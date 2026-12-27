#!/usr/bin/env python3
"""Ephemeral, capability-protected Rnote collaboration rooms (protocol v1)."""
import argparse
import asyncio
import gzip
import hashlib
import hmac
import json
import math
import os
import secrets
import shutil
import sys
import time
import unicodedata
import zlib
from collections import OrderedDict, deque
from dataclasses import dataclass, field
from pathlib import Path

from aiohttp import WSCloseCode, http_exceptions, web
from live import MAX_BODY as LIVE_MAX_BODY
from live import LiveRoom, sanitize_color
from ws import WsPeer, WsRoom, make_ws_handler

MAX_STROKES = 20_000
MAX_ROOMS = 100
MAX_PEERS = 32
MAX_ROOM_NAME_LEN = 80
MAX_CHAT_MESSAGES = 200
MAX_CHAT_THREADS = 50
MAX_CHAT_BYTES = 2 * 1024 * 1024
MAX_CHAT_TOTAL_BYTES = 4 * 1024 * 1024
MAX_CHAT_TITLE_CHARS = 80
DEFAULT_CHAT_THREAD_ID = "default"
DEFAULT_CHAT_THREAD_TITLE = "Основной чат"
DEFAULT_NEW_THREAD_TITLE = "Новый чат"
MAX_CHAT_CONTENT_BYTES = 65536
MAX_CHAT_REASONING_BYTES = 65536
MAX_CHAT_SOURCES = 20
_VALID_CHAT_ROLES = frozenset({"user", "assistant"})
_VALID_CHAT_CONTEXT_KINDS = frozenset({"none", "selection", "document"})
MAX_STATE_BYTES = 24 * 1024 * 1024
MAX_BLOB_BYTES = 16 * 1024 * 1024
MAX_ROOM_BLOBS_BYTES = 128 * 1024 * 1024
MAX_ROOM_BLOBS = 512
BLOB_CACHE_MAX_BYTES = 32 * 1024 * 1024
MAX_IMAGE_DIM = 8192
MAX_IMAGE_PIXELS = 16_777_216
_PNG_MAGIC = b"\x89PNG\r\n\x1a\n"
_JPEG_MAGIC = b"\xff\xd8\xff"
_BODY_CONCURRENCY = 4
MAX_LOG_BYTES = 32 * 1024 * 1024
REQUEST_MAX_BYTES = MAX_STATE_BYTES + 1024 * 1024
GZIP_MIN_BYTES = 4096
MAX_WAIT_SECS = 15.0
TTL = 24 * 60 * 60
CLIENT_TTL = 5 * 60
HTTP_ACTIVE_TTL = 30.0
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
    blob_meta: dict[str, tuple[int, str]] = field(default_factory=dict)
    blobs_bytes: int = 0
    blob_lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    live: LiveRoom = field(default_factory=LiveRoom)
    ws: WsRoom = field(default_factory=WsRoom)
    name: str | None = None
    chat_messages: list[dict] = field(default_factory=list)
    chat_threads: list[dict] = field(default_factory=list)
    chat_owner_hash: str | None = None
    chat_version: int = 0


class _BlobLruCache:
    """Bounded global LRU byte cache for disk-backed blobs."""

    def __init__(self, max_bytes: int = BLOB_CACHE_MAX_BYTES):
        self.max_bytes = max_bytes
        self._entries: OrderedDict[tuple[str, str], bytes] = OrderedDict()
        self.total_bytes = 0

    def get(self, key: tuple[str, str]) -> bytes | None:
        data = self._entries.get(key)
        if data is None:
            return None
        self._entries.move_to_end(key)
        return data

    def put(self, key: tuple[str, str], data: bytes) -> None:
        size = len(data)
        if size > self.max_bytes:
            return
        old = self._entries.pop(key, None)
        if old is not None:
            self.total_bytes -= len(old)
        while self._entries and self.total_bytes + size > self.max_bytes:
            _k, evicted = self._entries.popitem(last=False)
            self.total_bytes -= len(evicted)
        self._entries[key] = data
        self.total_bytes += size

    def remove_room(self, token: str) -> None:
        to_delete = [k for k in self._entries if k[0] == token]
        for key in to_delete:
            data = self._entries.pop(key)
            self.total_bytes -= len(data)


class _InvalidBlobError(Exception):
    def __init__(self, status: int, message: str):
        self.status = status
        self.message = message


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


def _strip_control_chars(text: str) -> str:
    return "".join(ch for ch in text if not unicodedata.category(ch).startswith("C"))


def _is_valid_sha256_hex(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(ch in "0123456789abcdef" for ch in value)
    )


def _sanitize_owner_hash(raw: object) -> str | None:
    return raw if _is_valid_sha256_hex(raw) else None


def _public_thread(thread: dict) -> dict:
    return {k: v for k, v in thread.items() if k != "owner_hash"}


def sanitize_chat_message(raw: object) -> dict | None:
    if not isinstance(raw, dict):
        return None

    raw_id = raw.get("id")
    if not isinstance(raw_id, str):
        return None
    msg_id = raw_id.strip()
    if not msg_id or len(msg_id) > 128:
        return None

    role = raw.get("role")
    if role not in _VALID_CHAT_ROLES:
        return None

    default_author = "Участник" if role == "user" else "AI"
    raw_author = raw.get("author")
    if raw_author is None:
        author = default_author
    elif isinstance(raw_author, str):
        cleaned_author = _strip_control_chars(raw_author).strip()[:32].rstrip()
        author = cleaned_author or default_author
    else:
        return None

    try:
        author_color = sanitize_color(raw.get("author_color"))
    except ValueError:
        author_color = None

    raw_model = raw.get("model")
    if raw_model is None:
        model = None
    elif isinstance(raw_model, str):
        cleaned_model = _strip_control_chars(raw_model).strip()
        if len(cleaned_model) > 128:
            return None
        model = cleaned_model or None
    else:
        return None

    raw_context = raw.get("context_kind")
    context_kind = raw_context if raw_context in _VALID_CHAT_CONTEXT_KINDS else "none"

    content = raw.get("content")
    if not isinstance(content, str) or len(content.encode("utf-8")) > MAX_CHAT_CONTENT_BYTES:
        return None

    raw_reasoning = raw.get("reasoning")
    if raw_reasoning is None:
        reasoning = None
    elif isinstance(raw_reasoning, str):
        if len(raw_reasoning.encode("utf-8")) > MAX_CHAT_REASONING_BYTES:
            return None
        reasoning = raw_reasoning or None
    else:
        return None

    raw_sources = raw.get("sources")
    sources: list[dict[str, str]] = []
    if raw_sources is not None:
        if not isinstance(raw_sources, list) or len(raw_sources) > MAX_CHAT_SOURCES:
            return None
        for item in raw_sources:
            if not isinstance(item, dict):
                return None
            raw_url = item.get("url")
            if not isinstance(raw_url, str):
                return None
            url = raw_url.strip()
            if (
                not url.startswith(("http://", "https://"))
                or len(url) > 512
                or any(unicodedata.category(ch).startswith("C") or ch.isspace() for ch in url)
            ):
                return None
            raw_title = item.get("title", "")
            if raw_title is None:
                title = ""
            elif isinstance(raw_title, str):
                title = _strip_control_chars(raw_title).strip()[:120].rstrip()
            else:
                return None
            sources.append({"title": title, "url": url})

    raw_ts = raw.get("created_at")
    if not isinstance(raw_ts, bool) and isinstance(raw_ts, (int, float)) and math.isfinite(raw_ts):
        created_at = int(raw_ts)
    else:
        created_at = int(time.time())

    return {
        "id": msg_id,
        "role": role,
        "author": author,
        "author_color": author_color,
        "model": model,
        "context_kind": context_kind,
        "content": content,
        "reasoning": reasoning,
        "sources": sources,
        "created_at": created_at,
    }


