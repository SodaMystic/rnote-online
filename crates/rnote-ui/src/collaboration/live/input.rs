use super::{ActiveBrush, Event, RnCanvas, push_laser};
use gtk4::{prelude::*, subclass::prelude::*};
use rnote_compose::{penevent::PenState, penpath::Element};
use rnote_engine::pens::PenStyle;
use std::time::Instant;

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

pub(crate) fn interrupt_brush(canvas:&RnCanvas){
    if !canvas.is_online() {return;}
    if let Some(session)=canvas.imp().online_session.borrow_mut().as_mut(){session.live.finish_brush(true);}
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

pub(crate) fn laser_owns_pointer(canvas:&RnCanvas)->bool {
    canvas.imp().online_session.borrow().as_ref().is_some_and(|s|s.live.laser_held || s.live.laser_drag)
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
    session.live.laser_held = pressed;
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
    live.cursor_dirty |= !live.cursor.is_some_and(|p|p[..2]==point[..2]);
    live.cursor = Some(point);
    if live.laser_held || live.laser_drag {
        live.laser_drag = state == PenState::Down;
        live.sample(None, point);
        push_laser(&mut live.local_laser, point, Instant::now());
        canvas.queue_draw();
        return true;
    }
    let engine = canvas.engine_ref();
    if state == PenState::Down && engine.is_laser_tool() {
        live.sample(None, point);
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
        if !cancel && (same || state == PenState::Up) && active.record([x,y,p]) {
            let id = active.id.clone();
            live.sample(Some(&id), [x, y, p]);
        }
        if cancel || !same {
            live.finish_brush(cancel || state != PenState::Up);
        }
    }
    if live.brush.is_none()
        && state == PenState::Down
        && let Some((key, style)) = preview
    {
        let id = session.state.borrow_mut().stroke_id(key).to_owned();
        let color = style.stroke_color().unwrap_or_default();
        let component = |c: f64| (c * 255.).round() as u8;
        let color = format!(
            "#{:02X}{:02X}{:02X}",
            component(color.r),
            component(color.g),
            component(color.b)
        );
        live.brush = Some(ActiveBrush::new(key,id.clone(),style.stroke_width(),color.clone(),[x,y,p]));
        live.queue(Event::Begin {
            id,
            x,
            y,
            p,
            width: style.stroke_width(),
            color,
        });
    }
}
