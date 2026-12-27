import asyncio
import gzip
import json
import struct
import unittest
import zlib
from unittest.mock import patch
from uuid import uuid4

import aiohttp
import server
import ws as ws_mod
from aiohttp import WSMsgType
from aiohttp.test_utils import TestClient, TestServer


def pack_cursor(tool: int, x: float, y: float, width: float | None = None) -> bytes:
    if width is None:
        return struct.pack("<BBdd", ws_mod.OP_CURSOR, tool, x, y)
    return struct.pack("<BBddf", ws_mod.OP_CURSOR, tool, x, y, width)


def pack_hide() -> bytes:
    return bytes([ws_mod.OP_HIDE])


def pack_ink_begin(
    stroke_id: str,
    x: float,
    y: float,
    p: int,
    width: float,
    rgba: tuple[int, int, int, int],
    flags: int = 0,
) -> bytes:
    id_bytes = stroke_id.encode("utf-8")
    r, g, b, a = rgba
    return (
        struct.pack("<BBB", ws_mod.OP_INK_BEGIN, flags, len(id_bytes))
        + id_bytes
        + struct.pack("<ddBfBBBB", x, y, p, width, r, g, b, a)
    )


def pack_ink_points(stroke_id: str, deltas: list[tuple[int, int, int]]) -> bytes:
    id_bytes = stroke_id.encode("utf-8")
    parts = [
        struct.pack("<BB", ws_mod.OP_INK_POINTS, len(id_bytes)),
        id_bytes,
        struct.pack("<H", len(deltas)),
    ]
    for dx10, dy10, p in deltas:
        parts.append(struct.pack("<hhB", dx10, dy10, p))
    return b"".join(parts)


def pack_ink_abs_points(stroke_id: str, points: list[tuple[float, float, int]]) -> bytes:
    id_bytes = stroke_id.encode("utf-8")
    parts = [
        struct.pack("<BB", ws_mod.OP_INK_ABS_POINTS, len(id_bytes)),
        id_bytes,
        struct.pack("<H", len(points)),
    ]
    for x, y, p in points:
        parts.append(struct.pack("<ddB", x, y, p))
    return b"".join(parts)


def pack_ink_end(stroke_id: str) -> bytes:
    id_bytes = stroke_id.encode("utf-8")
    return struct.pack("<BB", ws_mod.OP_INK_END, len(id_bytes)) + id_bytes


def pack_ink_cancel(stroke_id: str) -> bytes:
    id_bytes = stroke_id.encode("utf-8")
    return struct.pack("<BB", ws_mod.OP_INK_CANCEL, len(id_bytes)) + id_bytes


def pack_laser(
    base: tuple[float, float, int],
    deltas: list[tuple[int, int, int]] = (),
) -> bytes:
    bx, by, bp = base
    parts = [struct.pack("<BHddB", ws_mod.OP_LASER, 1 + len(deltas), bx, by, bp)]
    for dx10, dy10, p in deltas:
        parts.append(struct.pack("<hhB", dx10, dy10, p))
    return b"".join(parts)


def pack_activity(mode: int, bounds: tuple[float, float, float, float] | None = None) -> bytes:
    if bounds is None:
        return struct.pack("<BBB", ws_mod.OP_ACTIVITY, mode, 0)
    return struct.pack("<BBBdddd", ws_mod.OP_ACTIVITY, mode, 1, *bounds)


class WsTransportTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.app = server.make_app()
        self.client = TestClient(TestServer(self.app))
        await self.client.start_server()
        resp = await self.client.post(
            "/rooms", json={"protocol": 1, "document": {"title": "ws"}, "strokes": {}}
        )
        self.assertEqual(resp.status, 201)
        self.token = (await resp.json())["room"]
        self.room = f"/rooms/{self.token}"
        self.ws_url = f"{self.room}/ws"

    async def asyncTearDown(self):
        await self.client.close()

    async def recv_json(self, ws, *, expect_gzip: bool | None = None, timeout: float = 2.0):
        msg = await asyncio.wait_for(ws.receive(), timeout=timeout)
        if msg.type == WSMsgType.TEXT:
            if expect_gzip is True:
                self.fail(f"Expected 0x11 gzipped binary frame, got text: {msg.data[:80]!r}")
            return json.loads(msg.data)
        if msg.type == WSMsgType.BINARY:
            if expect_gzip is False:
                self.fail(f"Expected text JSON frame, got binary opcode {msg.data[:1]!r}")
            self.assertGreater(len(msg.data), 1)
            self.assertEqual(msg.data[0], ws_mod.OP_DURABLE_S2C_GZIP)
            raw = gzip.decompress(msg.data[1:])
            return json.loads(raw)
        self.fail(f"Expected JSON WS message, got {msg.type!r} ({msg.data!r})")

    async def recv_binary(self, ws, timeout: float = 2.0) -> bytes:
        msg = await asyncio.wait_for(ws.receive(), timeout=timeout)
        self.assertEqual(msg.type, WSMsgType.BINARY, f"Expected BINARY, got {msg.type!r}: {msg.data!r}")
        return msg.data

    async def connect_peer(self, client_id: str | None = None, since: int = 0):
        cid = client_id or str(uuid4())
        ws = await self.client.ws_connect(self.ws_url)
        await ws.send_json({"type": "hello", "client": cid, "since": since})
        welcome = await self.recv_json(ws)
        self.assertEqual(welcome["type"], "welcome")
        return ws, cid, welcome

    async def test_unknown_room_returns_404_before_upgrade(self):
        with self.assertRaises(aiohttp.WSServerHandshakeError) as ctx:
            await self.client.ws_connect("/rooms/nonexistent/ws")
        self.assertEqual(ctx.exception.status, 404)

    async def test_handshake_peers_ping_pong_and_disconnect_cleanup(self):
        ws_a, cid_a, welcome_a = await self.connect_peer()
        try:
            self.assertEqual(welcome_a["peer_id"], 1)
            self.assertEqual(welcome_a["revision"], 0)
            self.assertFalse(welcome_a["resync"])
            self.assertEqual(welcome_a["events"], [])
            self.assertEqual(len(welcome_a["peers"]), 1)
            self.assertEqual(welcome_a["peers"][0]["client"], cid_a)
            self.assertEqual(welcome_a["peers"][0]["peer_id"], 1)
            self.assertEqual(welcome_a["peers"][0]["name"], "Гость #1")
            self.assertEqual(welcome_a["peers"][0]["tool"], 0)

            await ws_a.send_json({"type": "ping"})
            self.assertEqual(await self.recv_json(ws_a), {"type": "pong"})

            ws_b, cid_b, welcome_b = await self.connect_peer()
            try:
                self.assertEqual(welcome_b["peer_id"], 2)
                self.assertEqual({p["client"] for p in welcome_b["peers"]}, {cid_a, cid_b})

                peers_msg = await self.recv_json(ws_a)
                self.assertEqual(peers_msg["type"], "peers")
                self.assertEqual({p["client"] for p in peers_msg["peers"]}, {cid_a, cid_b})
            finally:
                await ws_b.close()

            after_leave = await self.recv_json(ws_a)
            self.assertEqual(after_leave["type"], "peers")
            self.assertEqual([p["client"] for p in after_leave["peers"]], [cid_a])
        finally:
            await ws_a.close()

    async def test_nicknames_and_guest_slot_reuse(self):
        # First guest leaves -> next guest reuses #1 instead of jumping to #2/#3/#4.
        ws_a, _, welcome_a = await self.connect_peer()
        self.assertEqual(welcome_a["peers"][0]["name"], "Гость #1")
        await ws_a.close()
        await asyncio.sleep(0.05)

        ws_a2, _, welcome_a2 = await self.connect_peer()
        self.assertEqual(welcome_a2["peers"][0]["name"], "Гость #1")

        # Named peer keeps sanitized nickname and does not consume a guest number.
        cid_named = str(uuid4())
        ws_named = await self.client.ws_connect(self.ws_url)
        await ws_named.send_json(
            {"type": "hello", "client": cid_named, "since": 0, "name": "  Аня\n\t✨  ", "color": "#FF00AA"}
        )
        welcome_named = await self.recv_json(ws_named)
        named_badge = next(p for p in welcome_named["peers"] if p["client"] == cid_named)
        self.assertEqual(named_badge["name"], "Аня ✨")
        self.assertEqual(named_badge["color"], "#ff00aa")

        # Invalid color is rejected cleanly with 400.
        ws_bad_color = await self.client.ws_connect(self.ws_url)
        await ws_bad_color.send_json(
            {"type": "hello", "client": str(uuid4()), "since": 0, "color": "red\"><script>"}
        )
        err_msg = await self.recv_json(ws_bad_color)
        self.assertEqual(err_msg["type"], "error")
        self.assertEqual(err_msg["status"], 400)
        await ws_bad_color.close()

        # Next guest gets #2 (not #3).
        ws_g2, _, welcome_g2 = await self.connect_peer()
        g2_badge = next(p for p in welcome_g2["peers"] if p["name"].startswith("Гость #") and p["name"] != "Гость #1")
        self.assertEqual(g2_badge["name"], "Гость #2")

        await ws_g2.close()
        await ws_named.close()
        await ws_a2.close()

    async def test_invalid_hello_and_max_peers_limit(self):
        bad_hellos = [
            "not-json",
            json.dumps({"type": "wrong", "client": str(uuid4()), "since": 0}),
            json.dumps({"type": "hello", "client": "not-a-uuid", "since": 0}),
            json.dumps({"type": "hello", "client": str(uuid4()).upper(), "since": 0}),
            json.dumps({"type": "hello", "client": str(uuid4()), "since": -1}),
            json.dumps({"type": "hello", "client": str(uuid4()), "since": True}),
            f'{{"type":"hello","client":"{uuid4()}","since":NaN}}',
        ]
        for raw_hello in bad_hellos:
            with self.subTest(hello=raw_hello):
                ws = await self.client.ws_connect(self.ws_url)
                await ws.send_str(raw_hello)
                err = await self.recv_json(ws)
                self.assertEqual(err["type"], "error")
                self.assertIsNone(err["seq"])
                self.assertEqual(err["status"], 400)
                close_msg = await asyncio.wait_for(ws.receive(), timeout=2.0)
                self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))
                await ws.close()

        # MAX_PEERS limit across HTTP clients and WS peers.
        orig_max = server.MAX_PEERS
        server.MAX_PEERS = 2
        try:
            # One HTTP client + one WS peer fills the room (2/2).
            http_resp = await self.client.post(
                self.room + "/events",
                json={"client": str(uuid4()), "seq": 1, "since": 0, "upserts": {}, "deletes": []},
            )
            self.assertEqual(http_resp.status, 200)

            ws_a, _cid_a, _ = await self.connect_peer()
            try:
                # Third peer via WS gets 503 error frame and closes.
                ws_blocked = await self.client.ws_connect(self.ws_url)
                await ws_blocked.send_json({"type": "hello", "client": str(uuid4()), "since": 0})
                err = await self.recv_json(ws_blocked)
                self.assertEqual(
                    err,
                    {"type": "error", "seq": None, "status": 503, "message": "Participant limit reached"},
                )
                close_msg = await asyncio.wait_for(ws_blocked.receive(), timeout=2.0)
                self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))
                await ws_blocked.close()

                # Third peer via HTTP /events also sees 503 because WS peer counts toward MAX_PEERS.
                http_blocked = await self.client.post(
                    self.room + "/events",
                    json={"client": str(uuid4()), "seq": 1, "since": 0, "upserts": {}, "deletes": []},
                )
                self.assertEqual(http_blocked.status, 503)
            finally:
                await ws_a.close()
        finally:
            server.MAX_PEERS = orig_max

    async def test_binary_live_frames_all_opcodes(self):
        ws_a, _cid_a, welcome_a = await self.connect_peer()
        ws_b, _cid_b, _welcome_b = await self.connect_peer()
        try:
            # Consume peers broadcast on A.
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            pid_a = welcome_a["peer_id"]

            frames = [
                pack_cursor(3, 12.5, -44.25),
                pack_cursor(2, 12.5, -44.25, 24.5),
                pack_hide(),
                pack_ink_begin("s1", 10.0, 20.0, 128, 3.5, (10, 20, 30, 255), flags=1),
                pack_ink_points("s1", [(15, -5, 200), (20, 10, 255)]),
                pack_ink_abs_points("s1", [(100.5, 200.25, 180)]),
                pack_ink_end("s1"),
                pack_ink_begin("s2", 0.0, 0.0, 64, 1.0, (255, 0, 0, 128)),
                pack_ink_cancel("s2"),
                pack_laser((50.0, 60.0, 255)),
                pack_laser((50.0, 60.0, 255), [(10, 20, 200), (-5, 15, 150)]),
                pack_activity(1, (1.0, 2.0, 10.0, 20.0)),
                pack_activity(0, None),
            ]
            for raw in frames:
                await ws_a.send_bytes(raw)
                got = await self.recv_binary(ws_b)
                expected = struct.pack("<BH", raw[0], pid_a) + raw[1:]
                self.assertEqual(got, expected)
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_cursor_width_legacy_and_new_roundtrip_and_replay(self):
        ws_a, _cid_a, welcome_a = await self.connect_peer()
        ws_b, _cid_b, _welcome_b = await self.connect_peer()
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            pid_a = welcome_a["peer_id"]

            # 1. New 21B payload with positive width broadcasts verbatim and replays as 21B.
            raw_w = pack_cursor(2, 50.25, -12.5, 24.5)
            self.assertEqual(len(raw_w), 22)
            await ws_a.send_bytes(raw_w)
            got_w = await self.recv_binary(ws_b)
            self.assertEqual(got_w, struct.pack("<BH", ws_mod.OP_CURSOR, pid_a) + raw_w[1:])

            ws_c, _cid_c, _ = await self.connect_peer()
            try:
                replay_w = await self.recv_binary(ws_c)
                self.assertEqual(
                    replay_w,
                    struct.pack("<BHBddf", ws_mod.OP_CURSOR, pid_a, 2, 50.25, -12.5, 24.5),
                )
            finally:
                await ws_c.close()

            # Drain peers join/leave broadcasts on B caused by C.
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")

            # 2. New 21B payload with width=0.0 broadcasts verbatim and replays as legacy 17B.
            raw_z = pack_cursor(3, 10.0, 20.0, 0.0)
            self.assertEqual(len(raw_z), 22)
            await ws_a.send_bytes(raw_z)
            got_z = await self.recv_binary(ws_b)
            self.assertEqual(got_z, struct.pack("<BH", ws_mod.OP_CURSOR, pid_a) + raw_z[1:])

            ws_d, _cid_d, _ = await self.connect_peer()
            try:
                replay_z = await self.recv_binary(ws_d)
                self.assertEqual(
                    replay_z,
                    struct.pack("<BHBdd", ws_mod.OP_CURSOR, pid_a, 3, 10.0, 20.0),
                )
            finally:
                await ws_d.close()

            # Drain peers join/leave broadcasts on B caused by D.
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")

            # 3. Legacy 17B payload broadcasts verbatim and replays as 17B.
            raw_legacy = pack_cursor(1, -5.0, 8.75)
            self.assertEqual(len(raw_legacy), 18)
            await ws_a.send_bytes(raw_legacy)
            got_legacy = await self.recv_binary(ws_b)
            self.assertEqual(
                got_legacy, struct.pack("<BH", ws_mod.OP_CURSOR, pid_a) + raw_legacy[1:]
            )

            ws_e, _cid_e, _ = await self.connect_peer()
            try:
                replay_legacy = await self.recv_binary(ws_e)
                self.assertEqual(
                    replay_legacy,
                    struct.pack("<BHBdd", ws_mod.OP_CURSOR, pid_a, 1, -5.0, 8.75),
                )
            finally:
                await ws_e.close()
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_late_joiner_replays_cursor_strokes_with_decimation_and_activity(self):
        ws_a, cid_a, welcome_a = await self.connect_peer()
        try:
            pid_a = welcome_a["peer_id"]
            # Cursor with tool=4
            await ws_a.send_bytes(pack_cursor(4, 15.5, -8.5))
            # Active stroke 1: >128 points via delta frames to test decimation keeping first & last point
            await ws_a.send_bytes(pack_ink_begin("stroke-long", 0.0, 0.0, 100, 2.5, (1, 2, 3, 255), flags=2))
            deltas = [(10, 5, i % 256) for i in range(1, 201)]  # 200 delta points -> 201 total
            await ws_a.send_bytes(pack_ink_points("stroke-long", deltas))
            # Active stroke 2: single point (no 0x05 replay frame expected)
            await ws_a.send_bytes(pack_ink_begin("stroke-dot", 7.0, 9.0, 250, 4.0, (9, 8, 7, 255)))
            # Finished stroke 3: ended -> must NOT replay
            await ws_a.send_bytes(pack_ink_begin("stroke-done", 1.0, 1.0, 100, 1.0, (0, 0, 0, 255)))
            await ws_a.send_bytes(pack_ink_end("stroke-done"))
            # Activity with bounds
            await ws_a.send_bytes(pack_activity(1, (10.0, 20.0, 30.0, 40.0)))
            # Ping-pong ensures server processed all preceding binary frames before late joiner connects.
            await ws_a.send_json({"type": "ping"})
            self.assertEqual(await self.recv_json(ws_a), {"type": "pong"})

            ws_c, _cid_c, welcome_c = await self.connect_peer()
            try:
                alice_badge = next(p for p in welcome_c["peers"] if p["client"] == cid_a)
                self.assertEqual(alice_badge["tool"], 4)

                # Replay sequence: 0x01 CURSOR, 0x03 stroke-long, 0x05 stroke-long, 0x03 stroke-dot, 0x09 ACTIVITY.
                f_cursor = await self.recv_binary(ws_c)
                self.assertEqual(f_cursor, struct.pack("<BHBdd", ws_mod.OP_CURSOR, pid_a, 4, 15.5, -8.5))

                f_begin_long = await self.recv_binary(ws_c)
                self.assertEqual(f_begin_long[0], ws_mod.OP_INK_BEGIN)
                self.assertEqual(struct.unpack_from("<H", f_begin_long, 1)[0], pid_a)
                id_len = f_begin_long[4]
                self.assertEqual(f_begin_long[5 : 5 + id_len].decode(), "stroke-long")

                f_abs_long = await self.recv_binary(ws_c)
                self.assertEqual(f_abs_long[0], ws_mod.OP_INK_ABS_POINTS)
                self.assertEqual(struct.unpack_from("<H", f_abs_long, 1)[0], pid_a)
                abs_id_len = f_abs_long[3]
                self.assertEqual(f_abs_long[4 : 4 + abs_id_len].decode(), "stroke-long")
                count = struct.unpack_from("<H", f_abs_long, 4 + abs_id_len)[0]
                self.assertGreater(count, 0)
                self.assertLessEqual(count + 1, 128)  # total points including begin <= 128
                pts_off = 4 + abs_id_len + 2
                self.assertEqual(len(f_abs_long), pts_off + count * 17)
                last_x, last_y, last_p = struct.unpack_from("<ddB", f_abs_long, pts_off + (count - 1) * 17)
                # 200 steps of (+1.0, +0.5) => (200.0, 100.0), last p = 200
                self.assertAlmostEqual(last_x, 200.0, places=6)
                self.assertAlmostEqual(last_y, 100.0, places=6)
                self.assertEqual(last_p, 200)

                f_begin_dot = await self.recv_binary(ws_c)
                self.assertEqual(f_begin_dot[0], ws_mod.OP_INK_BEGIN)
                dot_id_len = f_begin_dot[4]
                self.assertEqual(f_begin_dot[5 : 5 + dot_id_len].decode(), "stroke-dot")

                f_act = await self.recv_binary(ws_c)
                self.assertEqual(
                    f_act,
                    struct.pack("<BHBBdddd", ws_mod.OP_ACTIVITY, pid_a, 1, 1, 10.0, 20.0, 30.0, 40.0),
                )
            finally:
                await ws_c.close()

            # Drain peers join/leave messages on A.
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # Durable commit of "stroke-long" clears it from Alice's active stroke checkpoint.
            await ws_a.send_json({
                "type": "commit",
                "seq": 1,
                "since": 0,
                "upserts": {"stroke-long": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                "deletes": [],
            })
            ack = await self.recv_json(ws_a)
            self.assertEqual(ack["type"], "ack")
            self.assertEqual(ack["revision"], 1)

            ws_d, _cid_d, welcome_d = await self.connect_peer(since=1)
            try:
                self.assertEqual(welcome_d["revision"], 1)
                self.assertEqual(welcome_d["events"], [])
                # Only cursor, stroke-dot, and activity should replay (NOT stroke-long!).
                f1 = await self.recv_binary(ws_d)
                self.assertEqual(f1[0], ws_mod.OP_CURSOR)
                f2 = await self.recv_binary(ws_d)
                self.assertEqual(f2[0], ws_mod.OP_INK_BEGIN)
                self.assertEqual(f2[5 : 5 + f2[4]].decode(), "stroke-dot")
                f3 = await self.recv_binary(ws_d)
                self.assertEqual(f3[0], ws_mod.OP_ACTIVITY)
            finally:
                await ws_d.close()
        finally:
            await ws_a.close()

    async def test_durable_commits_plain_and_gzip_push_and_resync(self):
        ws_a, cid_a, _ = await self.connect_peer()
        ws_b, cid_b, _ = await self.connect_peer()
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # 1. Plain JSON commit -> text ack + text durable push to B.
            commit_small = {
                "type": "commit",
                "seq": 1,
                "since": 0,
                "upserts": {"s1": {"stroke": {"shapestroke": {"v": 1}}, "layer": "document"}},
                "deletes": [],
            }
            await ws_a.send_json(commit_small)
            ack1 = await self.recv_json(ws_a, expect_gzip=False)
            self.assertEqual(ack1, {"type": "ack", "seq": 1, "revision": 1, "events": []})

            push1 = await self.recv_json(ws_b, expect_gzip=False)
            self.assertEqual(push1["type"], "durable")
            self.assertEqual(push1["revision"], 1)
            self.assertEqual(len(push1["events"]), 1)
            self.assertEqual(push1["events"][0]["client"], cid_a)
            self.assertIn("s1", push1["events"][0]["upserts"])

            # 2. Idempotent retry of seq=1 returns ack without pushing duplicate durable to B.
            await ws_a.send_json(commit_small)
            retry_ack = await self.recv_json(ws_a, expect_gzip=False)
            self.assertEqual(retry_ack, ack1)

            # 3. 0x10 gzipped binary commit with >= 4 KiB payload -> 0x11 gzipped durable push to B!
            big_stroke = {"stroke": {"brushstroke": {"blob": "x" * 6000}}, "layer": "document"}
            commit_big_raw = json.dumps({
                "type": "commit",
                "seq": 2,
                "since": 1,
                "upserts": {"s_big": big_stroke},
                "deletes": [],
            }).encode()
            await ws_a.send_bytes(bytes([ws_mod.OP_DURABLE_C2S_GZIP]) + gzip.compress(commit_big_raw))
            ack2 = await self.recv_json(ws_a, expect_gzip=False)
            self.assertEqual(ack2, {"type": "ack", "seq": 2, "revision": 2, "events": []})

            push2 = await self.recv_json(ws_b, expect_gzip=True)
            self.assertEqual(push2["type"], "durable")
            self.assertEqual(push2["revision"], 2)
            self.assertEqual(push2["events"][0]["upserts"]["s_big"], big_stroke)

            # 4. Late joiner with since=0 gets >= 4 KiB welcome as 0x11 gzipped binary frame.
            ws_c = await self.client.ws_connect(self.ws_url)
            try:
                await ws_c.send_json({"type": "hello", "client": str(uuid4()), "since": 0})
                welcome_c = await self.recv_json(ws_c, expect_gzip=True)
                self.assertEqual(welcome_c["type"], "welcome")
                self.assertEqual(welcome_c["revision"], 2)
                self.assertFalse(welcome_c["resync"])
                self.assertEqual([e["revision"] for e in welcome_c["events"]], [1, 2])
            finally:
                await ws_c.close()

            # 5. Client connecting with since > room.revision gets resync=True and events=[].
            ws_d, _cid_d, welcome_d = await self.connect_peer(since=99)
            try:
                self.assertTrue(welcome_d["resync"])
                self.assertEqual(welcome_d["revision"], 2)
                self.assertEqual(welcome_d["events"], [])
            finally:
                await ws_d.close()
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_http_ws_interoperability(self):
        ws_a, cid_a, _ = await self.connect_peer()
        http_cid = str(uuid4())
        try:
            # HTTP /events commit immediately pushes durable event to WS peer!
            http_resp = await self.client.post(
                self.room + "/events",
                json={
                    "client": http_cid,
                    "seq": 1,
                    "since": 0,
                    "upserts": {"from_http": {"stroke": {"shapestroke": {"v": 7}}, "layer": "document"}},
                    "deletes": [],
                },
            )
            self.assertEqual(http_resp.status, 200)
            self.assertEqual((await http_resp.json())["revision"], 1)

            push = await self.recv_json(ws_a)
            self.assertEqual(push["type"], "durable")
            self.assertEqual(push["revision"], 1)
            self.assertEqual(push["events"][0]["client"], http_cid)
            self.assertIn("from_http", push["events"][0]["upserts"])

            # HTTP long-poll waiter wakes immediately when WS peer commits!
            waiter = asyncio.create_task(
                self.client.post(
                    self.room + "/events",
                    json={
                        "client": http_cid,
                        "seq": 2,
                        "since": 1,
                        "wait": 5,
                        "upserts": {},
                        "deletes": [],
                    },
                )
            )
            await asyncio.sleep(0.05)

            await ws_a.send_json({
                "type": "commit",
                "seq": 1,
                "since": 1,
                "upserts": {"from_ws": {"stroke": {"brushstroke": {"v": 9}}, "layer": "document"}},
                "deletes": [],
            })
            ack = await self.recv_json(ws_a)
            self.assertEqual(ack["type"], "ack")
            self.assertEqual(ack["revision"], 2)

            http_woken = await waiter
            self.assertEqual(http_woken.status, 200)
            woken_body = await http_woken.json()
            self.assertEqual(woken_body["revision"], 2)
            self.assertEqual(len(woken_body["events"]), 1)
            self.assertEqual(woken_body["events"][0]["client"], cid_a)
            self.assertIn("from_ws", woken_body["events"][0]["upserts"])

            # Snapshot has both strokes.
            snap = await (await self.client.get(self.room)).json()
            self.assertEqual(snap["revision"], 2)
            self.assertEqual(set(snap["strokes"]), {"from_http", "from_ws"})
        finally:
            await ws_a.close()

    async def test_c3_c4_security_conflicts_and_malformed_binary_frames(self):
        ws_a, _cid_a, welcome_a = await self.connect_peer()
        ws_b, _cid_b, _ = await self.connect_peer()
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # C3: Non-finite JSON constants rejected with 400 (plain text + 0x10 gzipped), WS stays open.
            for literal in ("NaN", "Infinity", "-Infinity", "1e309"):
                bad_json = (
                    f'{{"type":"commit","seq":1,"since":0,'
                    f'"upserts":{{"bad":{{"stroke":{{"brushstroke":{{"x":{literal}}}}},"layer":"document"}}}},'
                    f'"deletes":[]}}'
                )
                await ws_a.send_str(bad_json)
                err = await self.recv_json(ws_a)
                self.assertEqual(err["type"], "error")
                self.assertEqual(err["status"], 400)

                await ws_a.send_bytes(
                    bytes([ws_mod.OP_DURABLE_C2S_GZIP]) + gzip.compress(bad_json.encode())
                )
                err_gz = await self.recv_json(ws_a)
                self.assertEqual(err_gz["type"], "error")
                self.assertEqual(err_gz["status"], 400)

            # C4: 48 MiB high-ratio zip bomb over 0x10 rejected with 413 via decompress_gzip_limited.
            bomb_48m_gz = gzip.compress(b"\x00" * (48 * 1024 * 1024), compresslevel=6)
            self.assertLess(len(bomb_48m_gz), 256 * 1024)
            with patch.object(
                server, "decompress_gzip_limited", wraps=server.decompress_gzip_limited
            ) as spy:
                await ws_a.send_bytes(bytes([ws_mod.OP_DURABLE_C2S_GZIP]) + bomb_48m_gz)
                err_bomb = await self.recv_json(ws_a)
                self.assertEqual(err_bomb["type"], "error")
                self.assertEqual(err_bomb["status"], 413)
                self.assertEqual(spy.call_count, 1)
                raw_arg, limit_arg = spy.call_args.args
                self.assertEqual(raw_arg[:2], b"\x1f\x8b")
                self.assertEqual(limit_arg, server.REQUEST_MAX_BYTES)

            # Malformed 0x10 gzip streams -> 400 error frame, WS stays open.
            for bad_gz in (b"", b"not-gzip", zlib.compress(b"{}")):
                await ws_a.send_bytes(bytes([ws_mod.OP_DURABLE_C2S_GZIP]) + bad_gz)
                err = await self.recv_json(ws_a)
                self.assertEqual(err["type"], "error")
                self.assertEqual(err["status"], 400)

            # 409 conflict on stale/ahead since without dropping WS.
            await ws_a.send_json({
                "type": "commit",
                "seq": 1,
                "since": 5,
                "upserts": {},
                "deletes": [],
            })
            err_409 = await self.recv_json(ws_a)
            self.assertEqual(err_409["type"], "error")
            self.assertEqual(err_409["seq"], 1)
            self.assertEqual(err_409["status"], 409)

            # Malformed binary live frames are dropped safely without disconnecting or reaching B.
            bad_binary_frames = [
                b"",
                b"\xff\x01\x02",  # unknown opcode
                pack_cursor(7, 0.0, 0.0),  # invalid tool > 6
                pack_cursor(0, float("nan"), 0.0),  # NaN coord
                pack_cursor(0, float("inf"), 0.0),  # Inf coord
                pack_cursor(0, 1e10, 0.0),  # out of [-1e9, 1e9]
                pack_cursor(0, 1.0, 2.0)[:-1],  # truncated cursor
                pack_cursor(2, 0.0, 0.0, -1.0),  # negative cursor width
                pack_cursor(2, 0.0, 0.0, float("nan")),  # NaN cursor width
                pack_cursor(2, 0.0, 0.0, float("inf")),  # Inf cursor width
                pack_cursor(2, 0.0, 0.0, 1e6),  # cursor width > 1e5
                pack_cursor(2, 0.0, 0.0, 10.0)[:-1],  # wrong cursor length (20B payload)
                bytes([ws_mod.OP_HIDE, 0x00]),  # non-empty HIDE
                pack_ink_begin("ok", 0.0, 0.0, 100, -1.0, (0, 0, 0, 255)),  # negative width
                pack_ink_begin("ok", 0.0, 0.0, 100, float("nan"), (0, 0, 0, 255)),  # NaN width
                struct.pack("<BBB", ws_mod.OP_INK_BEGIN, 0, 0) + b"\x00" * 25,  # id_len == 0
                struct.pack("<BBB", ws_mod.OP_INK_BEGIN, 0, 2) + b"\xff\xfe" + b"\x00" * 25,  # bad UTF-8
                pack_ink_points("ok", [(1, 2, 3)]) + b"\x00",  # extra trailing byte
                struct.pack("<BB", ws_mod.OP_INK_POINTS, 2) + b"ok" + struct.pack("<H", 0),  # count=0
                pack_ink_abs_points("ok", [(float("inf"), 0.0, 100)]),  # non-finite abs point
                pack_laser((float("nan"), 0.0, 100)),  # NaN laser base
                pack_laser((0.0, 0.0, 100), [(1, 2, 3)])[:-1],  # truncated laser
                pack_activity(2, None),  # invalid mode
                pack_activity(1, (10.0, 0.0, 5.0, 10.0)),  # inverted bounds x0 > x1
                bytes([ws_mod.OP_CURSOR]) + b"\x00" * (ws_mod.LIVE_FRAME_MAX_BYTES + 10),  # > 32 KiB
            ]
            for frame in bad_binary_frames:
                await ws_a.send_bytes(frame)

            # Now send a valid HIDE frame; B must receive ONLY that valid HIDE frame (nothing malformed before it).
            await ws_a.send_bytes(pack_hide())
            got = await self.recv_binary(ws_b)
            self.assertEqual(got, struct.pack("<BH", ws_mod.OP_HIDE, welcome_a["peer_id"]))

            # Room state must still be at revision 0 with no strokes.
            snap = await (await self.client.get(self.room)).json()
            self.assertEqual(snap["revision"], 0)
            self.assertEqual(snap["strokes"], {})

            # If room is removed while WS is open, next commit returns 404 and closes WS cleanly.
            del self.app[server.ROOMS][self.token]
            await ws_a.send_json({"type": "commit", "seq": 1, "since": 0, "upserts": {}, "deletes": []})
            err_404 = await self.recv_json(ws_a)
            self.assertEqual(err_404["type"], "error")
            self.assertEqual(err_404["status"], 404)
            close_msg = await asyncio.wait_for(ws_a.receive(), timeout=2.0)
            self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_active_strokes_capped_at_32_and_server_shutdown_closes_ws(self):
        ws_a, _cid_a, _ = await self.connect_peer()
        for i in range(35):
            await ws_a.send_bytes(pack_ink_begin(f"s{i}", float(i), 0.0, 100, 1.0, (0, 0, 0, 255)))
        await ws_a.send_json({"type": "ping"})
        self.assertEqual(await self.recv_json(ws_a), {"type": "pong"})

        room = self.app[server.ROOMS][self.token]
        peer_a = next(iter(room.ws.peers_by_id.values()))
        self.assertEqual(len(peer_a.active_strokes), 32)
        self.assertNotIn("s0", peer_a.active_strokes)
        self.assertNotIn("s2", peer_a.active_strokes)
        self.assertIn("s3", peer_a.active_strokes)
        self.assertIn("s34", peer_a.active_strokes)

        # Closing the TestClient triggers cleanup(), which must cleanly close open WS connections.
        await self.client.close()
        close_msg = await asyncio.wait_for(ws_a.receive(), timeout=2.0)
        self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))

    async def test_reconnect_replaces_stale_peer_peer_id_wrap_and_hello_timeout(self):
        # 1. Reconnecting with same client UUID replaces old connection without duplicating roster.
        cid = str(uuid4())
        ws_old, _, w1 = await self.connect_peer(client_id=cid)
        ws_new, _, w2 = await self.connect_peer(client_id=cid)
        try:
            self.assertNotEqual(w1["peer_id"], w2["peer_id"])
            self.assertEqual([p["client"] for p in w2["peers"]], [cid])
            close_msg = await asyncio.wait_for(ws_old.receive(), timeout=2.0)
            self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))
        finally:
            await ws_old.close()
            await ws_new.close()

        # 2. peer_id wraps from 65535 to 1 while skipping active IDs.
        room = self.app[server.ROOMS][self.token]
        room.ws.next_peer_id = 65535
        ws_1, _, w_65535 = await self.connect_peer()
        ws_2, _, w_1 = await self.connect_peer()
        ws_3, _, w_2 = await self.connect_peer()
        try:
            self.assertEqual(w_65535["peer_id"], 65535)
            self.assertEqual(w_1["peer_id"], 1)
            self.assertEqual(w_2["peer_id"], 2)
        finally:
            await ws_1.close()
            await ws_2.close()
            await ws_3.close()

        # 3. Hello timeout closes connection with 400 error frame.
        orig_timeout = ws_mod.HELLO_TIMEOUT_SECS
        ws_mod.HELLO_TIMEOUT_SECS = 0.05
        try:
            ws_silent = await self.client.ws_connect(self.ws_url)
            try:
                err = await self.recv_json(ws_silent)
                self.assertEqual(err["type"], "error")
                self.assertEqual(err["status"], 400)
                close_msg = await asyncio.wait_for(ws_silent.receive(), timeout=2.0)
                self.assertIn(close_msg.type, (WSMsgType.CLOSE, WSMsgType.CLOSED))
            finally:
                await ws_silent.close()
        finally:
            ws_mod.HELLO_TIMEOUT_SECS = orig_timeout

    async def test_welcome_resync_when_history_evicted(self):
        orig_log = server.MAX_LOG_BYTES
        server.MAX_LOG_BYTES = 1
        try:
            # Commit 2 revisions so rev 1 is evicted from room.events (only rev 2 remains).
            for seq in (1, 2):
                resp = await self.client.post(
                    self.room + "/events",
                    json={
                        "client": str(uuid4()),
                        "seq": 1,
                        "since": seq - 1,
                        "upserts": {f"s{seq}": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                        "deletes": [],
                    },
                )
                self.assertEqual(resp.status, 200)

            # since=0 is older than room.events[0]["revision"] - 1 (= 1) -> resync=True.
            ws_stale, _, w_stale = await self.connect_peer(since=0)
            try:
                self.assertTrue(w_stale["resync"])
                self.assertEqual(w_stale["revision"], 2)
                self.assertEqual(w_stale["events"], [])
            finally:
                await ws_stale.close()

            # since=1 matches room.events[0]["revision"] - 1 -> resync=False, receives rev 2.
            ws_ok, _, w_ok = await self.connect_peer(since=1)
            try:
                self.assertFalse(w_ok["resync"])
                self.assertEqual(w_ok["revision"], 2)
                self.assertEqual([e["revision"] for e in w_ok["events"]], [2])
            finally:
                await ws_ok.close()
        finally:
            server.MAX_LOG_BYTES = orig_log

    async def test_ordered_durable_broadcast_when_first_compresses_slower(self):
        import time

        ws_a, _cid_a, _ = await self.connect_peer()
        try:
            room = self.app[server.ROOMS][self.token]
            orig_encode = ws_mod._encode_raw_json_frame_sync

            def delayed_encode(raw: bytes, gzip_min_bytes: int):
                if b'"revision":1' in raw:
                    time.sleep(0.08)
                return orig_encode(raw, gzip_min_bytes)

            ev1 = {"revision": 1, "client": "sender-1", "upserts": {"s1": {"pad": "a" * 5000}}, "deletes": []}
            ev2 = {"revision": 2, "client": "sender-1", "upserts": {"s2": {}}, "deletes": []}

            with patch.object(ws_mod, "_encode_raw_json_frame_sync", side_effect=delayed_encode):
                await asyncio.gather(
                    room.ws.broadcast_durable(
                        exclude_client="sender-1",
                        revision=1,
                        event=ev1,
                        dump_fn=server.dump_compact,
                        gzip_min_bytes=server.GZIP_MIN_BYTES,
                    ),
                    room.ws.broadcast_durable(
                        exclude_client="sender-1",
                        revision=2,
                        event=ev2,
                        dump_fn=server.dump_compact,
                        gzip_min_bytes=server.GZIP_MIN_BYTES,
                    ),
                )

            m1 = await self.recv_json(ws_a, expect_gzip=True)
            m2 = await self.recv_json(ws_a, expect_gzip=False)
            self.assertEqual([m1["revision"], m2["revision"]], [1, 2])
        finally:
            await ws_a.close()

    async def test_slow_peer_does_not_block_sender_and_overflow_drops_or_closes(self):
        ws_a, _cid_a, _ = await self.connect_peer()
        ws_b, _cid_b, _ = await self.connect_peer()
        ws_slow, _cid_slow, _ = await self.connect_peer()
        try:
            # Drain peers broadcasts
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")

            room = self.app[server.ROOMS][self.token]
            slow_peer = room.ws.peers_by_client[_cid_slow]

            gate = asyncio.Event()

            async def blocked_send(_data):
                await gate.wait()

            # Block the slow peer's underlying socket send indefinitely.
            with patch.object(slow_peer.ws, "send_bytes", side_effect=blocked_send), patch.object(
                slow_peer.ws, "send_str", side_effect=blocked_send
            ):
                # Sender commits & broadcasts live frame -> healthy peer B receives immediately.
                await ws_a.send_bytes(pack_cursor(1, 5.0, 6.0))
                live_b = await self.recv_binary(ws_b, timeout=1.0)
                self.assertEqual(live_b[0], ws_mod.OP_CURSOR)

                await ws_a.send_json({
                    "type": "commit",
                    "seq": 1,
                    "since": 0,
                    "upserts": {"fast": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                    "deletes": [],
                })
                ack = await self.recv_json(ws_a, timeout=1.0)
                self.assertEqual(ack["revision"], 1)
                push_b = await self.recv_json(ws_b, timeout=1.0)
                self.assertEqual(push_b["revision"], 1)

                # Live queue overflow drops oldest frames without disconnecting.
                for i in range(ws_mod.LIVE_QUEUE_MAX + 5):
                    slow_peer.enqueue_frame(True, bytes([ws_mod.OP_HIDE]), live=True)
                self.assertLessEqual(len(slow_peer._live_queue), ws_mod.LIVE_QUEUE_MAX)
                self.assertIsNone(slow_peer._closed_reason)

                # Durable queue overflow triggers fatal close & unregisters peer.
                orig_max = ws_mod.DURABLE_QUEUE_MAX
                ws_mod.DURABLE_QUEUE_MAX = 2
                try:
                    for _ in range(5):
                        slow_peer.enqueue_frame(False, "{}", live=False)
                finally:
                    ws_mod.DURABLE_QUEUE_MAX = orig_max
                self.assertIsNotNone(slow_peer._closed_reason)
                self.assertNotIn(slow_peer.peer_id, room.ws.peers_by_id)
                gate.set()
        finally:
            await ws_a.close()
            await ws_b.close()
            await ws_slow.close()

    async def test_replaced_peer_ignored_in_handler(self):
        cid = str(uuid4())
        ws_old, _, w_old = await self.connect_peer(client_id=cid)
        room = self.app[server.ROOMS][self.token]
        old_peer = room.ws.peers_by_id[w_old["peer_id"]]
        ws_new, _, _w_new = await self.connect_peer(client_id=cid)
        try:
            self.assertIsNot(room.ws.peers_by_id.get(old_peer.peer_id), old_peer)
            # Send a commit referencing the replaced peer's old frame directly through ws_old;
            # room revision must remain 0.
            await ws_old.send_json({
                "type": "commit",
                "seq": 1,
                "since": 0,
                "upserts": {"stale": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                "deletes": [],
            })
            await asyncio.sleep(0.05)
            snap = await (await self.client.get(self.room)).json()
            self.assertEqual(snap["revision"], 0)
            self.assertEqual(snap["strokes"], {})
        finally:
            await ws_old.close()
            await ws_new.close()

    async def test_op_ink_points_coord_bound_and_invalid_frame_no_touch(self):
        ws_a, cid_a, _ = await self.connect_peer()
        try:
            room = self.app[server.ROOMS][self.token]
            peer_a = room.ws.peers_by_client[cid_a]

            # Start stroke near the 1e9 coordinate boundary.
            near_max = 1e9 - 1.0
            await ws_a.send_bytes(pack_ink_begin("edge", near_max, 0.0, 100, 1.0, (0, 0, 0, 255)))
            await ws_a.send_json({"type": "ping"})
            self.assertEqual((await self.recv_json(ws_a))["type"], "pong")

            room.touched -= 100.0
            touched_before = room.touched

            # Delta (+20 -> +2.0) crosses 1e9; frame must be dropped and NOT touch room or mutate stroke.
            overflow_frame = pack_ink_points("edge", [(20, 0, 100)])
            self.assertIsNone(ws_mod._parse_and_apply_live_frame(peer_a, overflow_frame))
            self.assertEqual(peer_a.active_strokes["edge"].last_x, near_max)
            await ws_a.send_bytes(overflow_frame)
            await ws_a.send_bytes(pack_cursor(99, 0.0, 0.0))  # invalid tool
            await asyncio.sleep(0.05)
            self.assertEqual(room.touched, touched_before)
        finally:
            await ws_a.close()

    async def test_ack_precedes_next_durable_on_committing_peer(self):
        ws_a, _cid_a, _ = await self.connect_peer()
        ws_b, _cid_b, _ = await self.connect_peer()
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            await ws_a.send_json({
                "type": "commit",
                "seq": 1,
                "since": 0,
                "upserts": {"a1": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                "deletes": [],
            })
            # Wait for B to observe rev 1, then immediately commit rev 2.
            push1 = await self.recv_json(ws_b)
            self.assertEqual(push1["type"], "durable")
            self.assertEqual(push1["revision"], 1)
            await ws_b.send_json({
                "type": "commit",
                "seq": 1,
                "since": 1,
                "upserts": {"b2": {"stroke": {"brushstroke": {}}, "layer": "document"}},
                "deletes": [],
            })
            # A MUST receive ack(1) strictly before durable(2)!
            m1 = await self.recv_json(ws_a)
            m2 = await self.recv_json(ws_a)
            self.assertEqual(m1["type"], "ack")
            self.assertEqual(m1["revision"], 1)
            self.assertEqual(m2["type"], "durable")
            self.assertEqual(m2["revision"], 2)
        finally:
            await ws_a.close()
            await ws_b.close()


if __name__ == "__main__":
    unittest.main()