def _sanitize_timestamp(raw_ts: object, default: int | None = None) -> int:
    if not isinstance(raw_ts, bool) and isinstance(raw_ts, (int, float)) and math.isfinite(raw_ts):
        return int(raw_ts)
    return int(time.time()) if default is None else default


def sanitize_thread_id(raw: object) -> str | None:
    if not isinstance(raw, str):
        return None
    tid = raw.strip()
    if not tid or len(tid) > 128 or tid in (".", ".."):
        return None
    if any(
        ch in "/\\"
        or ch.isspace()
        or unicodedata.category(ch).startswith("C")
        for ch in tid
    ):
        return None
    return tid


def sanitize_thread_title(raw: object, default: str = DEFAULT_NEW_THREAD_TITLE) -> str:
    if not isinstance(raw, str):
        return default
    cleaned = _strip_control_chars(raw).strip()[:MAX_CHAT_TITLE_CHARS].rstrip()
    return cleaned or default


def _thread_title_from_message(msg: dict, thread_id: str, thread_title: object) -> str:
    if thread_title is not None:
        return sanitize_thread_title(thread_title)
    if thread_id == DEFAULT_CHAT_THREAD_ID:
        return DEFAULT_CHAT_THREAD_TITLE
    if msg["role"] == "user":
        collapsed = " ".join(_strip_control_chars(msg["content"]).split())
        if collapsed:
            return sanitize_thread_title(collapsed)
    return DEFAULT_NEW_THREAD_TITLE


def _find_chat_thread(room: Room, thread_id: str) -> dict | None:
    for thread in room.chat_threads:
        if thread["id"] == thread_id:
            return thread
    return None


def _default_chat_messages(room: Room) -> list[dict]:
    thread = _find_chat_thread(room, DEFAULT_CHAT_THREAD_ID)
    return thread["messages"] if thread is not None else []


def _sync_default_chat_messages(room: Room) -> None:
    thread = _find_chat_thread(room, DEFAULT_CHAT_THREAD_ID)
    room.chat_messages = thread["messages"] if thread is not None else []


def _evict_oldest_thread(threads: list[dict], *, protect_id: str | None = None) -> None:
    if not threads:
        return
    candidates = [
        (i, t)
        for i, t in enumerate(threads)
        if t["id"] != DEFAULT_CHAT_THREAD_ID and t["id"] != protect_id
    ]
    if not candidates:
        candidates = [(i, t) for i, t in enumerate(threads) if t["id"] != protect_id]
    if not candidates:
        return
    evict_idx, _ = min(candidates, key=lambda item: (item[1]["updated_at"], item[0]))
    threads.pop(evict_idx)


def _trim_chat_messages(messages: list[dict]) -> None:
    while len(messages) > MAX_CHAT_MESSAGES:
        messages.pop(0)
    while len(messages) > 1 and len(dump_compact(messages)) > MAX_CHAT_BYTES:
        messages.pop(0)


def _trim_all_chat_threads(threads: list[dict], *, protect_id: str | None = None) -> None:
    for thread in threads:
        _trim_chat_messages(thread["messages"])
    while len(threads) > MAX_CHAT_THREADS:
        _evict_oldest_thread(threads, protect_id=protect_id)
    while threads and len(dump_compact(threads)) > MAX_CHAT_TOTAL_BYTES:
        multi = [t for t in threads if len(t["messages"]) > 1]
        if multi:
            victim = min(multi, key=lambda t: (t["messages"][0]["created_at"], t["updated_at"]))
            victim["messages"].pop(0)
            continue
        non_empty = [t for t in threads if t["messages"]]
        if len(non_empty) <= 1:
            break
        victim = min(non_empty, key=lambda t: (t["messages"][0]["created_at"], t["updated_at"]))
        victim["messages"].pop(0)


def verify_chat_owner(room: Room, owner_key: object) -> bool:
    if not room.chat_owner_hash or not isinstance(owner_key, str) or not owner_key.strip():
        return False
    digest = hashlib.sha256(owner_key.encode("utf-8")).hexdigest()
    return hmac.compare_digest(digest, room.chat_owner_hash)


def verify_thread_owner(room: Room, thread: dict | None, owner_key: object) -> bool:
    if not isinstance(owner_key, str) or not owner_key.strip():
        return False
    thread_owner_hash = _sanitize_owner_hash(thread.get("owner_hash")) if thread is not None else None
    if thread_owner_hash is not None:
        digest = hashlib.sha256(owner_key.encode("utf-8")).hexdigest()
        return hmac.compare_digest(digest, thread_owner_hash)
    return verify_chat_owner(room, owner_key)


async def _safe_flush_room(
    state_dir: Path,
    token: str,
    room: Room,
    rooms: dict[str, Room],
) -> None:
    try:
        await _flush_room(state_dir, token, room, rooms)
    except OSError:
        pass


