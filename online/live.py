"""Bounded, transient room feed. This state is never serialized with a document."""
from collections import deque
from dataclasses import dataclass, field
import re
from uuid import UUID

from aiohttp import web


MAX_BODY = 32 * 1024
MAX_HISTORY_BYTES = 256 * 1024
PEER_TTL = 10
HISTORY_TTL = 2
COLORS = ('#3579dc', '#dc4765', '#269964', '#ac52c4', '#c47416', '#078b96')


def number(value, low=-1e9, high=1e9):
    return type(value) in (int, float) and low <= value <= high


def valid_event(event):
    if not isinstance(event, dict):
        return False
    kind = event.get('kind')
    if kind in ('hide', 'leave'):
        return len(event) == 1
    if kind == 'cursor':
        return len(event) == 3 and number(event.get('x')) and number(event.get('y'))
    if kind == 'activity':
        bounds = event.get('bounds')
        return (event.keys() == {'kind', 'mode', 'bounds'} and event['mode'] in ('text', 'select')
                and (bounds is None or (isinstance(bounds, list) and len(bounds) == 4
                     and all(number(v) for v in bounds) and bounds[0] <= bounds[2]
                     and bounds[1] <= bounds[3])))
    if kind != 'laser':
        if not isinstance(event.get('id'), str) or not 1 <= len(event['id']) <= 100:
            return False
    if kind in ('end', 'cancel'):
        return len(event) == 2
    if kind == 'begin':
        color = event.get('color')
        return (len(event) == 7 and number(event.get('x')) and number(event.get('y'))
                and number(event.get('p'), 0, 1) and number(event.get('width'), 0, 1e5)
                and isinstance(color, str) and re.fullmatch(r'#[0-9a-fA-F]{6}', color))
    if kind in ('append', 'laser'):
        points = event.get('points')
        return (len(event) == (3 if kind == 'append' else 2) and isinstance(points, list)
                and 1 <= len(points) <= 256 and all(isinstance(point, list) and len(point) == 3
                and number(point[0]) and number(point[1]) and number(point[2], 0, 1)
                for point in points))
    return False


@dataclass
class Peer:
    badge: dict
    seen: float
    seq: int = 0
    last_request: bytes = b''


@dataclass
class LiveRoom:
    peers: dict = field(default_factory=dict)
    departed: dict = field(default_factory=dict)
    history: deque = field(default_factory=deque)
    history_bytes: int = 0
    cursor: int = 0
    guest_count: int = 0

    def prune(self, now):
        for client in [cid for cid, peer in self.peers.items() if now - peer.seen >= PEER_TTL]:
            peer = self.peers.pop(client)
            self.remember_departure(client, peer.seq, now)
        for client in [cid for cid, (_, left) in self.departed.items() if now - left >= PEER_TTL]:
            del self.departed[client]
        while self.history and (now - self.history[0][0] >= HISTORY_TTL
                                or self.history_bytes > MAX_HISTORY_BYTES or len(self.history) > 512):
            self.history_bytes -= self.history.popleft()[1]

    def remember_departure(self, client, seq, now):
        self.departed[client] = (seq, now)
        if len(self.departed) > 128:
            del self.departed[next(iter(self.departed))]

    def exchange(self, data, digest, now, peer_limit, encode):
        client, seq, since = data.get('client'), data.get('seq'), data.get('since')
        events = data.get('events')
        try:
            if str(UUID(client)) != client:
                raise ValueError
        except (ValueError, TypeError, AttributeError):
            raise web.HTTPBadRequest(text='Invalid live client')
        if (type(seq) is not int or not 1 <= seq < 2**64 or type(since) is not int
                or not 0 <= since < 2**64 or not isinstance(events, list) or len(events) > 32
                or not all(valid_event(event) for event in events)
                or any(event['kind'] == 'leave' for event in events[:-1])):
            raise web.HTTPBadRequest(text='Invalid live batch')
        self.prune(now)
        peer = self.peers.get(client)
        joining = peer is None
        leaving = bool(events and events[-1]['kind'] == 'leave')
        if joining and not leaving:
            departed = self.departed.get(client)
            if departed and seq <= departed[0]:
                raise web.HTTPConflict(text='Stale live sequence')
            if len(self.peers) >= peer_limit:
                raise web.HTTPServiceUnavailable(text='Participant limit reached')
            guest = self.guest_count
            self.guest_count += 1
            badge = {'client': client, 'name': f'Гость #{guest + 1}', 'color': COLORS[guest % len(COLORS)]}
            peer = self.peers[client] = Peer(badge, now)
            self.departed.pop(client, None)
        if peer is not None:
            if seq < peer.seq or (seq == peer.seq and peer.last_request != digest):
                raise web.HTTPConflict(text='Stale live sequence')
            if seq > peer.seq:
                for event in events:
                    self.cursor += 1
                    envelope = dict(event, client=client)
                    size = len(encode(envelope))
                    self.history.append((now, size, self.cursor, envelope))
                    self.history_bytes += size
                peer.last_request = digest
                peer.seq = seq
            peer.seen = now
            if leaving:
                del self.peers[client]
                self.remember_departure(client, seq, now)
        self.prune(now)
        reset = joining or not self.cursor - len(self.history) <= since <= self.cursor
        delivered = []
        if not reset:
            # Most polls are caught up; walk only the unread tail.
            for _, _, index, event in reversed(self.history):
                if index <= since:
                    break
                if event['client'] != client:
                    delivered.append(event)
            delivered.reverse()
        return {'peers': [p.badge for p in self.peers.values()], 'cursor': self.cursor,
                'reset': reset, 'events': delivered}
