"""Unified WebSocket transport for live binary frames and durable room sync."""
from __future__ import annotations

import asyncio
import gzip
import math
import struct
import time
import zlib
from dataclasses import dataclass, field
from uuid import UUID

from aiohttp import WSCloseCode, WSMsgType, web
from live import allocate_color, allocate_guest_slot, sanitize_color, sanitize_nickname

LIVE_FRAME_MAX_BYTES = 32 * 1024
HELLO_TIMEOUT_SECS = 5.0
MAX_ACTIVE_STROKES_PER_PEER = 32
MAX_CHECKPOINT_POINTS = 128
LIVE_SEND_TIMEOUT_SECS = 5.0
DURABLE_SEND_TIMEOUT_SECS = 30.0

OP_CURSOR = 0x01
OP_HIDE = 0x02
OP_INK_BEGIN = 0x03
OP_INK_POINTS = 0x04
OP_INK_ABS_POINTS = 0x05
OP_INK_END = 0x06
OP_INK_CANCEL = 0x07
OP_LASER = 0x08
OP_ACTIVITY = 0x09
OP_DURABLE_C2S_GZIP = 0x10
OP_DURABLE_S2C_GZIP = 0x11

_CURSOR_STRUCT = struct.Struct("<Bdd")
_CURSOR_W_STRUCT = struct.Struct("<Bddf")
_INK_BEGIN_TAIL_STRUCT = struct.Struct("<ddBfBBBB")
_DELTA_POINT_STRUCT = struct.Struct("<hhB")
_ABS_POINT_STRUCT = struct.Struct("<ddB")
_LASER_HEAD_STRUCT = struct.Struct("<HddB")
_BOUNDS_STRUCT = struct.Struct("<dddd")
_U16_STRUCT = struct.Struct("<H")
_BROADCAST_PREFIX_STRUCT = struct.Struct("<BH")


def _valid_coord(value: float) -> bool:
    return math.isfinite(value) and -1e9 <= value <= 1e9


def _valid_width(value: float) -> bool:
    return math.isfinite(value) and 0.0 <= value <= 1e5


def _decimate_points(
    points: list[tuple[float, float, int]],
    max_points: int = MAX_CHECKPOINT_POINTS,
) -> list[tuple[float, float, int]]:
    while len(points) > max_points:
        last = points[-1]
        odd_last = (len(points) - 1) % 2 != 0
        points = points[::2]
        if odd_last:
            points.append(last)
    return points


@dataclass
class ActiveStroke:
    stroke_id: str
    flags: int
    width: float
    rgba: tuple[int, int, int, int]
    points: list[tuple[float, float, int]]
    last_x: float
    last_y: float


@dataclass
class WsPeer:
    peer_id: int
    client: str
    name: str
    color: str
    ws: web.WebSocketResponse
    tool: int = 0
    guest_num: int | None = None
    cursor: tuple[int, float, float, float] | None = None
    active_strokes: dict[str, ActiveStroke] = field(default_factory=dict)
    activity: tuple[int, tuple[float, float, float, float] | None] | None = None
    send_lock: asyncio.Lock = field(default_factory=asyncio.Lock)

    def badge(self) -> dict:
        return {
            "peer_id": self.peer_id,
            "client": self.client,
            "name": self.name,
            "color": self.color,
            "tool": self.tool,
        }

    async def send_frame(
        self,
        is_binary: bool,
        data: bytes | str,
        *,
        timeout: float = DURABLE_SEND_TIMEOUT_SECS,
    ) -> bool:
        if self.ws.closed:
            return False
        async with self.send_lock:
            return await self._send_unlocked(is_binary, data, timeout=timeout)

    async def _send_unlocked(
        self,
        is_binary: bool,
        data: bytes | str,
        *,
        timeout: float = DURABLE_SEND_TIMEOUT_SECS,
    ) -> bool:
        if self.ws.closed:
            return False
        try:
            coro = self.ws.send_bytes(data) if is_binary else self.ws.send_str(data)
            await asyncio.wait_for(coro, timeout=timeout)
            return True
        except (asyncio.TimeoutError, ConnectionResetError, RuntimeError, OSError):
            return False

    async def close(
        self,
        code: int = WSCloseCode.GOING_AWAY,
        message: bytes = b"",
    ) -> None:
        if self.ws.closed:
            return
        try:
            await asyncio.wait_for(self.ws.close(code=code, message=message), timeout=2.0)
        except (asyncio.TimeoutError, ConnectionResetError, RuntimeError, OSError):
            pass


