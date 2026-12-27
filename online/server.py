#!/usr/bin/env python3
"""Ephemeral, capability-protected Rnote collaboration rooms (protocol v1)."""
import argparse
import asyncio
import gzip
import hashlib
import json
import math
import os
import secrets
import shutil
import sys
import time
import unicodedata
import zlib
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path

from aiohttp import WSCloseCode, http_exceptions, web
from live import MAX_BODY as LIVE_MAX_BODY
from live import LiveRoom
from ws import WsRoom, make_ws_handler

MAX_STROKES = 20_000
MAX_ROOMS = 100
MAX_PEERS = 32
MAX_ROOM_NAME_LEN = 80
MAX_STATE_BYTES = 24 * 1024 * 1024
MAX_BLOB_BYTES = 16 * 1024 * 1024
MAX_ROOM_BLOBS_BYTES = 128 * 1024 * 1024
MAX_ROOM_BLOBS = 512
_PNG_MAGIC = b"\x89PNG\r\n\x1a\n"
_JPEG_MAGIC = b"\xff\xd8\xff"
MAX_LOG_BYTES = 32 * 1024 * 1024
REQUEST_MAX_BYTES = MAX_STATE_BYTES + 1024 * 1024
GZIP_MIN_BYTES = 4096
MAX_WAIT_SECS = 15.0
TTL = 24 * 60 * 60
CLIENT_TTL = 5 * 60
AUTOSAVE_INTERVAL = 10.0
DEFAULT_STATE_DIR = Path(__file__).resolve().parent / "rooms_data"
VALID_STROKE_VARIANTS = frozenset({
    "brushstroke",
    "shapestroke",
    "textstroke",
    "vectorimage",
    "bitmapimage",
})
VALID_LAYER_STRINGS = frozenset({
    "highlighter",
    "image",
    "document",
    "Highlighter",
    "Image",
    "Document",
})
VALID_LAYER_DICT_KEYS = frozenset({
    "user_layer",
    "UserLayer",
})


@dataclass
class ClientRecord:
    seq: int
    since: int
    revision: int
    payload_hash: bytes
    last_seen: float


@dataclass
class Room:
    document_raw: bytes
    document_bytes: int
    stroke_raw: dict = field(default_factory=dict)
    stroke_sizes: dict = field(default_factory=dict)
    strokes_bytes: int = 0
    revision: int = 0
    events: deque = field(default_factory=lambda: deque(maxlen=512))
    event_sizes: deque = field(default_factory=lambda: deque(maxlen=512))
    clients: dict = field(default_factory=dict)
    log_bytes: int = 0
    touched: float = field(default_factory=time.monotonic)
    updated_at: float = field(default_factory=time.time)
    saved_updated_at: float = 0.0
    dirty: bool = False
    notify: asyncio.Condition = field(default_factory=asyncio.Condition)
    disk_lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    snapshot_cache_rev: int = -1
    snapshot_cache_plain: bytes | None = None
    snapshot_cache_gzip: bytes | None = None
    active_waiters: set[str] = field(default_factory=set)
    blobs: dict[str, bytes] = field(default_factory=dict)
    blobs_bytes: int = 0
    blob_lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    live: LiveRoom = field(default_factory=LiveRoom)
    ws: WsRoom = field(default_factory=WsRoom)
    name: str | None = None


class _PayloadTooLargeError(Exception):
    def __init__(self, actual_size: int):
        self.actual_size = actual_size


def _reject_json_constant(value: str):
    raise ValueError(f"Invalid JSON constant: {value}")


def _parse_finite_float(value: str) -> float:
    parsed = float(value)
    if not math.isfinite(parsed):
        raise ValueError(f"Non-finite JSON float: {value}")
    return parsed


def load_json_strict(raw: bytes | str):
    return json.loads(
        raw,
        parse_constant=_reject_json_constant,
        parse_float=_parse_finite_float,
    )


def dump_compact(obj) -> bytes:
    return json.dumps(obj, separators=(",", ":"), allow_nan=False).encode()


def stroke_entry_size(key: str, raw_bytes: bytes) -> int:
    return len(raw_bytes) + len(json.dumps(key, allow_nan=False).encode()) + 2


def decompress_gzip_limited(data: bytes, max_bytes: int) -> bytes:
    if not data:
        raise zlib.error("Empty gzip stream")
    dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
    chunks = []
    total = 0
    chunk_size = 64 * 1024
    decompress_step = 256 * 1024
    view = memoryview(data)
    offset = 0
    while offset < len(view):
        chunk = view[offset : offset + chunk_size]
        offset += chunk_size
        remaining = max_bytes - total
        piece = dec.decompress(chunk, min(remaining + 1, decompress_step))
        total += len(piece)
        if total > max_bytes:
            raise _PayloadTooLargeError(total)
        if piece:
            chunks.append(piece)
        while dec.unconsumed_tail:
            remaining = max_bytes - total
            piece = dec.decompress(
                dec.unconsumed_tail, min(remaining + 1, decompress_step)
            )
            total += len(piece)
            if total > max_bytes:
                raise _PayloadTooLargeError(total)
            if piece:
                chunks.append(piece)
        if dec.eof:
            if dec.unused_data or offset < len(view):
                raise zlib.error("Trailing data after gzip stream")
            break
    if not dec.eof:
        raise zlib.error("Truncated gzip stream")
    tail = dec.flush()
    total += len(tail)
    if total > max_bytes:
        raise _PayloadTooLargeError(total)
    if tail:
        chunks.append(tail)
    return b"".join(chunks)


