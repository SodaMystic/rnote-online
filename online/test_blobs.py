import asyncio
import hashlib
import os
import stat
import struct
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import server
from aiohttp.test_utils import TestClient, TestServer
from server import BLOB_CACHE, ROOMS, _PNG_MAGIC, _JPEG_MAGIC, _delete_room_blobs_dir, _room_blobs_dir, make_app
from yarl import URL


def _make_png(payload: bytes = b"test-png-data", *, width: int = 1, height: int = 1) -> tuple[bytes, str]:
    ihdr_data = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    ihdr_chunk = struct.pack(">I", 13) + b"IHDR" + ihdr_data + b"\x00\x00\x00\x00"
    data = _PNG_MAGIC + ihdr_chunk + payload
    return data, hashlib.sha256(data).hexdigest()


def _make_jpeg(
    payload: bytes = b"test-jpeg-data",
    *,
    width: int = 1,
    height: int = 1,
    sof_marker: int = 0xC0,
) -> tuple[bytes, str]:
    sof = bytes([0xFF, sof_marker]) + struct.pack(">HBHHBBBB", 11, 8, height, width, 1, 1, 0x11, 0)
    data = b"\xff\xd8" + sof + payload
    return data, hashlib.sha256(data).hexdigest()


class BlobsTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.app = make_app()
        self.client = TestClient(TestServer(self.app))
        await self.client.start_server()
        response = await self.client.post(
            "/rooms", json={"protocol": 1, "document": {}, "strokes": {}}
        )
        self.assertEqual(response.status, 201)
        self.token = (await response.json())["room"]
        self.room_path = f"/rooms/{self.token}"

    async def asyncTearDown(self):
        await self.client.close()

    async def _send_event(self, peer, seq, since, upserts=None, deletes=None, room_path=None):
        return await self.client.post(
            (room_path or self.room_path) + "/events",
            json={
                "client": peer * 16,
                "seq": seq,
                "since": since,
                "upserts": upserts or {},
                "deletes": deletes or [],
            },
        )

    async def test_upload_dedup_head_get_png_and_jpeg(self):
        png_bytes, png_id = _make_png(b"x" * 16_384)
        jpeg_bytes, jpeg_id = _make_jpeg(b"j" * 8_192)

        for data, blob_id, expected_ct in (
            (png_bytes, png_id, "image/png"),
            (jpeg_bytes, jpeg_id, "image/jpeg"),
        ):
            put = await self.client.put(f"{self.room_path}/blobs/{blob_id}", data=data)
            self.assertEqual(put.status, 201)
            self.assertEqual(put.headers["Cache-Control"], "no-store")
            self.assertEqual(put.headers["X-Content-Type-Options"], "nosniff")
            self.assertEqual(
                await put.json(),
                {"blob": blob_id, "size": len(data), "duplicate": False},
            )

            bytes_after_first = self.app[ROOMS][self.token].blobs_bytes

            dup = await self.client.put(f"{self.room_path}/blobs/{blob_id}", data=data)
            self.assertEqual(dup.status, 200)
            self.assertEqual(
                await dup.json(),
                {"blob": blob_id, "size": len(data), "duplicate": True},
            )
            self.assertEqual(self.app[ROOMS][self.token].blobs_bytes, bytes_after_first)

            head = await self.client.head(f"{self.room_path}/blobs/{blob_id}")
            self.assertEqual(head.status, 200)
            self.assertEqual(head.headers["Content-Type"], expected_ct)
            self.assertEqual(head.headers["Content-Length"], str(len(data)))
            self.assertEqual(head.headers["Cache-Control"], "no-store")
            self.assertEqual(head.headers["X-Content-Type-Options"], "nosniff")
            self.assertEqual(await head.read(), b"")

            get = await self.client.get(
                f"{self.room_path}/blobs/{blob_id}",
                headers={"Accept-Encoding": "gzip"},
            )
            self.assertEqual(get.status, 200)
            self.assertEqual(get.headers["Content-Type"], expected_ct)
            self.assertNotIn("Content-Encoding", get.headers)
            self.assertEqual(get.headers["Cache-Control"], "no-store")
            self.assertEqual(get.headers["X-Content-Type-Options"], "nosniff")
            self.assertEqual(await get.read(), data)

        self.assertEqual(
            self.app[ROOMS][self.token].blobs_bytes, len(png_bytes) + len(jpeg_bytes)
        )

    async def test_head_and_get_missing_blob_return_404(self):
        missing_id = "0" * 64
        head = await self.client.head(f"{self.room_path}/blobs/{missing_id}")
        self.assertEqual(head.status, 404)
        get = await self.client.get(f"{self.room_path}/blobs/{missing_id}")
        self.assertEqual(get.status, 404)

    async def test_rejects_invalid_uploads_and_ids(self):
        png_bytes, png_id = _make_png(b"hello")
        wrong_id = "f" * 64

        # Wrong SHA-256
        resp = await self.client.put(f"{self.room_path}/blobs/{wrong_id}", data=png_bytes)
        self.assertEqual(resp.status, 400)

        # Uppercase, short, non-hex, and path-traversal blob IDs
        bad_ids = [
            png_id.upper(),
            png_id[:63],
            png_id + "a",
            "g" * 64,
            "%2e%2e",
            "..foo",
            "not-a-hash",
        ]
        for bad_id in bad_ids:
            for method in ("put", "head", "get"):
                url = URL(f"{self.room_path}/blobs/{bad_id}", encoded=True)
                if method == "put":
                    resp = await self.client.put(url, data=png_bytes)
                elif method == "head":
                    resp = await self.client.head(url)
                else:
                    resp = await self.client.get(url)
                self.assertEqual(
                    resp.status, 400, f"Expected 400 for {method.upper()} {bad_id!r}, got {resp.status}"
                )

        # Encoded slash traversal never succeeds (400 or 404 depending on router)
        for bad_trav in ("..%2f" + png_id[:59], "..%2f..%2fetc%2fpasswd"):
            url = URL(f"{self.room_path}/blobs/{bad_trav}", encoded=True)
            resp = await self.client.get(url)
            self.assertIn(resp.status, (400, 404))

        # Non-PNG/JPEG bytes (even with matching SHA-256)
        raw_other = b"GIF89a" + b"\x00" * 16
        other_id = hashlib.sha256(raw_other).hexdigest()
        resp = await self.client.put(f"{self.room_path}/blobs/{other_id}", data=raw_other)
        self.assertEqual(resp.status, 400)

        # Empty body
        empty_id = hashlib.sha256(b"").hexdigest()
        resp = await self.client.put(f"{self.room_path}/blobs/{empty_id}", data=b"")
        self.assertEqual(resp.status, 400)

        # Unknown room
        resp = await self.client.put(f"/rooms/unknown/blobs/{png_id}", data=png_bytes)
        self.assertEqual(resp.status, 404)
        resp = await self.client.head(f"/rooms/unknown/blobs/{png_id}")
        self.assertEqual(resp.status, 404)
        resp = await self.client.get(f"/rooms/unknown/blobs/{png_id}")
        self.assertEqual(resp.status, 404)

        self.assertEqual(self.app[ROOMS][self.token].blobs, {})
        self.assertEqual(self.app[ROOMS][self.token].blobs_bytes, 0)

    async def test_room_isolation(self):
        other_resp = await self.client.post(
            "/rooms", json={"protocol": 1, "document": {}, "strokes": {}}
        )
        other_token = (await other_resp.json())["room"]
        other_path = f"/rooms/{other_token}"

        png_bytes, png_id = _make_png(b"isolated-room-a")
        put = await self.client.put(f"{self.room_path}/blobs/{png_id}", data=png_bytes)
        self.assertEqual(put.status, 201)

        head_b = await self.client.head(f"{other_path}/blobs/{png_id}")
        self.assertEqual(head_b.status, 404)
        get_b = await self.client.get(f"{other_path}/blobs/{png_id}")
        self.assertEqual(get_b.status, 404)

    async def test_max_blob_bytes_enforced_and_room_stays_healthy(self):
        with mock.patch.object(server, "MAX_BLOB_BYTES", 64):
            oversized, oversized_id = _make_png(b"a" * 64)
            # Known Content-Length rejected upfront with 413
            resp = await self.client.put(
                f"{self.room_path}/blobs/{oversized_id}", data=oversized
            )
            self.assertEqual(resp.status, 413)

            # Chunked upload without Content-Length rejected mid-stream with 413
            async def chunk_gen():
                yield _PNG_MAGIC + b"a" * 30
                yield b"b" * 40

            resp = await self.client.put(
                f"{self.room_path}/blobs/{oversized_id}", data=chunk_gen()
            )
            self.assertEqual(resp.status, 413)

            # Valid small upload still succeeds
            ok_data, ok_id = _make_png(b"ok")
            resp = await self.client.put(f"{self.room_path}/blobs/{ok_id}", data=ok_data)
            self.assertEqual(resp.status, 201)

        # Room still accepts strokes
        ev = await self._send_event(
            "a", 1, 0, {"s1": {"stroke": {"brushstroke": {}}, "layer": "document"}}
        )
        self.assertEqual(ev.status, 200)

    async def test_max_room_blobs_bytes_enforced_and_room_stays_healthy(self):
        b1, id1 = _make_png(b"1" * 20)
        b2, id2 = _make_png(b"2" * 20)
        limit = len(b1) + 5
        with mock.patch.object(server, "MAX_ROOM_BLOBS_BYTES", limit):
            r1 = await self.client.put(f"{self.room_path}/blobs/{id1}", data=b1)
            self.assertEqual(r1.status, 201)
            # Duplicate still returns 200 even when room is near quota
            r1_dup = await self.client.put(f"{self.room_path}/blobs/{id1}", data=b1)
            self.assertEqual(r1_dup.status, 200)
            # New blob pushing past quota returns 413
            r2 = await self.client.put(f"{self.room_path}/blobs/{id2}", data=b2)
            self.assertEqual(r2.status, 413)

        self.assertEqual(len(self.app[ROOMS][self.token].blobs), 1)
        ev = await self._send_event(
            "a", 1, 0, {"s1": {"stroke": {"brushstroke": {}}, "layer": "document"}}
        )
        self.assertEqual(ev.status, 200)

    async def test_max_room_blobs_count_enforced_and_room_stays_healthy(self):
        b1, id1 = _make_png(b"1")
        b2, id2 = _make_jpeg(b"2")
        b3, id3 = _make_png(b"3")
        with mock.patch.object(server, "MAX_ROOM_BLOBS", 2):
            self.assertEqual(
                (await self.client.put(f"{self.room_path}/blobs/{id1}", data=b1)).status, 201
            )
            self.assertEqual(
                (await self.client.put(f"{self.room_path}/blobs/{id2}", data=b2)).status, 201
            )
            # Duplicate still returns 200 at count limit
            self.assertEqual(
                (await self.client.put(f"{self.room_path}/blobs/{id1}", data=b1)).status, 200
            )
            # 3rd distinct blob rejected with 413
            self.assertEqual(
                (await self.client.put(f"{self.room_path}/blobs/{id3}", data=b3)).status, 413
            )

        self.assertEqual(len(self.app[ROOMS][self.token].blobs), 2)
        ev = await self._send_event(
            "a", 1, 0, {"s1": {"stroke": {"brushstroke": {}}, "layer": "document"}}
        )
        self.assertEqual(ev.status, 200)

    async def test_validate_strokes_bitmapimage_blob_field(self):
        valid_id = "a" * 64
        # Valid blob id accepted
        r = await self._send_event(
            "a",
            1,
            0,
            {
                "img_ok": {
                    "stroke": {"bitmapimage": {"image": {"blob": valid_id}}},
                    "layer": "image",
                }
            },
        )
        self.assertEqual(r.status, 200)

        # bitmapimage without blob or with blob=None still accepted
        r = await self._send_event(
            "a",
            2,
            1,
            {
                "img_legacy": {
                    "stroke": {"bitmapimage": {"image": {"data": "abc"}}},
                    "layer": "image",
                },
                "img_none": {
                    "stroke": {"bitmapimage": {"image": {"blob": None}}},
                    "layer": "image",
                },
            },
        )
        self.assertEqual(r.status, 200)

        # Invalid blob ids rejected with 400
        for bad_blob in ("", "A" * 64, "a" * 63, "z" * 64, 123, ["a" * 64], "../etc/passwd"):
            r = await self._send_event(
                "a",
                3,
                2,
                {
                    "img_bad": {
                        "stroke": {"bitmapimage": {"image": {"blob": bad_blob}}},
                        "layer": "image",
                    }
                },
            )
            self.assertEqual(r.status, 400, f"Expected 400 for blob={bad_blob!r}")

        # Room revision unaffected by rejected commits
        snap = await (await self.client.get(self.room_path)).json()
        self.assertEqual(snap["revision"], 2)
        self.assertNotIn("img_bad", snap["strokes"])

    async def test_room_expired_mid_upload_returns_404(self):
        png_bytes, png_id = _make_png(b"expire-mid-upload")

        async def slow_chunks():
            yield png_bytes[:8]
            self.app[ROOMS].pop(self.token, None)
            await asyncio.sleep(0)
            yield png_bytes[8:]

        resp = await self.client.put(
            f"{self.room_path}/blobs/{png_id}", data=slow_chunks()
        )
        self.assertEqual(resp.status, 404)

    async def test_blob_dimension_validation(self):
        # Oversized PNG dimensions -> 413
        for w, h in ((8193, 1), (1, 8193), (5000, 5000)):
            data, bid = _make_png(b"x", width=w, height=h)
            resp = await self.client.put(f"{self.room_path}/blobs/{bid}", data=data)
            self.assertEqual(resp.status, 413, f"Expected 413 for PNG {w}x{h}")

        # Zero PNG dimensions -> 400
        for w, h in ((0, 10), (10, 0)):
            data, bid = _make_png(b"x", width=w, height=h)
            resp = await self.client.put(f"{self.room_path}/blobs/{bid}", data=data)
            self.assertEqual(resp.status, 400, f"Expected 400 for PNG {w}x{h}")

        # Corrupt/truncated PNG & JPEG headers -> 400
        for corrupt in (
            _PNG_MAGIC + b"short",
            _PNG_MAGIC + struct.pack(">I", 13) + b"IDAT" + b"\x00" * 17,
            _JPEG_MAGIC + b"not-markers",
            b"\xff\xd8\xff\xda\x00\x02",  # SOS before SOF
        ):
            bid = hashlib.sha256(corrupt).hexdigest()
            resp = await self.client.put(f"{self.room_path}/blobs/{bid}", data=corrupt)
            self.assertEqual(resp.status, 400)

        # Oversized JPEG SOF0 -> 413
        bad_jpg, bad_jpg_id = _make_jpeg(b"", width=9000, height=10)
        resp = await self.client.put(f"{self.room_path}/blobs/{bad_jpg_id}", data=bad_jpg)
        self.assertEqual(resp.status, 413)

        # Valid JPEG with DHT segment before SOF2 (progressive) -> 201
        dht = b"\xff\xc4" + struct.pack(">H", 4) + b"\x00\x00"
        sof2 = b"\xff\xc2" + struct.pack(">HBHHBBBB", 11, 8, 128, 256, 1, 1, 0x11, 0)
        prog_jpg = b"\xff\xd8" + dht + sof2
        prog_id = hashlib.sha256(prog_jpg).hexdigest()
        resp = await self.client.put(f"{self.room_path}/blobs/{prog_id}", data=prog_jpg)
        self.assertEqual(resp.status, 201)

    async def test_missing_blob_head_get_does_not_extend_ttl(self):
        room = self.app[ROOMS][self.token]
        room.touched -= 100.0
        room.updated_at -= 100.0
        t_before = room.touched
        u_before = room.updated_at

        missing_id = "0" * 64
        self.assertEqual((await self.client.head(f"{self.room_path}/blobs/{missing_id}")).status, 404)
        self.assertEqual((await self.client.get(f"{self.room_path}/blobs/{missing_id}")).status, 404)
        self.assertEqual(room.touched, t_before)
        self.assertEqual(room.updated_at, u_before)