async def create_chat_thread(
    room: Room,
    raw_thread: object,
    *,
    state_dir: Path | None = None,
    token: str | None = None,
    rooms: dict[str, Room] | None = None,
) -> tuple[dict, bool]:
    async with room.ws.durable_lock:
        if rooms is not None and token is not None and rooms.get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if not isinstance(raw_thread, dict):
            raise ValueError("Invalid chat thread")
        tid = sanitize_thread_id(raw_thread.get("id"))
        if tid is None:
            raise ValueError("Invalid thread id")
        existing = _find_chat_thread(room, tid)
        if existing is not None:
            return existing, False
        default_title = (
            DEFAULT_CHAT_THREAD_TITLE if tid == DEFAULT_CHAT_THREAD_ID else DEFAULT_NEW_THREAD_TITLE
        )
        title = sanitize_thread_title(raw_thread.get("title"), default=default_title)
        now_ts = int(time.time())
        created_at = _sanitize_timestamp(raw_thread.get("created_at"), default=now_ts)
        updated_at = _sanitize_timestamp(raw_thread.get("updated_at"), default=created_at)
        while len(room.chat_threads) >= MAX_CHAT_THREADS:
            _evict_oldest_thread(room.chat_threads)
        owner_hash = _sanitize_owner_hash(raw_thread.get("owner_hash"))
        thread = {
            "id": tid,
            "title": title,
            "created_at": created_at,
            "updated_at": updated_at,
            "messages": [],
        }
        if owner_hash is not None:
            thread["owner_hash"] = owner_hash
        room.chat_threads.append(thread)
        _sync_default_chat_messages(room)
        room.chat_version += 1
        room.touched = time.monotonic()
        room.updated_at = time.time()
        room.dirty = True
        if state_dir is not None and token is not None and rooms is not None:
            room.ws.spawn(_safe_flush_room(state_dir, token, room, rooms))
        await room.ws.broadcast_json_all(
            {"type": "chat_thread_created", "thread": _public_thread(thread)},
            dump_compact,
            GZIP_MIN_BYTES,
        )
        return thread, True


async def rename_chat_thread(
    room: Room,
    thread_id: object,
    title: object,
    *,
    state_dir: Path | None = None,
    token: str | None = None,
    rooms: dict[str, Room] | None = None,
) -> dict | None:
    async with room.ws.durable_lock:
        if rooms is not None and token is not None and rooms.get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        tid = sanitize_thread_id(thread_id)
        if tid is None:
            raise ValueError("Invalid thread id")
        thread = _find_chat_thread(room, tid)
        if thread is None:
            return None
        clean_title = sanitize_thread_title(title)
        thread["title"] = clean_title
        thread["updated_at"] = int(time.time())
        room.chat_version += 1
        room.touched = time.monotonic()
        room.updated_at = time.time()
        room.dirty = True
        if state_dir is not None and token is not None and rooms is not None:
            room.ws.spawn(_safe_flush_room(state_dir, token, room, rooms))
        await room.ws.broadcast_json_all(
            {"type": "chat_thread_renamed", "thread_id": tid, "title": clean_title},
            dump_compact,
            GZIP_MIN_BYTES,
        )
        return thread


async def delete_chat_thread(
    room: Room,
    thread_id: object,
    owner_key: object,
    *,
    state_dir: Path | None = None,
    token: str | None = None,
    rooms: dict[str, Room] | None = None,
) -> tuple[bool, bool]:
    async with room.ws.durable_lock:
        if rooms is not None and token is not None and rooms.get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        tid = sanitize_thread_id(thread_id)
        if tid is None:
            if not verify_chat_owner(room, owner_key):
                return False, False
            return True, False
        idx = next((i for i, t in enumerate(room.chat_threads) if t["id"] == tid), None)
        thread = room.chat_threads[idx] if idx is not None else None
        if not verify_thread_owner(room, thread, owner_key):
            return False, False
        if idx is None:
            return True, False
        removed = room.chat_threads.pop(idx)
        removed["messages"].clear()
        _sync_default_chat_messages(room)
        room.chat_version += 1
        room.touched = time.monotonic()
        room.updated_at = time.time()
        room.dirty = True
        if state_dir is not None and token is not None and rooms is not None:
            room.ws.spawn(_safe_flush_room(state_dir, token, room, rooms))
        await room.ws.broadcast_json_all(
            {"type": "chat_thread_deleted", "thread_id": tid},
            dump_compact,
            GZIP_MIN_BYTES,
        )
        return True, True


async def append_chat_message(
    room: Room,
    raw_msg: object,
    thread_id: object = DEFAULT_CHAT_THREAD_ID,
    thread_title: object = None,
    owner_hash: object = None,
    *,
    state_dir: Path | None = None,
    token: str | None = None,
    rooms: dict[str, Room] | None = None,
) -> tuple[dict, str, bool]:
    async with room.ws.durable_lock:
        if rooms is not None and token is not None and rooms.get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if thread_id is None:
            tid = DEFAULT_CHAT_THREAD_ID
        else:
            tid = sanitize_thread_id(thread_id)
            if tid is None:
                raise ValueError("Invalid thread id")
        msg = sanitize_chat_message(raw_msg)
        if msg is None:
            raise ValueError("Invalid chat message")
        thread = _find_chat_thread(room, tid)
        if thread is None:
            while len(room.chat_threads) >= MAX_CHAT_THREADS:
                _evict_oldest_thread(room.chat_threads, protect_id=tid)
            title = _thread_title_from_message(msg, tid, thread_title)
            clean_owner_hash = _sanitize_owner_hash(owner_hash)
            thread = {
                "id": tid,
                "title": title,
                "created_at": msg["created_at"],
                "updated_at": msg["created_at"],
                "messages": [],
            }
            if clean_owner_hash is not None:
                thread["owner_hash"] = clean_owner_hash
            room.chat_threads.append(thread)
        for existing in thread["messages"]:
            if existing["id"] == msg["id"]:
                return existing, tid, False
        thread["messages"].append(msg)
        _trim_chat_messages(thread["messages"])
        _trim_all_chat_threads(room.chat_threads, protect_id=tid)
        thread["updated_at"] = int(time.time())
        _sync_default_chat_messages(room)
        room.chat_version += 1
        room.touched = time.monotonic()
        room.updated_at = time.time()
        room.dirty = True
        if state_dir is not None and token is not None and rooms is not None:
            room.ws.spawn(_safe_flush_room(state_dir, token, room, rooms))
        await room.ws.broadcast_json_all(
            {"type": "chat_message", "thread_id": tid, "message": msg},
            dump_compact,
            GZIP_MIN_BYTES,
        )
        return msg, tid, True


