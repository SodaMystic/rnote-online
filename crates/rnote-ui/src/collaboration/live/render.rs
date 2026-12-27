use super::super::ws_proto::Tool;
use super::{LASER_LIFE, Mode, Point, Preview, RnCanvas};
use gtk4::{prelude::*, subclass::prelude::*};
use p2d::bounding_volume::{Aabb, BoundingVolume};
use p2d::math::Vector2;
use rnote_compose::ext::AabbExt;
use rnote_engine::ext::GrapheneRectExt;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const DEFAULT_LOCAL_LASER_RGBA: [f64; 4] = [
    0xDC as f64 / 255.0,
    0x47 as f64 / 255.0,
    0x65 as f64 / 255.0,
    1.0,
];

pub(crate) fn tick(canvas: &RnCanvas) {
    let mut slot = canvas.imp().online_session.borrow_mut();
    let Some(session) = slot.as_mut() else { return };
    let live = &mut session.live;
    if live.local_laser.is_empty() && live.overlays.is_empty() {
        return;
    }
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
        .is_some_and(|(_, t)| now.saturating_duration_since(*t) >= LASER_LIFE)
    {
        trail.pop_front();
    }
}

#[inline]
fn set_rgba(cx: &cairo::Context, rgba: [f64; 4], alpha: f64) {
    cx.set_source_rgba(rgba[0], rgba[1], rgba[2], alpha);
}

#[inline]
fn stroke_width_for_pressure(base_width: f64, pressure: f64) -> f64 {
    (base_width * (0.3 + 0.7 * pressure)).clamp(0.1, 1e5)
}

#[inline]
fn quad_to_cubic_controls(q0: [f64; 2], q1: [f64; 2], q2: [f64; 2]) -> ([f64; 2], [f64; 2]) {
    let c1 = [
        q0[0] + (2.0 / 3.0) * (q1[0] - q0[0]),
        q0[1] + (2.0 / 3.0) * (q1[1] - q0[1]),
    ];
    let c2 = [
        q2[0] + (2.0 / 3.0) * (q1[0] - q2[0]),
        q2[1] + (2.0 / 3.0) * (q1[1] - q2[1]),
    ];
    (c1, c2)
}

#[inline]
fn merge_bounds(acc: &mut Option<Aabb>, rect: Aabb) {
    match acc {
        Some(existing) => existing.merge(&rect),
        None => *acc = Some(rect),
    }
}

#[inline]
fn doc_rect_to_surface(
    mins: Vector2,
    maxs: Vector2,
    offset: Vector2,
    zoom: f64,
    pad_left: f64,
    pad_top: f64,
    pad_right: f64,
    pad_bottom: f64,
) -> Aabb {
    Aabb::new_positive(
        Vector2::new(
            mins.x * zoom - offset.x - pad_left,
            mins.y * zoom - offset.y - pad_top,
        ),
        Vector2::new(
            maxs.x * zoom - offset.x + pad_right,
            maxs.y * zoom - offset.y + pad_bottom,
        ),
    )
}

fn trail_doc_bounds(trail: &VecDeque<(Point, Instant)>) -> Option<(Vector2, Vector2)> {
    let mut iter = trail.iter();
    let &([x0, y0, _], _) = iter.next()?;
    let mut min_x = x0;
    let mut min_y = y0;
    let mut max_x = x0;
    let mut max_y = y0;
    for &([x, y, _], _) in iter {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    Some((Vector2::new(min_x, min_y), Vector2::new(max_x, max_y)))
}

/// Draw a live ink preview with local quadratic midpoint Bézier smoothing.
/// Batches consecutive segments with similar pressure width into fewer `cx.stroke()` calls.
const EDGE_MARGIN: f64 = 28.0;
const MAX_EDGE_LABEL_CHARS: usize = 14;

#[derive(Debug, Clone, Copy, PartialEq)]
struct EdgeIndicator {
    /// Anchor position in surface coordinates (inset from viewport edges).
    x: f64,
    y: f64,
    /// Direction angle (radians) from viewport center toward the off-screen cursor.
    angle: f64,
}

fn compute_edge_indicator(
    cursor_sx: f64,
    cursor_sy: f64,
    view_w: f64,
    view_h: f64,
    margin: f64,
) -> Option<EdgeIndicator> {
    if view_w <= 0.0 || view_h <= 0.0 {
        return None;
    }
    if cursor_sx >= 0.0 && cursor_sx <= view_w && cursor_sy >= 0.0 && cursor_sy <= view_h {
        return None;
    }
    if !cursor_sx.is_finite() || !cursor_sy.is_finite() {
        return None;
    }
    let cx = view_w * 0.5;
    let cy = view_h * 0.5;
    let dx = cursor_sx - cx;
    let dy = cursor_sy - cy;
    if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
        return None;
    }
    let mx = margin.min(view_w * 0.45);
    let my = margin.min(view_h * 0.45);
    let tx = if dx.abs() > 1e-6 {
        (cx - mx) / dx.abs()
    } else {
        f64::INFINITY
    };
    let ty = if dy.abs() > 1e-6 {
        (cy - my) / dy.abs()
    } else {
        f64::INFINITY
    };
    let t = tx.min(ty);
    Some(EdgeIndicator {
        x: cx + dx * t,
        y: cy + dy * t,
        angle: dy.atan2(dx),
    })
}