def _encode_json_frame_sync(
    payload: dict,
    dump_fn,
    gzip_min_bytes: int,
) -> tuple[bool, bytes | str]:
    raw = dump_fn(payload)
    if len(raw) >= gzip_min_bytes:
        return True, bytes([OP_DURABLE_S2C_GZIP]) + gzip.compress(raw, compresslevel=5)
    return False, raw.decode("utf-8")


async def _prepare_json_frame(
    payload: dict,
    dump_fn,
    gzip_min_bytes: int,
    *,
    offload: bool = True,
) -> tuple[bool, bytes | str]:
    if offload:
        return await asyncio.to_thread(_encode_json_frame_sync, payload, dump_fn, gzip_min_bytes)
    return _encode_json_frame_sync(payload, dump_fn, gzip_min_bytes)


def _encode_cursor_replay(peer_id: int, cursor: tuple[int, float, float, float]) -> bytes:
    tool, x, y, width = cursor
    if width > 0.0:
        return _BROADCAST_PREFIX_STRUCT.pack(OP_CURSOR, peer_id) + _CURSOR_W_STRUCT.pack(
            tool, x, y, width
        )
    return _BROADCAST_PREFIX_STRUCT.pack(OP_CURSOR, peer_id) + _CURSOR_STRUCT.pack(tool, x, y)


def _encode_ink_begin_replay(peer_id: int, stroke: ActiveStroke) -> bytes:
    id_bytes = stroke.stroke_id.encode("utf-8")
    x0, y0, p0 = stroke.points[0]
    r, g, b, a = stroke.rgba
    return (
        struct.pack("<BHBB", OP_INK_BEGIN, peer_id, stroke.flags, len(id_bytes))
        + id_bytes
        + _INK_BEGIN_TAIL_STRUCT.pack(x0, y0, p0, stroke.width, r, g, b, a)
    )


def _encode_ink_abs_points_replay(peer_id: int, stroke: ActiveStroke) -> bytes:
    id_bytes = stroke.stroke_id.encode("utf-8")
    tail = stroke.points[1:]
    parts = [
        struct.pack("<BHB", OP_INK_ABS_POINTS, peer_id, len(id_bytes)),
        id_bytes,
        _U16_STRUCT.pack(len(tail)),
    ]
    for x, y, p in tail:
        parts.append(_ABS_POINT_STRUCT.pack(x, y, p))
    return b"".join(parts)


def _encode_activity_replay(
    peer_id: int,
    activity: tuple[int, tuple[float, float, float, float] | None],
) -> bytes:
    mode, bounds = activity
    if bounds is None:
        return struct.pack("<BHBB", OP_ACTIVITY, peer_id, mode, 0)
    x0, y0, x1, y1 = bounds
    return struct.pack("<BHBB", OP_ACTIVITY, peer_id, mode, 1) + _BOUNDS_STRUCT.pack(x0, y0, x1, y1)


def _snapshot_peer_replay_frames(other: WsPeer) -> list[bytes]:
    frames: list[bytes] = []
    if other.cursor is not None:
        frames.append(_encode_cursor_replay(other.peer_id, other.cursor))
    for stroke in other.active_strokes.values():
        if not stroke.points:
            continue
        frames.append(_encode_ink_begin_replay(other.peer_id, stroke))
        if len(stroke.points) > 1:
            frames.append(_encode_ink_abs_points_replay(other.peer_id, stroke))
    if other.activity is not None:
        frames.append(_encode_activity_replay(other.peer_id, other.activity))
    return frames


