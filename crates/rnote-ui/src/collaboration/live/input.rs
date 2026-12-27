use super::super::ws_proto::{FLAG_HIGHLIGHTER, Tool};
use super::{ActiveBrush, Event, Live, RnAppWindow, RnCanvas, push_laser};
use gtk4::{prelude::*, subclass::prelude::*};
use rnote_compose::{penevent::PenState, penpath::Element};
use rnote_engine::{
    Engine,
    pens::{
        PenStyle,
        pensconfig::{brushconfig::BrushStyle, shaperconfig::ShaperStyle},
    },
};
use std::time::Instant;

#[inline]
fn sanitize_width(width: f64) -> f32 {
    if width.is_finite() && width > 0.0 {
        (width as f32).min(1e5)
    } else {
        0.0
    }
}

pub(super) fn detect_tool_and_width(canvas: &RnCanvas, engine: &Engine, live: &Live) -> (Tool, f32) {
    if live.laser_held || live.laser_drag || engine.is_laser_tool() {
        return (Tool::Laser, 0.0);
    }
    match engine.current_pen_style_w_override() {
        PenStyle::Brush => {
            let Some(w) = canvas.root().and_downcast::<RnAppWindow>() else {
                return (Tool::Brush, 0.0);
            };
            let config = w.engine_config();
            let guard = config.read();
            let brush = &guard.pens_config.brush_config;
            match brush.style {
                BrushStyle::Marker => {
                    (Tool::Highlighter, sanitize_width(brush.marker_options.stroke_width))
                }
                BrushStyle::Solid => (Tool::Brush, sanitize_width(brush.solid_options.stroke_width)),
                BrushStyle::Textured => {
                    (Tool::Brush, sanitize_width(brush.textured_options.stroke_width))
                }
            }
        }
        PenStyle::Eraser => {
            let width = canvas
                .root()
                .and_downcast::<RnAppWindow>()
                .map_or(0.0, |w| {
                    let config = w.engine_config();
                    let guard = config.read();
                    sanitize_width(guard.pens_config.eraser_config.width)
                });
            (Tool::Eraser, width)
        }
        PenStyle::Selector => (Tool::Selector, 0.0),
        PenStyle::Shaper => {
            let width = canvas
                .root()
                .and_downcast::<RnAppWindow>()
                .map_or(0.0, |w| {
                    let config = w.engine_config();
                    let guard = config.read();
                    let shaper = &guard.pens_config.shaper_config;
                    match shaper.style {
                        ShaperStyle::Smooth => sanitize_width(shaper.smooth_options.stroke_width),
                        ShaperStyle::Rough => sanitize_width(shaper.rough_options.stroke_width),
                    }
                });
            (Tool::Shaper, width)
        }
        PenStyle::Typewriter => (Tool::Typewriter, 0.0),
        PenStyle::Tools => (Tool::Brush, 0.0),
    }
}

pub(crate) fn hide(canvas: &RnCanvas) {
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        let live = &mut session.live;
        live.cursor_dirty |= live.cursor.take().is_some();
    }
}

pub(crate) fn blur(canvas: &RnCanvas) {
    hide(canvas);
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        session.live.laser_held = false;
        // Keep an interrupted laser drag captured until the physical release. Otherwise
        // focusing the canvas again while the button is down can create a durable stroke.
    }
    interrupt_brush(canvas);
}

pub(crate) fn interrupt_brush(canvas: &RnCanvas) {
    if !canvas.is_online() {
        return;
    }
    if let Some(session) = canvas.imp().online_session.borrow_mut().as_mut() {
        session.live.finish_brush(true);
    }
    // The brush creates its store entry at pointer-down. Finish its geometry/style once
    // if the widget loses focus without receiving a release, so sync cannot get stuck
    // behind an unfinished gesture or publish the engine's temporary preview style.
    if canvas.engine_ref().active_brush().is_some() {
        canvas.imp().online_pointer_down.set(false);
        let (_, flags) = canvas.engine_mut().handle_pen_event(
            rnote_compose::PenEvent::Cancel,
            None,
            Instant::now(),
        );
        canvas.emit_handle_widget_flags(flags);
    }
}

pub(crate) fn laser_owns_pointer(canvas: &RnCanvas) -> bool {
    canvas
        .imp()
        .online_session
        .borrow()
        .as_ref()
        .is_some_and(|s| s.live.laser_held || s.live.laser_drag)
}

