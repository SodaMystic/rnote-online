//! Session-only input and overlays. Coordinates on the wire are always document coordinates.
mod checkpoint;
mod cursor;
mod input;
mod render;
#[cfg(test)]
mod tests;
pub(crate) use input::{
    blur, brush_sample, hide, interrupt_brush, laser_key, laser_owns_pointer, pointer,
};
pub(crate) use render::{draw, tick};

use super::{
    CollaborationState, EncodedBody, RnAppWindow, RnCanvas, request_limited,
    ws_client::WsHandle,
    ws_proto::{
        ActivityMode, FLAG_HIGHLIGHTER, LiveFrame, Tool, WsPeer, decode_pressure, encode_activity,
        encode_cursor, encode_hide, encode_ink_cancel, encode_ink_end, encode_laser, quantize10,
    },
};
use checkpoint::ActiveBrush;
use gtk4::{gdk, glib, prelude::*, subclass::prelude::*};
use rnote_engine::{pens::PenStyle, store::StrokeKey};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

type Point = [f64; 3];
type Bounds = [f64; 4];
const LASER_LIFE: Duration = Duration::from_millis(1800);
const STALE: Duration = Duration::from_secs(10);
const MAX_POINTS: usize = 4096;
const MAX_WS_PENDING_FRAMES: usize = 64;
const MAX_WS_LASER_BATCH: usize = 256;

#[derive(Debug, Clone, PartialEq)]
struct Peer {
    client: String,
    name: String,
    color: String,
    rgba: [f64; 4],
    tool: Tool,
}

#[derive(Debug, Deserialize)]
struct HttpPeer {
    client: String,
    name: String,
    color: String,
}

impl From<HttpPeer> for Peer {
    fn from(p: HttpPeer) -> Self {
        let rgba = parse_rgba(&p.color);
        Self {
            client: p.client,
            name: p.name,
            color: p.color,
            rgba,
            tool: Tool::Brush,
        }
    }
}

impl From<WsPeer> for Peer {
    fn from(p: WsPeer) -> Self {
        let rgba = parse_rgba(&p.color);
        Self {
            client: p.client,
            name: p.name,
            color: p.color,
            rgba,
            tool: Tool::from_u8(p.tool),
        }
    }
}

fn parse_hex_rgba(color: &str) -> Option<[f64; 4]> {
    let hex = color.strip_prefix('#')?;
    if !hex.is_ascii() {
        return None;
    }
    let parse_byte = |s: &str| u8::from_str_radix(s, 16).ok();
    match hex.len() {
        6 => {
            if let (Some(r), Some(g), Some(b)) = (
                parse_byte(&hex[0..2]),
                parse_byte(&hex[2..4]),
                parse_byte(&hex[4..6]),
            ) {
                return Some([r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, 1.0]);
            }
        }
        8 => {
            if let (Some(r), Some(g), Some(b), Some(a)) = (
                parse_byte(&hex[0..2]),
                parse_byte(&hex[2..4]),
                parse_byte(&hex[4..6]),
                parse_byte(&hex[6..8]),
            ) {
                return Some([
                    r as f64 / 255.0,
                    g as f64 / 255.0,
                    b as f64 / 255.0,
                    a as f64 / 255.0,
                ]);
            }
        }
        3 => {
            let nibble = |s: &str| u8::from_str_radix(s, 16).ok().map(|v| v * 17);
            if let (Some(r), Some(g), Some(b)) = (
                nibble(&hex[0..1]),
                nibble(&hex[1..2]),
                nibble(&hex[2..3]),
            ) {
                return Some([r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, 1.0]);
            }
        }
        _ => {}
    }
    None
}

pub(super) fn parse_rgba(color: &str) -> [f64; 4] {
    if let Some(rgba) = parse_hex_rgba(color) {
        return rgba;
    }
    if let Ok(c) = gdk::RGBA::parse(color) {
        return [
            c.red() as f64,
            c.green() as f64,
            c.blue() as f64,
            c.alpha() as f64,
        ];
    }
    [0.0, 0.0, 0.0, 1.0]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Text,
    Select,
}

impl From<ActivityMode> for Mode {
    fn from(mode: ActivityMode) -> Self {
        match mode {
            ActivityMode::Select => Self::Select,
            ActivityMode::Text => Self::Text,
        }
    }
}