def _parse_and_apply_live_frame(peer: WsPeer, data: bytes) -> bytes | None:
    """Validate binary live frame, update peer checkpoint, return S->C frame or None."""
    if not data or len(data) > LIVE_FRAME_MAX_BYTES:
        return None
    opcode = data[0]
    payload = memoryview(data)[1:]
    plen = len(payload)

    if opcode == OP_CURSOR:
        if plen == _CURSOR_STRUCT.size:
            tool, x, y = _CURSOR_STRUCT.unpack(payload)
            width = 0.0
        elif plen == _CURSOR_W_STRUCT.size:
            tool, x, y, width = _CURSOR_W_STRUCT.unpack(payload)
            if not _valid_width(width):
                return None
        else:
            return None
        if tool > 6 or not _valid_coord(x) or not _valid_coord(y):
            return None
        peer.tool = tool
        peer.cursor = (tool, x, y, width)
        return _BROADCAST_PREFIX_STRUCT.pack(OP_CURSOR, peer.peer_id) + data[1:]

    if opcode == OP_HIDE:
        if plen != 0:
            return None
        peer.cursor = None
        return _BROADCAST_PREFIX_STRUCT.pack(OP_HIDE, peer.peer_id)

    if opcode == OP_INK_BEGIN:
        if plen < 2 + 1 + _INK_BEGIN_TAIL_STRUCT.size:
            return None
        flags = payload[0]
        id_len = payload[1]
        if not 1 <= id_len <= 100 or plen != 2 + id_len + _INK_BEGIN_TAIL_STRUCT.size:
            return None
        try:
            stroke_id = bytes(payload[2 : 2 + id_len]).decode("utf-8")
        except UnicodeDecodeError:
            return None
        x, y, p, width, r, g, b, a = _INK_BEGIN_TAIL_STRUCT.unpack_from(payload, 2 + id_len)
        if not _valid_coord(x) or not _valid_coord(y) or not _valid_width(width):
            return None
        peer.active_strokes.pop(stroke_id, None)
        if len(peer.active_strokes) >= MAX_ACTIVE_STROKES_PER_PEER:
            oldest = next(iter(peer.active_strokes))
            del peer.active_strokes[oldest]
        peer.active_strokes[stroke_id] = ActiveStroke(
            stroke_id=stroke_id,
            flags=flags,
            width=width,
            rgba=(r, g, b, a),
            points=[(x, y, p)],
            last_x=x,
            last_y=y,
        )
        return _BROADCAST_PREFIX_STRUCT.pack(OP_INK_BEGIN, peer.peer_id) + data[1:]

    if opcode == OP_INK_POINTS:
        if plen < 1 + 1 + 2 + _DELTA_POINT_STRUCT.size:
            return None
        id_len = payload[0]
        if not 1 <= id_len <= 100 or plen < 1 + id_len + 2:
            return None
        try:
            stroke_id = bytes(payload[1 : 1 + id_len]).decode("utf-8")
        except UnicodeDecodeError:
            return None
        count = _U16_STRUCT.unpack_from(payload, 1 + id_len)[0]
        points_offset = 1 + id_len + 2
        if not 1 <= count <= 256 or plen != points_offset + count * _DELTA_POINT_STRUCT.size:
            return None
        stroke = peer.active_strokes.get(stroke_id)
        if stroke is not None:
            lx = stroke.last_x
            ly = stroke.last_y
            pts = stroke.points
            for dx10, dy10, p in _DELTA_POINT_STRUCT.iter_unpack(payload[points_offset:]):
                lx += dx10 / 10.0
                ly += dy10 / 10.0
                pts.append((lx, ly, p))
            stroke.last_x = lx
            stroke.last_y = ly
            if len(pts) > MAX_CHECKPOINT_POINTS:
                stroke.points = _decimate_points(pts)
        return _BROADCAST_PREFIX_STRUCT.pack(OP_INK_POINTS, peer.peer_id) + data[1:]

    if opcode == OP_INK_ABS_POINTS:
        if plen < 1 + 1 + 2 + _ABS_POINT_STRUCT.size:
            return None
        id_len = payload[0]
        if not 1 <= id_len <= 100 or plen < 1 + id_len + 2:
            return None
        try:
            stroke_id = bytes(payload[1 : 1 + id_len]).decode("utf-8")
        except UnicodeDecodeError:
            return None
        count = _U16_STRUCT.unpack_from(payload, 1 + id_len)[0]
        points_offset = 1 + id_len + 2
        if not 1 <= count <= 256 or plen != points_offset + count * _ABS_POINT_STRUCT.size:
            return None
        parsed_points: list[tuple[float, float, int]] = []
        for x, y, p in _ABS_POINT_STRUCT.iter_unpack(payload[points_offset:]):
            if not _valid_coord(x) or not _valid_coord(y):
                return None
            parsed_points.append((x, y, p))
        stroke = peer.active_strokes.get(stroke_id)
        if stroke is not None:
            stroke.points.extend(parsed_points)
            stroke.last_x = parsed_points[-1][0]
            stroke.last_y = parsed_points[-1][1]
            if len(stroke.points) > MAX_CHECKPOINT_POINTS:
                stroke.points = _decimate_points(stroke.points)
        return _BROADCAST_PREFIX_STRUCT.pack(OP_INK_ABS_POINTS, peer.peer_id) + data[1:]

    if opcode in (OP_INK_END, OP_INK_CANCEL):
        if plen < 2:
            return None
        id_len = payload[0]
        if not 1 <= id_len <= 100 or plen != 1 + id_len:
            return None
        try:
            stroke_id = bytes(payload[1:]).decode("utf-8")
        except UnicodeDecodeError:
            return None
        peer.active_strokes.pop(stroke_id, None)
        return _BROADCAST_PREFIX_STRUCT.pack(opcode, peer.peer_id) + data[1:]

    if opcode == OP_LASER:
        if plen < _LASER_HEAD_STRUCT.size:
            return None
        count, base_x, base_y, _base_p = _LASER_HEAD_STRUCT.unpack_from(payload, 0)
        if (
            not 1 <= count <= 256
            or not _valid_coord(base_x)
            or not _valid_coord(base_y)
            or plen != _LASER_HEAD_STRUCT.size + (count - 1) * _DELTA_POINT_STRUCT.size
        ):
            return None
        return _BROADCAST_PREFIX_STRUCT.pack(OP_LASER, peer.peer_id) + data[1:]

    if opcode == OP_ACTIVITY:
        if plen < 2:
            return None
        mode = payload[0]
        has_bounds = payload[1]
        if mode not in (0, 1) or has_bounds not in (0, 1):
            return None
        if has_bounds == 0:
            if plen != 2:
                return None
            peer.activity = (mode, None)
        else:
            if plen != 2 + _BOUNDS_STRUCT.size:
                return None
            x0, y0, x1, y1 = _BOUNDS_STRUCT.unpack_from(payload, 2)
            if (
                not _valid_coord(x0)
                or not _valid_coord(y0)
                or not _valid_coord(x1)
                or not _valid_coord(y1)
                or x0 > x1
                or y0 > y1
            ):
                return None
            peer.activity = (mode, (x0, y0, x1, y1))
        return _BROADCAST_PREFIX_STRUCT.pack(OP_ACTIVITY, peer.peer_id) + data[1:]

    return None


