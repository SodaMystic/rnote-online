//! Unified WebSocket wire protocol (Variant B) for live binary frames and durable JSON sync.
//!
//! Frame layout (all multi-byte integers and floats are Little-Endian):
//! - C->S live binary: `[opcode: u8][payload...]`
//! - S->C live binary: `[opcode: u8][peer_id: u16 LE][payload...]`
//! - C->S durable commit: Text JSON if `< GZIP_MIN_BYTES`, else Binary `[0x10][gzip(json)]`
//! - S->C control/durable: Text JSON or Binary `[0x11][gzip(json)]`

use super::{ExchangeEvent, GZIP_MIN_BYTES, MAX_RESPONSE_BYTES};
use anyhow::{Context, Result, bail};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    sync::Arc,
};

pub(crate) const OP_CURSOR: u8 = 0x01;
pub(crate) const OP_HIDE: u8 = 0x02;
pub(crate) const OP_INK_BEGIN: u8 = 0x03;
pub(crate) const OP_INK_POINTS: u8 = 0x04;
pub(crate) const OP_INK_ABS_POINTS: u8 = 0x05;
pub(crate) const OP_INK_END: u8 = 0x06;
pub(crate) const OP_INK_CANCEL: u8 = 0x07;
pub(crate) const OP_LASER: u8 = 0x08;
pub(crate) const OP_ACTIVITY: u8 = 0x09;

pub(crate) const OP_DURABLE_C2S_GZIP: u8 = 0x10;
pub(crate) const OP_DURABLE_S2C_GZIP: u8 = 0x11;

pub(crate) const FLAG_HIGHLIGHTER: u8 = 0x01;

const MAX_POINTS_PER_FRAME: usize = 4096;
const MAX_DELTA_BATCH: usize = 256;
pub(crate) const MAX_NICKNAME_LEN: usize = 32;