impl From<Mode> for ActivityMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Select => Self::Select,
            Mode::Text => Self::Text,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Event {
    Cursor {
        x: f64,
        y: f64,
    },
    Hide,
    Begin {
        id: String,
        x: f64,
        y: f64,
        p: f64,
        width: f64,
        color: String,
    },
    Append {
        id: String,
        points: Vec<Point>,
    },
    End {
        id: String,
    },
    Cancel {
        id: String,
    },
    Laser {
        points: Vec<Point>,
    },
    Activity {
        bounds: Option<Bounds>,
        mode: Mode,
    },
    Leave,
}

#[derive(Deserialize)]
struct Incoming {
    client: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Deserialize)]
struct Reply {
    cursor: u64,
    reset: bool,
    events: Vec<Incoming>,
    peers: Vec<HttpPeer>,
}

#[derive(Serialize)]
struct Poll<'a> {
    client: &'a str,
    seq: u64,
    since: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<&'a str>,
    events: Vec<Event>,
}

#[derive(Debug)]
struct Preview {
    points: Vec<Point>,
    bounds: [f64; 4],
    last_x10: i64,
    last_y10: i64,
    width: f64,
    rgba: [f64; 4],
    highlighter: bool,
    updated: Instant,
}

impl Preview {
    #[inline]
    fn extend_bounds(&mut self, x: f64, y: f64) {
        self.bounds[0] = self.bounds[0].min(x);
        self.bounds[1] = self.bounds[1].min(y);
        self.bounds[2] = self.bounds[2].max(x);
        self.bounds[3] = self.bounds[3].max(y);
    }
}

#[derive(Debug, Default)]
struct Overlay {
    cursor: Option<cursor::Cursor>,
    previews: BTreeMap<String, Preview>,
    activity: Option<(Mode, Bounds, Instant)>,
    laser: VecDeque<(Point, Instant)>,
}

#[derive(Debug, Default)]
pub(super) struct Live {
    client: String,
    ws_mode: bool,
    ws_tx: Option<WsHandle>,
    durable_wakeup: Option<smol::channel::Sender<()>>,
    live_wakeup: Option<smol::channel::Sender<()>>,
    store_dirty: bool,
    last_tool_check: Option<Instant>,
    reconnecting: bool,
    peers: Vec<Peer>,
    peer_id_map: BTreeMap<u16, String>,
    overlays: BTreeMap<String, Overlay>,
    pending: VecDeque<Event>,
    ws_pending_frames: VecDeque<Vec<u8>>,
    ws_laser_batch: Vec<Point>,
    cursor: Option<Point>,
    cursor_dirty: bool,
    local_tool: Tool,
    local_tool_width: f32,
    brush: Option<ActiveBrush>,
    activity: Option<(Mode, Bounds)>,
    laser_held: bool,
    laser_drag: bool,
    local_laser: VecDeque<(Point, Instant)>,
}

pub(crate) fn peer_cursors(canvas: &RnCanvas) -> Vec<(p2d::math::Vector2, [f64; 4], f64)> {
    let slot = canvas.imp().online_session.borrow();
    let Some(live) = slot.as_ref().map(|s| &s.live) else {
        return Vec::new();
    };
    let now = Instant::now();
    let mut out = Vec::new();
    for peer in &live.peers {
        if peer.client == live.client {
            continue;
        }
        if let Some(([x, y], alpha)) = live
            .overlays
            .get(&peer.client)
            .and_then(|overlay| overlay.cursor.as_ref())
            .and_then(|cursor| cursor.sample(now))
        {
            out.push((p2d::math::Vector2::new(x, y), peer.rgba, alpha));
        }
    }
    out
}