def _decode_json_body(raw: bytes, is_gzip: bool, max_bytes: int):
    if is_gzip:
        raw = decompress_gzip_limited(raw, max_bytes)
    data = load_json_strict(raw)
    return data, raw


def _encode_json_payload(payload, accept_gzip: bool) -> tuple[bytes, bool]:
    raw = dump_compact(payload)
    if len(raw) >= GZIP_MIN_BYTES and accept_gzip:
        return gzip.compress(raw, compresslevel=5), True
    return raw, False


def _sha256_digest(raw: bytes) -> bytes:
    return hashlib.sha256(raw).digest()


def _serialize_upserts(upserts: dict) -> tuple[dict[str, bytes], dict[str, int]]:
    upsert_raw = {k: dump_compact(v) for k, v in upserts.items()}
    upsert_sizes = {k: stroke_entry_size(k, raw_v) for k, raw_v in upsert_raw.items()}
    return upsert_raw, upsert_sizes


def sanitize_room_name(raw) -> str | None:
    if raw is None:
        return None
    if not isinstance(raw, str):
        raise web.HTTPBadRequest(text="Invalid room name")
    replaced = "".join(
        " " if (ch in ("/", "\\", "\0") or unicodedata.category(ch) == "Cc") else ch
        for ch in raw
    )
    collapsed = " ".join(replaced.split())
    trimmed = collapsed.strip(". ")
    if not trimmed:
        return None
    truncated = trimmed[:MAX_ROOM_NAME_LEN].rstrip(". ")
    return truncated or None


def _build_snapshot_response_body(
    document_raw: bytes,
    stroke_items: list,
    revision: int,
    accept_gzip: bool,
    name: str | None = None,
) -> tuple[bytes, bytes | None]:
    parts = [
        b'{"protocol":1,"document":',
        document_raw,
        b',"strokes":{',
    ]
    for i, (key, val_raw) in enumerate(stroke_items):
        if i:
            parts.append(b",")
        parts.append(json.dumps(key, allow_nan=False).encode())
        parts.append(b":")
        parts.append(val_raw)
    parts.append(b'},"revision":')
    parts.append(str(revision).encode())
    if name is not None:
        parts.append(b',"name":')
        parts.append(json.dumps(name, allow_nan=False).encode())
    parts.append(b"}")
    plain = b"".join(parts)
    if len(plain) >= GZIP_MIN_BYTES and accept_gzip:
        return plain, gzip.compress(plain, compresslevel=5)
    return plain, None


def _serialize_initial_room(document: dict, strokes: dict):
    doc_raw = dump_compact(document)
    stroke_raw = {}
    stroke_sizes = {}
    strokes_bytes = 0
    for key, val in strokes.items():
        raw_v = dump_compact(val)
        size = stroke_entry_size(key, raw_v)
        stroke_raw[key] = raw_v
        stroke_sizes[key] = size
        strokes_bytes += size
    return doc_raw, stroke_raw, stroke_sizes, strokes_bytes


async def raw_json_response(request, raw: bytes, status: int = 200) -> web.Response:
    if len(raw) >= GZIP_MIN_BYTES and "gzip" in request.headers.get("Accept-Encoding", ""):
        compressed = await asyncio.to_thread(gzip.compress, raw, compresslevel=5)
        return web.Response(
            body=compressed,
            status=status,
            content_type="application/json",
            headers={"Content-Encoding": "gzip", "Vary": "Accept-Encoding"},
        )
    return web.Response(body=raw, status=status, content_type="application/json")


async def json_response(request, payload, status: int = 200) -> web.Response:
    accept_gzip = "gzip" in request.headers.get("Accept-Encoding", "")
    events = payload.get("events") if isinstance(payload, dict) else None
    if events:
        body, is_gzip = await asyncio.to_thread(_encode_json_payload, payload, accept_gzip)
        if is_gzip:
            return web.Response(
                body=body,
                status=status,
                content_type="application/json",
                headers={"Content-Encoding": "gzip", "Vary": "Accept-Encoding"},
            )
        return web.Response(body=body, status=status, content_type="application/json")
    raw = dump_compact(payload)
    return await raw_json_response(request, raw, status=status)