fn truncate_label(name: &str, max_chars: usize) -> String {
    let mut chars = name.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut out: String = collected
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        out.push('…');
        out
    } else {
        collected
    }
}

fn rounded_rect(cx: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let pi = std::f64::consts::PI;
    cx.new_sub_path();
    cx.arc(x + w - r, y + r, r, -pi * 0.5, 0.0);
    cx.arc(x + w - r, y + h - r, r, 0.0, pi * 0.5);
    cx.arc(x + r, y + h - r, r, pi * 0.5, pi);
    cx.arc(x + r, y + r, r, pi, pi * 1.5);
    cx.close_path();
}

fn draw_offscreen_indicator(
    snapshot: &gtk4::Snapshot,
    surface_bounds: Aabb,
    indicator: EdgeIndicator,
    name: &str,
    rgba: [f64; 4],
    alpha: f64,
) -> Result<(), cairo::Error> {
    let label = truncate_label(name, MAX_EDGE_LABEL_CHARS);
    let cos = indicator.angle.cos();
    let sin = indicator.angle.sin();
    let tip_offset = 14.0;
    let tip_x = indicator.x + cos * tip_offset;
    let tip_y = indicator.y + sin * tip_offset;

    // Shift the pill inward along the opposite vector so the name stays inside the canvas.
    let est_half_w = (label.chars().count() as f64 * 4.5 + 18.0).clamp(24.0, 90.0);
    let est_half_h = 12.0;
    let margin = 10.0;
    let view_w = surface_bounds.maxs.x;
    let view_h = surface_bounds.maxs.y;
    let center_x = (indicator.x - cos * (est_half_w * 0.45 + 6.0))
        .clamp((est_half_w + margin).min(view_w * 0.5), (view_w - est_half_w - margin).max(view_w * 0.5));
    let center_y = (indicator.y - sin * (est_half_h + 10.0))
        .clamp((est_half_h + margin).min(view_h * 0.5), (view_h - est_half_h - margin).max(view_h * 0.5));

    let clip_pad_x = est_half_w + 32.0;
    let clip_pad_y = 40.0;
    let rect = Aabb::new_positive(
        Vector2::new(
            (center_x - clip_pad_x).min(tip_x - 16.0),
            (center_y - clip_pad_y).min(tip_y - 16.0),
        ),
        Vector2::new(
            (center_x + clip_pad_x).max(tip_x + 16.0),
            (center_y + clip_pad_y).max(tip_y + 16.0),
        ),
    );
    let Some(mut clipped) = rect.intersection(&surface_bounds) else {
        return Ok(());
    };
    clipped = clipped.ceil();
    clipped.ensure_positive();
    let ext = clipped.extents();
    if ext.x <= 0.0 || ext.y <= 0.0 {
        return Ok(());
    }

    snapshot.save();
    let res = (|| -> Result<(), cairo::Error> {
        let cx = snapshot.append_cairo(&gtk4::graphene::Rect::from_p2d_aabb(clipped));
        cx.set_line_cap(cairo::LineCap::Round);
        cx.set_line_join(cairo::LineJoin::Round);

        // Directional chevron arrow at the viewport edge.
        cx.save()?;
        cx.translate(indicator.x, indicator.y);
        cx.rotate(indicator.angle);
        cx.move_to(tip_offset, 0.0);
        cx.line_to(-2.0, -7.5);
        cx.line_to(1.5, 0.0);
        cx.line_to(-2.0, 7.5);
        cx.close_path();
        set_rgba(&cx, rgba, 0.95 * alpha);
        cx.fill_preserve()?;
        cx.set_source_rgba(1.0, 1.0, 1.0, 0.95 * alpha);
        cx.set_line_width(1.2);
        cx.stroke()?;
        cx.restore()?;

        // Compact rounded pill with peer name kept safely inside the viewport.
        cx.set_font_size(11.5);
        let text_ext = cx.text_extents(&label)?;
        let pill_w = text_ext.x_advance() + 14.0;
        let pill_h = 20.0;
        let pill_x = (center_x - pill_w * 0.5).clamp(6.0, (view_w - pill_w - 6.0).max(6.0));
        let pill_y = (center_y - pill_h * 0.5).clamp(6.0, (view_h - pill_h - 6.0).max(6.0));
        rounded_rect(&cx, pill_x, pill_y, pill_w, pill_h, 10.0);
        set_rgba(&cx, rgba, 0.92 * alpha);
        cx.fill_preserve()?;
        cx.set_source_rgba(1.0, 1.0, 1.0, 0.9 * alpha);
        cx.set_line_width(1.2);
        cx.stroke()?;

        cx.move_to(pill_x + 7.0, pill_y + 14.0);
        cx.set_source_rgba(1.0, 1.0, 1.0, alpha);
        cx.show_text(&label)?;
        Ok(())
    })();
    snapshot.restore();
    res
}