pub(crate) fn roster(canvas: &RnCanvas) -> Option<(String, String)> {
    let slot = canvas.imp().online_session.borrow();
    let session = slot.as_ref()?;
    let live = &session.live;
    let mut tooltip = vec!["Удерживайте L над холстом для лазерной указки".to_owned()];
    for peer in &live.peers {
        let name = glib::markup_escape_text(&peer.name);
        let color = if gdk::RGBA::parse(&peer.color).is_ok() {
            glib::markup_escape_text(&peer.color).to_string()
        } else {
            "#808080".into()
        };
        let me = if peer.client == live.client {
            " (вы)"
        } else {
            ""
        };
        tooltip.push(format!("<span foreground=\"{color}\">●</span> {name}{me}"));
    }
    let label = session.room_name.as_deref().unwrap_or("Онлайн-комната");
    let title = if live.reconnecting {
        format!("{label} · Переподключение…")
    } else if live.peers.is_empty() {
        format!("{label} · Подключение…")
    } else {
        format!("{label} · Участники: {}", live.peers.len())
    };
    Some((title, tooltip.join("\n")))
}

pub(super) fn refresh_title(canvas: &RnCanvas) {
    if let Some(window) = canvas.root().and_downcast::<RnAppWindow>()
        && window.active_tab_canvas().as_ref() == Some(canvas)
    {
        window.refresh_titles(canvas);
    }
}

/// Legacy HTTP `/live` polling loop — started ONLY when WS handshake reports `FallbackToHttp`.
pub(super) fn start_http_fallback(
    canvas: &RnCanvas,
    url: &str,
    client: String,
    nickname: Option<String>,
    cursor_color: Option<String>,
    running: Rc<Cell<bool>>,
) {
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        session.live.switch_to_http_fallback();
        session.live.client = client.clone();
    }
    let weak = canvas.downgrade();
    let url = format!("{url}/live");
    glib::spawn_future_local(async move {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(3))
            .redirects(0)
            .build();
        let mut since = 0;
        let mut seq = 0;
        let mut last_activity = Instant::now();
        let mut heartbeat = Instant::now();
        let mut backoff = Duration::from_millis(200);
        while running.get() {
            let started = Instant::now();
            let events = {
                let Some(canvas) = weak.upgrade() else { break };
                let mut slot = canvas.imp().online_session.borrow_mut();
                let Some(session) = slot.as_mut() else { break };
                let refresh = heartbeat.elapsed() >= Duration::from_secs(2);
                if refresh {
                    heartbeat = started;
                }
                let events = session.live.batch(&canvas, refresh);
                if !events.is_empty() && !refresh {
                    last_activity = started;
                }
                events
            };
            seq += 1;
            let result = exchange(
                &agent,
                &url,
                Poll {
                    client: &client,
                    seq,
                    since,
                    name: nickname.as_deref(),
                    color: cursor_color.as_deref(),
                    events,
                },
            )
            .await;
            if !running.get() {
                break;
            }
            let delay = {
                let Some(canvas) = weak.upgrade() else { break };
                let mut slot = canvas.imp().online_session.borrow_mut();
                let Some(session) = slot.as_mut() else { break };
                let live = &mut session.live;
                let (header, redraw, delay) = match result {
                    Ok(reply) => {
                        since = reply.cursor;
                        let reconnected = std::mem::take(&mut live.reconnecting);
                        let (changed, redraw, moved) =
                            live.receive(reply, &client, &session.state.borrow());
                        if moved {
                            last_activity = started;
                        }
                        backoff = Duration::from_millis(200);
                        let interval = if last_activity.elapsed() < Duration::from_secs(3) {
                            40
                        } else {
                            250
                        };
                        (
                            reconnected || changed,
                            redraw,
                            Duration::from_millis(interval).saturating_sub(started.elapsed()),
                        )
                    }
                    Err(_) => {
                        let first = !live.reconnecting;
                        live.reconnecting = true;
                        live.peers.clear();
                        live.overlays.clear();
                        live.pending.clear();
                        live.cursor_dirty = true;
                        let delay = backoff;
                        backoff = (backoff * 2).min(Duration::from_secs(3));
                        (first, first, delay)
                    }
                };
                drop(slot);
                if header {
                    refresh_title(&canvas);
                }
                if redraw {
                    canvas.queue_draw();
                }
                delay
            };
            if !delay.is_zero() {
                glib::timeout_future(delay).await;
            }
        }
        let _ = exchange(
            &agent,
            &url,
            Poll {
                client: &client,
                seq: seq + 1,
                since,
                name: nickname.as_deref(),
                color: cursor_color.as_deref(),
                events: vec![Event::Leave],
            },
        )
        .await;
    });
}