def validate_strokes(strokes):
    if not isinstance(strokes, dict) or len(strokes) > MAX_STROKES:
        raise web.HTTPBadRequest(text="Invalid stroke map")
    for key, value in strokes.items():
        if not isinstance(key, str) or not 1 <= len(key) <= 100:
            raise web.HTTPBadRequest(text="Invalid stroke id")
        if not isinstance(value, dict):
            raise web.HTTPBadRequest(text="Invalid stroke payload")
        keys = set(value)
        if not {"stroke", "layer"}.issubset(keys) or not keys.issubset({"stroke", "layer", "chrono_t"}):
            raise web.HTTPBadRequest(text="Invalid stroke payload")
        stroke_val = value["stroke"]
        if not isinstance(stroke_val, dict) or len(stroke_val) != 1:
            raise web.HTTPBadRequest(text="Invalid stroke structure")
        stroke_kind, stroke_body = next(iter(stroke_val.items()))
        if stroke_kind not in VALID_STROKE_VARIANTS or not isinstance(stroke_body, dict):
            raise web.HTTPBadRequest(text="Invalid stroke structure")
        if stroke_kind == "bitmapimage":
            image = stroke_body.get("image")
            if isinstance(image, dict) and "blob" in image and image["blob"] is not None:
                if not _is_valid_blob_id(image["blob"]):
                    raise web.HTTPBadRequest(text="Invalid blob id")
        elif stroke_kind == "brushstroke":
            path = stroke_body.get("path")
            if isinstance(path, dict) and "lineto_d1000" in path:
                if "segments" in path:
                    raise web.HTTPBadRequest(text="Invalid brushstroke path")
                deltas = path["lineto_d1000"]
                if (
                    not isinstance(deltas, list)
                    or not 3 <= len(deltas) <= 300_000
                    or len(deltas) % 3 != 0
                ):
                    raise web.HTTPBadRequest(text="Invalid brushstroke lineto_d1000")
                for item in deltas:
                    if type(item) is not int or abs(item) > 2_000_000_000_000:
                        raise web.HTTPBadRequest(text="Invalid brushstroke lineto_d1000 value")
        layer_val = value["layer"]
        if isinstance(layer_val, str):
            if layer_val not in VALID_LAYER_STRINGS:
                raise web.HTTPBadRequest(text="Invalid stroke layer")
        elif isinstance(layer_val, dict) and len(layer_val) == 1:
            layer_kind, layer_id = next(iter(layer_val.items()))
            if (
                layer_kind not in VALID_LAYER_DICT_KEYS
                or type(layer_id) is not int
                or not 0 <= layer_id <= 0xFFFFFFFF
            ):
                raise web.HTTPBadRequest(text="Invalid stroke layer")
        else:
            raise web.HTTPBadRequest(text="Invalid stroke layer")
        if "chrono_t" in value:
            chrono_t = value["chrono_t"]
            if chrono_t is not None and (type(chrono_t) is not int or not 0 <= chrono_t <= 0xFFFFFFFF):
                raise web.HTTPBadRequest(text="Invalid stroke chrono_t")


def _is_valid_room_token(token: str) -> bool:
    return (
        32 <= len(token) <= 100
        and all(ch.isalnum() or ch in "-_" for ch in token)
    )


def _is_valid_blob_id(blob_id: str) -> bool:
    return (
        isinstance(blob_id, str)
        and len(blob_id) == 64
        and all(ch in "0123456789abcdef" for ch in blob_id)
    )


def _detect_blob_content_type(data: bytes) -> str | None:
    if data.startswith(_PNG_MAGIC):
        return "image/png"
    if data.startswith(_JPEG_MAGIC):
        return "image/jpeg"
    return None


def _room_blobs_dir(state_dir: Path, token: str) -> Path:
    return state_dir / f"{token}.blobs"


def _save_blob_file(state_dir: Path, token: str, blob_id: str, data: bytes) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    blobs_dir = _room_blobs_dir(state_dir, token)
    blobs_dir.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(blobs_dir, 0o700)
    except OSError:
        pass
    target = blobs_dir / blob_id
    tmp = blobs_dir / f"{blob_id}.{secrets.token_hex(4)}.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
    except BaseException:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    os.replace(tmp, target)


def _load_room_blobs_from_dir(state_dir: Path, token: str) -> tuple[dict[str, bytes], int]:
    blobs: dict[str, bytes] = {}
    blobs_bytes = 0
    blobs_dir = _room_blobs_dir(state_dir, token)
    if not blobs_dir.is_dir():
        return blobs, blobs_bytes
    for path in sorted(blobs_dir.iterdir()):
        blob_id = path.name
        if not _is_valid_blob_id(blob_id):
            continue
        if len(blobs) >= MAX_ROOM_BLOBS:
            break
        try:
            if path.is_symlink() or not path.is_file():
                continue
            stat_size = path.stat().st_size
            if (
                stat_size == 0
                or stat_size > MAX_BLOB_BYTES
                or blobs_bytes + stat_size > MAX_ROOM_BLOBS_BYTES
            ):
                continue
            data = path.read_bytes()
        except OSError:
            continue
        if (
            not data
            or len(data) > MAX_BLOB_BYTES
            or blobs_bytes + len(data) > MAX_ROOM_BLOBS_BYTES
        ):
            continue
        if _detect_blob_content_type(data) is None:
            continue
        if hashlib.sha256(data).hexdigest() != blob_id:
            continue
        blobs[blob_id] = data
        blobs_bytes += len(data)
    return blobs, blobs_bytes


def _delete_room_blobs_dir(state_dir: Path, token: str) -> None:
    shutil.rmtree(_room_blobs_dir(state_dir, token), ignore_errors=True)


def _save_room_file(state_dir: Path, token: str, body: bytes) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    target = state_dir / f"{token}.json.gz"
    tmp = state_dir / f"{token}.{secrets.token_hex(4)}.tmp"
    compressed = gzip.compress(body, compresslevel=5)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(compressed)
            fh.flush()
            os.fsync(fh.fileno())
    except BaseException:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    os.replace(tmp, target)


def _delete_room_file(state_dir: Path, token: str) -> None:
    try:
        (state_dir / f"{token}.json.gz").unlink(missing_ok=True)
    except OSError:
        pass