fn draw_preview(cx: &cairo::Context, preview: &Preview) -> Result<(), cairo::Error> {
    let pts = &preview.points;
    if pts.is_empty() {
        return Ok(());
    }

    if preview.highlighter {
        cx.save()?;
        cx.set_operator(cairo::Operator::Over);
        let alpha = if preview.rgba[3] < 0.99 {
            preview.rgba[3].clamp(0.05, 1.0)
        } else {
            0.45
        };
        set_rgba(cx, preview.rgba, alpha);
        let width = preview.width.clamp(0.1, 1e5);
        if pts.len() == 1 {
            cx.new_path();
            cx.arc(pts[0][0], pts[0][1], width / 2.0, 0.0, std::f64::consts::TAU);
            cx.fill()?;
        } else if pts.len() == 2 {
            cx.set_line_width(width);
            cx.move_to(pts[0][0], pts[0][1]);
            cx.line_to(pts[1][0], pts[1][1]);
            cx.stroke()?;
        } else {
            cx.set_line_width(width);
            let m0 = [(pts[0][0] + pts[1][0]) * 0.5, (pts[0][1] + pts[1][1]) * 0.5];
            cx.move_to(pts[0][0], pts[0][1]);
            cx.line_to(m0[0], m0[1]);
            let mut prev_mid = m0;
            for i in 1..(pts.len() - 1) {
                let ctrl = [pts[i][0], pts[i][1]];
                let next_mid = [
                    (pts[i][0] + pts[i + 1][0]) * 0.5,
                    (pts[i][1] + pts[i + 1][1]) * 0.5,
                ];
                let (c1, c2) = quad_to_cubic_controls(prev_mid, ctrl, next_mid);
                cx.curve_to(c1[0], c1[1], c2[0], c2[1], next_mid[0], next_mid[1]);
                prev_mid = next_mid;
            }
            let last = pts[pts.len() - 1];
            cx.line_to(last[0], last[1]);
            cx.stroke()?;
        }
        cx.restore()?;
        return Ok(());
    }

    let alpha = (preview.rgba[3] * 0.85).clamp(0.05, 1.0);
    set_rgba(cx, preview.rgba, alpha);

    match pts.len() {
        1 => {
            let w = stroke_width_for_pressure(preview.width, pts[0][2]);
            cx.new_path();
            cx.arc(pts[0][0], pts[0][1], w / 2.0, 0.0, std::f64::consts::TAU);
            cx.fill()?;
        }
        2 => {
            let avg_p = (pts[0][2] + pts[1][2]) * 0.5;
            cx.set_line_width(stroke_width_for_pressure(preview.width, avg_p));
            cx.move_to(pts[0][0], pts[0][1]);
            cx.line_to(pts[1][0], pts[1][1]);
            cx.stroke()?;
        }
        _ => {
            // Batch consecutive Bézier segments whose width differs by < 0.25 doc units
            // so mouse strokes (constant pressure) render in 1 single Cairo stroke() call.
            const WIDTH_BATCH_EPS: f64 = 0.25;
            let m0 = [(pts[0][0] + pts[1][0]) * 0.5, (pts[0][1] + pts[1][1]) * 0.5];
            let mut batch_width =
                stroke_width_for_pressure(preview.width, (pts[0][2] + pts[1][2]) * 0.5);
            cx.set_line_width(batch_width);
            cx.move_to(pts[0][0], pts[0][1]);
            cx.line_to(m0[0], m0[1]);

            let mut prev_mid = m0;
            for i in 1..(pts.len() - 1) {
                let ctrl = [pts[i][0], pts[i][1]];
                let next_mid = [
                    (pts[i][0] + pts[i + 1][0]) * 0.5,
                    (pts[i][1] + pts[i + 1][1]) * 0.5,
                ];
                let (c1, c2) = quad_to_cubic_controls(prev_mid, ctrl, next_mid);
                let smooth_p = 0.25 * pts[i - 1][2] + 0.5 * pts[i][2] + 0.25 * pts[i + 1][2];
                let seg_width = stroke_width_for_pressure(preview.width, smooth_p);
                if (seg_width - batch_width).abs() >= WIDTH_BATCH_EPS {
                    cx.stroke()?;
                    batch_width = seg_width;
                    cx.set_line_width(batch_width);
                    cx.move_to(prev_mid[0], prev_mid[1]);
                }
                cx.curve_to(c1[0], c1[1], c2[0], c2[1], next_mid[0], next_mid[1]);
                prev_mid = next_mid;
            }

            let last = pts[pts.len() - 1];
            let prev = pts[pts.len() - 2];
            let end_width = stroke_width_for_pressure(preview.width, (prev[2] + last[2]) * 0.5);
            if (end_width - batch_width).abs() >= WIDTH_BATCH_EPS {
                cx.stroke()?;
                cx.set_line_width(end_width);
                cx.move_to(prev_mid[0], prev_mid[1]);
            }
            cx.line_to(last[0], last[1]);
            cx.stroke()?;
        }
    }
    Ok(())
}