async def clear_chat_messages(
    room: Room,
    owner_key: object,
    thread_id: object = None,
    *,
    state_dir: Path | None = None,
    token: str | None = None,
    rooms: dict[str, Room] | None = None,
) -> bool:
    async with room.ws.durable_lock:
        if rooms is not None and token is not None and rooms.get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if thread_id is not None:
            tid = sanitize_thread_id(thread_id)
            if tid is None:
                raise ValueError("Invalid thread id")
            thread = _find_chat_thread(room, tid)
            if not verify_thread_owner(room, thread, owner_key):
                return False
            if thread is not None:
                thread["messages"].clear()
                thread["updated_at"] = int(time.time())
            broadcast_payload: dict = {"type": "chat_cleared", "thread_id": tid}
        else:
            if not verify_chat_owner(room, owner_key):
                return False
            for t in room.chat_threads:
                t["messages"].clear()
            room.chat_threads.clear()
            room.chat_messages.clear()
            broadcast_payload = {"type": "chat_cleared"}
        _sync_default_chat_messages(room)
        room.chat_version += 1
        room.touched = time.monotonic()
        room.updated_at = time.time()
        room.dirty = True
        if state_dir is not None and token is not None and rooms is not None:
            room.ws.spawn(_safe_flush_room(state_dir, token, room, rooms))
        await room.ws.broadcast_json_all(
            broadcast_payload,
            dump_compact,
            GZIP_MIN_BYTES,
        )
        return True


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
            if isinstance(path, dict):
                if "segments" in path and not isinstance(path["segments"], list):
                    raise web.HTTPBadRequest(text="Invalid brushstroke path")
                if "lineto_d1000" in path:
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


def _parse_png_dimensions(data: bytes) -> tuple[int, int]:
    if len(data) < 33:
        raise _InvalidBlobError(400, "Truncated PNG header")
    ihdr_len = int.from_bytes(data[8:12], "big")
    chunk_type = data[12:16]
    if ihdr_len != 13 or chunk_type != b"IHDR":
        raise _InvalidBlobError(400, "Invalid PNG IHDR chunk")
    width = int.from_bytes(data[16:20], "big")
    height = int.from_bytes(data[20:24], "big")
    return width, height


def _parse_jpeg_dimensions(data: bytes) -> tuple[int, int]:
    length = len(data)
    if length < 4 or data[0:2] != b"\xff\xd8":
        raise _InvalidBlobError(400, "Invalid JPEG header")
    pos = 2
    while pos < length:
        if data[pos] != 0xFF:
            raise _InvalidBlobError(400, "Corrupt JPEG marker stream")
        while pos < length and data[pos] == 0xFF:
            pos += 1
        if pos >= length:
            raise _InvalidBlobError(400, "Truncated JPEG marker")
        marker = data[pos]
        pos += 1
        if marker in (0xD9, 0xDA):
            raise _InvalidBlobError(400, "JPEG missing SOF segment")
        if marker == 0x01 or 0xD0 <= marker <= 0xD7:
            continue
        if marker == 0x00 or marker == 0xD8:
            raise _InvalidBlobError(400, "Invalid JPEG marker")
        if pos + 2 > length:
            raise _InvalidBlobError(400, "Truncated JPEG segment length")
        seg_len = int.from_bytes(data[pos : pos + 2], "big")
        if seg_len < 2 or pos + seg_len > length:
            raise _InvalidBlobError(400, "Invalid JPEG segment length")
        if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
            if seg_len < 7:
                raise _InvalidBlobError(400, "Invalid JPEG SOF segment")
            height = int.from_bytes(data[pos + 3 : pos + 5], "big")
            width = int.from_bytes(data[pos + 5 : pos + 7], "big")
            return width, height
        pos += seg_len
    raise _InvalidBlobError(400, "JPEG missing SOF segment")


def _validate_blob_image(data: bytes) -> str:
    content_type = _detect_blob_content_type(data)
    if content_type is None:
        raise _InvalidBlobError(400, "Unsupported blob format")
    if content_type == "image/png":
        width, height = _parse_png_dimensions(data)
    else:
        width, height = _parse_jpeg_dimensions(data)
    if width <= 0 or height <= 0:
        raise _InvalidBlobError(400, "Invalid image dimensions")
    if width > MAX_IMAGE_DIM or height > MAX_IMAGE_DIM or width * height > MAX_IMAGE_PIXELS:
        raise _InvalidBlobError(413, "Image dimensions exceed limit")
    return content_type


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


def _load_room_blobs_from_dir(state_dir: Path, token: str) -> tuple[dict[str, tuple[int, str]], int]:
    blob_meta: dict[str, tuple[int, str]] = {}
    blobs_bytes = 0
    blobs_dir = _room_blobs_dir(state_dir, token)
    if not blobs_dir.is_dir():
        return blob_meta, blobs_bytes
    for path in sorted(blobs_dir.iterdir()):
        blob_id = path.name
        if not _is_valid_blob_id(blob_id):
            continue
        if len(blob_meta) >= MAX_ROOM_BLOBS:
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
        try:
            content_type = _validate_blob_image(data)
        except _InvalidBlobError:
            continue
        if hashlib.sha256(data).hexdigest() != blob_id:
            continue
        blob_meta[blob_id] = (len(data), content_type)
        blobs_bytes += len(data)
    return blob_meta, blobs_bytes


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
    _delete_chat_owner_file(state_dir, token)


def _chat_owner_path(state_dir: Path, token: str) -> Path:
    return state_dir / f"{token}.chat.json"


def _save_chat_owner_file(state_dir: Path, token: str, chat_owner_hash: str) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    target = _chat_owner_path(state_dir, token)
    tmp = state_dir / f"{token}.chat.{secrets.token_hex(4)}.tmp"
    body = dump_compact({"chat_owner_hash": chat_owner_hash})
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(body)
            fh.flush()
            os.fsync(fh.fileno())
    except BaseException:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    os.replace(tmp, target)


def _load_chat_owner_file(state_dir: Path, token: str) -> str | None:
    path = _chat_owner_path(state_dir, token)
    try:
        if path.is_symlink() or not path.is_file():
            return None
        raw = path.read_bytes()
        data = load_json_strict(raw)
        if isinstance(data, dict):
            val = data.get("chat_owner_hash")
            if _is_valid_sha256_hex(val):
                return val
    except (OSError, ValueError, UnicodeError, RecursionError):
        pass
    return None


