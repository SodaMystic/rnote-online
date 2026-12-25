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


if __name__ == '__main__':
    unittest.main()