async fn exchange(agent: &ureq::Agent, url: &str, poll: Poll<'_>) -> anyhow::Result<Reply> {
    let body = Arc::new(EncodedBody {
        bytes: serde_json::to_vec(&poll)?,
        gzip: false,
    });
    Ok(request_limited(agent.clone(), url.to_owned(), Some(body), 512 * 1024).await?)
}

impl Live {
    pub(super) fn init_ws(
        &mut self,
        client: String,
        durable_wakeup: smol::channel::Sender<()>,
        live_wakeup: smol::channel::Sender<()>,
    ) {
        self.client = client;
        self.ws_mode = true;
        self.durable_wakeup = Some(durable_wakeup);
        self.live_wakeup = Some(live_wakeup);
    }

    pub(super) fn set_client(&mut self, client: String) {
        self.client = client;
    }

    pub(super) fn attach_ws(&mut self, ws: WsHandle) {
        self.ws_mode = true;
        self.ws_tx = Some(ws);
    }

    pub(super) fn detach_ws(&mut self, reconnecting: bool) -> (bool, bool) {
        if let Some(ws) = self.ws_tx.take() {
            ws.close();
        }
        let changed = self.reconnecting != reconnecting || !self.peers.is_empty();
        let redraw = !self.overlays.is_empty();
        self.reconnecting = reconnecting;
        self.peers.clear();
        self.peer_id_map.clear();
        self.overlays.clear();
        self.ws_pending_frames.clear();
        self.ws_laser_batch.clear();
        self.cursor_dirty = true;
        (changed, redraw)
    }

    pub(super) fn close_ws(&mut self) {
        if let Some(ws) = self.ws_tx.take() {
            ws.close();
        }
        if let Some(wake) = self.durable_wakeup.take() {
            let _ = wake.try_send(());
            wake.close();
        }
        if let Some(wake) = self.live_wakeup.take() {
            let _ = wake.try_send(());
            wake.close();
        }
    }

    pub(super) fn switch_to_http_fallback(&mut self) {
        if let Some(ws) = self.ws_tx.take() {
            ws.close();
        }
        self.ws_mode = false;
        self.ws_pending_frames.clear();
        self.ws_laser_batch.clear();
        self.peer_id_map.clear();
        self.cursor_dirty = true;
    }

