use super::{LASER_LIFE, Mode, Point, RnCanvas};
use gtk4::{gdk, prelude::*, subclass::prelude::*};
use rnote_engine::ext::GrapheneRectExt;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
pub(crate) fn tick(canvas: &RnCanvas) {
    let mut slot = canvas.imp().online_session.borrow_mut();
    let Some(session) = slot.as_mut() else { return };
    let live = &mut session.live;
    let now = Instant::now();
    let mut redraw = !live.local_laser.is_empty();
    expire_laser(&mut live.local_laser, now);
    for overlay in live.overlays.values_mut() {
        redraw |= overlay
            .cursor
            .as_mut()
            .is_some_and(|c| c.advance_frame(now));
        redraw |= !overlay.laser.is_empty();
        expire_laser(&mut overlay.laser, now);
    }
    if redraw {
        canvas.queue_draw();
    }
}

pub(super) fn expire_laser(trail: &mut VecDeque<(Point, Instant)>, now: Instant) {
    while trail
        .front()
        .is_some_and(|(_, t)| now.duration_since(*t) >= LASER_LIFE)
    {
        trail.pop_front();
    }
}

fn set_color(cx: &cairo::Context, color: &str, alpha: f64) {
    let color = gdk::RGBA::parse(color).unwrap_or(gdk::RGBA::BLACK);
    cx.set_source_rgba(
        color.red() as f64,
        color.green() as f64,
        color.blue() as f64,
        alpha,
    );
}

fn laser(
    cx: &cairo::Context,
    trail: &VecDeque<(Point, Instant)>,
    color: &str,
    zoom: f64,
) -> Result<(), cairo::Error> {
    let mut previous = None;
    for &([x, y, _], t) in trail {
        let alpha = (1. - t.elapsed().as_secs_f64() / LASER_LIFE.as_secs_f64()).clamp(0., 1.);
        set_color(cx, color, alpha);
        if let Some((px, py, then)) = previous
            && t.duration_since(then) < Duration::from_millis(100)
        {
            cx.set_line_width(3. / zoom);
            cx.move_to(px, py);
            cx.line_to(x, y);
            cx.stroke()?;
        }
        cx.arc(x, y, 2.5 / zoom, 0., std::f64::consts::TAU);
        cx.fill()?;
        previous = Some((x, y, t));
    }
    Ok(())
}

pub(crate) fn draw(canvas: &RnCanvas, snapshot: &gtk4::Snapshot) -> anyhow::Result<()> {
    let slot = canvas.imp().online_session.borrow();
    let Some(session) = slot.as_ref() else {
        return Ok(());
    };
    let live = &session.live;
    if live.overlays.is_empty() && live.local_laser.is_empty() {
        return Ok(());
    }
    let engine = canvas.engine_ref();
    let camera = &engine.camera;
    let zoom = camera.total_zoom();
    snapshot.save();
    snapshot.transform(Some(&camera.transform_for_gtk_snapshot()));
    let cx = snapshot.append_cairo(&gtk4::graphene::Rect::from_p2d_aabb(camera.viewport()));
    snapshot.restore();
    cx.set_line_cap(cairo::LineCap::Round);
    cx.set_line_join(cairo::LineJoin::Round);
    let durable = session.state.borrow();
    for peer in &live.peers {
        let Some(overlay) = live.overlays.get(&peer.client) else {
            continue;
        };
        for (id, preview) in &overlay.previews {
            if durable.contains_durable_id(id) {
                continue;
            }
            set_color(&cx, &preview.color, 0.85);
            let mut previous = None;
            for &[x, y, p] in &preview.points {
                let width = (preview.width * (0.3 + 0.7 * p)).clamp(0.1, 1e5);
                if let Some((px, py)) = previous {
                    cx.set_line_width(width);
                    cx.move_to(px, py);
                    cx.line_to(x, y);
                    cx.stroke()?;
                } else {
                    cx.arc(x, y, width / 2., 0., std::f64::consts::TAU);
                    cx.fill()?;
                }
                previous = Some((x, y));
            }
        }
        if let Some((mode, [x0, y0, x1, y1], _)) = overlay.activity {
            set_color(&cx, &peer.color, 0.85);
            cx.set_line_width(1.5 / zoom);
            cx.set_dash(&[5. / zoom, 3. / zoom], 0.);
            cx.rectangle(x0, y0, x1 - x0, y1 - y0);
            cx.stroke()?;
            cx.set_dash(&[], 0.);
            cx.set_font_size(12. / zoom);
            cx.move_to(x0, y0 - 3. / zoom);
            let activity = match mode {
                Mode::Text => "Текст",
                Mode::Select => "Выделение",
            };
            cx.show_text(&format!("{} · {activity}", peer.name))?;
        }
        laser(&cx, &overlay.laser, &peer.color, zoom)?;
        if let Some(([x, y], alpha)) = overlay
            .cursor
            .as_ref()
            .and_then(|c| c.sample(Instant::now()))
        {
            cx.save()?;
            cx.translate(x, y);
            cx.scale(1. / zoom, 1. / zoom);
            cx.move_to(0., 0.);
            cx.line_to(5., 16.);
            cx.line_to(9., 10.);
            cx.line_to(15., 8.);
            cx.close_path();
            set_color(&cx, &peer.color, alpha);
            cx.fill_preserve()?;
            cx.set_source_rgba(1., 1., 1., alpha);
            cx.set_line_width(1.);
            cx.stroke()?;
            cx.set_font_size(12.);
            let extents = cx.text_extents(&peer.name)?;
            set_color(&cx, &peer.color, 0.95 * alpha);
            cx.rectangle(11., 12., extents.x_advance() + 8., 18.);
            cx.fill()?;
            cx.move_to(15., 25.);
            cx.set_source_rgba(1., 1., 1., alpha);
            cx.show_text(&peer.name)?;
            cx.restore()?;
        }
    }
    let local_color = live
        .peers
        .iter()
        .find(|p| p.client == live.client)
        .map_or("#dc4765", |p| p.color.as_str());
    laser(&cx, &live.local_laser, local_color, zoom)?;
    Ok(())
}
