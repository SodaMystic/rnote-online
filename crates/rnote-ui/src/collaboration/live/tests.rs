use super::render::expire_laser;
use super::*;
use rnote_engine::Engine;
use serde_json::json;

fn reply(events: Vec<serde_json::Value>) -> Reply {
    serde_json::from_value(json!({
        "peers": [{"client": "other", "name": "Гость #2", "color": "#269964"}],
        "cursor": 1,
        "reset": false,
        "events": events
    }))
    .unwrap()
}

fn begin() -> serde_json::Value {
    json!({"client": "other", "kind": "begin", "id": "stroke", "x": 1, "y": 2, "p": 0.5, "width": 4, "color": "#123456"})
}

#[test]
fn preview_handoff_ignores_late_live_events() -> anyhow::Result<()> {
    use rnote_engine::engine::collaboration::{SharedStroke, StrokeChanges};
    use rnote_engine::strokes::{ShapeStroke, Stroke};
    let mut live = Live::default();
    let mut state = CollaborationState::default();
    live.receive(
        reply(vec![
            begin(),
            json!({"client": "other", "kind": "append", "id": "stroke", "points": [[3, 4, 0.8]]}),
            json!({"client": "other", "kind": "end", "id": "stroke"}),
        ]),
        "me",
        &state,
    );
    assert_eq!(live.overlays["other"].previews["stroke"].points.len(), 2);
    let mut engine = Engine::default();
    assert!(engine.take_snapshot().stroke_components.is_empty());
    let stroke = SharedStroke {
        stroke: Stroke::ShapeStroke(ShapeStroke::default()),
        layer: Default::default(),
        chrono_t: None,
    };
    let _ = state.apply_resilient(
        &mut engine,
        StrokeChanges {
            upserts: BTreeMap::from([("stroke".into(), serde_json::to_value(stroke)?)]),
            deletes: vec![],
        },
        false,
    )?;
    live.receive(reply(vec![begin()]), "me", &state);
    assert!(live.overlays["other"].previews.is_empty());
    assert_eq!(engine.take_snapshot().stroke_components.len(), 1);
    Ok(())
}

#[test]
fn cancel_reset_leave_and_stale_presence_clear_overlays() {
    let mut live = Live::default();
    let state = CollaborationState::default();
    live.receive(
        reply(vec![
            begin(),
            json!({"client": "other", "kind": "cancel", "id": "stroke"}),
        ]),
        "me",
        &state,
    );
    assert!(live.overlays["other"].previews.is_empty());
    let old = Instant::now() - STALE;
    let overlay = live.overlays.get_mut("other").unwrap();
    overlay.activity = Some((Mode::Text, [0.; 4], old));
    overlay.cursor = Some(cursor::Cursor::new([0., 0.], Tool::Brush, 0.0, old));
    live.receive(reply(vec![]), "me", &state);
    let other = &live.overlays["other"];
    assert!(
        other.activity.is_none()
            && other
                .cursor
                .as_ref()
                .unwrap()
                .sample(Instant::now())
                .is_none()
    );
    let mut reset = reply(vec![]);
    reset.reset = true;
    live.receive(reset, "me", &state);
    assert!(live.overlays.is_empty());
    live.receive(reply(vec![begin()]), "me", &state);
    let mut left = reply(vec![]);
    left.peers.clear();
    live.receive(left, "me", &state);
    assert!(live.overlays.is_empty());
}

#[test]
fn laser_expiry_is_per_point_and_independent_of_http() {
    let now = Instant::now();
    let mut trail = VecDeque::new();
    push_laser(&mut trail, [1.; 3], now - LASER_LIFE);
    push_laser(&mut trail, [2.; 3], now);
    expire_laser(&mut trail, now);
    assert_eq!(trail.len(), 1);
    expire_laser(&mut trail, now + Duration::from_millis(1799));
    assert_eq!(trail.len(), 1);
    expire_laser(&mut trail, now + Duration::from_millis(1800));
    assert!(trail.is_empty());
}

#[test]
fn ws_live_binary_frames_reconstruct_ink_highlighter_and_tool() {
    let mut live = Live::default();
    live.set_client("me".into());
    let state = CollaborationState::default();
    live.on_ws_peers(
        vec![
            WsPeer {
                peer_id: 1,
                client: "me".into(),
                name: "Гость #1".into(),
                color: "#dc4765".into(),
                tool: 0,
            },
            WsPeer {
                peer_id: 2,
                client: "other".into(),
                name: "Гость #2".into(),
                color: "#269964".into(),
                tool: Tool::Highlighter.as_u8(),
            },
        ],
        false,
    );

    assert!(live.on_ws_live_frame(
        2,
        LiveFrame::Cursor {
            tool: Tool::Eraser,
            x: 10.0,
            y: 20.0,
            width: 24.0,
        },
        &state,
    ));
    assert_eq!(
        live.overlays["other"].cursor.as_ref().unwrap().tool(),
        Tool::Eraser
    );
    assert_eq!(
        live.overlays["other"].cursor.as_ref().unwrap().width(),
        24.0
    );

    assert!(live.on_ws_live_frame(
        2,
        LiveFrame::InkBegin {
            flags: FLAG_HIGHLIGHTER,
            id: "hl-1".into(),
            x: 10.0,
            y: 20.0,
            p: 255,
            width: 12.0,
            rgba: [255, 255, 0, 107],
        },
        &state,
    ));
    assert!(live.on_ws_live_frame(
        2,
        LiveFrame::InkPoints {
            id: "hl-1".into(),
            deltas: vec![(15, -5, 255), (20, 10, 128)],
        },
        &state,
    ));

    let preview = &live.overlays["other"].previews["hl-1"];
    assert!(preview.highlighter);
    assert_eq!(preview.points.len(), 3);
    assert!((preview.points[1][0] - 11.5).abs() < 1e-6);
    assert!((preview.points[1][1] - 19.5).abs() < 1e-6);
    assert!((preview.points[2][0] - 13.5).abs() < 1e-6);
    assert!((preview.points[2][1] - 20.5).abs() < 1e-6);
}