/// Normalize an optional user nickname or return `None` to fall back to `Гость #N`.
pub(crate) fn sanitize_nickname(raw: &str) -> Option<String> {
    let replaced: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(MAX_NICKNAME_LEN).collect();
    let trimmed = truncated.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Validate an optional `#RRGGBB` cursor color string into lowercase `#rrggbb`.
pub(crate) fn sanitize_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let bytes = trimmed.as_bytes();
    if bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
    {
        Some(trimmed)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum Tool {
    #[default]
    Brush = 0,
    Highlighter = 1,
    Eraser = 2,
    Selector = 3,
    Shaper = 4,
    Typewriter = 5,
    Laser = 6,
}

impl Tool {
    pub(crate) fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Brush,
            1 => Self::Highlighter,
            2 => Self::Eraser,
            3 => Self::Selector,
            4 => Self::Shaper,
            5 => Self::Typewriter,
            6 => Self::Laser,
            _ => Self::Brush,
        }
    }

    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ActivityMode {
    Select = 0,
    Text = 1,
}

impl ActivityMode {
    pub(crate) fn from_u8(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Select),
            1 => Ok(Self::Text),
            _ => bail!("invalid activity mode: {value}"),
        }
    }

    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WsPeer {
    pub(crate) peer_id: u16,
    pub(crate) client: String,
    pub(crate) name: String,
    pub(crate) color: String,
    #[serde(default)]
    pub(crate) tool: u8,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum ServerControl {
    Welcome {
        #[allow(dead_code)]
        peer_id: u16,
        revision: u64,
        #[serde(default)]
        resync: bool,
        #[serde(default)]
        peers: Vec<WsPeer>,
        #[serde(default)]
        events: Vec<ExchangeEvent>,
        #[serde(default)]
        chat: Vec<Value>,
        #[serde(default)]
        chats: Vec<Value>,
    },
    Peers {
        #[serde(default)]
        peers: Vec<WsPeer>,
    },
    Ack {
        seq: u64,
        revision: u64,
        #[serde(default)]
        events: Vec<ExchangeEvent>,
    },
    Durable {
        revision: u64,
        #[serde(default)]
        events: Vec<ExchangeEvent>,
    },
    Error {
        #[serde(default)]
        seq: Option<u64>,
        status: u16,
        #[serde(default)]
        message: String,
    },
    Pong,
    #[serde(rename = "chat_message")]
    ChatMessage {
        #[serde(default)]
        thread_id: Option<String>,
        message: Value,
    },
    #[serde(rename = "chat_cleared")]
    ChatCleared {
        #[serde(default)]
        thread_id: Option<String>,
    },
    #[serde(rename = "chat_thread_created")]
    ChatThreadCreated {
        thread: Value,
    },
    #[serde(rename = "chat_thread_renamed")]
    ChatThreadRenamed {
        thread_id: String,
        title: String,
    },
    #[serde(rename = "chat_thread_deleted")]
    ChatThreadDeleted {
        thread_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum ClientControl {
    #[serde(rename = "chat_append")]
    ChatAppend {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_hash: Option<String>,
        message: Value,
    },
    #[serde(rename = "chat_clear")]
    ChatClear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        owner_key: String,
    },
    #[serde(rename = "chat_thread_create")]
    ChatThreadCreate { thread: Value },
    #[serde(rename = "chat_thread_rename")]
    ChatThreadRename { thread_id: String, title: String },
    #[serde(rename = "chat_thread_delete")]
    ChatThreadDelete {
        thread_id: String,
        owner_key: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LiveFrame {
    Cursor {
        tool: Tool,
        x: f64,
        y: f64,
        width: f32,
    },
    Hide,
    InkBegin {
        flags: u8,
        id: String,
        x: f64,
        y: f64,
        p: u8,
        width: f32,
        rgba: [u8; 4],
    },
    InkPoints {
        id: String,
        deltas: Vec<(i16, i16, u8)>,
    },
    InkAbsPoints {
        id: String,
        points: Vec<(f64, f64, u8)>,
    },
    InkEnd {
        id: String,
    },
    InkCancel {
        id: String,
    },
    Laser {
        points: Vec<[f64; 3]>,
    },
    Activity {
        mode: ActivityMode,
        bounds: Option<[f64; 4]>,
    },
}

#[derive(Debug)]
pub(crate) enum EncodedWsCommit {
    Text(String),
    BinaryGzip(Vec<u8>),
}

#[derive(Serialize)]
struct HelloMessage<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    client: &'a str,
    since: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<&'a str>,
}

#[derive(Serialize)]
struct CommitMessage {
    #[serde(rename = "type")]
    msg_type: &'static str,
    seq: u64,
    since: u64,
    upserts: Arc<BTreeMap<String, Value>>,
    deletes: Arc<Vec<String>>,
}

/// Convert a validated room HTTP(S) URL (`http(s)://host/path/rooms/tok`) to its WS URL (`ws(s)://.../ws`).
pub(crate) fn room_http_to_ws_url(room_url: &str) -> Result<String> {
    let trimmed = room_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("http://") {
        Ok(format!("ws://{rest}/ws"))
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        Ok(format!("wss://{rest}/ws"))
    } else {
        bail!("unsupported room URL scheme for WebSocket");
    }
}

pub(crate) fn encode_hello(
    client: &str,
    since: u64,
    name: Option<&str>,
    color: Option<&str>,
) -> Result<String> {
    serde_json::to_string(&HelloMessage {
        msg_type: "hello",
        client,
        since,
        name,
        color,
    })
    .context("failed to serialize WS hello")
}

pub(crate) fn encode_client_control(control: &ClientControl) -> Result<String> {
    serde_json::to_string(control).context("failed to serialize WS client control")
}

pub(crate) fn encode_commit(
    seq: u64,
    since: u64,
    upserts: Arc<BTreeMap<String, Value>>,
    deletes: Arc<Vec<String>>,
) -> Result<EncodedWsCommit> {
    let raw = serde_json::to_vec(&CommitMessage {
        msg_type: "commit",
        seq,
        since,
        upserts,
        deletes,
    })
    .context("failed to serialize WS commit")?;

    if raw.len() >= GZIP_MIN_BYTES {
        let mut out = Vec::with_capacity(1 + raw.len() / 2);
        out.push(OP_DURABLE_C2S_GZIP);
        let mut encoder = GzEncoder::new(out, Compression::fast());
        encoder.write_all(&raw)?;
        let out = encoder.finish()?;
        Ok(EncodedWsCommit::BinaryGzip(out))
    } else {
        let text = String::from_utf8(raw).context("serialized JSON was not UTF-8")?;
        Ok(EncodedWsCommit::Text(text))
    }
}

pub(crate) fn decode_server_control_text(text: &str) -> Result<ServerControl> {
    if text.len() > MAX_RESPONSE_BYTES {
        bail!("server control text frame exceeds maximum size");
    }
    serde_json::from_str(text).context("invalid server control JSON")
}

pub(crate) fn decode_server_control_gzip(frame: &[u8]) -> Result<ServerControl> {
    let Some((&opcode, compressed)) = frame.split_first() else {
        bail!("empty binary control frame");
    };
    if opcode != OP_DURABLE_S2C_GZIP {
        bail!("unexpected binary control opcode: 0x{opcode:02x}");
    }
    let decoder = GzDecoder::new(compressed);
    let mut raw = Vec::new();
    decoder
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .context("failed to decompress gzip server control frame")?;
    if raw.len() > MAX_RESPONSE_BYTES {
        bail!("decompressed server control frame exceeds maximum size");
    }
    serde_json::from_slice(&raw).context("invalid gzipped server control JSON")
}

#[inline]
pub(crate) fn encode_pressure(pressure: f64) -> u8 {
    if !pressure.is_finite() {
        return 128;
    }
    (pressure.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[inline]
pub(crate) fn decode_pressure(p: u8) -> f64 {
    p as f64 / 255.0
}

#[inline]
pub(crate) fn quantize10(value: f64) -> i64 {
    (value * 10.0).round() as i64
}

pub(crate) fn encode_cursor(tool: Tool, x: f64, y: f64, width: f32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(22);
    buf.push(OP_CURSOR);
    buf.push(tool.as_u8());
    buf.extend_from_slice(&x.to_le_bytes());
    buf.extend_from_slice(&y.to_le_bytes());
    let clean_width = if width.is_finite() && width > 0.0 {
        width.min(1e5)
    } else {
        0.0
    };
    buf.extend_from_slice(&clean_width.to_le_bytes());
    buf
}

pub(crate) fn encode_hide() -> Vec<u8> {
    vec![OP_HIDE]
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_ink_begin(
    flags: u8,
    id: &str,
    x: f64,
    y: f64,
    p: u8,
    width: f32,
    rgba: [u8; 4],
) -> Result<Vec<u8>> {
    let id_bytes = id.as_bytes();
    if id_bytes.is_empty() || id_bytes.len() > u8::MAX as usize {
        bail!("invalid stroke id length: {}", id_bytes.len());
    }
    let mut buf = Vec::with_capacity(28 + id_bytes.len());
    buf.push(OP_INK_BEGIN);
    buf.push(flags);
    buf.push(id_bytes.len() as u8);
    buf.extend_from_slice(id_bytes);
    buf.extend_from_slice(&x.to_le_bytes());
    buf.extend_from_slice(&y.to_le_bytes());
    buf.push(p);
    buf.extend_from_slice(&width.to_le_bytes());
    buf.extend_from_slice(&rgba);
    Ok(buf)
}

pub(crate) fn encode_ink_points(id: &str, deltas: &[(i16, i16, u8)]) -> Result<Vec<u8>> {
    let id_bytes = id.as_bytes();
    if id_bytes.is_empty() || id_bytes.len() > u8::MAX as usize {
        bail!("invalid stroke id length: {}", id_bytes.len());
    }
    if deltas.len() > u16::MAX as usize {
        bail!("too many delta points: {}", deltas.len());
    }
    let mut buf = Vec::with_capacity(4 + id_bytes.len() + deltas.len() * 5);
    buf.push(OP_INK_POINTS);
    buf.push(id_bytes.len() as u8);
    buf.extend_from_slice(id_bytes);
    buf.extend_from_slice(&(deltas.len() as u16).to_le_bytes());
    for &(dx10, dy10, p) in deltas {
        buf.extend_from_slice(&dx10.to_le_bytes());
        buf.extend_from_slice(&dy10.to_le_bytes());
        buf.push(p);
    }
    Ok(buf)
}

pub(crate) fn encode_ink_abs_points(id: &str, points: &[(f64, f64, u8)]) -> Result<Vec<u8>> {
    let id_bytes = id.as_bytes();
    if id_bytes.is_empty() || id_bytes.len() > u8::MAX as usize {
        bail!("invalid stroke id length: {}", id_bytes.len());
    }
    if points.len() > u16::MAX as usize {
        bail!("too many absolute points: {}", points.len());
    }
    let mut buf = Vec::with_capacity(4 + id_bytes.len() + points.len() * 17);
    buf.push(OP_INK_ABS_POINTS);
    buf.push(id_bytes.len() as u8);
    buf.extend_from_slice(id_bytes);
    buf.extend_from_slice(&(points.len() as u16).to_le_bytes());
    for &(x, y, p) in points {
        buf.extend_from_slice(&x.to_le_bytes());
        buf.extend_from_slice(&y.to_le_bytes());
        buf.push(p);
    }
    Ok(buf)
}

pub(crate) fn encode_ink_end(id: &str) -> Result<Vec<u8>> {
    encode_id_only(OP_INK_END, id)
}

pub(crate) fn encode_ink_cancel(id: &str) -> Result<Vec<u8>> {
    encode_id_only(OP_INK_CANCEL, id)
}

fn encode_id_only(opcode: u8, id: &str) -> Result<Vec<u8>> {
    let id_bytes = id.as_bytes();
    if id_bytes.is_empty() || id_bytes.len() > u8::MAX as usize {
        bail!("invalid stroke id length: {}", id_bytes.len());
    }
    let mut buf = Vec::with_capacity(2 + id_bytes.len());
    buf.push(opcode);
    buf.push(id_bytes.len() as u8);
    buf.extend_from_slice(id_bytes);
    Ok(buf)
}

/// Encode laser trail samples into one or more `0x08 LASER` frames.
/// Splits into a new frame automatically if a jump exceeds `i16` delta bounds or batch limit.
pub(crate) fn encode_laser(points: &[[f64; 3]]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut i = 0;
    while i < points.len() {
        let [bx, by, bp] = points[i];
        if !bx.is_finite() || !by.is_finite() {
            i += 1;
            continue;
        }
        let mut last_x10 = quantize10(bx);
        let mut last_y10 = quantize10(by);
        let mut deltas: Vec<(i16, i16, u8)> = Vec::new();
        i += 1;
        while i < points.len() && deltas.len() + 1 < MAX_DELTA_BATCH {
            let [x, y, p] = points[i];
            if !x.is_finite() || !y.is_finite() {
                i += 1;
                continue;
            }
            let qx = quantize10(x);
            let qy = quantize10(y);
            let dx = qx.saturating_sub(last_x10);
            let dy = qy.saturating_sub(last_y10);
            if let (Ok(dx16), Ok(dy16)) = (i16::try_from(dx), i16::try_from(dy)) {
                last_x10 += dx16 as i64;
                last_y10 += dy16 as i64;
                deltas.push((dx16, dy16, encode_pressure(p)));
                i += 1;
            } else {
                break;
            }
        }
        let count = (1 + deltas.len()) as u16;
        let mut buf = Vec::with_capacity(20 + deltas.len() * 5);
        buf.push(OP_LASER);
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&bx.to_le_bytes());
        buf.extend_from_slice(&by.to_le_bytes());
        buf.push(encode_pressure(bp));
        for (dx10, dy10, p) in deltas {
            buf.extend_from_slice(&dx10.to_le_bytes());
            buf.extend_from_slice(&dy10.to_le_bytes());
            buf.push(p);
        }
        frames.push(buf);
    }
    frames
}

pub(crate) fn encode_activity(mode: ActivityMode, bounds: Option<[f64; 4]>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(if bounds.is_some() { 35 } else { 3 });
    buf.push(OP_ACTIVITY);
    buf.push(mode.as_u8());
    match bounds {
        Some([x0, y0, x1, y1]) => {
            buf.push(1);
            buf.extend_from_slice(&x0.to_le_bytes());
            buf.extend_from_slice(&y0.to_le_bytes());
            buf.extend_from_slice(&x1.to_le_bytes());
            buf.extend_from_slice(&y1.to_le_bytes());
        }
        None => {
            buf.push(0);
        }
    }
    buf
}

/// Zero-drift quantized delta encoder for 5-byte `0x04 INK_POINTS` frames,
/// with automatic fallback to `0x05 INK_ABS_POINTS` when a jump exceeds `i16` range.
#[derive(Debug, Clone)]
pub(crate) struct DeltaEncoder {
    id: String,
    last_x10: i64,
    last_y10: i64,
    pending_deltas: Vec<(i16, i16, u8)>,
}

impl DeltaEncoder {
    pub(crate) fn new(id: String, start_x: f64, start_y: f64) -> Self {
        Self {
            id,
            last_x10: quantize10(start_x),
            last_y10: quantize10(start_y),
            pending_deltas: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, x: f64, y: f64, pressure: f64, out_frames: &mut Vec<Vec<u8>>) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let qx = quantize10(x);
        let qy = quantize10(y);
        let dx = qx.saturating_sub(self.last_x10);
        let dy = qy.saturating_sub(self.last_y10);
        let p = encode_pressure(pressure);

        if let (Ok(dx16), Ok(dy16)) = (i16::try_from(dx), i16::try_from(dy)) {
            self.last_x10 += dx16 as i64;
            self.last_y10 += dy16 as i64;
            self.pending_deltas.push((dx16, dy16, p));
            if self.pending_deltas.len() >= MAX_DELTA_BATCH {
                self.flush(out_frames);
            }
        } else {
            self.flush(out_frames);
            if let Ok(frame) = encode_ink_abs_points(&self.id, &[(x, y, p)]) {
                out_frames.push(frame);
            }
            self.last_x10 = qx;
            self.last_y10 = qy;
        }
    }

    pub(crate) fn flush(&mut self, out_frames: &mut Vec<Vec<u8>>) {
        if self.pending_deltas.is_empty() {
            return;
        }
        if let Ok(frame) = encode_ink_points(&self.id, &self.pending_deltas) {
            out_frames.push(frame);
        }
        self.pending_deltas.clear();
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            bail!("truncated binary frame (need {n}, have {})", self.remaining());
        }
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read_exact(2)?.try_into().unwrap()))
    }

    fn read_i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.read_exact(2)?.try_into().unwrap()))
    }

    fn read_f32(&mut self) -> Result<f32> {
        let v = f32::from_le_bytes(self.read_exact(4)?.try_into().unwrap());
        if !v.is_finite() {
            bail!("non-finite f32 in binary frame");
        }
        Ok(v)
    }

    fn read_f64(&mut self) -> Result<f64> {
        let v = f64::from_le_bytes(self.read_exact(8)?.try_into().unwrap());
        if !v.is_finite() {
            bail!("non-finite f64 in binary frame");
        }
        Ok(v)
    }

    fn read_id(&mut self) -> Result<String> {
        let len = self.read_u8()? as usize;
        if len == 0 {
            bail!("empty stroke id in binary frame");
        }
        let raw = self.read_exact(len)?;
        let s = std::str::from_utf8(raw).context("non-UTF-8 stroke id in binary frame")?;
        Ok(s.to_owned())
    }

    fn ensure_eof(&self) -> Result<()> {
        if self.remaining() != 0 {
            bail!("trailing bytes in binary frame: {}", self.remaining());
        }
        Ok(())
    }
}

