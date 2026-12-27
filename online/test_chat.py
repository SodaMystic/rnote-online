import asyncio
import gzip
import hashlib
import json
import tempfile
import time
import unittest
from pathlib import Path
from uuid import uuid4

import server
import ws as ws_mod
from aiohttp import WSMsgType
from aiohttp.test_utils import TestClient, TestServer


def make_msg(msg_id: str = "msg-1", **overrides) -> dict:
    base = {
        "id": msg_id,
        "role": "user",
        "author": "Alice",
        "author_color": "#3579DC",
        "model": None,
        "context_kind": "none",
        "content": "Привет, AI!",
        "reasoning": None,
        "sources": [],
        "created_at": 1700000000,
    }
    base.update(overrides)
    return base


class SharedChatTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.app = server.make_app()
        self.client = TestClient(TestServer(self.app))
        await self.client.start_server()
        resp = await self.client.post(
            "/rooms",
            json={"protocol": 1, "document": {"title": "chat"}, "strokes": {}},
        )
        self.assertEqual(resp.status, 201)
        created = await resp.json()
        self.token = created["room"]
        self.owner_key = created["chat_owner_key"]
        self.room = f"/rooms/{self.token}"
        self.ws_url = f"{self.room}/ws"

    async def asyncTearDown(self):
        await self.client.close()

    async def recv_json(self, ws, timeout: float = 2.0):
        msg = await asyncio.wait_for(ws.receive(), timeout=timeout)
        if msg.type == WSMsgType.TEXT:
            return json.loads(msg.data)
        if msg.type == WSMsgType.BINARY:
            self.assertEqual(msg.data[0], ws_mod.OP_DURABLE_S2C_GZIP)
            return json.loads(gzip.decompress(msg.data[1:]))
        self.fail(f"Expected JSON WS message, got {msg.type!r} ({msg.data!r})")

    async def connect_peer(self, client_id: str | None = None, since: int = 0):
        cid = client_id or str(uuid4())
        ws = await self.client.ws_connect(self.ws_url)
        await ws.send_json({"type": "hello", "client": cid, "since": since})
        welcome = await self.recv_json(ws)
        self.assertEqual(welcome["type"], "welcome")
        return ws, cid, welcome

    async def test_owner_key_returned_once_and_never_leaked(self):
        self.assertIsInstance(self.owner_key, str)
        self.assertGreaterEqual(len(self.owner_key), 32)
        owner_hash = hashlib.sha256(self.owner_key.encode("utf-8")).hexdigest()

        room_obj = self.app[server.ROOMS][self.token]
        self.assertEqual(room_obj.chat_owner_hash, owner_hash)

        snap_resp = await self.client.get(self.room)
        self.assertEqual(snap_resp.status, 200)
        snap_text = await snap_resp.text()
        self.assertNotIn("chat_owner_hash", snap_text)
        self.assertNotIn("chat_owner_key", snap_text)
        self.assertNotIn(self.owner_key, snap_text)
        self.assertNotIn(owner_hash, snap_text)

        chat_resp = await self.client.get(f"{self.room}/chat")
        self.assertEqual(chat_resp.status, 200)
        chat_text = await chat_resp.text()
        self.assertEqual(json.loads(chat_text), {"messages": [], "threads": []})
        self.assertNotIn("chat_owner_hash", chat_text)
        self.assertNotIn("chat_owner_key", chat_text)
        self.assertNotIn(self.owner_key, chat_text)
        self.assertNotIn(owner_hash, chat_text)

        chats_resp = await self.client.get(f"{self.room}/chats")
        self.assertEqual(chats_resp.status, 200)
        chats_text = await chats_resp.text()
        self.assertEqual(json.loads(chats_text), {"threads": []})
        self.assertNotIn(self.owner_key, chats_text)
        self.assertNotIn(owner_hash, chats_text)

        ws, _cid, welcome = await self.connect_peer()
        try:
            welcome_text = json.dumps(welcome)
            self.assertEqual(welcome["chat"], [])
            self.assertEqual(welcome["chats"], [])
            self.assertNotIn("chat_owner_hash", welcome_text)
            self.assertNotIn("chat_owner_key", welcome_text)
            self.assertNotIn(self.owner_key, welcome_text)
            self.assertNotIn(owner_hash, welcome_text)
        finally:
            await ws.close()

    async def test_rest_append_dedup_validation_and_strip_api_key(self):
        # Wrapped {"message": ...} with unknown api_key and owner_key fields
        raw = make_msg(
            "m-1",
            author="Al\x00ice\x07",
            author_color="#3579DC",
            role="assistant",
            model="gpt-5",
            context_kind="selection",
            content="Ответ",
            reasoning="Рассуждение",
            sources=[{"title": "Docs", "url": "https://example.com/docs"}],
            api_key="sk-secret-must-not-be-stored",
            owner_key="should-also-be-stripped",
        )
        resp = await self.client.post(f"{self.room}/chat", json={"message": raw})
        self.assertEqual(resp.status, 201)
        body = await resp.json()
        msg = body["message"]
        self.assertEqual(msg["id"], "m-1")
        self.assertEqual(msg["author"], "Alice")
        self.assertEqual(msg["author_color"], "#3579dc")
        self.assertEqual(msg["model"], "gpt-5")
        self.assertEqual(msg["context_kind"], "selection")
        self.assertEqual(msg["reasoning"], "Рассуждение")
        self.assertEqual(msg["sources"], [{"title": "Docs", "url": "https://example.com/docs"}])
        self.assertNotIn("api_key", msg)
        self.assertNotIn("owner_key", msg)

        # Duplicate ID returns 200 and does not duplicate
        dup_resp = await self.client.post(
            f"{self.room}/chat",
            json={"message": make_msg("m-1", content="Другой текст")},
        )
        self.assertEqual(dup_resp.status, 200)
        dup_body = await dup_resp.json()
        self.assertEqual(dup_body["message"]["content"], "Ответ")

        # Direct message dict also works
        direct_resp = await self.client.post(
            f"{self.room}/chat",
            json=make_msg("m-2", role="user", author="", content="Без автора"),
        )
        self.assertEqual(direct_resp.status, 201)
        direct_msg = (await direct_resp.json())["message"]
        self.assertEqual(direct_msg["author"], "Участник")

        # Assistant default author + defaults for missing optional fields
        ai_min_resp = await self.client.post(
            f"{self.room}/chat",
            json={
                "id": "m-3",
                "role": "assistant",
                "content": "ok",
                "context_kind": "bogus",
                "author_color": "not-a-color",
            },
        )
        self.assertEqual(ai_min_resp.status, 201)
        ai_min = (await ai_min_resp.json())["message"]
        self.assertEqual(ai_min["author"], "AI")
        self.assertEqual(ai_min["context_kind"], "none")
        self.assertIsNone(ai_min["author_color"])
        self.assertIsInstance(ai_min["created_at"], int)

        # Invalid messages are rejected with 400
        invalid_cases = [
            make_msg("", content="empty id"),
            make_msg("x" * 129, content="long id"),
            make_msg("bad-role", role="system"),
            make_msg("big-content", content="a" * (server.MAX_CHAT_CONTENT_BYTES + 1)),
            make_msg("big-utf8", content="я" * (server.MAX_CHAT_CONTENT_BYTES // 2 + 1)),
            make_msg("big-reasoning", reasoning="r" * (server.MAX_CHAT_REASONING_BYTES + 1)),
            make_msg("js-url", sources=[{"title": "bad", "url": "javascript:alert(1)"}]),
            make_msg("data-url", sources=[{"title": "bad", "url": "data:text/html,hi"}]),
            make_msg("ftp-url", sources=[{"title": "bad", "url": "ftp://example.com/a"}]),
            make_msg(
                "too-many-sources",
                sources=[
                    {"title": f"s{i}", "url": f"https://example.com/{i}"}
                    for i in range(server.MAX_CHAT_SOURCES + 1)
                ],
            ),
            {"message": "not-a-dict"},
        ]
        for bad in invalid_cases:
            payload = bad if bad == {"message": "not-a-dict"} else {"message": bad}
            r = await self.client.post(f"{self.room}/chat", json=payload)
            self.assertEqual(r.status, 400, f"Expected 400 for {bad!r}, got {r.status}")

        get_resp = await self.client.get(f"{self.room}/chat")
        self.assertEqual(get_resp.status, 200)
        stored = (await get_resp.json())["messages"]
        self.assertEqual([m["id"] for m in stored], ["m-1", "m-2", "m-3"])
        for m in stored:
            self.assertNotIn("api_key", m)
            self.assertNotIn("owner_key", m)

    async def test_clear_chat_owner_only_rest_and_ws(self):
        resp = await self.client.post(f"{self.room}/chat", json={"message": make_msg("c-1")})
        self.assertEqual(resp.status, 201)

        # Non-creator via REST
        for bad_key in ("", "   ", "wrong-key", None):
            r = await self.client.post(
                f"{self.room}/chat/clear", json={"owner_key": bad_key}
            )
            self.assertEqual(r.status, 403)
            self.assertEqual(
                (await r.json())["error"], "Only room creator can clear chat"
            )

        # Message still intact
        stored = (await (await self.client.get(f"{self.room}/chat")).json())["messages"]
        self.assertEqual(len(stored), 1)

        # Connect two WS peers to observe clear broadcast and error isolation
        ws_a, _cid_a, _w_a = await self.connect_peer()
        ws_b, _cid_b, _w_b = await self.connect_peer()
        try:
            # Drain peers roster update on ws_a
            peers_msg = await self.recv_json(ws_a)
            self.assertEqual(peers_msg["type"], "peers")

            # Non-creator clear via WS: error only to sender
            await ws_a.send_json({"type": "chat_clear", "owner_key": "nope"})
            err = await self.recv_json(ws_a)
            self.assertEqual(err["type"], "error")
            self.assertEqual(err["status"], 403)
            self.assertEqual(err["message"], "Only room creator can clear chat")

            with self.assertRaises(asyncio.TimeoutError):
                await asyncio.wait_for(ws_b.receive(), timeout=0.1)

            # Creator clear via WS broadcasts chat_cleared to all peers
            await ws_a.send_json({"type": "chat_clear", "owner_key": self.owner_key})
            got_a = await self.recv_json(ws_a)
            got_b = await self.recv_json(ws_b)
            self.assertEqual(got_a, {"type": "chat_cleared"})
            self.assertEqual(got_b, {"type": "chat_cleared"})

            stored = (await (await self.client.get(f"{self.room}/chat")).json())["messages"]
            self.assertEqual(stored, [])

            # Re-add and clear via REST with valid owner_key
            r2 = await self.client.post(f"{self.room}/chat", json={"message": make_msg("c-2")})
            self.assertEqual(r2.status, 201)
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_message")
            self.assertEqual((await self.recv_json(ws_b))["type"], "chat_message")

            clr = await self.client.post(
                f"{self.room}/chat/clear", json={"owner_key": self.owner_key}
            )
            self.assertEqual(clr.status, 200)
            self.assertEqual(await clr.json(), {"cleared": True})
            self.assertEqual(await self.recv_json(ws_a), {"type": "chat_cleared"})
            self.assertEqual(await self.recv_json(ws_b), {"type": "chat_cleared"})
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_ws_chat_append_broadcast_and_late_join_welcome(self):
        ws_a, _cid_a, _w_a = await self.connect_peer()
        ws_b, _cid_b, _w_b = await self.connect_peer()
        ws_c = None
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # Invalid chat_append returns error 400 to sender only
            await ws_a.send_json(
                {"type": "chat_append", "message": make_msg("bad", role="invalid")}
            )
            err = await self.recv_json(ws_a)
            self.assertEqual(err["type"], "error")
            self.assertEqual(err["status"], 400)
            with self.assertRaises(asyncio.TimeoutError):
                await asyncio.wait_for(ws_b.receive(), timeout=0.1)

            # Valid chat_append broadcasts to BOTH sender and other peer
            msg_payload = make_msg("w-1", content="Всем привет!", api_key="secret")
            await ws_a.send_json({"type": "chat_append", "message": msg_payload})
            got_a = await self.recv_json(ws_a)
            got_b = await self.recv_json(ws_b)
            self.assertEqual(got_a["type"], "chat_message")
            self.assertEqual(got_a, got_b)
            self.assertEqual(got_a["message"]["id"], "w-1")
            self.assertEqual(got_a["message"]["content"], "Всем привет!")
            self.assertNotIn("api_key", got_a["message"])

            # Duplicate chat_append does not rebroadcast
            await ws_a.send_json({"type": "chat_append", "message": msg_payload})
            with self.assertRaises(asyncio.TimeoutError):
                await asyncio.wait_for(ws_a.receive(), timeout=0.1)

            # Late joiner receives history in welcome.chat
            ws_c, _cid_c, welcome_c = await self.connect_peer()
            self.assertEqual(len(welcome_c["chat"]), 1)
            self.assertEqual(welcome_c["chat"][0]["id"], "w-1")
            self.assertNotIn("chat_owner_hash", json.dumps(welcome_c))
            self.assertNotIn("chat_owner_key", json.dumps(welcome_c))
        finally:
            await ws_a.close()
            await ws_b.close()
            if ws_c is not None:
                await ws_c.close()

    async def test_chat_trimming_keeps_newest(self):
        room_obj = self.app[server.ROOMS][self.token]
        for i in range(server.MAX_CHAT_MESSAGES + 5):
            await server.append_chat_message(room_obj, make_msg(f"t-{i}", content=f"msg {i}"))
        self.assertEqual(len(room_obj.chat_messages), server.MAX_CHAT_MESSAGES)
        self.assertEqual(room_obj.chat_messages[0]["id"], "t-5")
        self.assertEqual(room_obj.chat_messages[-1]["id"], f"t-{server.MAX_CHAT_MESSAGES + 4}")

    async def test_persistence_across_restart_and_legacy_room_file(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            state_dir = Path(tmpdir)
            app1 = server.make_app(state_dir=state_dir)
            client1 = TestClient(TestServer(app1))
            await client1.start_server()
            try:
                resp = await client1.post(
                    "/rooms",
                    json={"protocol": 1, "document": {"title": "persist"}, "strokes": {}},
                )
                self.assertEqual(resp.status, 201)
                created = await resp.json()
                token = created["room"]
                owner_key = created["chat_owner_key"]
                owner_hash = hashlib.sha256(owner_key.encode("utf-8")).hexdigest()

                r = await client1.post(
                    f"/rooms/{token}/chat",
                    json={"message": make_msg("p-1", content="Сохранённый чат")},
                )
                self.assertEqual(r.status, 201)
            finally:
                await client1.close()

            # Add a legacy room file without chat_messages or chat_owner_hash
            legacy_token = "L" * 43
            legacy_body = server.dump_compact(
                {
                    "protocol": 1,
                    "document": {"title": "legacy"},
                    "strokes": {},
                    "revision": 0,
                    "updated_at": time.time(),
                }
            )
            (state_dir / f"{legacy_token}.json.gz").write_bytes(gzip.compress(legacy_body))

            app2 = server.make_app(state_dir=state_dir)
            client2 = TestClient(TestServer(app2))
            await client2.start_server()
            try:
                # Persisted chat + owner hash survived restart
                chat_resp = await client2.get(f"/rooms/{token}/chat")
                self.assertEqual(chat_resp.status, 200)
                msgs = (await chat_resp.json())["messages"]
                self.assertEqual(len(msgs), 1)
                self.assertEqual(msgs[0]["id"], "p-1")
                self.assertEqual(msgs[0]["content"], "Сохранённый чат")

                self.assertEqual(app2[server.ROOMS][token].chat_owner_hash, owner_hash)

                bad_clr = await client2.post(
                    f"/rooms/{token}/chat/clear", json={"owner_key": "wrong"}
                )
                self.assertEqual(bad_clr.status, 403)
                good_clr = await client2.post(
                    f"/rooms/{token}/chat/clear", json={"owner_key": owner_key}
                )
                self.assertEqual(good_clr.status, 200)

                # Legacy room loaded cleanly with empty chat and no owner hash
                legacy_room = app2[server.ROOMS][legacy_token]
                self.assertEqual(legacy_room.chat_messages, [])
                self.assertEqual(legacy_room.chat_threads, [])
                self.assertIsNone(legacy_room.chat_owner_hash)
                legacy_clr = await client2.post(
                    f"/rooms/{legacy_token}/chat/clear", json={"owner_key": "anything"}
                )
                self.assertEqual(legacy_clr.status, 403)
            finally:
                await client2.close()

    async def test_multithread_create_rename_delete_rest_and_ws(self):
        ws_a, _cid_a, _w_a = await self.connect_peer()
        ws_b, _cid_b, _w_b = await self.connect_peer()
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # Create thread via REST
            r = await self.client.post(
                f"{self.room}/chats",
                json={"thread": {"id": "topic-1", "title": "Физика\x00 101", "created_at": 1700000100}},
            )
            self.assertEqual(r.status, 201)
            body = await r.json()
            self.assertEqual(body["thread"]["id"], "topic-1")
            self.assertEqual(body["thread"]["title"], "Физика 101")
            self.assertEqual(body["thread"]["messages"], [])

            ev_a = await self.recv_json(ws_a)
            ev_b = await self.recv_json(ws_b)
            self.assertEqual(ev_a["type"], "chat_thread_created")
            self.assertEqual(ev_a, ev_b)
            self.assertEqual(ev_a["thread"]["id"], "topic-1")

            # Dedup create returns 200 and does not rebroadcast
            r_dup = await self.client.post(
                f"{self.room}/chats",
                json={"id": "topic-1", "title": "Другое имя"},
            )
            self.assertEqual(r_dup.status, 200)
            self.assertEqual((await r_dup.json())["thread"]["title"], "Физика 101")
            with self.assertRaises(asyncio.TimeoutError):
                await asyncio.wait_for(ws_a.receive(), timeout=0.1)

            # Invalid thread id rejected with 400
            for bad_id in ("", "   ", "a/b", "bad\x00id", "..", "x" * 129):
                rb = await self.client.post(f"{self.room}/chats", json={"id": bad_id, "title": "x"})
                self.assertEqual(rb.status, 400, f"Expected 400 for {bad_id!r}")

            # Rename via REST
            rn = await self.client.post(
                f"{self.room}/chats/topic-1/rename",
                json={"title": "  Квантовая механика\x07  "},
            )
            self.assertEqual(rn.status, 200)
            self.assertEqual((await rn.json())["thread"]["title"], "Квантовая механика")
            rn_a = await self.recv_json(ws_a)
            rn_b = await self.recv_json(ws_b)
            self.assertEqual(rn_a["type"], "chat_thread_renamed")
            self.assertEqual(rn_a, rn_b)
            self.assertEqual(rn_a["thread_id"], "topic-1")
            self.assertEqual(rn_a["title"], "Квантовая механика")

            # Rename nonexistent -> 404
            rn404 = await self.client.post(f"{self.room}/chats/missing/rename", json={"title": "Nope"})
            self.assertEqual(rn404.status, 404)

            # Create + rename via WS
            await ws_a.send_json(
                {"type": "chat_thread_create", "thread": {"id": "topic-2", "title": "Математика"}}
            )
            c2_a = await self.recv_json(ws_a)
            c2_b = await self.recv_json(ws_b)
            self.assertEqual(c2_a["type"], "chat_thread_created")
            self.assertEqual(c2_a["thread"]["id"], "topic-2")
            self.assertEqual(c2_a, c2_b)

            await ws_a.send_json(
                {"type": "chat_thread_rename", "thread_id": "topic-2", "title": "Алгебра"}
            )
            r2_a = await self.recv_json(ws_a)
            r2_b = await self.recv_json(ws_b)
            self.assertEqual(r2_a["type"], "chat_thread_renamed")
            self.assertEqual(r2_a["title"], "Алгебра")
            self.assertEqual(r2_a, r2_b)

            # Delete non-creator -> 403 REST and WS (error isolated to sender)
            d403 = await self.client.post(
                f"{self.room}/chats/topic-1/delete", json={"owner_key": "wrong"}
            )
            self.assertEqual(d403.status, 403)
            await ws_a.send_json(
                {"type": "chat_thread_delete", "thread_id": "topic-1", "owner_key": "wrong"}
            )
            err = await self.recv_json(ws_a)
            self.assertEqual(err["type"], "error")
            self.assertEqual(err["status"], 403)
            with self.assertRaises(asyncio.TimeoutError):
                await asyncio.wait_for(ws_b.receive(), timeout=0.1)

            # Delete nonexistent as creator -> 404
            d404 = await self.client.post(
                f"{self.room}/chats/missing/delete", json={"owner_key": self.owner_key}
            )
            self.assertEqual(d404.status, 404)

            # Delete via REST as creator -> broadcasts chat_thread_deleted
            d_ok = await self.client.post(
                f"{self.room}/chats/topic-1/delete", json={"owner_key": self.owner_key}
            )
            self.assertEqual(d_ok.status, 200)
            self.assertEqual(await d_ok.json(), {"deleted": True})
            del_a = await self.recv_json(ws_a)
            del_b = await self.recv_json(ws_b)
            self.assertEqual(del_a, {"type": "chat_thread_deleted", "thread_id": "topic-1"})
            self.assertEqual(del_a, del_b)

            # Delete via WS as creator
            await ws_a.send_json(
                {"type": "chat_thread_delete", "thread_id": "topic-2", "owner_key": self.owner_key}
            )
            del2_a = await self.recv_json(ws_a)
            del2_b = await self.recv_json(ws_b)
            self.assertEqual(del2_a, {"type": "chat_thread_deleted", "thread_id": "topic-2"})
            self.assertEqual(del2_a, del2_b)

            listed = await (await self.client.get(f"{self.room}/chats")).json()
            self.assertEqual(listed, {"threads": []})
        finally:
            await ws_a.close()
            await ws_b.close()

    async def test_chat_append_autocreates_thread_and_late_join_gets_all_threads(self):
        ws_a, _cid_a, _w_a = await self.connect_peer()
        ws_b, _cid_b, _w_b = await self.connect_peer()
        ws_c = None
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # WS chat_append into a new thread auto-creates it using message snippet as title
            await ws_a.send_json(
                {
                    "type": "chat_append",
                    "thread_id": "auto-1",
                    "message": make_msg("a-1", role="user", content="  Разбери  уравнение  Шрёдингера  "),
                }
            )
            m1_a = await self.recv_json(ws_a)
            m1_b = await self.recv_json(ws_b)
            self.assertEqual(m1_a["type"], "chat_message")
            self.assertEqual(m1_a["thread_id"], "auto-1")
            self.assertEqual(m1_a["message"]["id"], "a-1")
            self.assertEqual(m1_a, m1_b)

            # REST /chats/{thread_id}/messages into another thread with explicit thread_title
            r = await self.client.post(
                f"{self.room}/chats/auto-2/messages",
                json={
                    "thread_title": "Заголовок из запроса",
                    "message": make_msg("a-2", role="assistant", content="Привет"),
                },
            )
            self.assertEqual(r.status, 201)
            body = await r.json()
            self.assertEqual(body["thread_id"], "auto-2")
            m2_a = await self.recv_json(ws_a)
            m2_b = await self.recv_json(ws_b)
            self.assertEqual(m2_a["type"], "chat_message")
            self.assertEqual(m2_a["thread_id"], "auto-2")
            self.assertEqual(m2_a, m2_b)

            # Default thread message
            await ws_a.send_json(
                {"type": "chat_append", "message": make_msg("d-1", content="В основном чате")}
            )
            d1_a = await self.recv_json(ws_a)
            d1_b = await self.recv_json(ws_b)
            self.assertEqual(d1_a["thread_id"], "default")
            self.assertEqual(d1_a, d1_b)

            # Late joiner receives all threads in welcome.chats and default in welcome.chat
            ws_c, _cid_c, welcome_c = await self.connect_peer()
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")
            self.assertEqual([m["id"] for m in welcome_c["chat"]], ["d-1"])
            self.assertEqual(len(welcome_c["chats"]), 3)
            by_id = {t["id"]: t for t in welcome_c["chats"]}
            self.assertEqual(by_id["auto-1"]["title"], "Разбери уравнение Шрёдингера")
            self.assertEqual(by_id["auto-2"]["title"], "Заголовок из запроса")
            self.assertEqual(by_id["default"]["title"], "Основной чат")

            # REST /chats returns same threads
            rest_chats = await (await self.client.get(f"{self.room}/chats")).json()
            self.assertEqual([t["id"] for t in rest_chats["threads"]], ["auto-1", "auto-2", "default"])

            # Clearing a single thread preserves the others
            clr_one = await self.client.post(
                f"{self.room}/chat/clear",
                json={"owner_key": self.owner_key, "thread_id": "auto-1"},
            )
            self.assertEqual(clr_one.status, 200)
            self.assertEqual(await self.recv_json(ws_a), {"type": "chat_cleared", "thread_id": "auto-1"})
            self.assertEqual(await self.recv_json(ws_b), {"type": "chat_cleared", "thread_id": "auto-1"})
            after = {t["id"]: t["messages"] for t in (await (await self.client.get(f"{self.room}/chats")).json())["threads"]}
            self.assertEqual(after["auto-1"], [])
            self.assertEqual([m["id"] for m in after["auto-2"]], ["a-2"])
            self.assertEqual([m["id"] for m in after["default"]], ["d-1"])
        finally:
            await ws_a.close()
            await ws_b.close()
            if ws_c is not None:
                await ws_c.close()

    async def test_multithread_persistence_and_legacy_migration(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            state_dir = Path(tmpdir)
            app1 = server.make_app(state_dir=state_dir)
            client1 = TestClient(TestServer(app1))
            await client1.start_server()
            try:
                resp = await client1.post(
                    "/rooms",
                    json={"protocol": 1, "document": {"title": "multi"}, "strokes": {}},
                )
                self.assertEqual(resp.status, 201)
                token = (await resp.json())["room"]

                r1 = await client1.post(
                    f"/rooms/{token}/chats",
                    json={"id": "t-a", "title": "Ветка A"},
                )
                self.assertEqual(r1.status, 201)
                r2 = await client1.post(
                    f"/rooms/{token}/chats/t-a/messages",
                    json={"message": make_msg("m-a", content="Сообщение A")},
                )
                self.assertEqual(r2.status, 201)
                r3 = await client1.post(
                    f"/rooms/{token}/chats/t-b/messages",
                    json={"thread_title": "Ветка B", "message": make_msg("m-b", content="Сообщение B")},
                )
                self.assertEqual(r3.status, 201)
            finally:
                await client1.close()

            # Write a legacy room file using old chat_messages format
            migrated_token = "M" * 43
            migrated_body = server.dump_compact(
                {
                    "protocol": 1,
                    "document": {"title": "migrated"},
                    "strokes": {},
                    "revision": 0,
                    "updated_at": time.time(),
                    "chat_messages": [
                        make_msg("leg-1", content="Старое сообщение", created_at=1700000010),
                        make_msg("leg-2", content="Второе старое", created_at=1700000020),
                    ],
                }
            )
            (state_dir / f"{migrated_token}.json.gz").write_bytes(gzip.compress(migrated_body))

            app2 = server.make_app(state_dir=state_dir)
            client2 = TestClient(TestServer(app2))
            await client2.start_server()
            try:
                # Multi-thread room persisted all threads
                chats = (await (await client2.get(f"/rooms/{token}/chats")).json())["threads"]
                by_id = {t["id"]: t for t in chats}
                self.assertEqual(set(by_id.keys()), {"t-a", "t-b"})
                self.assertEqual(by_id["t-a"]["title"], "Ветка A")
                self.assertEqual([m["id"] for m in by_id["t-a"]["messages"]], ["m-a"])
                self.assertEqual(by_id["t-b"]["title"], "Ветка B")
                self.assertEqual([m["id"] for m in by_id["t-b"]["messages"]], ["m-b"])

                # Legacy chat_messages migrated into "default" thread
                mig_chats = (await (await client2.get(f"/rooms/{migrated_token}/chats")).json())["threads"]
                self.assertEqual(len(mig_chats), 1)
                self.assertEqual(mig_chats[0]["id"], "default")
                self.assertEqual(mig_chats[0]["title"], "Основной чат")
                self.assertEqual([m["id"] for m in mig_chats[0]["messages"]], ["leg-1", "leg-2"])

                mig_legacy = await (await client2.get(f"/rooms/{migrated_token}/chat")).json()
                self.assertEqual([m["id"] for m in mig_legacy["messages"]], ["leg-1", "leg-2"])
                self.assertEqual(len(mig_legacy["threads"]), 1)
            finally:
                await client2.close()

    async def test_thread_cap_evicts_oldest_non_default(self):
        room_obj = self.app[server.ROOMS][self.token]
        await server.create_chat_thread(
            room_obj, {"id": "default", "title": "Основной чат", "created_at": 1, "updated_at": 1}
        )
        for i in range(server.MAX_CHAT_THREADS):
            await server.create_chat_thread(
                room_obj,
                {"id": f"th-{i}", "title": f"Thread {i}", "created_at": 10 + i, "updated_at": 10 + i},
            )
        self.assertEqual(len(room_obj.chat_threads), server.MAX_CHAT_THREADS)
        ids = {t["id"] for t in room_obj.chat_threads}
        self.assertIn("default", ids)
        self.assertNotIn("th-0", ids)
        self.assertIn(f"th-{server.MAX_CHAT_THREADS - 1}", ids)

    async def test_per_thread_owner_hash_isolation_and_no_leak(self):
        b_key = "participant-b-secret-key-0123456789abcdef"
        b_hash = hashlib.sha256(b_key.encode("utf-8")).hexdigest()
        other_key = "other-participant-secret-key-9876543210"
        other_hash = hashlib.sha256(other_key.encode("utf-8")).hexdigest()

        ws_a, _cid_a, _w_a = await self.connect_peer()
        ws_b, _cid_b, _w_b = await self.connect_peer()
        ws_c = None
        try:
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")

            # Participant B creates a thread with owner_hash via REST
            r_create = await self.client.post(
                f"{self.room}/chats",
                json={
                    "thread": {
                        "id": "b-thread",
                        "title": "Ветка B",
                        "owner_hash": b_hash,
                    }
                },
            )
            self.assertEqual(r_create.status, 201)
            create_text = await r_create.text()
            self.assertNotIn("owner_hash", create_text)
            self.assertNotIn(b_hash, create_text)

            ev_a = await self.recv_json(ws_a)
            ev_b = await self.recv_json(ws_b)
            self.assertEqual(ev_a["type"], "chat_thread_created")
            self.assertEqual(ev_a, ev_b)
            ev_text = json.dumps(ev_a)
            self.assertNotIn("owner_hash", ev_text)
            self.assertNotIn(b_hash, ev_text)

            # Duplicate create with a different owner_hash must NOT overwrite B's owner_hash
            r_dup = await self.client.post(
                f"{self.room}/chats",
                json={"id": "b-thread", "title": "Hijack", "owner_hash": other_hash},
            )
            self.assertEqual(r_dup.status, 200)
            dup_text = await r_dup.text()
            self.assertNotIn("owner_hash", dup_text)
            self.assertNotIn(b_hash, dup_text)
            self.assertNotIn(other_hash, dup_text)

            # Rename response must also strip owner_hash
            r_rn = await self.client.post(
                f"{self.room}/chats/b-thread/rename", json={"title": "Ветка B renamed"}
            )
            self.assertEqual(r_rn.status, 200)
            rn_text = await r_rn.text()
            self.assertNotIn("owner_hash", rn_text)
            self.assertNotIn(b_hash, rn_text)
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_thread_renamed")
            self.assertEqual((await self.recv_json(ws_b))["type"], "chat_thread_renamed")

            # Post a message into b-thread
            r_msg = await self.client.post(
                f"{self.room}/chats/b-thread/messages",
                json={"message": make_msg("bm-1", content="Привет из B")},
            )
            self.assertEqual(r_msg.status, 201)
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_message")
            self.assertEqual((await self.recv_json(ws_b))["type"], "chat_message")

            # GET /chats, GET /chat, and welcome.chats must never leak owner_hash
            chats_text = await (await self.client.get(f"{self.room}/chats")).text()
            self.assertNotIn("owner_hash", chats_text)
            self.assertNotIn(b_hash, chats_text)

            chat_text = await (await self.client.get(f"{self.room}/chat")).text()
            self.assertNotIn("owner_hash", chat_text)
            self.assertNotIn(b_hash, chat_text)

            ws_c, _cid_c, welcome_c = await self.connect_peer()
            self.assertEqual((await self.recv_json(ws_a))["type"], "peers")
            self.assertEqual((await self.recv_json(ws_b))["type"], "peers")
            welcome_text = json.dumps(welcome_c)
            self.assertNotIn("owner_hash", welcome_text)
            self.assertNotIn(b_hash, welcome_text)
            self.assertEqual([t["id"] for t in welcome_c["chats"]], ["b-thread"])

            # Room creator (A) gets 403 trying to clear or delete B's thread (REST & WS)
            for key in (self.owner_key, other_key, "", None):
                r_clr_deny = await self.client.post(
                    f"{self.room}/chat/clear",
                    json={"owner_key": key, "thread_id": "b-thread"},
                )
                self.assertEqual(r_clr_deny.status, 403)
                r_del_deny = await self.client.post(
                    f"{self.room}/chats/b-thread/delete",
                    json={"owner_key": key},
                )
                self.assertEqual(r_del_deny.status, 403)

            await ws_a.send_json(
                {"type": "chat_clear", "thread_id": "b-thread", "owner_key": self.owner_key}
            )
            err_clr = await self.recv_json(ws_a)
            self.assertEqual(err_clr["type"], "error")
            self.assertEqual(err_clr["status"], 403)

            await ws_a.send_json(
                {"type": "chat_thread_delete", "thread_id": "b-thread", "owner_key": self.owner_key}
            )
            err_del = await self.recv_json(ws_a)
            self.assertEqual(err_del["type"], "error")
            self.assertEqual(err_del["status"], 403)

            # Whole-room clear stays room-creator-only
            r_all_deny = await self.client.post(
                f"{self.room}/chat/clear", json={"owner_key": b_key}
            )
            self.assertEqual(r_all_deny.status, 403)

            # Participant B can clear own thread via REST
            r_clr_ok = await self.client.post(
                f"{self.room}/chat/clear",
                json={"owner_key": b_key, "thread_id": "b-thread"},
            )
            self.assertEqual(r_clr_ok.status, 200)
            self.assertEqual(await self.recv_json(ws_a), {"type": "chat_cleared", "thread_id": "b-thread"})
            self.assertEqual(await self.recv_json(ws_b), {"type": "chat_cleared", "thread_id": "b-thread"})
            self.assertEqual(await self.recv_json(ws_c), {"type": "chat_cleared", "thread_id": "b-thread"})

            # Re-add message and clear via WS as B
            r_msg2 = await self.client.post(
                f"{self.room}/chats/b-thread/messages",
                json={"message": make_msg("bm-2", content="Снова B")},
            )
            self.assertEqual(r_msg2.status, 201)
            for w in (ws_a, ws_b, ws_c):
                self.assertEqual((await self.recv_json(w))["type"], "chat_message")

            await ws_b.send_json(
                {"type": "chat_clear", "thread_id": "b-thread", "owner_key": b_key}
            )
            for w in (ws_a, ws_b, ws_c):
                self.assertEqual(await self.recv_json(w), {"type": "chat_cleared", "thread_id": "b-thread"})

            # Participant B deletes own thread via REST
            r_del_ok = await self.client.post(
                f"{self.room}/chats/b-thread/delete", json={"owner_key": b_key}
            )
            self.assertEqual(r_del_ok.status, 200)
            self.assertEqual(await r_del_ok.json(), {"deleted": True})
            for w in (ws_a, ws_b, ws_c):
                self.assertEqual(
                    await self.recv_json(w),
                    {"type": "chat_thread_deleted", "thread_id": "b-thread"},
                )

            # Participant B creates via WS with owner_hash and deletes via WS
            await ws_b.send_json(
                {
                    "type": "chat_thread_create",
                    "thread": {"id": "b-ws", "title": "WS B", "owner_hash": b_hash},
                }
            )
            for w in (ws_a, ws_b, ws_c):
                ev = await self.recv_json(w)
                self.assertEqual(ev["type"], "chat_thread_created")
                self.assertNotIn("owner_hash", json.dumps(ev))
                self.assertNotIn(b_hash, json.dumps(ev))

            await ws_a.send_json(
                {"type": "chat_thread_delete", "thread_id": "b-ws", "owner_key": self.owner_key}
            )
            self.assertEqual((await self.recv_json(ws_a))["status"], 403)

            await ws_b.send_json(
                {"type": "chat_thread_delete", "thread_id": "b-ws", "owner_key": b_key}
            )
            for w in (ws_a, ws_b, ws_c):
                self.assertEqual(
                    await self.recv_json(w),
                    {"type": "chat_thread_deleted", "thread_id": "b-ws"},
                )
        finally:
            await ws_a.close()
            await ws_b.close()
            if ws_c is not None:
                await ws_c.close()

    async def test_per_thread_owner_hash_autocreate_and_legacy_fallback(self):
        b_key = "auto-creator-b-key-0123456789abcdef"
        b_hash = hashlib.sha256(b_key.encode("utf-8")).hexdigest()

        ws_a, _cid_a, _w_a = await self.connect_peer()
        try:
            # Auto-create via WS chat_append with owner_hash
            await ws_a.send_json(
                {
                    "type": "chat_append",
                    "thread_id": "auto-b-ws",
                    "owner_hash": b_hash,
                    "message": make_msg("ab-1", content="Auto WS"),
                }
            )
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_message")

            # Auto-create via REST POST /chats/{id}/messages with owner_hash
            r_rest = await self.client.post(
                f"{self.room}/chats/auto-b-rest/messages",
                json={
                    "owner_hash": b_hash,
                    "message": make_msg("ab-2", content="Auto REST"),
                },
            )
            self.assertEqual(r_rest.status, 201)
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_message")

            # Auto-create via REST POST /chat with owner_hash
            r_chat = await self.client.post(
                f"{self.room}/chat",
                json={
                    "thread_id": "auto-b-post-chat",
                    "owner_hash": b_hash,
                    "message": make_msg("ab-3", content="Auto POST /chat"),
                },
            )
            self.assertEqual(r_chat.status, 201)
            self.assertEqual((await self.recv_json(ws_a))["type"], "chat_message")

            # Room creator cannot clear/delete any of B's auto-created threads
            for tid in ("auto-b-ws", "auto-b-rest", "auto-b-post-chat"):
                c403 = await self.client.post(
                    f"{self.room}/chat/clear",
                    json={"owner_key": self.owner_key, "thread_id": tid},
                )
                self.assertEqual(c403.status, 403)
                d403 = await self.client.post(
                    f"{self.room}/chats/{tid}/delete",
                    json={"owner_key": self.owner_key},
                )
                self.assertEqual(d403.status, 403)

                # Creator B succeeds
                c200 = await self.client.post(
                    f"{self.room}/chat/clear",
                    json={"owner_key": b_key, "thread_id": tid},
                )
                self.assertEqual(c200.status, 200)
                self.assertEqual(
                    await self.recv_json(ws_a),
                    {"type": "chat_cleared", "thread_id": tid},
                )
                d200 = await self.client.post(
                    f"{self.room}/chats/{tid}/delete",
                    json={"owner_key": b_key},
                )
                self.assertEqual(d200.status, 200)
                self.assertEqual(
                    await self.recv_json(ws_a),
                    {"type": "chat_thread_deleted", "thread_id": tid},
                )

            # Invalid owner_hash (uppercase / wrong length / non-str) is ignored (legacy thread)
            for idx, bad_hash in enumerate((b_hash.upper(), "abcd", 12345)):
                tid = f"bad-hash-{idx}"
                r = await self.client.post(
                    f"{self.room}/chats",
                    json={"id": tid, "title": "Legacy", "owner_hash": bad_hash},
                )
                self.assertEqual(r.status, 201)
                self.assertEqual((await self.recv_json(ws_a))["type"], "chat_thread_created")
                # Room creator still owns legacy thread
                self.assertEqual(
                    (
                        await self.client.post(
                            f"{self.room}/chat/clear",
                            json={"owner_key": self.owner_key, "thread_id": tid},
                        )
                    ).status,
                    200,
                )
                self.assertEqual((await self.recv_json(ws_a))["type"], "chat_cleared")
                self.assertEqual(
                    (
                        await self.client.post(
                            f"{self.room}/chats/{tid}/delete",
                            json={"owner_key": self.owner_key},
                        )
                    ).status,
                    200,
                )
                self.assertEqual((await self.recv_json(ws_a))["type"], "chat_thread_deleted")
        finally:
            await ws_a.close()

    async def test_per_thread_owner_hash_persistence_across_restart(self):
        b_key = "persisted-b-key-0123456789abcdef"
        b_hash = hashlib.sha256(b_key.encode("utf-8")).hexdigest()

        with tempfile.TemporaryDirectory() as tmpdir:
            state_dir = Path(tmpdir)
            app1 = server.make_app(state_dir=state_dir)
            client1 = TestClient(TestServer(app1))
            await client1.start_server()
            try:
                resp = await client1.post(
                    "/rooms",
                    json={"protocol": 1, "document": {"title": "p-owner"}, "strokes": {}},
                )
                self.assertEqual(resp.status, 201)
                created = await resp.json()
                token = created["room"]
                room_owner_key = created["chat_owner_key"]

                r1 = await client1.post(
                    f"/rooms/{token}/chats",
                    json={"id": "b-persisted", "title": "Persisted B", "owner_hash": b_hash},
                )
                self.assertEqual(r1.status, 201)
                r2 = await client1.post(
                    f"/rooms/{token}/chats/b-persisted/messages",
                    json={"message": make_msg("bp-1", content="keep owner")},
                )
                self.assertEqual(r2.status, 201)
            finally:
                await client1.close()

            app2 = server.make_app(state_dir=state_dir)
            client2 = TestClient(TestServer(app2))
            await client2.start_server()
            try:
                chats_text = await (await client2.get(f"/rooms/{token}/chats")).text()
                self.assertNotIn("owner_hash", chats_text)
                self.assertNotIn(b_hash, chats_text)

                chat_text = await (await client2.get(f"/rooms/{token}/chat")).text()
                self.assertNotIn("owner_hash", chat_text)
                self.assertNotIn(b_hash, chat_text)

                # Room creator still gets 403 after restart
                c403 = await client2.post(
                    f"/rooms/{token}/chat/clear",
                    json={"owner_key": room_owner_key, "thread_id": "b-persisted"},
                )
                self.assertEqual(c403.status, 403)
                d403 = await client2.post(
                    f"/rooms/{token}/chats/b-persisted/delete",
                    json={"owner_key": room_owner_key},
                )
                self.assertEqual(d403.status, 403)

                # Thread owner B still succeeds after restart
                c200 = await client2.post(
                    f"/rooms/{token}/chat/clear",
                    json={"owner_key": b_key, "thread_id": "b-persisted"},
                )
                self.assertEqual(c200.status, 200)
                d200 = await client2.post(
                    f"/rooms/{token}/chats/b-persisted/delete",
                    json={"owner_key": b_key},
                )
                self.assertEqual(d200.status, 200)
            finally:
                await client2.close()


if __name__ == "__main__":
    unittest.main()
