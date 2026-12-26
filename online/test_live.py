import gzip
import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch
from uuid import uuid4

import server
from aiohttp.test_utils import TestClient, TestServer


class LiveRoomTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.state_dir = Path(directory.name)
        await self.start_server()
        self.room = await self.create_room()
        self.alice, self.bob = str(uuid4()), str(uuid4())

    async def start_server(self):
        self.http = TestClient(TestServer(server.make_app(state_dir=self.state_dir)))
        self.addAsyncCleanup(self.http.close)
        await self.http.start_server()

    async def create_room(self):
        async with self.http.post('/rooms', json={
            'protocol': 1, 'document': {'title': 'shared'}, 'strokes': {},
        }) as response:
            self.assertEqual(response.status, 201)
            return '/rooms/' + (await response.json())['room']

    async def live(self, client, seq, since, events=(), *, room=None, status=200):
        async with self.http.post((room or self.room) + '/live', json={
            'client': client, 'seq': seq, 'since': since, 'events': list(events),
        }) as response:
            self.assertEqual(response.status, status, await response.text())
            if status == 200:
                body = await response.json()
                self.assertIs(type(body['cursor']), int)
                self.assertGreaterEqual(body['cursor'], 0)
                self.assertIs(type(body['reset']), bool)
                return body

    def roster(self, body):
        peers = {peer['client']: peer for peer in body['peers']}
        self.assertEqual(len(peers), len(body['peers']))
        for peer in peers.values():
            self.assertTrue(peer['name'])
            self.assertTrue(peer['color'])
        return peers

    async def test_two_peers_receive_ordered_events_once(self):
        receiver = await self.live(self.bob, 1, 0)
        stroke = str(uuid4())
        begin = {'kind': 'begin', 'id': stroke, 'x': 1, 'y': 2,
                 'p': 0.5, 'width': 3, 'color': '#336699'}
        events = [
            {'kind': 'cursor', 'x': -2, 'y': 7}, begin,
            {'kind': 'append', 'id': stroke, 'points': [[2, 3, 0.5], [4, 5, 1]]},
            {'kind': 'end', 'id': stroke},
            dict(begin, id='second'), {'kind': 'cancel', 'id': 'second'},
            {'kind': 'laser', 'points': [[5, 6, 0.5], [7, 8, 1]]},
            {'kind': 'activity', 'bounds': [1, 2, 3, 4], 'mode': 'select'},
            {'kind': 'activity', 'bounds': None, 'mode': 'text'},
            {'kind': 'hide'},
        ]
        await self.live(self.alice, 1, 0, events)
        seen = await self.live(self.bob, 2, receiver['cursor'])
        self.assertFalse(seen['reset'])
        self.assertGreater(seen['cursor'], receiver['cursor'])
        self.assertEqual(seen['events'], [dict(event, client=self.alice) for event in events])
        alice = self.roster(seen)[self.alice]
        heartbeat = await self.live(self.bob, 3, seen['cursor'])
        self.assertEqual(heartbeat['events'], [])
        self.assertEqual(self.roster(heartbeat)[self.alice], alice)

    async def test_rooms_do_not_share_live_state(self):
        other = await self.create_room()
        await self.live(self.alice, 1, 0, [{'kind': 'cursor', 'x': 1, 'y': 3}])
        foreign = await self.live(self.bob, 1, 0, room=other)
        self.assertNotIn(self.alice, self.roster(foreign))
        self.assertEqual(foreign['events'], [])
        await self.live(self.bob, 1, 0, room='/rooms/unknown', status=404)
        local = await self.live(self.alice, 2, 0)
        self.assertNotIn(self.bob, self.roster(local))

    async def test_lost_response_retry_does_not_duplicate_events(self):
        event = {'kind': 'cursor', 'x': 12, 'y': 3}
        await self.live(self.bob, 1, 0)
        sent = await self.live(self.alice, 1, 0, [event])
        retry = await self.live(self.alice, 1, 0, [event])
        self.assertEqual(retry['cursor'], sent['cursor'])
        received = await self.live(self.bob, 2, 0)
        self.assertEqual(received['events'], [dict(event, client=self.alice)])
        await self.live(self.alice, 1, 0, [dict(event, x=77)], status=409)
        await self.live(self.alice, 2, sent['cursor'])
        await self.live(self.alice, 1, 0, [event], status=409)
        received = await self.live(self.bob, 3, received['cursor'])
        self.assertEqual(received['events'], [])

    async def test_invalid_batch_is_atomic(self):
        await self.live(self.bob, 1, 0)
        cursor = {'kind': 'cursor', 'x': 1, 'y': 2}
        for invalid in [dict(cursor, x=True), {'kind': 'append', 'id': 'a', 'points': [[1, 2]]},
                        {'kind': 'activity', 'bounds': [1, 2], 'mode': 'text'}]:
            with self.subTest(invalid=invalid):
                await self.live(self.alice, 1, 0, [cursor, invalid], status=400)
        for client, seq, since in [('invalid-client-id', 1, 0), (self.alice, 0, 0),
                                   (self.alice, True, 0), (self.alice, 1, 2**64)]:
            with self.subTest(client=client, seq=seq, since=since):
                await self.live(client, seq, since, [cursor], status=400)
        await self.live(self.alice, 1, 0, [cursor])
        received = await self.live(self.bob, 2, 0)
        self.assertEqual(received['events'], [dict(cursor, client=self.alice)])

    async def test_leave_removes_peer_on_next_heartbeat(self):
        await self.live(self.alice, 1, 0)
        joined = await self.live(self.bob, 1, 0)
        self.assertIn(self.alice, self.roster(joined))
        await self.live(self.alice, 2, joined['cursor'], [{'kind': 'leave'}])
        remaining = await self.live(self.bob, 2, joined['cursor'])
        self.assertNotIn(self.alice, self.roster(remaining))

    async def test_delayed_retry_after_leave_does_not_republish(self):
        cursor = {'kind': 'cursor', 'x': 3, 'y': 4}
        await self.live(self.alice, 1, 0, [cursor])
        joined = await self.live(self.bob, 1, 0)
        await self.live(self.alice, 2, joined['cursor'], [{'kind': 'leave'}])
        after_leave = await self.live(self.bob, 2, joined['cursor'])
        async with self.http.post(self.room + '/live', json={
            'client': self.alice, 'seq': 1, 'since': 0, 'events': [cursor],
        }) as retry:
            self.assertIn(retry.status, (200, 409))
        after_retry = await self.live(self.bob, 3, after_leave['cursor'])
        self.assertNotIn(self.alice, self.roster(after_retry))
        self.assertEqual(after_retry['events'], [])

    async def test_idle_peer_expires_without_leave(self):
        # Advance the server clock without changing asyncio's own monotonic clock.
        now = server.time.monotonic()
        with patch.object(server, 'time', wraps=server.time) as clock:
            clock.monotonic.return_value = now
            await self.live(self.alice, 1, 0)
            joined = await self.live(self.bob, 1, 0)
            self.assertIn(self.alice, self.roster(joined))
            clock.monotonic.return_value = now + 3600
            after = await self.live(str(uuid4()), 1, joined['cursor'])
            self.assertNotIn(self.alice, self.roster(after))
            self.assertNotIn(self.bob, self.roster(after))

    async def test_live_request_has_a_separate_wire_budget(self):
        # JSON padding keeps the decoded heartbeat valid; the wire size alone
        # must exceed the live budget while remaining well under a room snapshot.
        request = json.dumps({'client': self.alice, 'seq': 1, 'since': 0, 'events': []}).encode()
        padded = request + b' ' * (256 * 1024)
        for encoding, data in [('identity', padded), ('gzip', gzip.compress(padded))]:
            with self.subTest(encoding=encoding):
                headers = {'Content-Type': 'application/json', 'Content-Encoding': encoding}
                async with self.http.post(self.room + '/live', data=data, headers=headers) as response:
                    self.assertEqual(response.status, 413)
        await self.live(self.alice, 1, 0)

    async def test_slow_reader_resets_and_can_receive_new_events(self):
        slow = await self.live(self.bob, 1, 0)
        cursor = slow['cursor']
        # Append batches belonging to one gesture; unlike cursor motions,
        # these are incremental deltas rather than replaceable positions.
        stroke = str(uuid4())
        begin = {'kind': 'begin', 'id': stroke, 'x': 0, 'y': 0,
                 'p': 0.5, 'width': 2, 'color': '#336699'}
        started = await self.live(self.alice, 1, cursor, [begin])
        cursor = started['cursor']
        points = [[i, i, 0.5] for i in range(16)]
        append = {'kind': 'append', 'id': stroke, 'points': points}
        for seq in range(2, 35):
            sent = await self.live(self.alice, seq, cursor, [append] * 16)
            cursor = sent['cursor']
        stale = await self.live(self.bob, 2, slow['cursor'])
        self.assertTrue(stale['reset'])
        event = {'kind': 'hide'}
        await self.live(self.alice, 35, cursor, [event])
        recovered = await self.live(self.bob, 3, stale['cursor'])
        self.assertFalse(recovered['reset'])
        self.assertEqual(recovered['events'], [dict(event, client=self.alice)])

    async def test_restart_keeps_document_but_drops_presence_and_replay(self):
        event = {'kind': 'cursor', 'x': 123, 'y': 456}
        await self.live(self.alice, 1, 0, [event])
        # The durable channel must still accept seq=1 for the same client.
        stroke = {'stroke': {'shapestroke': {}}, 'layer': 'document'}
        async with self.http.post(self.room + '/events', json={
            'client': self.alice, 'seq': 1, 'since': 0,
            'upserts': {'ink': stroke}, 'deletes': [],
        }) as response:
            self.assertEqual(response.status, 200)
            self.assertEqual((await response.json())['revision'], 1)
        expected = {'protocol': 1, 'document': {'title': 'shared'},
                    'strokes': {'ink': stroke}, 'revision': 1}
        async with self.http.get(self.room) as response:
            self.assertEqual(await response.json(), expected)
        await self.http.close()
        saved = self.state_dir / (self.room.split('/')[-1] + '.json.gz')
        with gzip.open(saved, 'rt') as snapshot:
            persisted = json.load(snapshot)
        persisted.pop('updated_at')
        self.assertEqual(persisted, expected)
        await self.start_server()
        fresh = await self.live(self.bob, 1, 0)
        self.assertEqual(fresh['events'], [])
        self.assertNotIn(self.alice, self.roster(fresh))
        await self.live(self.alice, 1, fresh['cursor'], [event])
        async with self.http.get(self.room) as response:
            self.assertEqual(await response.json(), expected)

    async def test_durable_final_arrives_while_same_id_preview_is_active(self):
        stroke_id = str(uuid4())
        initial = {'protocol': 1, 'document': {'title': 'shared'}, 'revision': 0, 'strokes': {}}
        reader = await self.live(self.bob, 1, 0)
        begin = {'kind': 'begin', 'id': stroke_id, 'x': 1, 'y': 2,
                 'p': 0.5, 'width': 2, 'color': '#336699'}
        append = {'kind': 'append', 'id': stroke_id, 'points': [[3, 4, 1]]}
        writer = await self.live(self.alice, 1, 0, [begin, append])
        seen = await self.live(self.bob, 2, reader['cursor'])
        self.assertEqual(seen['events'], [dict(e, client=self.alice) for e in (begin, append)])
        async with self.http.get(self.room) as response:
            self.assertEqual(await response.json(), initial)

        final_strokes = {stroke_id: {'stroke': {'brushstroke': {}}, 'layer': 'document'}}
        async with self.http.post(self.room + '/events', json={
            'client': self.alice, 'seq': 1, 'since': 0, 'upserts': final_strokes, 'deletes': [],
        }) as response:
            self.assertEqual(response.status, 200)
            self.assertEqual((await response.json())['revision'], 1)
        async with self.http.post(self.room + '/events', json={
            'client': self.bob, 'seq': 1, 'since': 0, 'upserts': {}, 'deletes': [],
        }) as response:
            self.assertEqual(response.status, 200)
            self.assertEqual((await response.json())['events'], [{
                'client': self.alice, 'revision': 1, 'upserts': final_strokes, 'deletes': [],
            }])

        # The last live packet can take longer to arrive than the durable final.
        end = {'kind': 'end', 'id': stroke_id}
        await self.live(self.alice, 2, writer['cursor'], [append, end])
        tail = await self.live(self.bob, 3, seen['cursor'])
        self.assertEqual(tail['events'], [dict(e, client=self.alice) for e in (append, end)])
        async with self.http.get(self.room) as response:
            self.assertEqual(await response.json(), dict(initial, strokes=final_strokes, revision=1))

    async def test_non_finite_json_rejected_without_mutating_live_state(self):
        import live

        for bad in (float('nan'), float('inf'), float('-inf')):
            self.assertFalse(live.number(bad))

        await self.live(self.bob, 1, 0)
        headers = {'Content-Type': 'application/json'}
        for literal in ('NaN', 'Infinity', '-Infinity', '1e309'):
            body = (
                f'{{"client":"{self.alice}","seq":1,"since":0,'
                f'"events":[{{"kind":"cursor","x":{literal},"y":1}}]}}'
            ).encode()
            for encoding, payload in (('identity', body), ('gzip', gzip.compress(body))):
                with self.subTest(literal=literal, encoding=encoding):
                    req_headers = {**headers, 'Content-Encoding': encoding}
                    async with self.http.post(self.room + '/live', data=payload, headers=req_headers) as response:
                        self.assertEqual(response.status, 400)

        # Alice was never registered and can still join cleanly at seq=1.
        after = await self.live(self.bob, 2, 0)
        self.assertNotIn(self.alice, self.roster(after))
        self.assertEqual(after['events'], [])
        await self.live(self.alice, 1, 0, [{'kind': 'cursor', 'x': 5, 'y': 6}])

    async def test_live_high_ratio_gzip_bomb_rejected_with_bounded_decompression(self):
        bomb = gzip.compress(b'\x00' * (2 * 1024 * 1024), compresslevel=6)
        self.assertLess(len(bomb), server.LIVE_MAX_BODY)
        with patch.object(
            server, 'decompress_gzip_limited', wraps=server.decompress_gzip_limited
        ) as spy:
            async with self.http.post(
                self.room + '/live',
                data=bomb,
                headers={'Content-Type': 'application/json', 'Content-Encoding': 'gzip'},
            ) as response:
                self.assertEqual(response.status, 413)
            self.assertEqual(spy.call_count, 1)
            raw_arg, limit_arg = spy.call_args.args
            self.assertEqual(raw_arg[:2], b'\x1f\x8b')
            self.assertEqual(limit_arg, server.LIVE_MAX_BODY)
        await self.live(self.alice, 1, 0)

    async def test_nicknames_and_guest_slot_reuse(self):
        first = await self.live(self.alice, 1, 0)
        self.assertEqual(self.roster(first)[self.alice]['name'], 'Гость #1')
        await self.live(self.alice, 2, first['cursor'], [{'kind': 'leave'}])

        rejoined_id = str(uuid4())
        rejoined = await self.live(rejoined_id, 1, 0)
        self.assertEqual(self.roster(rejoined)[rejoined_id]['name'], 'Гость #1')

        async with self.http.post(self.room + '/live', json={
            'client': self.bob, 'seq': 1, 'since': 0, 'name': '  Боб\n  ', 'color': '#11AA55', 'events': [],
        }) as response:
            self.assertEqual(response.status, 200)
            body = await response.json()
            self.assertEqual(self.roster(body)[self.bob]['name'], 'Боб')
            self.assertEqual(self.roster(body)[self.bob]['color'], '#11aa55')

        async with self.http.post(self.room + '/live', json={
            'client': str(uuid4()), 'seq': 1, 'since': 0, 'color': 'not-a-hex', 'events': [],
        }) as response:
            self.assertEqual(response.status, 400)

        async with self.http.post(self.room + '/live', json={
            'client': str(uuid4()), 'seq': 1, 'since': 0, 'name': 123, 'events': [],
        }) as response:
            self.assertEqual(response.status, 400)