class BlobsPersistenceTest(unittest.IsolatedAsyncioTestCase):
    async def test_persistence_across_restart_and_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            state_dir = Path(tmp)
            png_bytes, png_id = _make_png(b"persist-png")
            jpeg_bytes, jpeg_id = _make_jpeg(b"persist-jpeg")

            # Start server 1 and upload blobs
            client1 = TestClient(TestServer(make_app(state_dir=state_dir)))
            await client1.start_server()
            try:
                resp = await client1.post(
                    "/rooms", json={"protocol": 1, "document": {}, "strokes": {}}
                )
                self.assertEqual(resp.status, 201)
                token = (await resp.json())["room"]

                r1 = await client1.put(f"/rooms/{token}/blobs/{png_id}", data=png_bytes)
                self.assertEqual(r1.status, 201)
                r2 = await client1.put(f"/rooms/{token}/blobs/{jpeg_id}", data=jpeg_bytes)
                self.assertEqual(r2.status, 201)
            finally:
                await client1.close()

            blobs_dir = _room_blobs_dir(state_dir, token)
            self.assertTrue(blobs_dir.is_dir())
            dir_mode = stat.S_IMODE(os.stat(blobs_dir).st_mode)
            file_mode = stat.S_IMODE(os.stat(blobs_dir / png_id).st_mode)
            self.assertEqual(dir_mode, 0o700)
            self.assertEqual(file_mode, 0o600)

            # Drop corrupt, wrong-magic, invalid-name, and symlink files in blobs_dir
            (blobs_dir / ("1" * 64)).write_bytes(_PNG_MAGIC + b"tampered")
            bad_magic = b"NOTANIMAGE12345"
            (blobs_dir / hashlib.sha256(bad_magic).hexdigest()).write_bytes(bad_magic)
            (blobs_dir / "not-a-valid-blob-id").write_bytes(png_bytes)
            link_target = state_dir / "outside.png"
            link_target.write_bytes(_PNG_MAGIC + b"symlink")
            link_id = hashlib.sha256(_PNG_MAGIC + b"symlink").hexdigest()
            os.symlink(link_target, blobs_dir / link_id)

            # Start server 2 on the same state_dir
            app2 = make_app(state_dir=state_dir)
            client2 = TestClient(TestServer(app2))
            await client2.start_server()
            try:
                room = app2[ROOMS][token]
                self.assertEqual(set(room.blob_meta.keys()), {png_id, jpeg_id})
                self.assertEqual(room.blobs, {})
                self.assertEqual(room.blobs_bytes, len(png_bytes) + len(jpeg_bytes))

                get_png = await client2.get(f"/rooms/{token}/blobs/{png_id}")
                self.assertEqual(get_png.status, 200)
                self.assertEqual(get_png.headers["Content-Type"], "image/png")
                self.assertEqual(await get_png.read(), png_bytes)

                get_jpeg = await client2.get(f"/rooms/{token}/blobs/{jpeg_id}")
                self.assertEqual(get_jpeg.status, 200)
                self.assertEqual(get_jpeg.headers["Content-Type"], "image/jpeg")
                self.assertEqual(await get_jpeg.read(), jpeg_bytes)

                # Invalid/tampered/symlinked blobs were skipped
                self.assertEqual(
                    (await client2.head(f"/rooms/{token}/blobs/{'1' * 64}")).status, 404
                )
                self.assertEqual(
                    (await client2.head(f"/rooms/{token}/blobs/{link_id}")).status, 404
                )
            finally:
                await client2.close()

            # Cleanup removes the entire blobs dir
            _delete_room_blobs_dir(state_dir, token)
            self.assertFalse(blobs_dir.exists())

    async def test_disk_backed_blob_lru_cache_eviction(self):
        with tempfile.TemporaryDirectory() as tmp:
            state_dir = Path(tmp)
            app = make_app(state_dir=state_dir)
            b1, id1 = _make_png(b"1" * 200)
            b2, id2 = _make_png(b"2" * 200)
            app[BLOB_CACHE].max_bytes = len(b1) + 10

            client = TestClient(TestServer(app))
            await client.start_server()
            try:
                resp = await client.post(
                    "/rooms", json={"protocol": 1, "document": {}, "strokes": {}}
                )
                token = (await resp.json())["room"]
                self.assertEqual((await client.put(f"/rooms/{token}/blobs/{id1}", data=b1)).status, 201)
                self.assertEqual((await client.put(f"/rooms/{token}/blobs/{id2}", data=b2)).status, 201)
                # Cache holds only b2 after b1 is evicted, yet room.blobs is empty.
                self.assertEqual(app[ROOMS][token].blobs, {})
                self.assertIsNone(app[BLOB_CACHE].get((token, id1)))
                self.assertIsNotNone(app[BLOB_CACHE].get((token, id2)))
                # GET b1 reloads cleanly from disk.
                got1 = await client.get(f"/rooms/{token}/blobs/{id1}")
                self.assertEqual(got1.status, 200)
                self.assertEqual(await got1.read(), b1)
            finally:
                await client.close()


if __name__ == "__main__":
    unittest.main()
