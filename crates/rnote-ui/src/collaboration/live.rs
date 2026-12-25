//! Session-only input and overlays. Coordinates on the wire are always document coordinates.
mod checkpoint;
mod cursor;
mod input;
mod render;
#[cfg(test)]
mod tests;
pub(crate) use input::{blur, brush_sample, hide, interrupt_brush, laser_key, laser_owns_pointer,pointer};
pub(crate) use render::{draw, tick};

use super::{CollaborationState, EncodedBody, RnAppWindow, RnCanvas, request_limited};
use gtk4::{gdk, glib, prelude::*, subclass::prelude::*};
use checkpoint::ActiveBrush;
use rnote_engine::{
    pens::PenStyle,
    store::StrokeKey,
};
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

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Peer {
    client: String,
    name: String,
    color: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Text,
    Select,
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
    peers: Vec<Peer>,
}
#[derive(Serialize)]
struct Poll<'a> {
    client: &'a str,
    seq: u64,
    since: u64,
    events: Vec<Event>,
}

#[derive(Debug)]
struct Preview {
    points: Vec<Point>,
    width: f64,
    color: String,
    updated: Instant,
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
    reconnecting: bool,
    peers: Vec<Peer>,
    overlays: BTreeMap<String, Overlay>,
    pending: VecDeque<Event>,
    cursor: Option<Point>,
    cursor_dirty: bool,
    brush: Option<ActiveBrush>,
    activity: Option<(Mode, Bounds)>,
    laser_held: bool,
    laser_drag: bool,
    local_laser: VecDeque<(Point, Instant)>,
}

pub(crate) fn roster(canvas: &RnCanvas) -> Option<(String, String)> {
    let slot = canvas.imp().online_session.borrow();
    let live = &slot.as_ref()?.live;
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
    let title = if live.reconnecting {
        "Онлайн-комната · Переподключение…".into()
    } else if live.peers.is_empty() {
        "Онлайн-комната · Подключение…".into()
    } else {
        format!("Онлайн-комната · Участники: {}", live.peers.len())
    };
    Some((title, tooltip.join("\n")))
}

fn refresh_title(canvas: &RnCanvas) {
    if let Some(window) = canvas.root().and_downcast::<RnAppWindow>()
        && window.active_tab_canvas().as_ref() == Some(canvas)
    {
        window.refresh_titles(canvas);
    }
}

pub(super) fn start(canvas: &RnCanvas, url: &str, client: String, running: Rc<Cell<bool>>) {
    canvas
        .imp()
        .online_session
        .borrow_mut()
        .as_mut()
        .unwrap()
        .live
        .client = client.clone();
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
                        if moved {last_activity=started;}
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
        if let Some(active) = self.brush.take() {
            let id=active.id;
            self.queue(if cancel {
                Event::Cancel { id }
            } else {
                Event::End { id }
            });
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
        self.drain_input(&mut events,heartbeat || self.reconnecting);
        events
    }

    fn drain_input(&mut self,events:&mut Vec<Event>,checkpoint:bool){
        if checkpoint && let Some(active)=&self.brush {
            // The checkpoint already includes samples awaiting transmission. Replaying
            // those packets after the replacement would double back over the same path.
            self.pending.retain(|e|!matches!(e,Event::Begin{id,..}|Event::Append{id,..} if id==&active.id));
            active.checkpoint(events);
        }
        // At most 128 checkpoint triples and 128 queued triples fit the 32 KiB request.
        events.extend(self.pending.drain(..self.pending.len().min(4)));
    }

    fn receive(&mut self, reply: Reply, client: &str, state: &CollaborationState) -> (bool, bool,bool) {
        let now = Instant::now();
        let roster_changed = self.peers != reply.peers;
        let mut redraw = reply.reset || roster_changed;
        let mut moved=false;
        self.peers = reply.peers;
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
                    Some(cursor) => moved |= cursor.move_to([x, y], now),
                    None => {overlay.cursor = Some(cursor::Cursor::new([x, y], now));moved=true;},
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
                            width,
                            color,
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
                        preview.points.extend(points.into_iter().take(256));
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
                    moved |= overlay.activity.map(|(m,b,_)|(m,b)) != bounds.map(|b|(mode,b));
                    overlay.activity = bounds.map(|b| (mode, b, now))
                }
                Event::Laser { points } => {
                    moved=true;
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
        (roster_changed, redraw,moved)
    }
}

fn push_laser(trail: &mut VecDeque<(Point, Instant)>, point: Point, now: Instant) {
    if trail.len() >= 256 {
        trail.pop_front();
    }
    trail.push_back((point, now));
}