pub(crate) fn laser_key(canvas: &RnCanvas, pressed: bool) -> bool {
    let mut slot = canvas.imp().online_session.borrow_mut();
    let Some(session) = slot.as_mut() else {
        return false;
    };
    if pressed
        && (canvas.engine_ref().current_pen_style_w_override() == PenStyle::Typewriter
            || canvas.imp().online_pointer_down.get() && !session.live.laser_held)
    {
        return false;
    }
    if session.live.laser_held != pressed {
        session.live.laser_held = pressed;
        session.live.cursor_dirty = true;
    }
    true
}

/// Called before engine dispatch so a laser drag never starts a brush or edits a selection.
pub(crate) fn pointer(canvas: &RnCanvas, element: Element, state: PenState) -> bool {
    let mut slot = canvas.imp().online_session.borrow_mut();
    let Some(session) = slot.as_mut() else {
        return false;
    };
    let live = &mut session.live;
    let point = [element.pos.x, element.pos.y, element.pressure.clamp(0., 1.)];
    if !point.iter().all(|v| v.is_finite()) {
        return false;
    }
    let moved_enough = live
        .cursor
        .is_none_or(|p| (p[0] - point[0]).abs() >= 0.25 || (p[1] - point[1]).abs() >= 0.25);
    if moved_enough {
        let was_clean = !live.cursor_dirty;
        live.cursor_dirty = true;
        live.cursor = Some(point);
        if was_clean {
            live.notify_live_wakeup();
        }
    }
    if live.laser_held || live.laser_drag {
        live.laser_drag = state == PenState::Down;
        live.record_laser_sample(point);
        push_laser(&mut live.local_laser, point, Instant::now());
        canvas.queue_draw();
        return true;
    }
    // Avoid walking the GTK widget tree (`canvas.root()`) or locking `engine_config` on every
    // high-frequency motion sample; tool detection runs lazily in `flush_ws`.
    if state == PenState::Down && canvas.engine_ref().is_laser_tool() {
        live.record_laser_sample(point);
    }
    false
}

pub(crate) fn brush_sample(canvas: &RnCanvas, element: Element, state: PenState, cancel: bool) {
    let mut slot = canvas.imp().online_session.borrow_mut();
    let Some(session) = slot.as_mut() else { return };
    let live = &mut session.live;
    let engine = canvas.engine_ref();
    let preview = engine.active_brush();
    let [x, y, p] = [element.pos.x, element.pos.y, element.pressure.clamp(0., 1.)];
    if ![x, y, p].iter().all(|v| v.is_finite()) {
        return;
    }
    if let Some(active) = &mut live.brush {
        let same = preview.is_some_and(|(key, _)| key == active.key);
        if !cancel && (same || state == PenState::Up) {
            if live.ws_mode {
                let mut overflow = Vec::new();
                active.record_ws([x, y, p], state == PenState::Up, &mut overflow);
                for frame in overflow {
                    live.push_ws_frame(frame);
                }
            } else if active.record([x, y, p]) {
                let id = active.id.clone();
                live.sample(Some(&id), [x, y, p]);
            }
        }
        if cancel || !same {
            let was_cancelled = cancel || state != PenState::Up;
            live.finish_brush(was_cancelled);
            if !was_cancelled {
                live.mark_store_dirty(true);
            }
        }
    }
    if live.brush.is_none()
        && state == PenState::Down
        && let Some((key, style)) = preview
    {
        let id = session.state.borrow_mut().stroke_id(key).to_owned();
        let color = style.stroke_color().unwrap_or_default();
        let component = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        let rgba = [
            component(color.r),
            component(color.g),
            component(color.b),
            component(color.a),
        ];
        let hex = format!("#{:02X}{:02X}{:02X}", rgba[0], rgba[1], rgba[2]);
        let is_highlighter = rgba[3] < 250
            || canvas
                .root()
                .and_downcast::<RnAppWindow>()
                .is_some_and(|w| {
                    w.engine_config().read().pens_config.brush_config.style == BrushStyle::Marker
                });
        let flags = if is_highlighter { FLAG_HIGHLIGHTER } else { 0 };
        let active = ActiveBrush::new(
            key,
            id.clone(),
            style.stroke_width(),
            hex.clone(),
            rgba,
            flags,
            [x, y, p],
        );
        if live.ws_mode {
            if let Some(frame) = active.ws_begin_frame() {
                live.send_ws_immediate(frame);
            }
            live.notify_live_wakeup();
        } else {
            live.queue(Event::Begin {
                id,
                x,
                y,
                p,
                width: style.stroke_width(),
                color: hex,
            });
        }
        live.brush = Some(active);
    }
}