def _serialize_room_for_disk(
    document_raw: bytes,
    stroke_items: list,
    revision: int,
    updated_at: float,
    name: str | None = None,
) -> bytes:
    if not math.isfinite(updated_at):
        raise ValueError("Non-finite updated_at")
    parts = [
        b'{"protocol":1,"document":',
        document_raw,
        b',"strokes":{',
    ]
    for i, (key, val_raw) in enumerate(stroke_items):
        if i:
            parts.append(b",")
        parts.append(json.dumps(key, allow_nan=False).encode())
        parts.append(b":")
        parts.append(val_raw)
    parts.append(b'},"revision":')
    parts.append(str(revision).encode())
    parts.append(b',"updated_at":')
    parts.append(f"{updated_at:.3f}".encode())
    if name is not None:
        parts.append(b',"name":')
        parts.append(json.dumps(name, allow_nan=False).encode())
    parts.append(b"}")
    return b"".join(parts)


def _load_rooms_from_dir(state_dir: Path) -> dict[str, Room]:
    rooms: dict[str, Room] = {}
    if not state_dir.exists():
        return rooms
    now_wall = time.time()
    now_mono = time.monotonic()
    for path in sorted(state_dir.glob("*.json.gz")):
        token = path.name[: -len(".json.gz")]
        if not _is_valid_room_token(token):
            continue
        if len(rooms) >= MAX_ROOMS:
            break
        try:
            raw_gz = path.read_bytes()
            raw = decompress_gzip_limited(raw_gz, REQUEST_MAX_BYTES)
            data = load_json_strict(raw)
            if not isinstance(data, dict) or data.get("protocol") != 1:
                continue
            updated_at_raw = data.get("updated_at", path.stat().st_mtime)
            if isinstance(updated_at_raw, bool) or not isinstance(updated_at_raw, (int, float)):
                continue
            updated_at = float(updated_at_raw)
            if not math.isfinite(updated_at):
                continue
            if now_wall - updated_at > TTL:
                path.unlink(missing_ok=True)
                _delete_room_blobs_dir(state_dir, token)
                continue
            document = data.get("document")
            strokes = data.get("strokes")
            revision = data.get("revision", 0)
            if (
                not isinstance(document, dict)
                or not isinstance(strokes, dict)
                or type(revision) is not int
                or revision < 0
                or len(strokes) > MAX_STROKES
            ):
                continue
            doc_raw, stroke_raw, stroke_sizes, strokes_bytes = _serialize_initial_room(
                document, strokes
            )
            doc_bytes = len(doc_raw)
            if doc_bytes + strokes_bytes > MAX_STATE_BYTES:
                continue
            blobs, blobs_bytes = _load_room_blobs_from_dir(state_dir, token)
            raw_name = data.get("name")
            name = sanitize_room_name(raw_name) if isinstance(raw_name, str) else None
            age = max(0.0, now_wall - updated_at)
            rooms[token] = Room(
                document_raw=doc_raw,
                document_bytes=doc_bytes,
                stroke_raw=stroke_raw,
                stroke_sizes=stroke_sizes,
                strokes_bytes=strokes_bytes,
                revision=revision,
                touched=now_mono - age,
                updated_at=updated_at,
                saved_updated_at=updated_at,
                dirty=False,
                blobs=blobs,
                blobs_bytes=blobs_bytes,
                name=name,
            )
        except Exception:
            continue
    return rooms


async def _flush_room(
    state_dir: Path,
    token: str,
    room: Room,
    rooms: dict[str, Room],
) -> None:
    async with room.disk_lock:
        if rooms.get(token) is not room:
            return
        revision = room.revision
        updated_at = room.updated_at
        document_raw = room.document_raw
        stroke_items = list(room.stroke_raw.items())
        name = room.name
        body = await asyncio.to_thread(
            _serialize_room_for_disk, document_raw, stroke_items, revision, updated_at, name
        )
        if rooms.get(token) is not room:
            return
        await asyncio.to_thread(_save_room_file, state_dir, token, body)
        if room.revision == revision:
            room.dirty = False
        room.saved_updated_at = max(room.saved_updated_at, updated_at)


async def read_json_body(request, max_bytes=None):
    if max_bytes is None:
        max_bytes = REQUEST_MAX_BYTES
    encodings = request.headers.getall("Content-Encoding", [])
    if len(encodings) > 1:
        raise web.HTTPBadRequest(text="Unsupported Content-Encoding")
    encoding = encodings[0].strip().lower() if encodings else ""
    if encoding not in ("", "identity", "gzip"):
        raise web.HTTPBadRequest(text="Unsupported Content-Encoding")
    is_gzip = encoding == "gzip"
    if request.content_length is not None and request.content_length > max_bytes:
        raise web.HTTPRequestEntityTooLarge(
            max_size=max_bytes, actual_size=request.content_length
        )
    body = bytearray()
    chunk_size = min(64 * 1024, max_bytes + 1)
    try:
        async for chunk in request.content.iter_chunked(chunk_size):
            if len(body) + len(chunk) > max_bytes:
                raise web.HTTPRequestEntityTooLarge(
                    max_size=max_bytes, actual_size=len(body) + len(chunk)
                )
            body.extend(chunk)
    except http_exceptions.ContentEncodingError:
        raise web.HTTPBadRequest(text="Invalid gzip body")
    raw = bytes(body)
    try:
        if is_gzip or len(raw) >= GZIP_MIN_BYTES:
            data, raw = await asyncio.to_thread(
                _decode_json_body, raw, is_gzip, max_bytes
            )
        else:
            data = load_json_strict(raw)
    except _PayloadTooLargeError as err:
        raise web.HTTPRequestEntityTooLarge(
            max_size=max_bytes, actual_size=err.actual_size
        )
    except zlib.error:
        raise web.HTTPBadRequest(text="Invalid gzip body")
    except (ValueError, UnicodeError, RecursionError):
        raise web.HTTPBadRequest(text="Invalid JSON")
    if not isinstance(data, dict):
        raise web.HTTPBadRequest(text="Expected an object")
    return data, raw