@dataclass
class WsRoom:
    peers_by_id: dict[int, WsPeer] = field(default_factory=dict)
    peers_by_client: dict[str, WsPeer] = field(default_factory=dict)
    next_peer_id: int = 1
    _tasks: set[asyncio.Task] = field(default_factory=set)

    def spawn(self, coro) -> asyncio.Task:
        task = asyncio.create_task(coro)
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)
        return task

    def client_ids(self) -> set[str]:
        return set(self.peers_by_client.keys())

    def has_other_peers(self, exclude_client: str) -> bool:
        for peer in self.peers_by_id.values():
            if peer.client != exclude_client and not peer.ws.closed:
                return True
        return False

    def roster(self) -> list[dict]:
        return [peer.badge() for peer in self.peers_by_id.values()]

    def allocate_peer_id(self) -> int:
        for _ in range(65535):
            pid = self.next_peer_id
            self.next_peer_id = 1 if pid >= 65535 else pid + 1
            if pid not in self.peers_by_id:
                return pid
        raise RuntimeError("No peer_id available")

    def add_peer(
        self,
        client: str,
        ws: web.WebSocketResponse,
        nickname: str | None = None,
        custom_color: str | None = None,
    ) -> tuple[WsPeer, WsPeer | None]:
        replaced = self.peers_by_client.pop(client, None)
        if replaced is not None:
            self.peers_by_id.pop(replaced.peer_id, None)
        peer_id = self.allocate_peer_id()
        used_guests = {p.guest_num for p in self.peers_by_id.values() if p.guest_num is not None}
        used_colors = {p.color for p in self.peers_by_id.values()}
        if nickname is None:
            guest_num = allocate_guest_slot(used_guests)
            name = f"Гость #{guest_num}"
            color = custom_color or allocate_color(used_colors, guest_num)
        else:
            guest_num = None
            name = nickname
            color = custom_color or allocate_color(used_colors, len(self.peers_by_id) + 1)
        peer = WsPeer(
            peer_id=peer_id,
            client=client,
            name=name,
            color=color,
            ws=ws,
            guest_num=guest_num,
        )
        self.peers_by_id[peer_id] = peer
        self.peers_by_client[client] = peer
        return peer, replaced

    def remove_peer(self, peer: WsPeer) -> bool:
        if self.peers_by_id.get(peer.peer_id) is not peer:
            return False
        del self.peers_by_id[peer.peer_id]
        if self.peers_by_client.get(peer.client) is peer:
            del self.peers_by_client[peer.client]
        return True

    def clear_committed_strokes(self, client: str, upserts_keys, deletes) -> None:
        peer = self.peers_by_client.get(client)
        if peer is None or not peer.active_strokes:
            return
        for key in upserts_keys:
            peer.active_strokes.pop(key, None)
        for key in deletes:
            peer.active_strokes.pop(key, None)

    async def broadcast_binary(self, exclude_peer_id: int, frame: bytes) -> None:
        targets = [
            p for p in self.peers_by_id.values()
            if p.peer_id != exclude_peer_id and not p.ws.closed
        ]
        if not targets:
            return
        await asyncio.gather(
            *(p.send_frame(True, frame, timeout=LIVE_SEND_TIMEOUT_SECS) for p in targets),
            return_exceptions=True,
        )

    async def broadcast_peers(self, dump_fn, *, exclude_peer_id: int | None = None) -> None:
        targets = [
            p for p in self.peers_by_id.values()
            if (exclude_peer_id is None or p.peer_id != exclude_peer_id) and not p.ws.closed
        ]
        if not targets:
            return
        text = dump_fn({"type": "peers", "peers": self.roster()}).decode("utf-8")
        await asyncio.gather(
            *(p.send_frame(False, text, timeout=LIVE_SEND_TIMEOUT_SECS) for p in targets),
            return_exceptions=True,
        )

    async def broadcast_durable(
        self,
        *,
        exclude_client: str,
        revision: int,
        event: dict,
        dump_fn,
        gzip_min_bytes: int,
    ) -> None:
        targets = [
            p for p in self.peers_by_id.values()
            if p.client != exclude_client and not p.ws.closed
        ]
        if not targets:
            return
        payload = {"type": "durable", "revision": revision, "events": [event]}
        is_binary, encoded = await _prepare_json_frame(payload, dump_fn, gzip_min_bytes)
        # Re-filter closed peers after thread offload.
        targets = [p for p in targets if not p.ws.closed]
        if not targets:
            return
        await asyncio.gather(
            *(p.send_frame(is_binary, encoded, timeout=DURABLE_SEND_TIMEOUT_SECS) for p in targets),
            return_exceptions=True,
        )

    async def close_all(
        self,
        code: int = WSCloseCode.GOING_AWAY,
        message: bytes = b"",
    ) -> None:
        peers = list(self.peers_by_id.values())
        self.peers_by_id.clear()
        self.peers_by_client.clear()
        for task in list(self._tasks):
            task.cancel()
        if peers:
            await asyncio.gather(
                *(p.close(code=code, message=message) for p in peers),
                return_exceptions=True,
            )
        if self._tasks:
            await asyncio.gather(*list(self._tasks), return_exceptions=True)