def _delete_chat_owner_file(state_dir: Path, token: str) -> None:
    try:
        _chat_owner_path(state_dir, token).unlink(missing_ok=True)
    except OSError:
        pass


def _serialize_room_for_disk(
    document_raw: bytes,
    stroke_items: list,
    revision: int,
    updated_at: float,
    name: str | None = None,
    chat_messages: list[dict] | None = None,
    chat_owner_hash: str | None = None,
    chat_threads: list[dict] | None = None,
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
    if chat_threads:
        parts.append(b',"chat_threads":')
        parts.append(dump_compact(chat_threads))
    elif chat_messages:
        parts.append(b',"chat_messages":')
        parts.append(dump_compact(chat_messages))
    if chat_owner_hash is not None:
        parts.append(b',"chat_owner_hash":')
        parts.append(json.dumps(chat_owner_hash, allow_nan=False).encode())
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
                _delete_chat_owner_file(state_dir, token)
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
            blob_meta, blobs_bytes = _load_room_blobs_from_dir(state_dir, token)
            raw_name = data.get("name")
            name = sanitize_room_name(raw_name) if isinstance(raw_name, str) else None
            raw_threads = data.get("chat_threads")
            chat_threads: list[dict] = []
            if isinstance(raw_threads, list):
                seen_thread_ids: set[str] = set()
                for raw_t in raw_threads:
                    if not isinstance(raw_t, dict):
                        continue
                    tid = sanitize_thread_id(raw_t.get("id"))
                    if tid is None or tid in seen_thread_ids:
                        continue
                    seen_thread_ids.add(tid)
                    default_title = (
                        DEFAULT_CHAT_THREAD_TITLE
                        if tid == DEFAULT_CHAT_THREAD_ID
                        else DEFAULT_NEW_THREAD_TITLE
                    )
                    title = sanitize_thread_title(raw_t.get("title"), default=default_title)
                    t_created = _sanitize_timestamp(raw_t.get("created_at"), default=int(updated_at))
                    t_updated = _sanitize_timestamp(raw_t.get("updated_at"), default=t_created)
                    msgs: list[dict] = []
                    raw_t_msgs = raw_t.get("messages")
                    if isinstance(raw_t_msgs, list):
                        seen_msg_ids: set[str] = set()
                        for raw_item in raw_t_msgs:
                            msg = sanitize_chat_message(raw_item)
                            if msg is not None and msg["id"] not in seen_msg_ids:
                                seen_msg_ids.add(msg["id"])
                                msgs.append(msg)
                    thread_entry = {
                        "id": tid,
                        "title": title,
                        "created_at": t_created,
                        "updated_at": t_updated,
                        "messages": msgs,
                    }
                    owner_hash = _sanitize_owner_hash(raw_t.get("owner_hash"))
                    if owner_hash is not None:
                        thread_entry["owner_hash"] = owner_hash
                    chat_threads.append(thread_entry)
                _trim_all_chat_threads(chat_threads)
            else:
                raw_chat = data.get("chat_messages")
                legacy_msgs: list[dict] = []
                if isinstance(raw_chat, list):
                    seen_chat_ids: set[str] = set()
                    for raw_item in raw_chat:
                        msg = sanitize_chat_message(raw_item)
                        if msg is not None and msg["id"] not in seen_chat_ids:
                            seen_chat_ids.add(msg["id"])
                            legacy_msgs.append(msg)
                    _trim_chat_messages(legacy_msgs)
                if legacy_msgs:
                    chat_threads.append(
                        {
                            "id": DEFAULT_CHAT_THREAD_ID,
                            "title": DEFAULT_CHAT_THREAD_TITLE,
                            "created_at": legacy_msgs[0]["created_at"],
                            "updated_at": legacy_msgs[-1]["created_at"],
                            "messages": legacy_msgs,
                        }
                    )
            default_msgs = next(
                (t["messages"] for t in chat_threads if t["id"] == DEFAULT_CHAT_THREAD_ID),
                [],
            )
            raw_owner_hash = data.get("chat_owner_hash")
            chat_owner_hash = (
                raw_owner_hash
                if _is_valid_sha256_hex(raw_owner_hash)
                else _load_chat_owner_file(state_dir, token)
            )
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
                blob_meta=blob_meta,
                blobs_bytes=blobs_bytes,
                name=name,
                chat_messages=default_msgs,
                chat_threads=chat_threads,
                chat_owner_hash=chat_owner_hash,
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
        chat_version = room.chat_version
        updated_at = room.updated_at
        document_raw = room.document_raw
        stroke_items = list(room.stroke_raw.items())
        name = room.name
        chat_threads = []
        for t in room.chat_threads:
            entry = {
                "id": t["id"],
                "title": t["title"],
                "created_at": t["created_at"],
                "updated_at": t["updated_at"],
                "messages": list(t["messages"]),
            }
            owner_hash = _sanitize_owner_hash(t.get("owner_hash"))
            if owner_hash is not None:
                entry["owner_hash"] = owner_hash
            chat_threads.append(entry)
        chat_owner_hash = room.chat_owner_hash
        body = await asyncio.to_thread(
            _serialize_room_for_disk,
            document_raw,
            stroke_items,
            revision,
            updated_at,
            name,
            None,
            None,
            chat_threads,
        )
        if rooms.get(token) is not room:
            return
        await asyncio.to_thread(_save_room_file, state_dir, token, body)
        if chat_owner_hash is not None:
            await asyncio.to_thread(_save_chat_owner_file, state_dir, token, chat_owner_hash)
        if room.revision == revision and room.chat_version == chat_version:
            room.dirty = False
        room.saved_updated_at = max(room.saved_updated_at, updated_at)


async def _read_json_body_inner(request, max_bytes: int, is_gzip: bool):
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
    use_sem = (
        is_gzip
        or request.content_length is None
        or request.content_length >= GZIP_MIN_BYTES
    )
    if use_sem:
        async with request.app[BODY_SEMAPHORE]:
            return await _read_json_body_inner(request, max_bytes, is_gzip)
    return await _read_json_body_inner(request, max_bytes, is_gzip)


def get_room(request, *, touch: bool = True):
    room = request.app[ROOMS].get(request.match_info["room"])
    if room is None:
        raise web.HTTPNotFound(text="Room not found or expired")
    if touch:
        room.touched = time.monotonic()
        room.updated_at = time.time()
    return room


def prune_stale_clients(room: Room, now: float, ttl: float | None = None):
    max_idle = CLIENT_TTL if ttl is None else ttl
    active_ws = room.ws.client_ids()
    stale = [
        cid for cid, rec in room.clients.items()
        if now - rec.last_seen > max_idle
        and cid not in active_ws
        and cid not in room.active_waiters
    ]
    for cid in stale:
        del room.clients[cid]


def admit_peer(room: Room, client: str, now: float) -> bool:
    live_peers = room.active_waiters | room.ws.client_ids()
    if client in live_peers or client in room.clients:
        return True
    if len(live_peers | room.clients.keys()) < MAX_PEERS:
        return True
    prune_stale_clients(room, now)
    if len(live_peers | room.clients.keys()) < MAX_PEERS:
        return True
    idle_ttl = min(CLIENT_TTL, HTTP_ACTIVE_TTL)
    idle = sorted(
        (
            (rec.last_seen, cid)
            for cid, rec in room.clients.items()
            if cid not in live_peers and now - rec.last_seen > idle_ttl
        ),
        key=lambda item: item[0],
    )
    need = len(live_peers | room.clients.keys()) - MAX_PEERS + 1
    for _last_seen, cid in idle[:need]:
        del room.clients[cid]
    return len(live_peers | room.clients.keys()) < MAX_PEERS


def _build_event_bytes(
    revision: int,
    client: str,
    upsert_raw: dict[str, bytes],
    deletes: list[str],
) -> bytes:
    parts = [
        b'{"revision":',
        str(revision).encode(),
        b',"client":',
        json.dumps(client, allow_nan=False).encode(),
        b',"upserts":{',
    ]
    for i, (key, val_raw) in enumerate(upsert_raw.items()):
        if i:
            parts.append(b",")
        parts.append(json.dumps(key, allow_nan=False).encode())
        parts.append(b":")
        parts.append(val_raw)
    parts.append(b'},"deletes":')
    parts.append(dump_compact(deletes))
    parts.append(b"}")
    return b"".join(parts)


def _build_exchange_response_bytes(revision: int, events_raw: list[bytes]) -> bytes:
    return (
        b'{"revision":'
        + str(revision).encode()
        + b',"events":['
        + b",".join(events_raw)
        + b"]}"
    )


def filter_replay_events(events, client: str):
    # If every event in the window belongs to the caller itself, omit the redundant echo.
    if not any(event_client != client for _rev, event_client, _raw in events):
        return []
    return [raw for _rev, _cid, raw in events]


async def create(request):
    rooms = request.app[ROOMS]
    if len(rooms) >= MAX_ROOMS:
        raise web.HTTPServiceUnavailable(text="Room limit reached")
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
    chat_owner_key = secrets.token_urlsafe(32)
    chat_owner_hash = hashlib.sha256(chat_owner_key.encode("utf-8")).hexdigest()
    room = Room(
        document_raw=doc_raw,
        document_bytes=doc_bytes,
        stroke_raw=stroke_raw,
        stroke_sizes=stroke_sizes,
        strokes_bytes=strokes_bytes,
        dirty=True,
        name=room_name,
        chat_owner_hash=chat_owner_hash,
    )
    rooms[token] = room
    state_dir = request.app[STATE_DIR]
    if state_dir is not None:
        try:
            await _flush_room(state_dir, token, room, rooms)
        except OSError:
            pass
    resp_payload = {"room": token, "revision": 0, "chat_owner_key": chat_owner_key}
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
    ack_peer: WsPeer | None = None,
) -> tuple[int, list[bytes], bytes | None]:
    if rooms.get(room_token) is not room:
        raise web.HTTPNotFound(text="Room not found or expired")
    if type(seq) is not int or seq < 1 or type(since) is not int or since < 0:
        raise web.HTTPBadRequest(text="Invalid sequence")
    if since > room.revision:
        raise web.HTTPConflict(text="Revision is ahead of server")
    if (
        (room.events and since < room.events[0][0] - 1)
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
    if not admit_peer(room, client, now):
        raise web.HTTPServiceUnavailable(text="Participant limit reached")

    prev = room.clients.get(client)
    previous_seq = prev.seq if prev is not None else 0

    # Support idempotent retries when a response was lost in transit.
    if prev is not None and seq == previous_seq:
        if (
            prev.since == since
            and prev.payload_hash == raw_hash
            and (not room.events or prev.since >= room.events[0][0] - 1)
        ):
            prev.last_seen = now
            replayed = [
                entry for entry in room.events
                if prev.since < entry[0] <= prev.revision
            ]
            return prev.revision, filter_replay_events(replayed, client), None
        raise web.HTTPConflict(text="Unexpected sequence")

    if seq != previous_seq + 1:
        raise web.HTTPConflict(text="Unexpected sequence")

    pending = [entry[2] for entry in room.events if entry[0] > since]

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
            (room.events and since < room.events[0][0] - 1)
            or (not room.events and since < room.revision)
        ):
            raise web.HTTPConflict(text="History expired; save locally and rejoin")
        prev_after = room.clients.get(client)
        if seq != (prev_after.seq if prev_after is not None else 0) + 1:
            raise web.HTTPConflict(text="Unexpected sequence")
        now = time.monotonic()
        room.touched = now
        room.updated_at = time.time()
        pending = [entry[2] for entry in room.events if entry[0] > since]

    if not upserts and not deletes:
        room.clients[client] = ClientRecord(
            seq=seq,
            since=since,
            revision=room.revision,
            payload_hash=raw_hash,
            last_seen=now,
        )
        return room.revision, pending, None

    if upserts:
        if raw_len >= GZIP_MIN_BYTES or len(upserts) >= 8:
            upsert_raw, upsert_sizes = await asyncio.to_thread(_serialize_upserts, upserts)
        else:
            upsert_raw, upsert_sizes = _serialize_upserts(upserts)
    else:
        upsert_raw, upsert_sizes = {}, {}

    # Hold the room's durable ordering lock across revision commit, Ack(rev) enqueue,
    # and Durable(rev) broadcast so frames are always emitted in ascending revision order
    # and Durable(rev+1) can never overtake Ack(rev).
    async with room.ws.durable_lock:
        if rooms.get(room_token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if since > room.revision:
            raise web.HTTPConflict(text="Revision is ahead of server")
        if (
            (room.events and since < room.events[0][0] - 1)
            or (not room.events and since < room.revision)
        ):
            raise web.HTTPConflict(text="History expired; save locally and rejoin")
        prev_after = room.clients.get(client)
        if seq != (prev_after.seq if prev_after is not None else 0) + 1:
            raise web.HTTPConflict(text="Unexpected sequence")
        now = time.monotonic()
        pending = [entry[2] for entry in room.events if entry[0] > since]

        # Validate limits incrementally before committing. No await occurs during commit.
        seen_deletes: set[str] = set()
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
        committed_rev = room.revision
        room.snapshot_cache_rev = -1
        room.snapshot_cache_plain = None
        room.snapshot_cache_gzip = None
        room.touched = now
        room.updated_at = time.time()
        room.dirty = True

        event_bytes = _build_event_bytes(committed_rev, client, upsert_raw, deletes)
        event_size = len(event_bytes)
        while room.events and (
            len(room.events) >= 512 or room.log_bytes + event_size > MAX_LOG_BYTES
        ):
            room.events.popleft()
            room.log_bytes -= room.event_sizes.popleft()
        room.events.append((committed_rev, client, event_bytes))
        room.event_sizes.append(event_size)
        room.log_bytes += event_size
        # Only echo the sender's own commit when concurrent foreign events preceded it
        # so the client resolves same-object conflicts in exact server order.
        if pending:
            pending.append(event_bytes)

        room.clients[client] = ClientRecord(
            seq=seq,
            since=since,
            revision=committed_rev,
            payload_hash=raw_hash,
            last_seen=now,
        )

        room.ws.clear_committed_strokes(client, upserts.keys(), seen_deletes)
        async with room.notify:
            room.notify.notify_all()

        if ack_peer is not None and room.ws.peers_by_id.get(ack_peer.peer_id) is ack_peer:
            ack_raw = (
                b'{"type":"ack","seq":'
                + str(seq).encode()
                + b',"revision":'
                + str(committed_rev).encode()
                + b',"events":['
                + b",".join(pending)
                + b"]}"
            )
            await ack_peer.enqueue_encoded_json(
                ack_raw,
                GZIP_MIN_BYTES,
                offload=bool(pending) or len(ack_raw) >= GZIP_MIN_BYTES,
            )

        if room.ws.has_other_peers(client):
            await room.ws._broadcast_durable_locked(
                exclude_client=client,
                revision=committed_rev,
                event_raw=event_bytes,
                gzip_min_bytes=GZIP_MIN_BYTES,
            )

    return committed_rev, pending, event_bytes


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
    resp_raw = _build_exchange_response_bytes(revision, pending)
    return await raw_json_response(request, resp_raw)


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


async def get_chat(request):
    room = get_room(request)
    return await json_response(
        request,
        {
            "messages": list(_default_chat_messages(room)),
            "threads": [_public_thread(t) for t in room.chat_threads],
        },
        status=200,
    )


async def post_chat(request):
    token = request.match_info["room"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=MAX_CHAT_BYTES)
    raw_msg = data["message"] if "message" in data else data
    thread_id = data.get("thread_id", DEFAULT_CHAT_THREAD_ID)
    thread_title = data.get("thread_title")
    owner_hash = data.get("owner_hash")
    try:
        msg, tid, created = await append_chat_message(
            room,
            raw_msg,
            thread_id=thread_id,
            thread_title=thread_title,
            owner_hash=owner_hash,
            state_dir=request.app[STATE_DIR],
            token=token,
            rooms=request.app[ROOMS],
        )
    except ValueError as err:
        return await json_response(request, {"error": str(err)}, status=400)
    return await json_response(
        request, {"thread_id": tid, "message": msg}, status=201 if created else 200
    )


async def clear_chat(request):
    token = request.match_info["room"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=16 * 1024)
    try:
        ok = await clear_chat_messages(
            room,
            data.get("owner_key"),
            thread_id=data.get("thread_id"),
            state_dir=request.app[STATE_DIR],
            token=token,
            rooms=request.app[ROOMS],
        )
    except ValueError as err:
        return await json_response(request, {"error": str(err)}, status=400)
    if not ok:
        return await json_response(
            request, {"error": "Only room creator can clear chat"}, status=403
        )
    return await json_response(request, {"cleared": True}, status=200)


async def get_chats(request):
    room = get_room(request)
    return await json_response(
        request, {"threads": [_public_thread(t) for t in room.chat_threads]}, status=200
    )


async def post_chats(request):
    token = request.match_info["room"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=16 * 1024)
    raw_thread = data["thread"] if "thread" in data else data
    try:
        thread, created = await create_chat_thread(
            room,
            raw_thread,
            state_dir=request.app[STATE_DIR],
            token=token,
            rooms=request.app[ROOMS],
        )
    except ValueError as err:
        return await json_response(request, {"error": str(err)}, status=400)
    return await json_response(
        request, {"thread": _public_thread(thread)}, status=201 if created else 200
    )


async def post_chat_thread_message(request):
    token = request.match_info["room"]
    thread_id = request.match_info["thread_id"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=MAX_CHAT_BYTES)
    raw_msg = data["message"] if "message" in data else data
    thread_title = data.get("thread_title")
    owner_hash = data.get("owner_hash")
    try:
        msg, tid, created = await append_chat_message(
            room,
            raw_msg,
            thread_id=thread_id,
            thread_title=thread_title,
            owner_hash=owner_hash,
            state_dir=request.app[STATE_DIR],
            token=token,
            rooms=request.app[ROOMS],
        )
    except ValueError as err:
        return await json_response(request, {"error": str(err)}, status=400)
    return await json_response(
        request, {"thread_id": tid, "message": msg}, status=201 if created else 200
    )


async def rename_chat_thread_handler(request):
    token = request.match_info["room"]
    thread_id = request.match_info["thread_id"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=16 * 1024)
    try:
        thread = await rename_chat_thread(
            room,
            thread_id,
            data.get("title"),
            state_dir=request.app[STATE_DIR],
            token=token,
            rooms=request.app[ROOMS],
        )
    except ValueError as err:
        return await json_response(request, {"error": str(err)}, status=400)
    if thread is None:
        return await json_response(request, {"error": "Chat thread not found"}, status=404)
    return await json_response(request, {"thread": _public_thread(thread)}, status=200)


async def delete_chat_thread_handler(request):
    token = request.match_info["room"]
    thread_id = request.match_info["thread_id"]
    room = get_room(request)
    data, _ = await read_json_body(request, max_bytes=16 * 1024)
    authorized, deleted = await delete_chat_thread(
        room,
        thread_id,
        data.get("owner_key"),
        state_dir=request.app[STATE_DIR],
        token=token,
        rooms=request.app[ROOMS],
    )
    if not authorized:
        return await json_response(
            request, {"error": "Only room creator can delete chat thread"}, status=403
        )
    if not deleted:
        return await json_response(request, {"error": "Chat thread not found"}, status=404)
    return await json_response(request, {"deleted": True}, status=200)


async def put_blob(request):
    token = request.match_info["room"]
    room = get_room(request, touch=False)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    if request.content_length is not None and request.content_length > MAX_BLOB_BYTES:
        raise web.HTTPRequestEntityTooLarge(
            max_size=MAX_BLOB_BYTES, actual_size=request.content_length
        )
    async with request.app[BODY_SEMAPHORE]:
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
        try:
            content_type = _validate_blob_image(data)
        except _InvalidBlobError as err:
            if err.status == 413:
                raise web.HTTPRequestEntityTooLarge(
                    max_size=MAX_IMAGE_PIXELS, actual_size=MAX_IMAGE_PIXELS + 1
                )
            raise web.HTTPBadRequest(text=err.message)
        if len(data) >= 64 * 1024:
            actual_id = await asyncio.to_thread(lambda b: hashlib.sha256(b).hexdigest(), data)
            if request.app[ROOMS].get(token) is not room:
                raise web.HTTPNotFound(text="Room not found or expired")
        else:
            actual_id = hashlib.sha256(data).hexdigest()
        if actual_id != blob_id:
            raise web.HTTPBadRequest(text="Blob hash mismatch")

    state_dir = request.app[STATE_DIR]
    async with room.blob_lock:
        if request.app[ROOMS].get(token) is not room:
            raise web.HTTPNotFound(text="Room not found or expired")
        if blob_id in room.blob_meta:
            room.touched = time.monotonic()
            room.updated_at = time.time()
            return await json_response(
                request,
                {"blob": blob_id, "size": len(data), "duplicate": True},
                status=200,
            )
        if len(room.blob_meta) >= MAX_ROOM_BLOBS:
            raise web.HTTPRequestEntityTooLarge(
                max_size=MAX_ROOM_BLOBS, actual_size=len(room.blob_meta) + 1
            )
        if room.blobs_bytes + len(data) > MAX_ROOM_BLOBS_BYTES:
            raise web.HTTPRequestEntityTooLarge(
                max_size=MAX_ROOM_BLOBS_BYTES, actual_size=room.blobs_bytes + len(data)
            )
        if state_dir is not None:
            try:
                await asyncio.to_thread(_save_blob_file, state_dir, token, blob_id, data)
            except OSError:
                raise web.HTTPInternalServerError(text="Failed to persist blob")
            if request.app[ROOMS].get(token) is not room:
                await asyncio.to_thread(_delete_room_blobs_dir, state_dir, token)
                raise web.HTTPNotFound(text="Room not found or expired")
            request.app[BLOB_CACHE].put((token, blob_id), data)
        else:
            room.blobs[blob_id] = data
        room.blob_meta[blob_id] = (len(data), content_type)
        room.blobs_bytes += len(data)
        room.touched = time.monotonic()
        room.updated_at = time.time()

    return await json_response(
        request,
        {"blob": blob_id, "size": len(data), "duplicate": False},
        status=201,
    )


async def head_blob(request):
    room = get_room(request, touch=False)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    meta = room.blob_meta.get(blob_id)
    if meta is None:
        raise web.HTTPNotFound(text="Blob not found")
    size, content_type = meta
    room.touched = time.monotonic()
    room.updated_at = time.time()
    return web.Response(
        status=200,
        headers={
            "Content-Type": content_type,
            "Content-Length": str(size),
        },
    )


async def get_blob(request):
    token = request.match_info["room"]
    room = get_room(request, touch=False)
    blob_id = request.match_info["blob"]
    if not _is_valid_blob_id(blob_id):
        raise web.HTTPBadRequest(text="Invalid blob id")
    meta = room.blob_meta.get(blob_id)
    if meta is None:
        raise web.HTTPNotFound(text="Blob not found")
    _size, content_type = meta
    state_dir = request.app[STATE_DIR]
    if state_dir is None:
        data = room.blobs.get(blob_id)
        if data is None:
            raise web.HTTPNotFound(text="Blob not found")
    else:
        cache = request.app[BLOB_CACHE]
        data = cache.get((token, blob_id))
        if data is None:
            path = _room_blobs_dir(state_dir, token) / blob_id
            try:
                data = await asyncio.to_thread(path.read_bytes)
            except OSError:
                raise web.HTTPNotFound(text="Blob not found")
            if request.app[ROOMS].get(token) is not room:
                raise web.HTTPNotFound(text="Room not found or expired")
            cache.put((token, blob_id), data)
    room.touched = time.monotonic()
    room.updated_at = time.time()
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
                    app[BLOB_CACHE].remove_room(key)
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
BLOB_CACHE = web.AppKey("blob_cache", _BlobLruCache)
BODY_SEMAPHORE = web.AppKey("body_semaphore", asyncio.Semaphore)


def make_app(state_dir: Path | str | None = None):
    app = web.Application(client_max_size=REQUEST_MAX_BYTES, middlewares=[security_headers],
                          handler_args={'auto_decompress': False})
    app[ROOMS] = {}
    app[STATE_DIR] = Path(state_dir) if state_dir is not None else None
    app[BLOB_CACHE] = _BlobLruCache(BLOB_CACHE_MAX_BYTES)
    app[BODY_SEMAPHORE] = asyncio.Semaphore(_BODY_CONCURRENCY)
    app.router.add_post("/rooms", create)
    app.router.add_get("/rooms/{room}", snapshot)
    app.router.add_post("/rooms/{room}/events", exchange)
    app.router.add_post("/rooms/{room}/live", exchange_live)
    app.router.add_get("/rooms/{room}/chat", get_chat)
    app.router.add_post("/rooms/{room}/chat", post_chat)
    app.router.add_post("/rooms/{room}/chat/clear", clear_chat)
    app.router.add_get("/rooms/{room}/chats", get_chats)
    app.router.add_post("/rooms/{room}/chats", post_chats)
    app.router.add_post("/rooms/{room}/chats/{thread_id}/messages", post_chat_thread_message)
    app.router.add_post("/rooms/{room}/chats/{thread_id}/rename", rename_chat_thread_handler)
    app.router.add_post("/rooms/{room}/chats/{thread_id}/delete", delete_chat_thread_handler)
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