fn tool_hint(tool: Tool) -> Option<&'static str> {
    match tool {
        Tool::Brush => None,
        Tool::Highlighter => Some("маркер"),
        Tool::Eraser => Some("ластик"),
        Tool::Selector => Some("выделение"),
        Tool::Shaper => Some("фигура"),
        Tool::Typewriter => Some("текст"),
        Tool::Laser => Some("лазер"),
    }
}

fn laser(
    cx: &cairo::Context,
    trail: &VecDeque<(Point, Instant)>,
    rgba: [f64; 4],
    zoom: f64,
    now: Instant,
) -> Result<(), cairo::Error> {
    let mut previous = None;
    for &([x, y, _], t) in trail {
        let age = now.saturating_duration_since(t).as_secs_f64();
        let alpha = (1.0 - age / LASER_LIFE.as_secs_f64()).clamp(0.0, 1.0);
        set_rgba(cx, rgba, alpha);
        if let Some((px, py, then)) = previous
            && t.saturating_duration_since(then) < Duration::from_millis(100)
        {
            cx.set_line_width(3.0 / zoom);
            cx.move_to(px, py);
            cx.line_to(x, y);
            cx.stroke()?;
        }
        cx.new_path();
        cx.arc(x, y, 2.5 / zoom, 0.0, std::f64::consts::TAU);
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

    let now = Instant::now();
    let engine = canvas.engine_ref();
    let camera = &engine.camera;
    let zoom = camera.total_zoom();
    let offset = camera.offset();
    let surface_size = camera.size();
    if surface_size.x <= 0.0 || surface_size.y <= 0.0 {
        return Ok(());
    }
    let surface_bounds = Aabb::new_positive(Vector2::ZERO, surface_size);
    let durable = session.state.borrow();

    // First compute the tight surface-space dirty bounding box of actually visible overlays.
    // Avoids allocating a full-screen Cairo surface every frame (and skips Cairo completely
    // when remote peers are idle/faded/offscreen).
    let mut dirty_surface: Option<Aabb> = None;
    let mut offscreen_cursors = Vec::new();

    for peer in &live.peers {
        let Some(overlay) = live.overlays.get(&peer.client) else {
            continue;
        };
        for (id, preview) in &overlay.previews {
            if durable.contains_durable_id(id) || preview.points.is_empty() {
                continue;
            }
            let pad = (preview.width * zoom).max(4.0) + 4.0;
            let rect = doc_rect_to_surface(
                Vector2::new(preview.bounds[0], preview.bounds[1]),
                Vector2::new(preview.bounds[2], preview.bounds[3]),
                offset,
                zoom,
                pad,
                pad,
                pad,
                pad,
            );
            if let Some(clipped) = rect.intersection(&surface_bounds) {
                merge_bounds(&mut dirty_surface, clipped);
            }
        }
        if let Some((_, [x0, y0, x1, y1], _)) = overlay.activity {
            let rect = doc_rect_to_surface(
                Vector2::new(x0, y0),
                Vector2::new(x1, y1),
                offset,
                zoom,
                6.0,
                22.0,
                220.0,
                6.0,
            );
            if let Some(clipped) = rect.intersection(&surface_bounds) {
                merge_bounds(&mut dirty_surface, clipped);
            }
        }
        if let Some((mins, maxs)) = trail_doc_bounds(&overlay.laser) {
            let rect = doc_rect_to_surface(mins, maxs, offset, zoom, 8.0, 8.0, 8.0, 8.0);
            if let Some(clipped) = rect.intersection(&surface_bounds) {
                merge_bounds(&mut dirty_surface, clipped);
            }
        }
        if let Some(cursor) = overlay.cursor.as_ref()
            && let Some(([x, y], alpha)) = cursor.sample(now)
        {
            let sx = x * zoom - offset.x;
            let sy = y * zoom - offset.y;
            if let Some(indicator) =
                compute_edge_indicator(sx, sy, surface_size.x, surface_size.y, EDGE_MARGIN)
            {
                offscreen_cursors.push((peer, indicator, alpha));
            } else {
                let width = cursor.width() as f64;
                let ring_pad = if width > 0.0 {
                    (width * zoom * 0.5).clamp(2.0, 200.0) + 16.0
                } else {
                    16.0
                };
                let label_chars = peer.name.chars().count()
                    + tool_hint(cursor.tool()).map_or(0, |hint| hint.chars().count() + 3);
                let badge_right_pad = ((label_chars as f64) * 8.5 + 48.0).max(260.0);
                let rect = doc_rect_to_surface(
                    Vector2::new(x, y),
                    Vector2::new(x, y),
                    offset,
                    zoom,
                    ring_pad,
                    ring_pad,
                    ring_pad.max(badge_right_pad),
                    ring_pad.max(44.0),
                );
                if let Some(clipped) = rect.intersection(&surface_bounds) {
                    merge_bounds(&mut dirty_surface, clipped);
                }
            }
        }
    }

    if let Some((mins, maxs)) = trail_doc_bounds(&live.local_laser) {
        let rect = doc_rect_to_surface(mins, maxs, offset, zoom, 8.0, 8.0, 8.0, 8.0);
        if let Some(clipped) = rect.intersection(&surface_bounds) {
            merge_bounds(&mut dirty_surface, clipped);
        }
    }

    if let Some(mut bounds_on_surface) = dirty_surface {
        bounds_on_surface = bounds_on_surface.ceil();
        bounds_on_surface.ensure_positive();
        let extents = bounds_on_surface.extents();
        if extents.x > 0.0 && extents.y > 0.0 {
            // IMPORTANT: Never wrap `snapshot.append_cairo` in `snapshot.transform(camera_transform)`!
            // GTK4's `gtk_snapshot_append_cairo` applies scale+translate in the wrong order when
            // zoom != 1.0, shifting Cairo drawings by `-offset * (zoom - 1)` relative to GSK nodes.
            // Match `DrawableOnDoc::draw_on_doc_to_gtk_snapshot`: append in surface coords and apply
            // the camera transform directly on the Cairo context (`translate(-offset)` then `scale(zoom)`).
            snapshot.save();
            let res = (|| -> Result<(), cairo::Error> {
                let cx = snapshot.append_cairo(&gtk4::graphene::Rect::from_p2d_aabb(bounds_on_surface));
                cx.translate(-offset.x, -offset.y);
                cx.scale(zoom, zoom);
                cx.set_line_cap(cairo::LineCap::Round);
                cx.set_line_join(cairo::LineJoin::Round);

                for peer in &live.peers {
                    let Some(overlay) = live.overlays.get(&peer.client) else {
                        continue;
                    };
                    for (id, preview) in &overlay.previews {
                        if durable.contains_durable_id(id) || preview.points.is_empty() {
                            continue;
                        }
                        let pad = (preview.width * zoom).max(4.0) + 4.0;
                        let rect = doc_rect_to_surface(
                            Vector2::new(preview.bounds[0], preview.bounds[1]),
                            Vector2::new(preview.bounds[2], preview.bounds[3]),
                            offset,
                            zoom,
                            pad,
                            pad,
                            pad,
                            pad,
                        );
                        if !rect.intersects(&bounds_on_surface) {
                            continue;
                        }
                        draw_preview(&cx, preview)?;
                    }
                    if let Some((mode, [x0, y0, x1, y1], _)) = overlay.activity {
                        set_rgba(&cx, peer.rgba, 0.85);
                        cx.set_line_width(1.5 / zoom);
                        cx.set_dash(&[5.0 / zoom, 3.0 / zoom], 0.0);
                        cx.rectangle(x0, y0, x1 - x0, y1 - y0);
                        cx.stroke()?;
                        cx.set_dash(&[], 0.0);
                        cx.set_font_size(12.0 / zoom);
                        cx.move_to(x0, y0 - 3.0 / zoom);
                        let activity = match mode {
                            Mode::Text => "Текст",
                            Mode::Select => "Выделение",
                        };
                        cx.show_text(&format!("{} · {activity}", peer.name))?;
                        cx.new_path();
                    }
                    if !overlay.laser.is_empty() {
                        laser(&cx, &overlay.laser, peer.rgba, zoom, now)?;
                    }
                    if let Some(cursor) = overlay.cursor.as_ref()
                        && let Some(([x, y], alpha)) = cursor.sample(now)
                    {
                        let sx = x * zoom - offset.x;
                        let sy = y * zoom - offset.y;
                        if compute_edge_indicator(sx, sy, surface_size.x, surface_size.y, EDGE_MARGIN)
                            .is_some()
                        {
                            continue;
                        }
                        let tool = cursor.tool();
                        cx.save()?;
                        cx.translate(x, y);
                        cx.scale(1.0 / zoom, 1.0 / zoom);

                        let width = cursor.width() as f64;
                        if width > 0.0 {
                            let radius = (width * zoom * 0.5).clamp(2.0, 200.0);
                            match tool {
                                Tool::Eraser => {
                                    cx.new_path();
                                    cx.arc(0.0, 0.0, radius, 0.0, std::f64::consts::TAU);
                                    set_rgba(&cx, peer.rgba, 0.10 * alpha);
                                    cx.fill_preserve()?;
                                    cx.set_dash(&[4.0, 3.0], 0.0);
                                    set_rgba(&cx, peer.rgba, 0.85 * alpha);
                                    cx.set_line_width(1.5);
                                    cx.stroke()?;
                                    cx.set_dash(&[], 0.0);
                                }
                                Tool::Highlighter => {
                                    cx.new_path();
                                    cx.arc(0.0, 0.0, radius, 0.0, std::f64::consts::TAU);
                                    set_rgba(&cx, peer.rgba, 0.22 * alpha);
                                    cx.fill_preserve()?;
                                    set_rgba(&cx, peer.rgba, 0.75 * alpha);
                                    cx.set_line_width(1.2);
                                    cx.stroke()?;
                                }
                                Tool::Brush | Tool::Shaper => {
                                    cx.new_path();
                                    cx.arc(0.0, 0.0, radius, 0.0, std::f64::consts::TAU);
                                    cx.set_source_rgba(1.0, 1.0, 1.0, 0.65 * alpha);
                                    cx.set_line_width(2.4);
                                    cx.stroke_preserve()?;
                                    set_rgba(&cx, peer.rgba, 0.85 * alpha);
                                    cx.set_line_width(1.2);
                                    cx.stroke()?;
                                }
                                Tool::Selector | Tool::Typewriter | Tool::Laser => {}
                            }
                        } else if tool == Tool::Eraser {
                            cx.new_path();
                            cx.arc(0.0, 0.0, 10.0, 0.0, std::f64::consts::TAU);
                            set_rgba(&cx, peer.rgba, 0.14 * alpha);
                            cx.fill_preserve()?;
                            set_rgba(&cx, peer.rgba, 0.75 * alpha);
                            cx.set_line_width(1.5);
                            cx.stroke()?;
                        }

                        cx.move_to(0.0, 0.0);
                        cx.line_to(5.0, 16.0);
                        cx.line_to(9.0, 10.0);
                        cx.line_to(15.0, 8.0);
                        cx.close_path();
                        set_rgba(&cx, peer.rgba, alpha);
                        cx.fill_preserve()?;
                        cx.set_source_rgba(1.0, 1.0, 1.0, alpha);
                        cx.set_line_width(1.0);
                        cx.stroke()?;

                        cx.set_font_size(12.0);
                        let badge = match tool_hint(tool) {
                            Some(hint) => format!("{} · {hint}", peer.name),
                            None => peer.name.clone(),
                        };
                        let extents = cx.text_extents(&badge)?;
                        set_rgba(&cx, peer.rgba, 0.95 * alpha);
                        cx.rectangle(11.0, 12.0, extents.x_advance() + 8.0, 18.0);
                        cx.fill()?;
                        cx.move_to(15.0, 25.0);
                        cx.set_source_rgba(1.0, 1.0, 1.0, alpha);
                        cx.show_text(&badge)?;
                        cx.new_path();
                        cx.restore()?;
                    }
                }

                if !live.local_laser.is_empty() {
                    let local_rgba = live
                        .peers
                        .iter()
                        .find(|p| p.client == live.client)
                        .map_or(DEFAULT_LOCAL_LASER_RGBA, |p| p.rgba);
                    laser(&cx, &live.local_laser, local_rgba, zoom, now)?;
                }

                Ok(())
            })();
            snapshot.restore();
            res?;
        }
    }

    for (peer, indicator, alpha) in offscreen_cursors {
        draw_offscreen_indicator(snapshot, surface_bounds, indicator, &peer.name, peer.rgba, alpha)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_indicator_returns_none_inside_viewport() {
        assert_eq!(compute_edge_indicator(100.0, 200.0, 800.0, 600.0, 28.0), None);
        assert_eq!(compute_edge_indicator(0.0, 0.0, 800.0, 600.0, 28.0), None);
        assert_eq!(compute_edge_indicator(800.0, 600.0, 800.0, 600.0, 28.0), None);
    }

    #[test]
    fn edge_indicator_pins_to_expected_edges() {
        let right = compute_edge_indicator(1200.0, 300.0, 800.0, 600.0, 28.0).unwrap();
        assert!((right.x - 772.0).abs() < 1e-6);
        assert!((right.y - 300.0).abs() < 1e-6);
        assert!(right.angle.abs() < 1e-6);

        let left = compute_edge_indicator(-500.0, 300.0, 800.0, 600.0, 28.0).unwrap();
        assert!((left.x - 28.0).abs() < 1e-6);
        assert!((left.y - 300.0).abs() < 1e-6);
        assert!((left.angle.abs() - std::f64::consts::PI).abs() < 1e-6);

        let top = compute_edge_indicator(400.0, -400.0, 800.0, 600.0, 28.0).unwrap();
        assert!((top.x - 400.0).abs() < 1e-6);
        assert!((top.y - 28.0).abs() < 1e-6);
        assert!((top.angle + std::f64::consts::FRAC_PI_2).abs() < 1e-6);
    }

    #[test]
    fn truncate_label_handles_cyrillic_safely() {
        assert_eq!(truncate_label("Аня", 14), "Аня");
        assert_eq!(truncate_label("ОченьДлинноеИмяУчастника", 10), "ОченьДлин…");
    }
}