def get_room(request):
    room = request.app[ROOMS].get(request.match_info["room"])
    if room is None:
        raise web.HTTPNotFound(text="Room not found or expired")
    room.touched = time.monotonic()
    room.updated_at = time.time()
    return room


def prune_stale_clients(room: Room, now: float):
    active_ws = room.ws.client_ids()
    stale = [
        cid for cid, rec in room.clients.items()
        if now - rec.last_seen > CLIENT_TTL
        and cid not in active_ws
        and cid not in room.active_waiters
    ]
    for cid in stale:
        del room.clients[cid]


def filter_replay_events(events, client: str):
    # If every event in the window belongs to the caller itself, omit the redundant echo.
    if not any(event["client"] != client for event in events):
        return []
    return events


async def create(request):
    data, _ = await read_json_body(request)
    if data.get("protocol") != 1:
        raise web.HTTPBadRequest(text="Unsupported protocol")
    room_name = sanitize_room_name(data.get("name"))
    validate_strokes(data.get("strokes"))
    if not isinstance(data.get("document"), dict):
        raise web.HTTPBadRequest(text="Invalid document")
    if len(data["strokes"]) >= 64:
        doc_raw, stroke_raw, stroke_sizes, strokes_bytes = await asyncio.to_thread(
            _serialize_initial_room, data["document"], data["strokes"]
        )
    else:
        doc_raw, stroke_raw, stroke_sizes, strokes_bytes = _serialize_initial_room(
            data["document"], data["strokes"]
        )
    doc_bytes = len(doc_raw)
    total_size = doc_bytes + strokes_bytes
    if total_size > MAX_STATE_BYTES:
        raise web.HTTPRequestEntityTooLarge(max_size=MAX_STATE_BYTES, actual_size=total_size)
    rooms = request.app[ROOMS]
    if len(rooms) >= MAX_ROOMS:
        raise web.HTTPServiceUnavailable(text="Room limit reached")
    token = secrets.token_urlsafe(32)
    room = Room(
        document_raw=doc_raw,
        document_bytes=doc_bytes,
        stroke_raw=stroke_raw,
        stroke_sizes=stroke_sizes,
        strokes_bytes=strokes_bytes,
        dirty=True,
        name=room_name,
    )
    rooms[token] = room
    state_dir = request.app[STATE_DIR]
    if state_dir is not None:
        try:
            await _flush_room(state_dir, token, room, rooms)
        except OSError:
            pass
    resp_payload = {"room": token, "revision": 0}
    if room.name is not None:
        resp_payload["name"] = room.name
    return await json_response(request, resp_payload, status=201)


async def snapshot(request):
    room = get_room(request)
    accept_gzip = "gzip" in request.headers.get("Accept-Encoding", "")
    revision = room.revision
    if room.snapshot_cache_rev == revision and room.snapshot_cache_plain is not None:
        plain = room.snapshot_cache_plain
        if accept_gzip and len(plain) >= GZIP_MIN_BYTES:
            compressed = room.snapshot_cache_gzip
            if compressed is None:
                compressed = await asyncio.to_thread(gzip.compress, plain, compresslevel=5)
                if room.revision == revision:
                    room.snapshot_cache_rev = revision
                    room.snapshot_cache_plain = plain
                    room.snapshot_cache_gzip = compressed
            return web.Response(
                body=compressed,
                status=200,
                content_type="application/json",
                headers={"Content-Encoding": "gzip", "Vary": "Accept-Encoding"},
            )
        return web.Response(body=plain, status=200, content_type="application/json")

    document_raw = room.document_raw
    stroke_items = list(room.stroke_raw.items())
    room_name = room.name
    plain, compressed = await asyncio.to_thread(
        _build_snapshot_response_body, document_raw, stroke_items, revision, accept_gzip, room_name
    )
    if room.revision == revision:
        room.snapshot_cache_rev = revision
        room.snapshot_cache_plain = plain
        room.snapshot_cache_gzip = compressed
    if compressed is not None:
        return web.Response(
            body=compressed,
            status=200,
            content_type="application/json",
            headers={"Content-Encoding": "gzip", "Vary": "Accept-Encoding"},
        )
    return web.Response(body=plain, status=200, content_type="application/json")