    pub(super) fn notify_durable_wakeup(&self) {
        if let Some(wake) = &self.durable_wakeup {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn notify_live_wakeup(&self) {
        if let Some(wake) = &self.live_wakeup {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn mark_store_dirty(&mut self, wake_now: bool) {
        self.store_dirty = true;
        if wake_now {
            self.notify_durable_wakeup();
        }
    }

    pub(super) fn take_store_dirty(&mut self) -> bool {
        std::mem::take(&mut self.store_dirty)
    }

    pub(super) fn has_ws_pending(&self) -> bool {
        self.cursor_dirty
            || !self.ws_pending_frames.is_empty()
            || !self.ws_laser_batch.is_empty()
            || self.brush.is_some()
    }

    fn send_ws_immediate(&mut self, frame: Vec<u8>) {
        if let Some(ws) = &self.ws_tx {
            ws.send_live(frame);
        }
    }

    fn push_ws_frame(&mut self, frame: Vec<u8>) {
        if self.ws_pending_frames.len() >= MAX_WS_PENDING_FRAMES {
            self.ws_pending_frames.pop_front();
        }
        self.ws_pending_frames.push_back(frame);
    }

    fn record_laser_sample(&mut self, point: Point) {
        if self.ws_mode {
            if self.ws_laser_batch.len() >= MAX_WS_LASER_BATCH {
                self.ws_laser_batch.remove(0);
            }
            self.ws_laser_batch.push(point);
        } else {
            self.sample(None, point);
        }
    }

    /// Re-announce local cursor/tool/active stroke after a WebSocket (re)connect.
    pub(super) fn on_ws_welcome_ready(&mut self) {
        self.cursor_dirty = true;
        if let Some(active) = &self.brush {
            for frame in active.ws_checkpoint_frames() {
                self.send_ws_immediate(frame);
            }
        }
        if let Some((mode, bounds)) = self.activity {
            self.send_ws_immediate(encode_activity(mode.into(), Some(bounds)));
        }
    }

    pub(super) fn on_ws_peers(
        &mut self,
        ws_peers: Vec<WsPeer>,
        reset_overlays: bool,
    ) -> (bool, bool) {
        let reconnected = std::mem::take(&mut self.reconnecting);
        self.peer_id_map.clear();
        for p in &ws_peers {
            self.peer_id_map.insert(p.peer_id, p.client.clone());
        }
        let next_peers: Vec<Peer> = ws_peers.into_iter().map(Peer::from).collect();
        let roster_changed = reconnected || self.peers != next_peers;
        let mut redraw = reset_overlays || roster_changed;
        self.peers = next_peers;
        if reset_overlays {
            self.overlays.clear();
        }
        self.overlays
            .retain(|id, _| self.peers.iter().any(|peer| &peer.client == id));
        for peer in &self.peers {
            if let Some(overlay) = self.overlays.get_mut(&peer.client)
                && let Some(cursor) = overlay.cursor.as_mut()
            {
                redraw |= cursor.set_tool(peer.tool);
            }
        }
        (roster_changed, redraw)
    }

    pub(super) fn on_ws_live_frame(
        &mut self,
        peer_id: u16,
        frame: LiveFrame,
        state: &CollaborationState,
    ) -> bool {
        let Some(sender) = self.peer_id_map.get(&peer_id).cloned() else {
            return false;
        };
        if sender == self.client {
            return false;
        }
        let now = Instant::now();
        if matches!(
            frame,
            LiveFrame::Activity { bounds: None, .. } | LiveFrame::Hide
        ) && !self.overlays.contains_key(&sender)
        {
            return false;
        }

        let overlay = self.overlays.entry(sender.clone()).or_default();
        match frame {
            LiveFrame::Cursor { tool, x, y, width } => {
                if let Some(peer) = self.peers.iter_mut().find(|p| p.client == sender) {
                    peer.tool = tool;
                }
                match &mut overlay.cursor {
                    Some(cursor) => {
                        cursor.move_to([x, y], tool, width, now);
                    }
                    None => {
                        overlay.cursor = Some(cursor::Cursor::new([x, y], tool, width, now));
                    }
                }
            }
            LiveFrame::Hide => {
                overlay.cursor = None;
            }
            LiveFrame::InkBegin {
                flags,
                id,
                x,
                y,
                p,
                width,
                rgba,
            } => {
                if state.contains_durable_id(&id) {
                    return false;
                }
                if overlay.previews.len() >= 32 {
                    overlay.previews.pop_first();
                }
                overlay.previews.insert(
                    id,
                    Preview {
                        points: vec![[x, y, decode_pressure(p)]],
                        bounds: [x, y, x, y],
                        last_x10: quantize10(x),
                        last_y10: quantize10(y),
                        width: width as f64,
                        rgba: [
                            rgba[0] as f64 / 255.0,
                            rgba[1] as f64 / 255.0,
                            rgba[2] as f64 / 255.0,
                            rgba[3] as f64 / 255.0,
                        ],
                        highlighter: (flags & FLAG_HIGHLIGHTER) != 0,
                        updated: now,
                    },
                );
            }
            LiveFrame::InkPoints { id, deltas } => {
                if let Some(preview) = overlay.previews.get_mut(&id) {
                    if preview.points.len() + deltas.len() > MAX_POINTS {
                        let mut keep = false;
                        preview.points.retain(|_| {
                            keep = !keep;
                            keep
                        });
                    }
                    for (dx10, dy10, p) in deltas.into_iter().take(512) {
                        preview.last_x10 = preview.last_x10.saturating_add(dx10 as i64);
                        preview.last_y10 = preview.last_y10.saturating_add(dy10 as i64);
                        let px = preview.last_x10 as f64 / 10.0;
                        let py = preview.last_y10 as f64 / 10.0;
                        preview.extend_bounds(px, py);
                        preview.points.push([px, py, decode_pressure(p)]);
                    }
                    preview.updated = now;
                }
            }
            LiveFrame::InkAbsPoints { id, points } => {
                if let Some(preview) = overlay.previews.get_mut(&id) {
                    if preview.points.len() + points.len() > MAX_POINTS {
                        let mut keep = false;
                        preview.points.retain(|_| {
                            keep = !keep;
                            keep
                        });
                    }
                    for (x, y, p) in points.into_iter().take(512) {
                        preview.last_x10 = quantize10(x);
                        preview.last_y10 = quantize10(y);
                        preview.extend_bounds(x, y);
                        preview.points.push([x, y, decode_pressure(p)]);
                    }
                    preview.updated = now;
                }
            }
            LiveFrame::InkEnd { id } => {
                if let Some(preview) = overlay.previews.get_mut(&id) {
                    preview.updated = now;
                }
            }
            LiveFrame::InkCancel { id } => {
                overlay.previews.remove(&id);
            }
            LiveFrame::Laser { points } => {
                for point in points.into_iter().take(256) {
                    push_laser(&mut overlay.laser, point, now);
                }
            }
            LiveFrame::Activity { mode, bounds } => {
                let mode = Mode::from(mode);
                overlay.activity = bounds.map(|b| (mode, b, now));
            }
        }
        true
    }

    pub(super) fn prune_stale_and_durable(&mut self, state: &CollaborationState) -> bool {
        let mut redraw = false;
        for overlay in self.overlays.values_mut() {
            if overlay
                .activity
                .is_some_and(|(_, _, t)| t.elapsed() >= STALE)
            {
                overlay.activity = None;
                redraw = true;
            }
            let old = overlay.previews.len();
            overlay
                .previews
                .retain(|id, p| !state.contains_durable_id(id) && p.updated.elapsed() < STALE);
            redraw |= old != overlay.previews.len();
        }
        redraw
    }

    /// Flush batched cursor, tool, activity, ink deltas, and laser frames over WebSocket (~60Hz).
    pub(super) fn flush_ws(&mut self, canvas: &RnCanvas) {
        if !self.ws_mode || self.ws_tx.is_none() {
            return;
        }
        let engine = canvas.engine_ref();
        if self
            .brush
            .as_ref()
            .is_some_and(|active| engine.active_brush().map(|(k, _)| k) != Some(active.key))
        {
            self.finish_brush(true);
        }

        let check_tool = self
            .last_tool_check
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(200));
        if check_tool || (self.cursor_dirty && self.cursor.is_some()) {
            self.last_tool_check = Some(Instant::now());
            let (tool, width) = input::detect_tool_and_width(canvas, &engine, self);
            if tool != self.local_tool || (width - self.local_tool_width).abs() > 0.05 {
                self.local_tool = tool;
                self.local_tool_width = width;
                if self.cursor.is_some() {
                    self.cursor_dirty = true;
                }
            }
        }

        let mode = match engine.current_pen_style_w_override() {
            PenStyle::Selector => Some(Mode::Select),
            PenStyle::Typewriter => Some(Mode::Text),
            _ => None,
        };
        let activity = mode
            .filter(|_| canvas.is_mapped() && canvas.has_focus())
            .and_then(|mode| {
                let b = engine.current_pen_bounds()?;
                Some((mode, [b.mins.x, b.mins.y, b.maxs.x, b.maxs.y]))
            });
        drop(engine);

        if activity != self.activity {
            let mode_to_send = activity
                .or(self.activity)
                .map_or(ActivityMode::Select, |(m, _)| m.into());
            let frame = encode_activity(mode_to_send, activity.map(|(_, b)| b));
            self.activity = activity;
            self.send_ws_immediate(frame);
        }

        if self.cursor_dirty {
            let frame = match self.cursor {
                Some([x, y, _]) => encode_cursor(self.local_tool, x, y, self.local_tool_width),
                None => encode_hide(),
            };
            self.cursor_dirty = false;
            self.send_ws_immediate(frame);
        }

        if let Some(active) = &mut self.brush {
            let mut delta_frames = Vec::new();
            active.flush_ws(&mut delta_frames);
            for frame in delta_frames {
                self.push_ws_frame(frame);
            }
        }

        while let Some(frame) = self.ws_pending_frames.pop_front() {
            self.send_ws_immediate(frame);
        }

        if !self.ws_laser_batch.is_empty() {
            let frames = encode_laser(&self.ws_laser_batch);
            self.ws_laser_batch.clear();
            for frame in frames {
                self.send_ws_immediate(frame);
            }
        }
    }

    fn queue(&mut self, event: Event) {
        // Live samples are disposable. Never accumulate a backlog during an outage.
        if self.pending.len() >= 64 {
            self.pending.clear();
        }
        self.pending.push_back(event);
    }

    fn sample(&mut self, brush: Option<&str>, point: Point) {
        match (self.pending.back_mut(), brush) {
            (Some(Event::Append { id, points }), Some(key)) if id == key && points.len() < 32 => {
                points.push(point)
            }
            (Some(Event::Laser { points }), None) if points.len() < 32 => points.push(point),
            (_, Some(id)) => self.queue(Event::Append {
                id: id.into(),
                points: vec![point],
            }),
            (_, None) => self.queue(Event::Laser {
                points: vec![point],
            }),
        }
    }

    fn finish_brush(&mut self, cancel: bool) {
        if let Some(mut active) = self.brush.take() {
            if self.ws_mode {
                let mut trailing = Vec::new();
                if !cancel {
                    active.flush_ws(&mut trailing);
                }
                while let Some(frame) = self.ws_pending_frames.pop_front() {
                    self.send_ws_immediate(frame);
                }
                for frame in trailing {
                    self.send_ws_immediate(frame);
                }
                let end_frame = if cancel {
                    encode_ink_cancel(&active.id)
                } else {
                    encode_ink_end(&active.id)
                };
                if let Ok(frame) = end_frame {
                    self.send_ws_immediate(frame);
                }
            } else {
                let id = active.id;
                self.queue(if cancel {
                    Event::Cancel { id }
                } else {
                    Event::End { id }
                });
            }
        }
    }

    fn batch(&mut self, canvas: &RnCanvas, heartbeat: bool) -> Vec<Event> {
        let engine = canvas.engine_ref();
        if self
            .brush
            .as_ref()
            .is_some_and(|active| engine.active_brush().map(|(k, _)| k) != Some(active.key))
        {
            self.finish_brush(true);
        }
        let mode = match engine.current_pen_style_w_override() {
            PenStyle::Selector => Some(Mode::Select),
            PenStyle::Typewriter => Some(Mode::Text),
            _ => None,
        };
        let activity = mode
            .filter(|_| canvas.is_mapped() && canvas.has_focus())
            .and_then(|mode| {
                let b = engine.current_pen_bounds()?;
                Some((mode, [b.mins.x, b.mins.y, b.maxs.x, b.maxs.y]))
            });
        let mut events = Vec::new();
        if activity != self.activity || heartbeat || self.reconnecting {
            // Repeat even a clear: a response can be lost before we know whether the
            // server saw the previous clear. One activity slot is shared by both modes.
            events.push(Event::Activity {
                mode: activity.or(self.activity).map_or(Mode::Select, |(m, _)| m),
                bounds: activity.map(|(_, b)| b),
            });
            self.activity = activity;
        }
        if self.cursor_dirty {
            events.push(match self.cursor {
                Some([x, y, _]) => Event::Cursor { x, y },
                None => Event::Hide,
            });
            self.cursor_dirty = false;
        }
        self.drain_input(&mut events, heartbeat || self.reconnecting);
        events
    }

    fn drain_input(&mut self, events: &mut Vec<Event>, checkpoint: bool) {
        if checkpoint && let Some(active) = &self.brush {
            // The checkpoint already includes samples awaiting transmission. Replaying
            // those packets after the replacement would double back over the same path.
            self.pending.retain(|e| {
                !matches!(e, Event::Begin { id, .. } | Event::Append { id, .. } if id == &active.id)
            });
            active.checkpoint(events);
        }
        // At most 128 checkpoint triples and 128 queued triples fit the 32 KiB request.
        events.extend(self.pending.drain(..self.pending.len().min(4)));
    }

    fn receive(
        &mut self,
        reply: Reply,
        client: &str,
        state: &CollaborationState,
    ) -> (bool, bool, bool) {
        let now = Instant::now();
        let next_peers: Vec<Peer> = reply.peers.into_iter().map(Peer::from).collect();
        let roster_changed = self.peers != next_peers;
        let mut redraw = reply.reset || roster_changed;
        let mut moved = false;
        self.peers = next_peers;
        if reply.reset {
            self.overlays.clear();
        }
        self.overlays
            .retain(|id, _| self.peers.iter().any(|peer| &peer.client == id));
        for Incoming {
            client: sender,
            event,
        } in reply.events
        {
            if sender == client || !self.peers.iter().any(|peer| peer.client == sender) {
                continue;
            }
            redraw = true;
            // An idle peer's heartbeat carries an explicit activity clear. Don't allocate
            // a canvas overlay for it unless there is something to clear.
            if matches!(event, Event::Activity { bounds: None, .. } | Event::Hide)
                && !self.overlays.contains_key(&sender)
            {
                continue;
            }
            let overlay = self.overlays.entry(sender.clone()).or_default();
            match event {
                Event::Cursor { x, y } => match &mut overlay.cursor {
                    Some(cursor) => moved |= cursor.move_to([x, y], Tool::Brush, 0.0, now),
                    None => {
                        overlay.cursor = Some(cursor::Cursor::new([x, y], Tool::Brush, 0.0, now));
                        moved = true;
                    }
                },
                Event::Hide => overlay.cursor = None,
                Event::Begin {
                    id,
                    x,
                    y,
                    p,
                    width,
                    color,
                } if !state.contains_durable_id(&id) => {
                    if overlay.previews.len() >= 32 {
                        overlay.previews.pop_first();
                    }
                    overlay.previews.insert(
                        id,
                        Preview {
                            points: vec![[x, y, p]],
                            bounds: [x, y, x, y],
                            last_x10: quantize10(x),
                            last_y10: quantize10(y),
                            width,
                            rgba: parse_rgba(&color),
                            highlighter: false,
                            updated: now,
                        },
                    );
                }
                Event::Append { id, points } => {
                    if let Some(preview) = overlay.previews.get_mut(&id) {
                        // Decimate older geometry rather than losing the start of long strokes.
                        if preview.points.len() + points.len() > MAX_POINTS {
                            let mut keep = false;
                            preview.points.retain(|_| {
                                keep = !keep;
                                keep
                            });
                        }
                        for pt in points.into_iter().take(256) {
                            preview.last_x10 = quantize10(pt[0]);
                            preview.last_y10 = quantize10(pt[1]);
                            preview.extend_bounds(pt[0], pt[1]);
                            preview.points.push(pt);
                        }
                        preview.updated = now;
                    }
                }
                Event::End { id } => {
                    if let Some(preview) = overlay.previews.get_mut(&id) {
                        preview.updated = now;
                    }
                }
                Event::Cancel { id } => {
                    overlay.previews.remove(&id);
                }
                Event::Activity { bounds, mode } => {
                    moved |= overlay.activity.map(|(m, b, _)| (m, b))
                        != bounds.map(|b| (mode, b));
                    overlay.activity = bounds.map(|b| (mode, b, now))
                }
                Event::Laser { points } => {
                    moved = true;
                    for point in points.into_iter().take(256) {
                        push_laser(&mut overlay.laser, point, now);
                    }
                }
                Event::Leave => {
                    self.overlays.remove(&sender);
                }
                Event::Begin { .. } => {}
            }
        }
        redraw |= self.prune_stale_and_durable(state);
        (roster_changed, redraw, moved)
    }
}

pub(crate) fn on_store_modified(canvas: &RnCanvas) {
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        let drawing = canvas.imp().online_pointer_down.get()
            || canvas.engine_ref().active_brush().is_some();
        session.live.mark_store_dirty(!drawing);
    }
}

fn push_laser(trail: &mut VecDeque<(Point, Instant)>, point: Point, now: Instant) {
    if trail.len() >= 256 {
        trail.pop_front();
    }
    trail.push_back((point, now));
}

#[cfg(test)]
mod parse_rgba_tests {
    use super::*;

    #[test]
    fn parse_rgba_rejects_non_ascii_utf8_without_panicking() {
        assert_eq!(parse_hex_rgba("#абв"), None);
        assert_eq!(parse_hex_rgba("#й"), None);
        assert_eq!(parse_rgba("#абв"), [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(parse_rgba("#й"), [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(parse_hex_rgba("#fff"), Some([1.0, 1.0, 1.0, 1.0]));
        assert_eq!(
            parse_hex_rgba("#112233"),
            Some([0x11 as f64 / 255.0, 0x22 as f64 / 255.0, 0x33 as f64 / 255.0, 1.0])
        );
    }
}