def _is_canonical_uuid(value) -> bool:
    if not isinstance(value, str):
        return False
    try:
        return str(UUID(value)) == value
    except (ValueError, TypeError, AttributeError):
        return False


def make_ws_handler(server_mod):
    async def _send_error(
        ws_or_peer,
        *,
        seq: int | None,
        status: int,
        message: str,
    ) -> None:
        text = server_mod.dump_compact(
            {"type": "error", "seq": seq, "status": status, "message": message}
        ).decode("utf-8")
        if isinstance(ws_or_peer, WsPeer):
            await ws_or_peer.send_frame(False, text, timeout=LIVE_SEND_TIMEOUT_SECS)
        else:
            if not ws_or_peer.closed:
                try:
                    await asyncio.wait_for(ws_or_peer.send_str(text), timeout=LIVE_SEND_TIMEOUT_SECS)
                except (asyncio.TimeoutError, ConnectionResetError, RuntimeError, OSError):
                    pass

    async def _handle_json_message(
        rooms: dict,
        room_token: str,
        room,
        peer: WsPeer,
        data: dict,
        raw: bytes,
    ) -> bool:
        """Handle decoded JSON message. Returns False if the connection should close."""
        msg_type = data.get("type")
        if msg_type == "ping":
            pong = server_mod.dump_compact({"type": "pong"}).decode("utf-8")
            await peer.send_frame(False, pong, timeout=LIVE_SEND_TIMEOUT_SECS)
            return True

        if msg_type != "commit":
            await _send_error(peer, seq=None, status=400, message="Unsupported message type")
            return True

        seq_raw = data.get("seq")
        reply_seq = seq_raw if type(seq_raw) is int else None
        since = data.get("since")
        upserts = data.get("upserts", {})
        deletes = data.get("deletes", [])

        if len(raw) >= server_mod.GZIP_MIN_BYTES:
            raw_hash = await asyncio.to_thread(server_mod._sha256_digest, raw)
        else:
            raw_hash = server_mod._sha256_digest(raw)

        try:
            revision, pending, _committed = await server_mod.apply_durable_commit(
                rooms=rooms,
                room_token=room_token,
                room=room,
                client=peer.client,
                seq=seq_raw,
                since=since,
                upserts=upserts,
                deletes=deletes,
                raw_hash=raw_hash,
                raw_len=len(raw),
            )
        except web.HTTPException as err:
            await _send_error(
                peer,
                seq=reply_seq,
                status=err.status,
                message=err.text or "",
            )
            return err.status != 404

        ack_payload = {
            "type": "ack",
            "seq": seq_raw,
            "revision": revision,
            "events": pending,
        }
        offload = bool(pending) or len(raw) >= server_mod.GZIP_MIN_BYTES
        is_binary, encoded = await _prepare_json_frame(
            ack_payload,
            server_mod.dump_compact,
            server_mod.GZIP_MIN_BYTES,
            offload=offload,
        )
        await peer.send_frame(is_binary, encoded, timeout=DURABLE_SEND_TIMEOUT_SECS)
        return True

    async def ws_handler(request: web.Request) -> web.StreamResponse:
        room_token = request.match_info["room"]
        rooms = request.app[server_mod.ROOMS]
        room = rooms.get(room_token)
        if room is None:
            raise web.HTTPNotFound(text="Room not found or expired")
        room.touched = time.monotonic()
        room.updated_at = time.time()

        ws = web.WebSocketResponse(
            heartbeat=15.0,
            max_msg_size=server_mod.REQUEST_MAX_BYTES + 1024,
        )
        ws.headers["Cache-Control"] = "no-store"
        ws.headers["X-Content-Type-Options"] = "nosniff"
        await ws.prepare(request)

        # 1. Wait for initial "hello" text JSON frame within 5.0 seconds.
        try:
            first_msg = await asyncio.wait_for(ws.receive(), timeout=HELLO_TIMEOUT_SECS)
        except asyncio.TimeoutError:
            await _send_error(ws, seq=None, status=400, message="Handshake timeout")
            await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Handshake timeout")
            return ws

        if first_msg.type != WSMsgType.TEXT:
            if not ws.closed:
                await _send_error(ws, seq=None, status=400, message="Expected hello text frame")
                await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Invalid hello")
            return ws

        try:
            hello = server_mod.load_json_strict(first_msg.data)
        except (ValueError, UnicodeError, RecursionError):
            await _send_error(ws, seq=None, status=400, message="Invalid JSON")
            await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Invalid JSON")
            return ws

        if not isinstance(hello, dict) or hello.get("type") != "hello":
            await _send_error(ws, seq=None, status=400, message="Expected hello message")
            await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Invalid hello")
            return ws

        client = hello.get("client")
        since = hello.get("since")
        try:
            nickname = sanitize_nickname(hello.get("name"))
            custom_color = sanitize_color(hello.get("color"))
        except ValueError as err:
            await _send_error(ws, seq=None, status=400, message=str(err))
            await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Invalid hello")
            return ws
        if not _is_canonical_uuid(client) or type(since) is not int or since < 0:
            await _send_error(ws, seq=None, status=400, message="Invalid hello parameters")
            await ws.close(code=WSCloseCode.POLICY_VIOLATION, message=b"Invalid hello")
            return ws

        if rooms.get(room_token) is not room:
            await _send_error(ws, seq=None, status=404, message="Room not found or expired")
            await ws.close(code=WSCloseCode.GOING_AWAY, message=b"Room not found")
            return ws

        # 2. Enforce MAX_PEERS across active WS peers and non-stale HTTP clients.
        now = time.monotonic()
        active_peers = room.clients.keys() | room.active_waiters | room.ws.client_ids()
        if client not in active_peers and len(active_peers) >= server_mod.MAX_PEERS:
            server_mod.prune_stale_clients(room, now)
            active_peers = room.clients.keys() | room.active_waiters | room.ws.client_ids()
            if len(active_peers) >= server_mod.MAX_PEERS:
                await _send_error(
                    ws,
                    seq=None,
                    status=503,
                    message="Participant limit reached",
                )
                await ws.close(code=WSCloseCode.TRY_AGAIN_LATER, message=b"Participant limit reached")
                return ws

        room.touched = now
        room.updated_at = time.time()

        # 3. Register peer and snapshot initial durable catchup + active peers' replay frames.
        peer, replaced = room.ws.add_peer(client, ws, nickname=nickname, custom_color=custom_color)
        if replaced is not None:
            room.ws.spawn(
                replaced.close(code=WSCloseCode.OK, message=b"Replaced")
            )

        try:
            async with peer.send_lock:
                if (
                    since > room.revision
                    or (room.events and since < room.events[0]["revision"] - 1)
                    or (not room.events and since < room.revision)
                ):
                    resync = True
                    events = []
                else:
                    resync = False
                    events = [e for e in room.events if e["revision"] > since]

                welcome_payload = {
                    "type": "welcome",
                    "peer_id": peer.peer_id,
                    "revision": room.revision,
                    "resync": resync,
                    "peers": room.ws.roster(),
                    "events": events,
                }
                replay_frames: list[bytes] = []
                for other in room.ws.peers_by_id.values():
                    if other.peer_id != peer.peer_id:
                        replay_frames.extend(_snapshot_peer_replay_frames(other))

                is_binary, encoded_welcome = await _prepare_json_frame(
                    welcome_payload,
                    server_mod.dump_compact,
                    server_mod.GZIP_MIN_BYTES,
                    offload=bool(events),
                )
                ok = await peer._send_unlocked(
                    is_binary,
                    encoded_welcome,
                    timeout=DURABLE_SEND_TIMEOUT_SECS,
                )
                if not ok:
                    return ws
                for frame in replay_frames:
                    if not await peer._send_unlocked(True, frame, timeout=LIVE_SEND_TIMEOUT_SECS):
                        return ws

            # Broadcast updated roster to all OTHER connected WS peers.
            await room.ws.broadcast_peers(server_mod.dump_compact, exclude_peer_id=peer.peer_id)

            # 4. Main receive loop.
            async for msg in ws:
                if rooms.get(room_token) is not room:
                    await _send_error(peer, seq=None, status=404, message="Room not found or expired")
                    break

                if msg.type == WSMsgType.BINARY:
                    raw_bytes = msg.data
                    if not raw_bytes:
                        continue
                    opcode = raw_bytes[0]
                    if opcode == OP_DURABLE_C2S_GZIP:
                        gz_payload = raw_bytes[1:]
                        max_bytes = server_mod.REQUEST_MAX_BYTES
                        if len(gz_payload) > max_bytes:
                            await _send_error(peer, seq=None, status=413, message="Payload too large")
                            continue
                        try:
                            data, raw = await asyncio.to_thread(
                                server_mod._decode_json_body, gz_payload, True, max_bytes
                            )
                        except server_mod._PayloadTooLargeError:
                            await _send_error(peer, seq=None, status=413, message="Payload too large")
                            continue
                        except zlib.error:
                            await _send_error(peer, seq=None, status=400, message="Invalid gzip body")
                            continue
                        except (ValueError, UnicodeError, RecursionError):
                            await _send_error(peer, seq=None, status=400, message="Invalid JSON")
                            continue
                        if not isinstance(data, dict):
                            await _send_error(peer, seq=None, status=400, message="Expected an object")
                            continue
                        keep_open = await _handle_json_message(rooms, room_token, room, peer, data, raw)
                        if not keep_open:
                            break
                    elif OP_CURSOR <= opcode <= OP_ACTIVITY:
                        room.touched = time.monotonic()
                        out_frame = _parse_and_apply_live_frame(peer, raw_bytes)
                        if out_frame is not None:
                            await room.ws.broadcast_binary(peer.peer_id, out_frame)
                    # Unknown binary opcodes are dropped safely.

                elif msg.type == WSMsgType.TEXT:
                    raw_text = msg.data
                    raw_bytes = raw_text.encode("utf-8")
                    if len(raw_bytes) > server_mod.REQUEST_MAX_BYTES:
                        await _send_error(peer, seq=None, status=413, message="Payload too large")
                        continue
                    try:
                        if len(raw_bytes) >= server_mod.GZIP_MIN_BYTES:
                            data, raw_bytes = await asyncio.to_thread(
                                server_mod._decode_json_body,
                                raw_bytes,
                                False,
                                server_mod.REQUEST_MAX_BYTES,
                            )
                        else:
                            data = server_mod.load_json_strict(raw_text)
                    except (ValueError, UnicodeError, RecursionError):
                        await _send_error(peer, seq=None, status=400, message="Invalid JSON")
                        continue
                    if not isinstance(data, dict):
                        await _send_error(peer, seq=None, status=400, message="Expected an object")
                        continue
                    keep_open = await _handle_json_message(rooms, room_token, room, peer, data, raw_bytes)
                    if not keep_open:
                        break

                elif msg.type in (WSMsgType.CLOSE, WSMsgType.CLOSING, WSMsgType.CLOSED, WSMsgType.ERROR):
                    break
        finally:
            removed = room.ws.remove_peer(peer)
            if removed and rooms.get(room_token) is room:
                room.ws.spawn(room.ws.broadcast_peers(server_mod.dump_compact))
            if not ws.closed:
                try:
                    await peer.close(code=WSCloseCode.OK)
                except asyncio.CancelledError:
                    pass

        return ws

    return ws_handler
