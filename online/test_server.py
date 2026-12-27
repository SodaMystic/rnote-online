import unittest

from aiohttp.test_utils import TestClient, TestServer
from server import make_app


class RoomsTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.client = TestClient(TestServer(make_app()))
        await self.client.start_server()
        response = await self.client.post('/rooms', json={
            'protocol': 1, 'document': {}, 'strokes': {}})
        self.assertEqual(response.status, 201)
        self.room = '/rooms/' + (await response.json())['room']

    async def asyncTearDown(self):
        await self.client.close()

    async def send(self, peer, seq, since, upserts=None, deletes=None):
        return await self.client.post(self.room + '/events', json={
            'client': peer * 16, 'seq': seq, 'since': since,
            'upserts': upserts or {}, 'deletes': deletes or []})

    async def test_concurrent_strokes_and_late_join(self):
        for peer in ('a', 'b'):
            response = await self.send(peer, 1, 0, {peer: {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
            self.assertEqual(response.status, 200)
        state = await (await self.client.get(self.room)).json()
        self.assertEqual(set(state['strokes']), {'a', 'b'})
        response = await self.send('a', 2, 1)
        events = (await response.json())['events']
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]['client'], 'b' * 16)

    async def test_edit_delete_and_isolation(self):
        await self.send('a', 1, 0, {'s': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
        await self.send('b', 1, 1, deletes=['s'])
        state = await (await self.client.get(self.room)).json()
        self.assertEqual(state['strokes'], {})
        response = await self.client.get('/rooms/unknown')
        self.assertEqual(response.status, 404)

    async def test_invalid_requests_do_not_mutate_room(self):
        response = await self.send('a', 1, 0, {'s': 'invalid'})
        self.assertEqual(response.status, 400)
        response = await self.send('a', 1, 0, deletes=[''])
        self.assertEqual(response.status, 400)
        response = await self.send('a', 1, 10)
        self.assertEqual(response.status, 409)
        state = await (await self.client.get(self.room)).json()
        self.assertEqual(state['revision'], 0)

    async def test_poison_pill_invalid_stroke_schema_rejected(self):
        bad_payloads = [
            {'s': {'stroke': 123, 'layer': None}},
            {'s': {'stroke': {}, 'layer': {}}},
            {'s': {'stroke': {'unknown': {}}, 'layer': 'document'}},
            {'s': {'stroke': {'brushstroke': {}, 'shapestroke': {}}, 'layer': 'document'}},
            {'s': {'stroke': {'brushstroke': 123}, 'layer': 'document'}},
            {'s': {'stroke': {'brushstroke': {}}, 'layer': 'invalid_layer'}},
            {'s': {'stroke': {'brushstroke': {}}, 'layer': {'user_layer': True}}},
            {'s': {'stroke': {'brushstroke': {}}, 'layer': {'user_layer': -1}}},
            {'s': {'stroke': {'brushstroke': {}}, 'layer': {'user_layer': 0x1_0000_0000}}},
            {'s': {'stroke': {'brushstroke': {}}, 'layer': {'unknown_layer': 0}}},
        ]
        for payload in bad_payloads:
            response = await self.send('a', 1, 0, payload)
            self.assertEqual(response.status, 400, f"Expected 400 for {payload!r}")
        state = await (await self.client.get(self.room)).json()
        self.assertEqual(state['revision'], 0)
        self.assertEqual(state['strokes'], {})

    async def test_idempotent_retry_and_conflicting_sequence(self):
        first = await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 0}}})
        self.assertEqual(first.status, 200)
        first_body = await first.json()

        # Identical retry replays cached response without bumping revision.
        retry = await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 0}}})
        self.assertEqual(retry.status, 200)
        self.assertEqual(await retry.json(), first_body)

        # Different payload with same seq must be rejected.
        conflict = await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 2}}, 'layer': {'user_layer': 0}}})
        self.assertEqual(conflict.status, 409)

        # Old sequence after advancing must be rejected.
        second = await self.send('a', 2, 1)
        self.assertEqual(second.status, 200)
        stale_seq = await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 0}}})
        self.assertEqual(stale_seq.status, 409)

    async def test_snapshot_is_not_cached(self):
        response = await self.client.get(self.room)
        self.assertEqual(response.headers['Cache-Control'], 'no-store')

    async def test_stale_client_stops_without_partial_commit(self):
        for seq in range(1, 514):
            response = await self.send('a', seq, seq - 1,
                                       {'s': {'stroke': {'shapestroke': {'v': seq}}, 'layer': 'document'}})
            self.assertEqual(response.status, 200)
            await response.read()
        response = await self.send('b', 1, 0, {'bad': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
        self.assertEqual(response.status, 409)
        state = await (await self.client.get(self.room)).json()
        self.assertNotIn('bad', state['strokes'])

    async def test_same_object_conflict_uses_server_order(self):
        await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 1}}, 'layer': 'document'}})
        await self.send('b', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 2}}, 'layer': 'document'}})
        state = await (await self.client.get(self.room)).json()
        self.assertEqual(state['strokes']['s']['stroke']['shapestroke']['v'], 2)

    async def test_different_rooms_are_isolated(self):
        response = await self.client.post('/rooms', json={
            'protocol': 1, 'document': {}, 'strokes': {}})
        other = '/rooms/' + (await response.json())['room']
        await self.send('a', 1, 0, {'s': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
        state = await (await self.client.get(other)).json()
        self.assertEqual(state['strokes'], {})

    async def test_exchange_keeps_events_evicted_by_its_own_commit(self):
        import server
        original = server.MAX_LOG_BYTES
        server.MAX_LOG_BYTES = 1
        try:
            await self.send('a', 1, 0, {'first': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
            response = await self.send('b', 1, 0, {'second': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})
            self.assertEqual(response.status, 200)
            events = (await response.json())['events']
            self.assertEqual([event['revision'] for event in events], [1, 2])
        finally:
            server.MAX_LOG_BYTES = original

    async def test_stale_clients_are_pruned_at_peer_limit(self):
        import server
        orig_peers, orig_ttl = server.MAX_PEERS, server.CLIENT_TTL
        server.MAX_PEERS = 2
        server.CLIENT_TTL = -1
        try:
            self.assertEqual((await self.send('a', 1, 0)).status, 200)
            self.assertEqual((await self.send('b', 1, 0)).status, 200)
            self.assertEqual((await self.send('c', 1, 0)).status, 200)
        finally:
            server.MAX_PEERS, server.CLIENT_TTL = orig_peers, orig_ttl

    async def test_long_poll_waiters_count_toward_peer_limit(self):
        import asyncio
        import server
        orig_peers = server.MAX_PEERS
        server.MAX_PEERS = 1
        try:
            waiter = asyncio.create_task(
                self.client.post(self.room + '/events', json={
                    'client': 'w' * 16, 'seq': 1, 'since': 0, 'wait': 5,
                    'upserts': {}, 'deletes': [],
                })
            )
            await asyncio.sleep(0.05)
            blocked = await self.send('x', 1, 0)
            self.assertEqual(blocked.status, 503)
            waiter.cancel()
            try:
                await waiter
            except asyncio.CancelledError:
                pass
        finally:
            server.MAX_PEERS = orig_peers

    async def test_no_echo_without_concurrent_foreign_events(self):
        response = await self.send('a', 1, 0, {'s': {'stroke': {'shapestroke': {'v': 1}}, 'layer': 'document'}})
        self.assertEqual(response.status, 200)
        body = await response.json()
        self.assertEqual(body['revision'], 1)
        self.assertEqual(body['events'], [])

    async def test_gzip_snapshot_and_long_poll_wakeup(self):
        import asyncio
        big = {'s': {'stroke': {'brushstroke': {'blob': 'x' * 6000}}, 'layer': 'document'}}
        self.assertEqual((await self.send('a', 1, 0, big)).status, 200)
        snap = await self.client.get(self.room, headers={'Accept-Encoding': 'gzip'})
        self.assertEqual(snap.status, 200)
        self.assertEqual(snap.headers.get('Content-Encoding'), 'gzip')
        self.assertIn('s', (await snap.json())['strokes'])

        waiter = asyncio.create_task(
            self.client.post(self.room + '/events', json={
                'client': 'b' * 16, 'seq': 1, 'since': 1, 'wait': 5,
                'upserts': {}, 'deletes': [],
            })
        )
        await asyncio.sleep(0.05)
        self.assertEqual((await self.send('a', 2, 1, {'s2': {'stroke': {'brushstroke': {}}, 'layer': 'document'}})).status, 200)
        resp = await waiter
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertEqual(data['revision'], 2)
        self.assertEqual(len(data['events']), 1)

    async def test_gzip_request_bodies_and_zip_bomb_protection(self):
        import gzip
        import json
        import server

        create_payload = json.dumps({
            'protocol': 1,
            'document': {'width': 800, 'height': 600},
            'strokes': {'init': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 0}}},
        }).encode()
        create_resp = await self.client.post(
            '/rooms',
            data=gzip.compress(create_payload),
            headers={
                'Content-Type': 'application/json',
                'Content-Encoding': 'gzip',
            },
        )
        self.assertEqual(create_resp.status, 201)
        room_path = '/rooms/' + (await create_resp.json())['room']

        event_payload = json.dumps({
            'client': 'g' * 16,
            'seq': 1,
            'since': 0,
            'upserts': {'s1': {'stroke': {'brushstroke': {'blob': 'y' * 5000}}, 'layer': 'document'}},
            'deletes': [],
        }).encode()
        event_resp = await self.client.post(
            room_path + '/events',
            data=gzip.compress(event_payload),
            headers={
                'Content-Type': 'application/json',
                'Content-Encoding': 'gzip',
            },
        )
        self.assertEqual(event_resp.status, 200)
        self.assertEqual((await event_resp.json())['revision'], 1)

        # Idempotent retry of the same payload sent uncompressed matches hash.
        retry_resp = await self.client.post(
            room_path + '/events',
            data=event_payload,
            headers={'Content-Type': 'application/json'},
        )
        self.assertEqual(retry_resp.status, 200)
        self.assertEqual((await retry_resp.json())['revision'], 1)

        # Invalid gzip body is rejected with HTTP 400.
        bad_gzip = await self.client.post(
            room_path + '/events',
            data=b'not-a-gzip-stream',
            headers={
                'Content-Type': 'application/json',
                'Content-Encoding': 'gzip',
            },
        )
        self.assertEqual(bad_gzip.status, 400)

        # Zip bomb expanding beyond REQUEST_MAX_BYTES is rejected with HTTP 413.
        orig_limit = server.REQUEST_MAX_BYTES
        server.REQUEST_MAX_BYTES = 1024
        try:
            bomb_raw = json.dumps({
                'client': 'g' * 16,
                'seq': 2,
                'since': 1,
                'upserts': {'b': {'stroke': {'brushstroke': {'pad': 'a' * 20_000}}, 'layer': 'document'}},
                'deletes': [],
            }).encode()
            bomb_gz = gzip.compress(bomb_raw)
            self.assertLess(len(bomb_gz), server.REQUEST_MAX_BYTES)
            bomb_resp = await self.client.post(
                room_path + '/events',
                data=bomb_gz,
                headers={
                    'Content-Type': 'application/json',
                    'Content-Encoding': 'gzip',
                },
            )
            self.assertEqual(bomb_resp.status, 413)
        finally:
            server.REQUEST_MAX_BYTES = orig_limit

    async def test_cached_snapshot_consistency_after_create_upsert_delete(self):
        doc = {'layout': 'infinite', 'title': 'note "A"'}
        create_resp = await self.client.post('/rooms', json={
            'protocol': 1,
            'document': doc,
            'strokes': {
                'k1': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 1}},
                'k"2': {'stroke': {'shapestroke': {'v': 2}}, 'layer': {'user_layer': 2}},
            },
        })
        self.assertEqual(create_resp.status, 201)
        room_path = '/rooms/' + (await create_resp.json())['room']

        snap0 = await (await self.client.get(room_path)).json()
        self.assertEqual(snap0, {
            'protocol': 1,
            'document': doc,
            'strokes': {
                'k1': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'user_layer': 1}},
                'k"2': {'stroke': {'shapestroke': {'v': 2}}, 'layer': {'user_layer': 2}},
            },
            'revision': 0,
        })

        # Update existing stroke and insert a new one.
        ev1 = await self.client.post(room_path + '/events', json={
            'client': 'p' * 16,
            'seq': 1,
            'since': 0,
            'upserts': {
                'k1': {'stroke': {'shapestroke': {'v': 10}}, 'layer': {'user_layer': 1}},
                'k3': {'stroke': {'brushstroke': {'v': 3, 'pad': 'z' * 5000}}, 'layer': {'user_layer': 3}},
            },
            'deletes': [],
        })
        self.assertEqual(ev1.status, 200)

        # Delete k"2 and verify both gzipped and plain cached snapshots match.
        ev2 = await self.client.post(room_path + '/events', json={
            'client': 'p' * 16,
            'seq': 2,
            'since': 1,
            'upserts': {},
            'deletes': ['k"2'],
        })
        self.assertEqual(ev2.status, 200)

        expected = {
            'protocol': 1,
            'document': doc,
            'strokes': {
                'k1': {'stroke': {'shapestroke': {'v': 10}}, 'layer': {'user_layer': 1}},
                'k3': {'stroke': {'brushstroke': {'v': 3, 'pad': 'z' * 5000}}, 'layer': {'user_layer': 3}},
            },
            'revision': 2,
        }
        snap_gz = await self.client.get(room_path, headers={'Accept-Encoding': 'gzip'})
        self.assertEqual(snap_gz.status, 200)
        self.assertEqual(snap_gz.headers.get('Content-Encoding'), 'gzip')
        self.assertEqual(await snap_gz.json(), expected)

        snap_plain = await self.client.get(room_path, headers={'Accept-Encoding': 'identity'})
        self.assertEqual(snap_plain.status, 200)
        self.assertIsNone(snap_plain.headers.get('Content-Encoding'))
        self.assertEqual(await snap_plain.json(), expected)

    async def test_server_autosave_persists_rooms_across_restart(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmpdir:
            client1 = TestClient(TestServer(make_app(state_dir=tmpdir)))
            await client1.start_server()
            try:
                created = await client1.post('/rooms', json={
                    'protocol': 1,
                    'document': {'layout': 'infinite'},
                    'strokes': {'s0': {'stroke': {'shapestroke': {'v': 0}}, 'layer': {'UserLayer': 0}}},
                })
                self.assertEqual(created.status, 201)
                room_token = (await created.json())['room']
                resp = await client1.post(f'/rooms/{room_token}/events', json={
                    'client': 'p' * 16,
                    'seq': 1,
                    'since': 0,
                    'upserts': {'s1': {'stroke': {'shapestroke': {'v': 1}}, 'layer': {'UserLayer': 0}, 'chrono_t': 2}},
                    'deletes': [],
                })
                self.assertEqual(resp.status, 200)
            finally:
                # Closing the server flushes dirty rooms to disk.
                await client1.close()

            client2 = TestClient(TestServer(make_app(state_dir=tmpdir)))
            await client2.start_server()
            try:
                snap = await client2.get(f'/rooms/{room_token}')
                self.assertEqual(snap.status, 200)
                data = await snap.json()
                self.assertEqual(data['revision'], 1)
                self.assertEqual(data['document'], {'layout': 'infinite'})
                self.assertEqual(set(data['strokes']), {'s0', 's1'})
                self.assertEqual(data['strokes']['s1']['chrono_t'], 2)
            finally:
                await client2.close()

    async def test_non_finite_json_constants_rejected_on_all_endpoints(self):
        import gzip
        import json
        from uuid import uuid4

        non_finite_literals = ('NaN', 'Infinity', '-Infinity', '1e309', '-1e309')
        headers = {'Content-Type': 'application/json'}
        live_client = str(uuid4())

        # Seed room with a valid stroke first so we verify state and snapshots stay intact.
        seed = await self.send('a', 1, 0, {'ok': {'stroke': {'shapestroke': {'v': 1}}, 'layer': 'document'}})
        self.assertEqual(seed.status, 200)

        for literal in non_finite_literals:
            with self.subTest(literal=literal):
                # 1. POST /rooms
                create_body = (
                    f'{{"protocol":1,"document":{{"x":{literal}}},"strokes":{{}}}}'
                ).encode()
                resp = await self.client.post('/rooms', data=create_body, headers=headers)
                self.assertEqual(resp.status, 400)

                # 2. POST /rooms/{room}/events (inside stroke payload)
                stroke_body = (
                    f'{{"client":"{"b" * 16}","seq":1,"since":1,'
                    f'"upserts":{{"bad":{{"stroke":{{"brushstroke":{{"x":{literal}}}}},"layer":"document"}}}},'
                    f'"deletes":[]}}'
                ).encode()
                resp = await self.client.post(self.room + '/events', data=stroke_body, headers=headers)
                self.assertEqual(resp.status, 400)

                # 3. POST /rooms/{room}/events (as wait)
                wait_body = (
                    f'{{"client":"{"b" * 16}","seq":1,"since":1,"wait":{literal},'
                    f'"upserts":{{}},"deletes":[]}}'
                ).encode()
                resp = await self.client.post(self.room + '/events', data=wait_body, headers=headers)
                self.assertEqual(resp.status, 400)

                # 4. POST /rooms/{room}/events (large body exercising _decode_json_body thread path)
                large_body = stroke_body + (b' ' * 5000)
                resp = await self.client.post(self.room + '/events', data=large_body, headers=headers)
                self.assertEqual(resp.status, 400)

                # 5. POST /rooms/{room}/events (gzip-compressed body)
                resp = await self.client.post(
                    self.room + '/events',
                    data=gzip.compress(stroke_body),
                    headers={**headers, 'Content-Encoding': 'gzip'},
                )
                self.assertEqual(resp.status, 400)

                # 6. POST /rooms/{room}/live (uncompressed and gzipped)
                live_body = (
                    f'{{"client":"{live_client}","seq":1,"since":0,'
                    f'"events":[{{"kind":"cursor","x":{literal},"y":0}}]}}'
                ).encode()
                resp = await self.client.post(self.room + '/live', data=live_body, headers=headers)
                self.assertEqual(resp.status, 400)
                resp = await self.client.post(
                    self.room + '/live',
                    data=gzip.compress(live_body),
                    headers={**headers, 'Content-Encoding': 'gzip'},
                )
                self.assertEqual(resp.status, 400)

        # Huge integer wait overflowing float conversion must also return HTTP 400.
        huge_wait_body = (
            f'{{"client":"{"b" * 16}","seq":1,"since":1,"wait":{"1" + "0" * 400},'
            f'"upserts":{{}},"deletes":[]}}'
        ).encode()
        resp = await self.client.post(self.room + '/events', data=huge_wait_body, headers=headers)
        self.assertEqual(resp.status, 400)

        # Room state and subsequent strict-JSON snapshot must be completely untouched.
        snap = await self.client.get(self.room)
        self.assertEqual(snap.status, 200)
        raw_snap = await snap.read()
        parsed = json.loads(raw_snap, parse_constant=lambda v: (_ for _ in ()).throw(ValueError(v)))
        self.assertEqual(parsed['revision'], 1)
        self.assertEqual(set(parsed['strokes']), {'ok'})

    def test_dump_compact_rejects_non_finite_floats(self):
        import server

        for bad in (float('nan'), float('inf'), float('-inf')):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    server.dump_compact({'x': bad})

    def test_load_rooms_from_dir_skips_non_finite_files(self):
        import gzip
        import tempfile
        import time
        from pathlib import Path
        import server

        with tempfile.TemporaryDirectory() as tmpdir:
            state_dir = Path(tmpdir)
            now = time.time()
            valid_token = 'v' * 40
            valid_payload = (
                f'{{"protocol":1,"document":{{"ok":true}},"strokes":{{}},"revision":2,"updated_at":{now:.3f}}}'
            ).encode()
            (state_dir / f'{valid_token}.json.gz').write_bytes(gzip.compress(valid_payload))

            corrupt_cases = {
                'n' * 40: f'{{"protocol":1,"document":{{"x":NaN}},"strokes":{{}},"revision":0,"updated_at":{now:.3f}}}',
                'i' * 40: f'{{"protocol":1,"document":{{"x":Infinity}},"strokes":{{}},"revision":0,"updated_at":{now:.3f}}}',
                'm' * 40: f'{{"protocol":1,"document":{{"x":-Infinity}},"strokes":{{}},"revision":0,"updated_at":{now:.3f}}}',
                'o' * 40: f'{{"protocol":1,"document":{{"x":1e309}},"strokes":{{}},"revision":0,"updated_at":{now:.3f}}}',
                't' * 40: '{"protocol":1,"document":{},"strokes":{},"revision":0,"updated_at":NaN}',
                'u' * 40: '{"protocol":1,"document":{},"strokes":{},"revision":0,"updated_at":Infinity}',
                's' * 40: '{"protocol":1,"document":{},"strokes":{},"revision":0,"updated_at":"NaN"}',
                'w' * 40: '{"protocol":1,"document":{},"strokes":{},"revision":0,"updated_at":"Infinity"}',
            }
            for token, payload in corrupt_cases.items():
                (state_dir / f'{token}.json.gz').write_bytes(gzip.compress(payload.encode()))

            loaded = server._load_rooms_from_dir(state_dir)
            self.assertEqual(set(loaded.keys()), {valid_token})
            self.assertEqual(loaded[valid_token].revision, 2)

    async def test_auto_decompress_disabled_and_real_zip_bombs_rejected(self):
        import gzip
        import json
        from unittest.mock import patch
        from uuid import uuid4
        import server

        # Verify app handler_args explicitly disables aiohttp auto-decompression.
        app = make_app()
        self.assertEqual(app._handler_args, {'auto_decompress': False})

        # Valid gzip request must deliver raw 0x1f 0x8b bytes to decompress_gzip_limited.
        valid_event = json.dumps({
            'client': 'z' * 16,
            'seq': 1,
            'since': 0,
            'upserts': {'s1': {'stroke': {'brushstroke': {}}, 'layer': 'document'}},
            'deletes': [],
        }).encode()
        valid_gz = gzip.compress(valid_event)
        with patch.object(
            server, 'decompress_gzip_limited', wraps=server.decompress_gzip_limited
        ) as spy:
            resp = await self.client.post(
                self.room + '/events',
                data=valid_gz,
                headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
            )
            self.assertEqual(resp.status, 200)
            self.assertEqual(spy.call_count, 1)
            raw_arg, limit_arg = spy.call_args.args
            self.assertEqual(raw_arg[:2], b'\x1f\x8b')
            self.assertEqual(raw_arg, valid_gz)
            self.assertEqual(limit_arg, server.REQUEST_MAX_BYTES)

        # Raw uncompressed JSON with Content-Encoding: gzip must be rejected with 400
        # (never silently treated as valid uncompressed JSON).
        plain_create = json.dumps({'protocol': 1, 'document': {}, 'strokes': {}}).encode()
        for endpoint, payload in (('/rooms', plain_create), (self.room + '/events', valid_event)):
            with self.subTest(raw_json_as_gzip=endpoint):
                resp = await self.client.post(
                    endpoint,
                    data=payload,
                    headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
                )
                self.assertEqual(resp.status, 400)

        # Real high-ratio zip bomb (48 MiB of zeros, well above default 25 MiB REQUEST_MAX_BYTES,
        # while compressed wire size is ~50 KiB) without shrinking REQUEST_MAX_BYTES.
        bomb_48m_gz = gzip.compress(b'\x00' * (48 * 1024 * 1024), compresslevel=6)
        self.assertLess(len(bomb_48m_gz), 256 * 1024)
        self.assertLess(len(bomb_48m_gz), server.REQUEST_MAX_BYTES)

        for endpoint in ('/rooms', self.room + '/events'):
            with self.subTest(bomb_endpoint=endpoint):
                with patch.object(
                    server, 'decompress_gzip_limited', wraps=server.decompress_gzip_limited
                ) as spy:
                    resp = await self.client.post(
                        endpoint,
                        data=bomb_48m_gz,
                        headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
                    )
                    self.assertEqual(resp.status, 413)
                    self.assertEqual(spy.call_count, 1)
                    raw_arg, limit_arg = spy.call_args.args
                    self.assertEqual(raw_arg[:2], b'\x1f\x8b')
                    self.assertEqual(len(raw_arg), len(bomb_48m_gz))
                    self.assertEqual(limit_arg, server.REQUEST_MAX_BYTES)

        # Same 48 MiB zip bomb delivered via chunked Transfer-Encoding -> HTTP 413.
        async def chunked_bomb():
            step = 8192
            for i in range(0, len(bomb_48m_gz), step):
                yield bomb_48m_gz[i : i + step]

        with patch.object(
            server, 'decompress_gzip_limited', wraps=server.decompress_gzip_limited
        ) as spy:
            resp = await self.client.post(
                self.room + '/events',
                data=chunked_bomb(),
                headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
            )
            self.assertEqual(resp.status, 413)
            self.assertEqual(spy.call_count, 1)
            raw_arg, limit_arg = spy.call_args.args
            self.assertEqual(raw_arg[:2], b'\x1f\x8b')
            self.assertEqual(len(raw_arg), len(bomb_48m_gz))
            self.assertEqual(limit_arg, server.REQUEST_MAX_BYTES)

        # Live endpoint zip bomb (2 MiB of zeros -> ~2 KiB compressed, well below 32 KiB LIVE_MAX_BODY).
        bomb_2m_gz = gzip.compress(b'\x00' * (2 * 1024 * 1024), compresslevel=6)
        self.assertLess(len(bomb_2m_gz), server.LIVE_MAX_BODY)
        with patch.object(
            server, 'decompress_gzip_limited', wraps=server.decompress_gzip_limited
        ) as spy:
            resp = await self.client.post(
                self.room + '/live',
                data=bomb_2m_gz,
                headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
            )
            self.assertEqual(resp.status, 413)
            self.assertEqual(spy.call_count, 1)
            raw_arg, limit_arg = spy.call_args.args
            self.assertEqual(raw_arg[:2], b'\x1f\x8b')
            self.assertEqual(len(raw_arg), len(bomb_2m_gz))
            self.assertEqual(limit_arg, server.LIVE_MAX_BODY)

        # Verify server and room remain healthy after all rejected bombs.
        live_ok = await self.client.post(
            self.room + '/live',
            json={'client': str(uuid4()), 'seq': 1, 'since': 0, 'events': []},
        )
        self.assertEqual(live_ok.status, 200)

    async def test_content_encoding_and_gzip_edge_cases(self):
        import gzip
        import json
        import zlib
        from uuid import uuid4
        import server

        valid_event = json.dumps({
            'client': 'e' * 16,
            'seq': 1,
            'since': 0,
            'upserts': {},
            'deletes': [],
        }).encode()
        valid_gz = gzip.compress(valid_event)

        # Multiple Content-Encoding headers and unsupported encodings must return 400.
        bad_header_cases = [
            [('Content-Type', 'application/json'), ('Content-Encoding', 'deflate')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'br')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'gzip, gzip')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'gzip, identity')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'identity, gzip')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'gzip'), ('Content-Encoding', 'gzip')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'identity'), ('Content-Encoding', 'gzip')],
            [('Content-Type', 'application/json'), ('Content-Encoding', 'gzip'), ('Content-Encoding', 'deflate')],
        ]
        for hdrs in bad_header_cases:
            with self.subTest(headers=hdrs):
                resp = await self.client.post(
                    self.room + '/events',
                    data=valid_gz,
                    headers=hdrs,
                )
                self.assertEqual(resp.status, 400)

        # Malformed gzip streams: empty, truncated, raw zlib, trailing garbage, concatenated members -> 400.
        malformed_bodies = {
            'empty': b'',
            'truncated_header': valid_gz[:4],
            'truncated_body': valid_gz[:-1],
            'truncated_trailer': valid_gz[:-8],
            'raw_zlib': zlib.compress(valid_event),
            'trailing_byte': valid_gz + b'x',
            'trailing_nulls': valid_gz + b'\x00' * 16,
            'concatenated_gzip': valid_gz + gzip.compress(b'{}'),
        }
        for name, body in malformed_bodies.items():
            with self.subTest(malformed=name):
                resp = await self.client.post(
                    self.room + '/events',
                    data=body,
                    headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
                )
                self.assertEqual(resp.status, 400)

        # Exact boundary tests on /live (LIVE_MAX_BODY = 32 KiB):
        # exact max_bytes succeeds (200), max_bytes + 1 fails (413), both plain and gzipped, and chunked.
        live_client = str(uuid4())
        base_live = json.dumps({
            'client': live_client,
            'seq': 1,
            'since': 0,
            'events': [],
        }).encode()
        exact_plain = base_live + b' ' * (server.LIVE_MAX_BODY - len(base_live))
        over_plain = exact_plain + b' '
        self.assertEqual(len(exact_plain), server.LIVE_MAX_BODY)
        self.assertEqual(len(over_plain), server.LIVE_MAX_BODY + 1)

        resp = await self.client.post(
            self.room + '/live',
            data=gzip.compress(exact_plain),
            headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
        )
        self.assertEqual(resp.status, 200)

        resp = await self.client.post(
            self.room + '/live',
            data=gzip.compress(over_plain),
            headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
        )
        self.assertEqual(resp.status, 413)

        # Exact boundary uncompressed (seq=2) vs over boundary (Content-Length and chunked).
        base_live_2 = json.dumps({
            'client': live_client,
            'seq': 2,
            'since': 0,
            'events': [],
        }).encode()
        exact_plain_2 = base_live_2 + b' ' * (server.LIVE_MAX_BODY - len(base_live_2))
        over_plain_2 = exact_plain_2 + b' '

        resp = await self.client.post(
            self.room + '/live',
            data=exact_plain_2,
            headers={'Content-Type': 'application/json'},
        )
        self.assertEqual(resp.status, 200)

        resp = await self.client.post(
            self.room + '/live',
            data=over_plain_2,
            headers={'Content-Type': 'application/json'},
        )
        self.assertEqual(resp.status, 413)

        async def chunked_over():
            for i in range(0, len(over_plain_2), 4096):
                yield over_plain_2[i : i + 4096]

        resp = await self.client.post(
            self.room + '/live',
            data=chunked_over(),
            headers={'Content-Type': 'application/json'},
        )
        self.assertEqual(resp.status, 413)

    def test_decompress_gzip_limited_unit_boundaries(self):
        import gzip
        import zlib
        import server

        payload = b'a' * 1024
        gz = gzip.compress(payload)
        self.assertEqual(server.decompress_gzip_limited(gz, 1024), payload)
        with self.assertRaises(server._PayloadTooLargeError) as ctx:
            server.decompress_gzip_limited(gz, 1023)
        self.assertEqual(ctx.exception.actual_size, 1024)

        for bad in (b'', gz[:3], gz[:-1], gz + b'\x00', gz + gz, zlib.compress(payload)):
            with self.assertRaises(zlib.error):
                server.decompress_gzip_limited(bad, 4096)

    async def test_validate_strokes_compact_brushstroke_lineto_d1000(self):
        def make_stroke(path):
            return {
                's1': {
                    'stroke': {'brushstroke': {'path': path, 'style': {}}},
                    'layer': {'user_layer': 0},
                }
            }

        # Valid compact delta path passes through untouched.
        good = make_stroke({'lineto_d1000': [-1594923, 2058428, 554, -27, 100, -1]})
        resp = await self.client.post(
            '/rooms', json={'protocol': 1, 'document': {}, 'strokes': good}
        )
        self.assertEqual(resp.status, 201)

        # Invalid variants must be rejected with 400.
        for bad_path in (
            {'segments': [], 'lineto_d1000': [0, 0, 500]},
            {'lineto_d1000': []},
            {'lineto_d1000': [1, 2]},
            {'lineto_d1000': [0.5, 0, 500]},
            {'lineto_d1000': [True, 0, 500]},
            {'lineto_d1000': [2_000_000_000_001, 0, 500]},
        ):
            with self.subTest(bad_path=bad_path):
                resp = await self.client.post(
                    '/rooms', json={'protocol': 1, 'document': {}, 'strokes': make_stroke(bad_path)}
                )
                self.assertEqual(resp.status, 400)

    async def test_room_name_sanitization_snapshot_and_persistence(self):
        import tempfile
        import server

        # Reject non-string room names with HTTP 400.
        for bad_name in (123, True, ['note'], {'name': 'note'}):
            with self.subTest(bad_name=bad_name):
                resp = await self.client.post('/rooms', json={
                    'protocol': 1, 'document': {}, 'strokes': {}, 'name': bad_name,
                })
                self.assertEqual(resp.status, 400)

        # Empty / punctuation-only / control-only names become None and are omitted.
        for empty_name in ('', '   ', '...', '/\\.\x00\n\t.'):
            with self.subTest(empty_name=empty_name):
                resp = await self.client.post('/rooms', json={
                    'protocol': 1, 'document': {}, 'strokes': {}, 'name': empty_name,
                })
                self.assertEqual(resp.status, 201)
                created = await resp.json()
                self.assertNotIn('name', created)
                snap = await (await self.client.get('/rooms/' + created['room'])).json()
                self.assertNotIn('name', snap)

        # Sanitization strips path separators, control chars, collapses whitespace, trims dots, truncates.
        dirty = '  ../Math/Lecture\\1\x00\n\t  (Draft) .  '
        self.assertEqual(server.sanitize_room_name(dirty), 'Math Lecture 1 (Draft)')
        long_name = 'x' * 120
        self.assertEqual(len(server.sanitize_room_name(long_name)), server.MAX_ROOM_NAME_LEN)
        self.assertEqual(server.sanitize_room_name('a' * 79 + '.b'), 'a' * 79)

        with tempfile.TemporaryDirectory() as tmpdir:
            client1 = TestClient(TestServer(make_app(state_dir=tmpdir)))
            await client1.start_server()
            try:
                created_resp = await client1.post('/rooms', json={
                    'protocol': 1,
                    'document': {'layout': 'infinite'},
                    'strokes': {},
                    'name': dirty,
                })
                self.assertEqual(created_resp.status, 201)
                created = await created_resp.json()
                self.assertEqual(created['name'], 'Math Lecture 1 (Draft)')
                room_token = created['room']

                snap1 = await (await client1.get(f'/rooms/{room_token}')).json()
                self.assertEqual(snap1['name'], 'Math Lecture 1 (Draft)')
                # Cached snapshot preserves name on repeated GET.
                snap1_cached = await (await client1.get(f'/rooms/{room_token}')).json()
                self.assertEqual(snap1_cached['name'], 'Math Lecture 1 (Draft)')
            finally:
                await client1.close()

            client2 = TestClient(TestServer(make_app(state_dir=tmpdir)))
            await client2.start_server()
            try:
                snap2 = await (await client2.get(f'/rooms/{room_token}')).json()
                self.assertEqual(snap2['name'], 'Math Lecture 1 (Draft)')
            finally:
                await client2.close()

    async def test_max_rooms_rejected_before_reading_body(self):
        from unittest.mock import patch
        import server

        with patch.object(server, 'MAX_ROOMS', 1):
            with patch.object(server, 'read_json_body', wraps=server.read_json_body) as spy:
                resp = await self.client.post(
                    '/rooms',
                    json={'protocol': 1, 'document': {}, 'strokes': {'s': {'stroke': {'brushstroke': {}}, 'layer': 'document'}}},
                )
                self.assertEqual(resp.status, 503)
                self.assertEqual(spy.call_count, 0)

    async def test_stale_http_clients_evicted_at_peer_limit(self):
        import time
        import server

        room = self.client.app[server.ROOMS][self.room.rsplit('/', 1)[1]]
        orig_peers = server.MAX_PEERS
        server.MAX_PEERS = 2
        try:
            self.assertEqual((await self.send('a', 1, 0)).status, 200)
            self.assertEqual((await self.send('b', 1, 0)).status, 200)
            # Recently active HTTP clients still block a 3rd client.
            self.assertEqual((await self.send('c', 1, 0)).status, 503)
            # Once client 'a' is idle past HTTP_ACTIVE_TTL, admission evicts 'a' without waiting 300s.
            room.clients['a' * 16].last_seen = time.monotonic() - (server.HTTP_ACTIVE_TTL + 1.0)
            self.assertEqual((await self.send('c', 1, 0)).status, 200)
            self.assertNotIn('a' * 16, room.clients)
        finally:
            server.MAX_PEERS = orig_peers

    async def test_validate_strokes_segments_must_be_list(self):
        good = {'s': {'stroke': {'brushstroke': {'path': {'segments': []}}}, 'layer': 'document'}}
        self.assertEqual((await self.send('a', 1, 0, good)).status, 200)
        for bad_segments in ({}, 'abc', 42, None):
            with self.subTest(bad_segments=bad_segments):
                bad = {'s': {'stroke': {'brushstroke': {'path': {'segments': bad_segments}}}, 'layer': 'document'}}
                self.assertEqual((await self.send('a', 2, 1, bad)).status, 400)

    async def test_room_events_stored_as_serialized_bytes(self):
        import server

        resp = await self.send('a', 1, 0, {'s1': {'stroke': {'shapestroke': {'v': 1}}, 'layer': 'document'}})
        self.assertEqual(resp.status, 200)
        room = self.client.app[server.ROOMS][self.room.rsplit('/', 1)[1]]
        self.assertEqual(len(room.events), 1)
        rev, cid, raw = room.events[0]
        self.assertEqual(rev, 1)
        self.assertEqual(cid, 'a' * 16)
        self.assertIsInstance(raw, bytes)
        self.assertEqual(room.log_bytes, len(raw))


if __name__ == '__main__':
    unittest.main()