async def apply_durable_commit(
    *,
    rooms: dict[str, Room],
    room_token: str,
    room: Room,
    client: str,
    seq,
    since,
    upserts,
    deletes,
    raw_hash: bytes,
    raw_len: int,
    wait_secs: float = 0.0,
) -> tuple[int, list[dict], dict | None]:
    if rooms.get(room_token) is not room:
        raise web.HTTPNotFound(text="Room not found or expired")
    if type(seq) is not int or seq < 1 or type(since) is not int or since < 0:
        raise web.HTTPBadRequest(text="Invalid sequence")
    if since > room.revision:
        raise web.HTTPConflict(text="Revision is ahead of server")
    if (
        (room.events and since < room.events[0]["revision"] - 1)
        or (not room.events and since < room.revision)
    ):
        raise web.HTTPConflict(text="History expired; save locally and rejoin")

    validate_strokes(upserts)
    if (not isinstance(deletes, list) or len(deletes) > MAX_STROKES
            or any(not isinstance(key, str) or not 1 <= len(key) <= 100 for key in deletes)):
        raise web.HTTPBadRequest(text="Invalid deletions")
    if set(upserts).intersection(deletes):
        raise web.HTTPBadRequest(text="Conflicting operations")

    now = time.monotonic()
    active_peers = room.clients.keys() | room.active_waiters | room.ws.client_ids()
    if client not in active_peers and len(active_peers) >= MAX_PEERS:
        prune_stale_clients(room, now)
        active_peers = room.clients.keys() | room.active_waiters | room.ws.client_ids()
        if len(active_peers) >= MAX_PEERS:
            raise web.HTTPServiceUnavailable(text="Participant limit reached")

    prev = room.clients.get(client)
    previous_seq = prev.seq if prev is not None else 0

    # Support idempotent retries when a response was lost in transit.
    if prev is not None and seq == previous_seq:
        if (
            prev.since == since
            and prev.payload_hash == raw_hash
            and (not room.events or prev.since >= room.events[0]["revision"] - 1)
        ):
            prev.last_seen = now
            replayed = [
                event for event in room.events
                if prev.since < event["revision"] <= prev.revision
            ]
            return prev.revision, filter_replay_events(replayed, client), None
        raise web.HTTPConflict(text="Unexpected sequence")

    if seq != previous_seq + 1:
        raise web.HTTPConflict(text="Unexpected sequence")

    pending = [event for event in room.events if event["revision"] > since]

    # Optional long-polling when idle and caught up.
    if not upserts and not deletes and not pending and wait_secs > 0:
        room.active_waiters.add(client)
        try:
            async with room.notify:
                await asyncio.wait_for(
                    room.notify.wait_for(
                        lambda: room.revision > since or rooms.get(room_token) is not room
                    ),
                    timeout=wait_secs,
                )
        except asyncio.TimeoutError:
            pass
        finally:
            room.active_waiters.discard(client)
        if rooms.get(room_token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if (
            (room.events and since < room.events[0]["revision"] - 1)
            or (not room.events and since < room.revision)
        ):
            raise web.HTTPConflict(text="History expired; save locally and rejoin")
        prev_after = room.clients.get(client)
        if seq != (prev_after.seq if prev_after is not None else 0) + 1:
            raise web.HTTPConflict(text="Unexpected sequence")
        now = time.monotonic()
        room.touched = now
        room.updated_at = time.time()
        pending = [event for event in room.events if event["revision"] > since]

    committed_event = None
    seen_deletes: set[str] = set()
    if upserts or deletes:
        if upserts:
            if raw_len >= GZIP_MIN_BYTES or len(upserts) >= 8:
                upsert_raw, upsert_sizes = await asyncio.to_thread(_serialize_upserts, upserts)
                if rooms.get(room_token) is not room:
                    raise web.HTTPNotFound(text="Room not found or expired")
                if since > room.revision:
                    raise web.HTTPConflict(text="Revision is ahead of server")
                if (
                    (room.events and since < room.events[0]["revision"] - 1)
                    or (not room.events and since < room.revision)
                ):
                    raise web.HTTPConflict(text="History expired; save locally and rejoin")
                prev_after = room.clients.get(client)
                if seq != (prev_after.seq if prev_after is not None else 0) + 1:
                    raise web.HTTPConflict(text="Unexpected sequence")
                now = time.monotonic()
                room.touched = now
                room.updated_at = time.time()
                pending = [event for event in room.events if event["revision"] > since]
            else:
                upsert_raw, upsert_sizes = _serialize_upserts(upserts)
        else:
            upsert_raw, upsert_sizes = {}, {}
        # Validate limits incrementally before committing. No await occurs during commit.
        next_count = len(room.stroke_raw)
        next_strokes_bytes = room.strokes_bytes
        for key, new_size in upsert_sizes.items():
            old_size = room.stroke_sizes.get(key)
            if old_size is None:
                next_count += 1
                next_strokes_bytes += new_size
            else:
                next_strokes_bytes += new_size - old_size
        for key in deletes:
            if key in seen_deletes:
                continue
            seen_deletes.add(key)
            old_size = room.stroke_sizes.get(key)
            if old_size is not None:
                next_count -= 1
                next_strokes_bytes -= old_size

        if next_count > MAX_STROKES:
            raise web.HTTPRequestEntityTooLarge(max_size=MAX_STROKES, actual_size=next_count)
        total_size = room.document_bytes + next_strokes_bytes
        if total_size > MAX_STATE_BYTES:
            raise web.HTTPRequestEntityTooLarge(max_size=MAX_STATE_BYTES, actual_size=total_size)

        # Commit mutations in place.
        room.stroke_raw.update(upsert_raw)
        room.stroke_sizes.update(upsert_sizes)
        for key in seen_deletes:
            room.stroke_raw.pop(key, None)
            room.stroke_sizes.pop(key, None)
        room.strokes_bytes = next_strokes_bytes
        room.revision += 1
        room.snapshot_cache_rev = -1
        room.snapshot_cache_plain = None
        room.snapshot_cache_gzip = None
        room.touched = now
        room.updated_at = time.time()
        room.dirty = True
        committed_event = {
            "revision": room.revision,
            "client": client,
            "upserts": upserts,
            "deletes": deletes,
        }
        event_size = sum(upsert_sizes.values()) + sum(len(k) + 3 for k in deletes) + 96
        while room.events and (
            len(room.events) >= 512 or room.log_bytes + event_size > MAX_LOG_BYTES
        ):
            room.events.popleft()
            room.log_bytes -= room.event_sizes.popleft()
        room.events.append(committed_event)
        room.event_sizes.append(event_size)
        room.log_bytes += event_size
        # Only echo the sender's own commit when concurrent foreign events preceded it
        # so the client resolves same-object conflicts in exact server order.
        if pending:
            pending.append(committed_event)

    room.clients[client] = ClientRecord(
        seq=seq,
        since=since,
        revision=room.revision,
        payload_hash=raw_hash,
        last_seen=now,
    )

    if committed_event is not None:
        room.ws.clear_committed_strokes(client, upserts.keys(), seen_deletes)
        async with room.notify:
            room.notify.notify_all()
        if room.ws.has_other_peers(client):
            await room.ws.broadcast_durable(
                exclude_client=client,
                revision=room.revision,
                event=committed_event,
                dump_fn=dump_compact,
                gzip_min_bytes=GZIP_MIN_BYTES,
            )

    return room.revision, pending, committed_event


async def exchange(request):
    room_token = request.match_info["room"]
    room = get_room(request)
    data, raw = await read_json_body(request)
    if len(raw) >= GZIP_MIN_BYTES:
        raw_hash = await asyncio.to_thread(_sha256_digest, raw)
    else:
        raw_hash = _sha256_digest(raw)
    if request.app[ROOMS].get(room_token) is not room:
        raise web.HTTPNotFound(text="Room not found or expired")

    client, seq, since = data.get("client"), data.get("seq"), data.get("since")
    if not isinstance(client, str) or not 16 <= len(client) <= 100:
        raise web.HTTPBadRequest(text="Invalid client")

    wait_raw = data.get("wait", 0)
    if isinstance(wait_raw, bool) or not isinstance(wait_raw, (int, float)):
        raise web.HTTPBadRequest(text="Invalid wait")
    try:
        wait_val = float(wait_raw)
    except OverflowError:
        raise web.HTTPBadRequest(text="Invalid wait")
    if not math.isfinite(wait_val) or wait_val < 0:
        raise web.HTTPBadRequest(text="Invalid wait")
    wait_secs = min(wait_val, MAX_WAIT_SECS)

    upserts, deletes = data.get("upserts", {}), data.get("deletes", [])
    revision, pending, _committed = await apply_durable_commit(
        rooms=request.app[ROOMS],
        room_token=room_token,
        room=room,
        client=client,
        seq=seq,
        since=since,
        upserts=upserts,
        deletes=deletes,
        raw_hash=raw_hash,
        raw_len=len(raw),
        wait_secs=wait_secs,
    )
    return await json_response(request, {"revision": revision, "events": pending})


async def exchange_live(request):
    token = request.match_info['room']
    room = request.app[ROOMS].get(token)
    if room is None:
        raise web.HTTPNotFound(text='Room not found or expired')
    data, raw = await read_json_body(request, LIVE_MAX_BODY)
    if request.app[ROOMS].get(token) is not room:
        raise web.HTTPNotFound(text='Room not found or expired')
    now = time.monotonic()
    reply = room.live.exchange(data, _sha256_digest(raw), now, MAX_PEERS, dump_compact)
    room.touched = now
    return await json_response(request, reply)


async def put_blob(request):
    token = request.match_info["room"]
    room = get_room(request)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    if request.content_length is not None and request.content_length > MAX_BLOB_BYTES:
        raise web.HTTPRequestEntityTooLarge(
            max_size=MAX_BLOB_BYTES, actual_size=request.content_length
        )
    body = bytearray()
    chunk_size = min(64 * 1024, MAX_BLOB_BYTES + 1)
    async for chunk in request.content.iter_chunked(chunk_size):
        if len(body) + len(chunk) > MAX_BLOB_BYTES:
            raise web.HTTPRequestEntityTooLarge(
                max_size=MAX_BLOB_BYTES, actual_size=len(body) + len(chunk)
            )
        body.extend(chunk)
    data = bytes(body)
    if not data:
        raise web.HTTPBadRequest(text="Empty blob")
    if request.app[ROOMS].get(token) is not room:
        raise web.HTTPNotFound(text="Room not found or expired")
    content_type = _detect_blob_content_type(data)
    if content_type is None:
        raise web.HTTPBadRequest(text="Unsupported blob format")
    if len(data) >= 64 * 1024:
        actual_id = await asyncio.to_thread(lambda b: hashlib.sha256(b).hexdigest(), data)
        if request.app[ROOMS].get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
    else:
        actual_id = hashlib.sha256(data).hexdigest()
    if actual_id != blob_id:
        raise web.HTTPBadRequest(text="Blob hash mismatch")
    if blob_id in room.blobs:
        room.touched = time.monotonic()
        room.updated_at = time.time()
        return await json_response(
            request,
            {"blob": blob_id, "size": len(data), "duplicate": True},
            status=200,
        )
    if len(room.blobs) >= MAX_ROOM_BLOBS:
        raise web.HTTPRequestEntityTooLarge(
            max_size=MAX_ROOM_BLOBS, actual_size=len(room.blobs) + 1
        )
    if room.blobs_bytes + len(data) > MAX_ROOM_BLOBS_BYTES:
        raise web.HTTPRequestEntityTooLarge(
            max_size=MAX_ROOM_BLOBS_BYTES, actual_size=room.blobs_bytes + len(data)
        )
    room.blobs[blob_id] = data
    room.blobs_bytes += len(data)
    room.touched = time.monotonic()
    room.updated_at = time.time()
    state_dir = request.app[STATE_DIR]
    if state_dir is not None:
        async with room.blob_lock:
            if request.app[ROOMS].get(token) is room and blob_id in room.blobs:
                try:
                    await asyncio.to_thread(_save_blob_file, state_dir, token, blob_id, data)
                except OSError:
                    pass
    return await json_response(
        request,
        {"blob": blob_id, "size": len(data), "duplicate": False},
        status=201,
    )


async def head_blob(request):
    room = get_room(request)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    data = room.blobs.get(blob_id)
    if data is None:
        raise web.HTTPNotFound(text="Blob not found")
    content_type = _detect_blob_content_type(data) or "application/octet-stream"
    return web.Response(
        status=200,
        headers={
            "Content-Type": content_type,
            "Content-Length": str(len(data)),
        },
    )


async def get_blob(request):
    room = get_room(request)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    data = room.blobs.get(blob_id)
    if data is None:
        raise web.HTTPNotFound(text="Blob not found")
    content_type = _detect_blob_content_type(data) or "application/octet-stream"
    return web.Response(body=data, status=200, content_type=content_type)


@web.middleware
async def security_headers(request, handler):
    response = await handler(request)
    if not response.prepared:
        response.headers["Cache-Control"] = "no-store"
        response.headers["X-Content-Type-Options"] = "nosniff"
    return response


async def cleanup(app):
    state_dir = app[STATE_DIR]
    if state_dir is not None:
        state_dir.mkdir(parents=True, exist_ok=True)
        try:
            os.chmod(state_dir, 0o700)
        except OSError:
            pass
        loaded = await asyncio.to_thread(_load_rooms_from_dir, state_dir)
        app[ROOMS].update(loaded)

    async def expire():
        while True:
            await asyncio.sleep(60)
            now = time.monotonic()
            for key, room in list(app[ROOMS].items()):
                room.live.prune(now)
                if now - room.touched > TTL:
                    del app[ROOMS][key]
                    await room.ws.close_all(
                        code=WSCloseCode.GOING_AWAY, message=b"Room expired"
                    )
                    if state_dir is not None:
                        async with room.disk_lock:
                            await asyncio.to_thread(_delete_room_file, state_dir, key)
                        async with room.blob_lock:
                            await asyncio.to_thread(_delete_room_blobs_dir, state_dir, key)
                    async with room.notify:
                        room.notify.notify_all()

    async def autosave():
        while True:
            await asyncio.sleep(AUTOSAVE_INTERVAL)
            if state_dir is None:
                continue
            for token, room in list(app[ROOMS].items()):
                if room.dirty or (room.updated_at - room.saved_updated_at >= 3600):
                    try:
                        await _flush_room(state_dir, token, room, app[ROOMS])
                    except OSError:
                        pass

    expire_task = asyncio.create_task(expire())
    autosave_task = asyncio.create_task(autosave())
    yield
    expire_task.cancel()
    autosave_task.cancel()
    for task in (expire_task, autosave_task):
        try:
            await task
        except asyncio.CancelledError:
            pass
    for room in list(app[ROOMS].values()):
        await room.ws.close_all(
            code=WSCloseCode.GOING_AWAY, message=b"Server shutting down"
        )
    if state_dir is not None:
        for token, room in list(app[ROOMS].items()):
            if room.dirty or room.updated_at > room.saved_updated_at:
                try:
                    await _flush_room(state_dir, token, room, app[ROOMS])
                except OSError:
                    pass


ROOMS = web.AppKey("rooms", dict)
STATE_DIR = web.AppKey("state_dir", Path | None)


def make_app(state_dir: Path | str | None = None):
    app = web.Application(client_max_size=REQUEST_MAX_BYTES, middlewares=[security_headers],
                          handler_args={'auto_decompress': False})
    app[ROOMS] = {}
    app[STATE_DIR] = Path(state_dir) if state_dir is not None else None
    app.router.add_post("/rooms", create)
    app.router.add_get("/rooms/{room}", snapshot)
    app.router.add_post("/rooms/{room}/events", exchange)
    app.router.add_post("/rooms/{room}/live", exchange_live)
    app.router.add_get("/rooms/{room}/ws", make_ws_handler(sys.modules[__name__]))
    app.router.add_put("/rooms/{room}/blobs/{blob}", put_blob)
    app.router.add_head("/rooms/{room}/blobs/{blob}", head_blob)
    app.router.add_get("/rooms/{room}/blobs/{blob}", get_blob, allow_head=False)
    app.cleanup_ctx.append(cleanup)
    return app


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8787)
    parser.add_argument(
        "--state-dir",
        default=os.environ.get("RNOTE_ONLINE_STATE_DIR", str(DEFAULT_STATE_DIR)),
        help="Directory for room autosave files (pass empty string or 'none' to disable).",
    )
    args = parser.parse_args()
    raw_state_dir = (args.state_dir or "").strip()
    state_dir = None if not raw_state_dir or raw_state_dir.lower() == "none" else Path(raw_state_dir)
    # Room URLs are bearer credentials: never log request paths.
    web.run_app(make_app(state_dir=state_dir), host=args.host, port=args.port, access_log=None)