/// Decode a server-to-client binary live frame: `[opcode: u8][peer_id: u16 LE][payload...]`.
pub(crate) fn decode_s2c_live(frame: &[u8]) -> Result<(u16, LiveFrame)> {
    let mut r = Reader::new(frame);
    let opcode = r.read_u8()?;
    let peer_id = r.read_u16()?;
    let decoded = decode_payload(opcode, &mut r)?;
    Ok((peer_id, decoded))
}

fn decode_payload(opcode: u8, r: &mut Reader<'_>) -> Result<LiveFrame> {
    let frame = match opcode {
        OP_CURSOR => {
            let tool = Tool::from_u8(r.read_u8()?);
            let x = r.read_f64()?;
            let y = r.read_f64()?;
            let width = match r.remaining() {
                0 => 0.0,
                4 => {
                    let w = r.read_f32()?;
                    if !(0.0..=1e5).contains(&w) {
                        bail!("cursor width out of range: {w}");
                    }
                    w
                }
                other => bail!("invalid cursor trailing byte count: {other}"),
            };
            LiveFrame::Cursor { tool, x, y, width }
        }
        OP_HIDE => LiveFrame::Hide,
        OP_INK_BEGIN => {
            let flags = r.read_u8()?;
            let id = r.read_id()?;
            let x = r.read_f64()?;
            let y = r.read_f64()?;
            let p = r.read_u8()?;
            let width = r.read_f32()?;
            let rgba: [u8; 4] = r.read_exact(4)?.try_into().unwrap();
            LiveFrame::InkBegin {
                flags,
                id,
                x,
                y,
                p,
                width,
                rgba,
            }
        }
        OP_INK_POINTS => {
            let id = r.read_id()?;
            let count = r.read_u16()? as usize;
            if count > MAX_POINTS_PER_FRAME {
                bail!("too many ink delta points: {count}");
            }
            if r.remaining() != count * 5 {
                bail!(
                    "ink delta point byte length mismatch: expected {}, got {}",
                    count * 5,
                    r.remaining()
                );
            }
            let mut deltas = Vec::with_capacity(count);
            for _ in 0..count {
                let dx10 = r.read_i16()?;
                let dy10 = r.read_i16()?;
                let p = r.read_u8()?;
                deltas.push((dx10, dy10, p));
            }
            LiveFrame::InkPoints { id, deltas }
        }
        OP_INK_ABS_POINTS => {
            let id = r.read_id()?;
            let count = r.read_u16()? as usize;
            if count > MAX_POINTS_PER_FRAME {
                bail!("too many ink abs points: {count}");
            }
            if r.remaining() != count * 17 {
                bail!(
                    "ink abs point byte length mismatch: expected {}, got {}",
                    count * 17,
                    r.remaining()
                );
            }
            let mut points = Vec::with_capacity(count);
            for _ in 0..count {
                let x = r.read_f64()?;
                let y = r.read_f64()?;
                let p = r.read_u8()?;
                points.push((x, y, p));
            }
            LiveFrame::InkAbsPoints { id, points }
        }
        OP_INK_END => {
            let id = r.read_id()?;
            LiveFrame::InkEnd { id }
        }
        OP_INK_CANCEL => {
            let id = r.read_id()?;
            LiveFrame::InkCancel { id }
        }
        OP_LASER => {
            let count = r.read_u16()? as usize;
            if count == 0 || count > MAX_POINTS_PER_FRAME {
                bail!("invalid laser point count: {count}");
            }
            let expected = 17 + (count - 1) * 5;
            if r.remaining() != expected {
                bail!(
                    "laser byte length mismatch: expected {expected}, got {}",
                    r.remaining()
                );
            }
            let bx = r.read_f64()?;
            let by = r.read_f64()?;
            let bp = r.read_u8()?;
            let mut cur_x10 = quantize10(bx);
            let mut cur_y10 = quantize10(by);
            let mut points = Vec::with_capacity(count);
            points.push([bx, by, decode_pressure(bp)]);
            for _ in 1..count {
                let dx10 = r.read_i16()?;
                let dy10 = r.read_i16()?;
                let p = r.read_u8()?;
                cur_x10 = cur_x10.saturating_add(dx10 as i64);
                cur_y10 = cur_y10.saturating_add(dy10 as i64);
                points.push([
                    cur_x10 as f64 / 10.0,
                    cur_y10 as f64 / 10.0,
                    decode_pressure(p),
                ]);
            }
            LiveFrame::Laser { points }
        }
        OP_ACTIVITY => {
            let mode = ActivityMode::from_u8(r.read_u8()?)?;
            let has_bounds = r.read_u8()?;
            let bounds = match has_bounds {
                0 => None,
                1 => {
                    let x0 = r.read_f64()?;
                    let y0 = r.read_f64()?;
                    let x1 = r.read_f64()?;
                    let y1 = r.read_f64()?;
                    Some([x0, y0, x1, y1])
                }
                _ => bail!("invalid activity has_bounds flag: {has_bounds}"),
            };
            LiveFrame::Activity { mode, bounds }
        }
        other => bail!("unknown live frame opcode: 0x{other:02x}"),
    };
    r.ensure_eof()?;
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wrap a C->S binary frame as an S->C frame by inserting `peer_id` right after opcode.
    fn as_s2c(c2s: &[u8], peer_id: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(c2s.len() + 2);
        out.push(c2s[0]);
        out.extend_from_slice(&peer_id.to_le_bytes());
        out.extend_from_slice(&c2s[1..]);
        out
    }

    #[test]
    fn http_to_ws_url_conversion() {
        assert_eq!(
            room_http_to_ws_url("http://127.0.0.1:8787/rooms/abc123").unwrap(),
            "ws://127.0.0.1:8787/rooms/abc123/ws"
        );
        assert_eq!(
            room_http_to_ws_url("https://example.org/rnote/rooms/tok/").unwrap(),
            "wss://example.org/rnote/rooms/tok/ws"
        );
        assert!(room_http_to_ws_url("ftp://example.org/rooms/tok").is_err());
    }

    #[test]
    fn roundtrip_all_live_opcodes() {
        let peer = 42u16;

        // 0x01 CURSOR (new 21B payload = 22B C->S frame)
        let c2s = encode_cursor(Tool::Eraser, 123.5, -456.25, 24.5);
        assert_eq!(c2s.len(), 22);
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s, peer)).unwrap(),
            (
                peer,
                LiveFrame::Cursor {
                    tool: Tool::Eraser,
                    x: 123.5,
                    y: -456.25,
                    width: 24.5,
                }
            )
        );

        // 0x01 CURSOR (legacy 17B payload = 18B C->S frame -> width = 0.0)
        let mut legacy_c2s = Vec::with_capacity(18);
        legacy_c2s.push(OP_CURSOR);
        legacy_c2s.push(Tool::Highlighter.as_u8());
        legacy_c2s.extend_from_slice(&12.5f64.to_le_bytes());
        legacy_c2s.extend_from_slice(&(-44.25f64).to_le_bytes());
        assert_eq!(
            decode_s2c_live(&as_s2c(&legacy_c2s, peer)).unwrap(),
            (
                peer,
                LiveFrame::Cursor {
                    tool: Tool::Highlighter,
                    x: 12.5,
                    y: -44.25,
                    width: 0.0,
                }
            )
        );

        // 0x02 HIDE
        let c2s = encode_hide();
        assert_eq!(c2s, vec![OP_HIDE]);
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s, peer)).unwrap(),
            (peer, LiveFrame::Hide)
        );

        // 0x03 INK_BEGIN
        let c2s =
            encode_ink_begin(FLAG_HIGHLIGHTER, "stroke-1", 10.25, 20.5, 200, 6.5, [255, 220, 0, 110])
                .unwrap();
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s, peer)).unwrap(),
            (
                peer,
                LiveFrame::InkBegin {
                    flags: FLAG_HIGHLIGHTER,
                    id: "stroke-1".into(),
                    x: 10.25,
                    y: 20.5,
                    p: 200,
                    width: 6.5,
                    rgba: [255, 220, 0, 110],
                }
            )
        );

        // 0x04 INK_POINTS (5 bytes/point)
        let deltas = vec![(10, -5, 128), (32767, -32768, 255)];
        let c2s = encode_ink_points("s", &deltas).unwrap();
        assert_eq!(c2s.len(), 1 + 1 + 1 + 2 + 2 * 5);
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s, peer)).unwrap(),
            (
                peer,
                LiveFrame::InkPoints {
                    id: "s".into(),
                    deltas,
                }
            )
        );

        // 0x05 INK_ABS_POINTS
        let abs = vec![(10000.5, -20000.25, 99)];
        let c2s = encode_ink_abs_points("s", &abs).unwrap();
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s, peer)).unwrap(),
            (
                peer,
                LiveFrame::InkAbsPoints {
                    id: "s".into(),
                    points: abs,
                }
            )
        );

        // 0x06 INK_END & 0x07 INK_CANCEL
        assert_eq!(
            decode_s2c_live(&as_s2c(&encode_ink_end("s1").unwrap(), peer)).unwrap(),
            (peer, LiveFrame::InkEnd { id: "s1".into() })
        );
        assert_eq!(
            decode_s2c_live(&as_s2c(&encode_ink_cancel("s2").unwrap(), peer)).unwrap(),
            (peer, LiveFrame::InkCancel { id: "s2".into() })
        );

        // 0x08 LASER
        let laser_pts = vec![[10.0, 20.0, 1.0], [12.3, 18.7, 0.5], [15.0, 25.4, 0.0]];
        let frames = encode_laser(&laser_pts);
        assert_eq!(frames.len(), 1);
        let (_, decoded) = decode_s2c_live(&as_s2c(&frames[0], peer)).unwrap();
        let LiveFrame::Laser { points } = decoded else {
            panic!("expected laser frame");
        };
        assert_eq!(points.len(), 3);
        for (orig, got) in laser_pts.iter().zip(points.iter()) {
            assert!((orig[0] - got[0]).abs() <= 0.051);
            assert!((orig[1] - got[1]).abs() <= 0.051);
            assert!((orig[2] - got[2]).abs() <= 1.0 / 255.0 + 1e-6);
        }

        // 0x09 ACTIVITY (with & without bounds)
        let c2s_none = encode_activity(ActivityMode::Select, None);
        assert_eq!(c2s_none, vec![OP_ACTIVITY, 0, 0]);
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s_none, peer)).unwrap(),
            (
                peer,
                LiveFrame::Activity {
                    mode: ActivityMode::Select,
                    bounds: None,
                }
            )
        );
        let bounds = [1.0, 2.0, 30.5, 40.25];
        let c2s_some = encode_activity(ActivityMode::Text, Some(bounds));
        assert_eq!(c2s_some.len(), 35);
        assert_eq!(
            decode_s2c_live(&as_s2c(&c2s_some, peer)).unwrap(),
            (
                peer,
                LiveFrame::Activity {
                    mode: ActivityMode::Text,
                    bounds: Some(bounds),
                }
            )
        );
    }

    #[test]
    fn delta_encoder_zero_drift_over_1000_points() {
        let start_x = 12.3456;
        let start_y = -98.7654;
        let mut enc = DeltaEncoder::new("stroke-drift".into(), start_x, start_y);
        let mut frames = Vec::new();
        let mut expected = Vec::new();

        for i in 1..=1000 {
            // Non-tenth irrational-like increments that would drift badly if truncated naively.
            let x = start_x + (i as f64) * 0.333_333_3;
            let y = start_y + (i as f64) * 0.142_857_1;
            let p = ((i % 100) as f64) / 100.0;
            expected.push((x, y));
            enc.push(x, y, p, &mut frames);
        }
        enc.flush(&mut frames);
        assert!(!frames.is_empty());

        let mut cur_x10 = quantize10(start_x);
        let mut cur_y10 = quantize10(start_y);
        let mut decoded = Vec::new();
        for f in &frames {
            assert_eq!(f[0], OP_INK_POINTS);
            let (_, LiveFrame::InkPoints { deltas, .. }) =
                decode_s2c_live(&as_s2c(f, 1)).unwrap()
            else {
                panic!("expected ink points");
            };
            for (dx10, dy10, _) in deltas {
                cur_x10 += dx10 as i64;
                cur_y10 += dy10 as i64;
                decoded.push((cur_x10 as f64 / 10.0, cur_y10 as f64 / 10.0));
            }
        }
        assert_eq!(decoded.len(), expected.len());
        for (idx, ((ex, ey), (gx, gy))) in expected.iter().zip(decoded.iter()).enumerate() {
            assert!(
                (ex - gx).abs() <= 0.050_001 && (ey - gy).abs() <= 0.050_001,
                "drift at point {idx}: expected ({ex}, {ey}), got ({gx}, {gy})"
            );
        }
    }

    #[test]
    fn delta_encoder_large_jump_falls_back_to_abs_points() {
        let mut enc = DeltaEncoder::new("jump".into(), 0.0, 0.0);
        let mut frames = Vec::new();
        enc.push(1.0, 2.0, 0.5, &mut frames);
        // Jump > 3276.7 doc units overflows i16 * 0.1 -> must flush delta and emit 0x05 ABS!
        enc.push(5000.5, -6000.25, 0.75, &mut frames);
        enc.push(5002.0, -5999.0, 0.8, &mut frames);
        enc.flush(&mut frames);

        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0][0], OP_INK_POINTS);
        assert_eq!(frames[1][0], OP_INK_ABS_POINTS);
        assert_eq!(frames[2][0], OP_INK_POINTS);

        let (_, LiveFrame::InkAbsPoints { points, .. }) =
            decode_s2c_live(&as_s2c(&frames[1], 7)).unwrap()
        else {
            panic!("expected abs frame");
        };
        assert_eq!(points, vec![(5000.5, -6000.25, encode_pressure(0.75))]);

        // Subsequent delta must be relative to the jumped point, keeping <= 0.05 error.
        let (_, LiveFrame::InkPoints { deltas, .. }) =
            decode_s2c_live(&as_s2c(&frames[2], 7)).unwrap()
        else {
            panic!("expected trailing delta frame");
        };
        assert_eq!(deltas.len(), 1);
        let x_after = (quantize10(5000.5) + deltas[0].0 as i64) as f64 / 10.0;
        let y_after = (quantize10(-6000.25) + deltas[0].1 as i64) as f64 / 10.0;
        assert!((x_after - 5002.0).abs() <= 0.051);
        assert!((y_after - (-5999.0)).abs() <= 0.051);
    }

    #[test]
    fn durable_commit_and_server_control_gzip_roundtrip() {
        // Small commit -> Text JSON
        let small = encode_commit(1, 0, Arc::new(BTreeMap::new()), Arc::new(vec![])).unwrap();
        let EncodedWsCommit::Text(text) = small else {
            panic!("small commit should be Text JSON");
        };
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["type"], "commit");
        assert_eq!(parsed["seq"], 1);
        assert_eq!(parsed["since"], 0);

        // Large commit (>= 4096 bytes) -> Binary [0x10][gzip(json)]
        let mut upserts = BTreeMap::new();
        upserts.insert("big".into(), Value::String("x".repeat(8192)));
        let large = encode_commit(2, 1, Arc::new(upserts), Arc::new(vec!["old".into()])).unwrap();
        let EncodedWsCommit::BinaryGzip(bytes) = large else {
            panic!("large commit should be BinaryGzip");
        };
        assert_eq!(bytes[0], OP_DURABLE_C2S_GZIP);
        let mut dec = GzDecoder::new(&bytes[1..]);
        let mut raw = String::new();
        dec.read_to_string(&mut raw).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["type"], "commit");
        assert_eq!(parsed["seq"], 2);
        assert_eq!(parsed["deletes"], serde_json::json!(["old"]));

        // S->C Text JSON controls (welcome, pong, error)
        let welcome = decode_server_control_text(
            r##"{"type":"welcome","peer_id":3,"revision":7,"resync":false,"peers":[{"peer_id":3,"client":"c1","name":"Гость #1","color":"#123456","tool":2}],"events":[]}"##,
        )
        .unwrap();
        assert!(matches!(
            welcome,
            ServerControl::Welcome {
                peer_id: 3,
                revision: 7,
                resync: false,
                ..
            }
        ));
        assert!(matches!(
            decode_server_control_text(r#"{"type":"pong"}"#).unwrap(),
            ServerControl::Pong
        ));

        // S->C Binary [0x11][gzip(json)]
        let payload = br#"{"type":"durable","revision":9,"events":[{"client":"c2","upserts":{},"deletes":["d1"]}]}"#;
        let mut gz = Vec::new();
        gz.push(OP_DURABLE_S2C_GZIP);
        let mut enc = GzEncoder::new(gz, Compression::fast());
        enc.write_all(payload).unwrap();
        let gz = enc.finish().unwrap();
        let ctrl = decode_server_control_gzip(&gz).unwrap();
        match ctrl {
            ServerControl::Durable { revision, events } => {
                assert_eq!(revision, 9);
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].deletes, vec!["d1"]);
            }
            _ => panic!("expected Durable"),
        }
    }

    #[test]
    fn malformed_binary_frames_are_rejected() {
        // Empty / too short
        assert!(decode_s2c_live(&[]).is_err());
        assert!(decode_s2c_live(&[OP_HIDE]).is_err());
        // Trailing bytes on HIDE
        assert!(decode_s2c_live(&[OP_HIDE, 1, 0, 0xFF]).is_err());
        // Unknown opcode
        assert!(decode_s2c_live(&[0x7F, 1, 0]).is_err());
        // Non-finite f64 in CURSOR
        let mut bad_cursor = vec![OP_CURSOR, 1, 0, 0];
        bad_cursor.extend_from_slice(&f64::NAN.to_le_bytes());
        bad_cursor.extend_from_slice(&0.0f64.to_le_bytes());
        assert!(decode_s2c_live(&bad_cursor).is_err());
        // Invalid width / trailing bytes in CURSOR
        for bad_w in [-1.0f32, f32::NAN, f32::INFINITY, 1e6] {
            let mut f = vec![OP_CURSOR, 1, 0, Tool::Eraser.as_u8()];
            f.extend_from_slice(&0.0f64.to_le_bytes());
            f.extend_from_slice(&0.0f64.to_le_bytes());
            f.extend_from_slice(&bad_w.to_le_bytes());
            assert!(decode_s2c_live(&f).is_err());
        }
        let mut bad_len_cursor = vec![OP_CURSOR, 1, 0, Tool::Brush.as_u8()];
        bad_len_cursor.extend_from_slice(&0.0f64.to_le_bytes());
        bad_len_cursor.extend_from_slice(&0.0f64.to_le_bytes());
        bad_len_cursor.extend_from_slice(&[0u8, 0u8]);
        assert!(decode_s2c_live(&bad_len_cursor).is_err());
        // Empty stroke id
        assert!(decode_s2c_live(&[OP_INK_END, 1, 0, 0]).is_err());
        // Zero laser count
        assert!(decode_s2c_live(&[OP_LASER, 1, 0, 0, 0]).is_err());
        // Invalid activity mode / has_bounds
        assert!(decode_s2c_live(&[OP_ACTIVITY, 1, 0, 2, 0]).is_err());
        assert!(decode_s2c_live(&[OP_ACTIVITY, 1, 0, 0, 2]).is_err());
        // Wrong gzip opcode
        assert!(decode_server_control_gzip(&[OP_DURABLE_C2S_GZIP, 1, 2]).is_err());
        // Corrupt gzip body
        assert!(decode_server_control_gzip(&[OP_DURABLE_S2C_GZIP, 0xDE, 0xAD]).is_err());
    }

    #[test]
    fn chat_control_frames_roundtrip() {
        let sample_msg = serde_json::json!({
            "id": "msg-1",
            "author": "Alice",
            "color": "#3584e4",
            "text": "Привет!",
        });
        let sample_thread = serde_json::json!({
            "id": "thread-1",
            "title": "Физика",
            "created_at": 100,
            "updated_at": 200,
            "messages": [sample_msg.clone()],
        });

        // Client -> Server chat_append (with & without thread metadata & owner_hash)
        let append = ClientControl::ChatAppend {
            thread_id: Some("thread-1".to_owned()),
            thread_title: Some("Физика".to_owned()),
            owner_hash: Some("sha256-deadbeef".to_owned()),
            message: sample_msg.clone(),
        };
        let encoded_append = encode_client_control(&append).unwrap();
        let append_json: Value = serde_json::from_str(&encoded_append).unwrap();
        assert_eq!(append_json["type"], "chat_append");
        assert_eq!(append_json["thread_id"], "thread-1");
        assert_eq!(append_json["thread_title"], "Физика");
        assert_eq!(append_json["owner_hash"], "sha256-deadbeef");
        assert_eq!(append_json["message"], sample_msg);
        assert_eq!(
            serde_json::from_str::<ClientControl>(&encoded_append).unwrap(),
            append
        );

        let append_legacy = ClientControl::ChatAppend {
            thread_id: None,
            thread_title: None,
            owner_hash: None,
            message: sample_msg.clone(),
        };
        let encoded_append_legacy = encode_client_control(&append_legacy).unwrap();
        let append_legacy_json: Value = serde_json::from_str(&encoded_append_legacy).unwrap();
        assert!(append_legacy_json.get("thread_id").is_none());
        assert!(append_legacy_json.get("thread_title").is_none());
        assert!(append_legacy_json.get("owner_hash").is_none());
        assert_eq!(
            serde_json::from_str::<ClientControl>(&encoded_append_legacy).unwrap(),
            append_legacy
        );

        // Client -> Server chat_clear
        let clear = ClientControl::ChatClear {
            thread_id: Some("thread-1".to_owned()),
            owner_key: "owner-xyz".to_owned(),
        };
        let encoded_clear = encode_client_control(&clear).unwrap();
        let clear_json: Value = serde_json::from_str(&encoded_clear).unwrap();
        assert_eq!(clear_json["type"], "chat_clear");
        assert_eq!(clear_json["thread_id"], "thread-1");
        assert_eq!(clear_json["owner_key"], "owner-xyz");
        assert_eq!(
            serde_json::from_str::<ClientControl>(&encoded_clear).unwrap(),
            clear
        );

        let clear_all = ClientControl::ChatClear {
            thread_id: None,
            owner_key: "owner-xyz".to_owned(),
        };
        let encoded_clear_all = encode_client_control(&clear_all).unwrap();
        let clear_all_json: Value = serde_json::from_str(&encoded_clear_all).unwrap();
        assert!(clear_all_json.get("thread_id").is_none());
        assert_eq!(
            serde_json::from_str::<ClientControl>(&encoded_clear_all).unwrap(),
            clear_all
        );

        // Client -> Server chat thread frames
        for frame in [
            ClientControl::ChatThreadCreate {
                thread: sample_thread.clone(),
            },
            ClientControl::ChatThreadRename {
                thread_id: "thread-1".to_owned(),
                title: "Новое название".to_owned(),
            },
            ClientControl::ChatThreadDelete {
                thread_id: "thread-1".to_owned(),
                owner_key: "owner-xyz".to_owned(),
            },
        ] {
            let encoded = encode_client_control(&frame).unwrap();
            assert_eq!(
                serde_json::from_str::<ClientControl>(&encoded).unwrap(),
                frame
            );
        }

        // Server -> Client Welcome with chat & chats snapshots
        let welcome_json = serde_json::json!({
            "type": "welcome",
            "peer_id": 1,
            "revision": 4,
            "resync": false,
            "peers": [],
            "events": [],
            "chat": [sample_msg],
            "chats": [sample_thread],
        })
        .to_string();
        match decode_server_control_text(&welcome_json).unwrap() {
            ServerControl::Welcome { chat, chats, .. } => {
                assert_eq!(chat, vec![sample_msg.clone()]);
                assert_eq!(chats, vec![sample_thread.clone()]);
            }
            _ => panic!("expected Welcome"),
        }

        // Legacy Welcome without chat or chats defaults to empty vecs
        let legacy_welcome = r#"{"type":"welcome","peer_id":1,"revision":0}"#;
        match decode_server_control_text(legacy_welcome).unwrap() {
            ServerControl::Welcome { chat, chats, .. } => {
                assert!(chat.is_empty());
                assert!(chats.is_empty());
            }
            _ => panic!("expected Welcome"),
        }

        // Server -> Client chat_message (with & without thread_id)
        let msg_frame = serde_json::json!({
            "type": "chat_message",
            "thread_id": "thread-1",
            "message": sample_msg,
        })
        .to_string();
        match decode_server_control_text(&msg_frame).unwrap() {
            ServerControl::ChatMessage { thread_id, message } => {
                assert_eq!(thread_id.as_deref(), Some("thread-1"));
                assert_eq!(message, sample_msg);
            }
            _ => panic!("expected ChatMessage"),
        }

        let legacy_msg_frame = serde_json::json!({
            "type": "chat_message",
            "message": sample_msg,
        })
        .to_string();
        match decode_server_control_text(&legacy_msg_frame).unwrap() {
            ServerControl::ChatMessage { thread_id, message } => {
                assert_eq!(thread_id, None);
                assert_eq!(message, sample_msg);
            }
            _ => panic!("expected ChatMessage"),
        }

        // Server -> Client chat_cleared (with & without thread_id)
        match decode_server_control_text(r#"{"type":"chat_cleared"}"#).unwrap() {
            ServerControl::ChatCleared { thread_id } => assert_eq!(thread_id, None),
            _ => panic!("expected ChatCleared"),
        }
        match decode_server_control_text(r#"{"type":"chat_cleared","thread_id":"thread-1"}"#)
            .unwrap()
        {
            ServerControl::ChatCleared { thread_id } => {
                assert_eq!(thread_id.as_deref(), Some("thread-1"));
            }
            _ => panic!("expected ChatCleared"),
        }

        // Server -> Client thread lifecycle frames
        let created_frame = serde_json::json!({
            "type": "chat_thread_created",
            "thread": sample_thread,
        })
        .to_string();
        match decode_server_control_text(&created_frame).unwrap() {
            ServerControl::ChatThreadCreated { thread } => assert_eq!(thread, sample_thread),
            _ => panic!("expected ChatThreadCreated"),
        }
        match decode_server_control_text(
            r#"{"type":"chat_thread_renamed","thread_id":"thread-1","title":"Алгебра"}"#,
        )
        .unwrap()
        {
            ServerControl::ChatThreadRenamed { thread_id, title } => {
                assert_eq!(thread_id, "thread-1");
                assert_eq!(title, "Алгебра");
            }
            _ => panic!("expected ChatThreadRenamed"),
        }
        match decode_server_control_text(
            r#"{"type":"chat_thread_deleted","thread_id":"thread-1"}"#,
        )
        .unwrap()
        {
            ServerControl::ChatThreadDeleted { thread_id } => assert_eq!(thread_id, "thread-1"),
            _ => panic!("expected ChatThreadDeleted"),
        }
    }
}
