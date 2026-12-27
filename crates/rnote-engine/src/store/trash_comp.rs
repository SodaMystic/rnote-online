// Imports
use super::chrono_comp::StrokeLayer;
use super::{StrokeKey, StrokeStore};
use crate::WidgetFlags;
use crate::strokes::{BrushStroke, Stroke};
use p2d::bounding_volume::Aabb;
use p2d::math::Vector2;
use rnote_compose::PenPath;
use rnote_compose::penpath::Segment;
use rnote_compose::shapes::Shapeable;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, rename = "trash_component")]
pub struct TrashComponent {
    #[serde(rename = "trashed")]
    pub trashed: bool,
}

impl Default for TrashComponent {
    fn default() -> Self {
        Self { trashed: false }
    }
}

fn circle_intersects_aabb(center: Vector2, radius: f64, aabb: &Aabb) -> bool {
    let cx = center.x.clamp(aabb.mins.x, aabb.maxs.x);
    let cy = center.y.clamp(aabb.mins.y, aabb.maxs.y);
    let dx = center.x - cx;
    let dy = center.y - cy;
    dx * dx + dy * dy <= radius * radius
}

fn point_to_line_seg_dist_sq(p: Vector2, a: Vector2, b: Vector2) -> f64 {
    let ab = b - a;
    let ab_len_sq = ab.x * ab.x + ab.y * ab.y;
    if ab_len_sq <= f64::EPSILON {
        let d = p - a;
        return d.x * d.x + d.y * d.y;
    }
    let t = (((p.x - a.x) * ab.x + (p.y - a.y) * ab.y) / ab_len_sq).clamp(0.0, 1.0);
    let cx = a.x + t * ab.x;
    let cy = a.y + t * ab.y;
    let dx = p.x - cx;
    let dy = p.y - cy;
    dx * dx + dy * dy
}

const MAX_FLATTEN_STEPS: usize = 1024;

fn finite_vec(v: Vector2) -> bool {
    v.x.is_finite() && v.y.is_finite()
}

fn curve_flatten_tolerance(points: &[Vector2], radius: f64) -> Option<f64> {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in points {
        if !finite_vec(*p) {
            return None;
        }
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    let span = (max_x - min_x).max(max_y - min_y);
    if !span.is_finite() {
        return None;
    }
    Some(((span / 128.0).max(radius * 0.1)).max(0.5))
}

fn circle_intersects_flattened(
    center: Vector2,
    r_sq: f64,
    start: Vector2,
    tolerance: f64,
    els: impl IntoIterator<Item = kurbo::PathEl>,
) -> bool {
    let mut hit = false;
    let mut steps = 0usize;
    let mut prev = start;
    kurbo::flatten(els, tolerance, |el| {
        if hit || steps >= MAX_FLATTEN_STEPS {
            return;
        }
        match el {
            kurbo::PathEl::MoveTo(p) => prev = Vector2::new(p.x, p.y),
            kurbo::PathEl::LineTo(p) => {
                steps += 1;
                let next = Vector2::new(p.x, p.y);
                if finite_vec(prev)
                    && finite_vec(next)
                    && point_to_line_seg_dist_sq(center, prev, next) <= r_sq
                {
                    hit = true;
                }
                prev = next;
            }
            _ => {}
        }
    });
    hit
}

fn circle_intersects_segment(center: Vector2, radius: f64, start: Vector2, seg: &Segment) -> bool {
    if !finite_vec(center) || !radius.is_finite() || radius < 0.0 || !finite_vec(start) {
        return false;
    }
    let r_sq = radius * radius;
    if !r_sq.is_finite() {
        return false;
    }
    match seg {
        Segment::LineTo { end } => {
            finite_vec(end.pos) && point_to_line_seg_dist_sq(center, start, end.pos) <= r_sq
        }
        Segment::QuadBezTo { cp, end } => {
            let Some(tolerance) = curve_flatten_tolerance(&[start, *cp, end.pos], radius) else {
                return false;
            };
            circle_intersects_flattened(
                center,
                r_sq,
                start,
                tolerance,
                [
                    kurbo::PathEl::MoveTo(kurbo::Point::new(start.x, start.y)),
                    kurbo::PathEl::QuadTo(
                        kurbo::Point::new(cp.x, cp.y),
                        kurbo::Point::new(end.pos.x, end.pos.y),
                    ),
                ],
            )
        }
        Segment::CubBezTo { cp1, cp2, end } => {
            let Some(tolerance) = curve_flatten_tolerance(&[start, *cp1, *cp2, end.pos], radius)
            else {
                return false;
            };
            circle_intersects_flattened(
                center,
                r_sq,
                start,
                tolerance,
                [
                    kurbo::PathEl::MoveTo(kurbo::Point::new(start.x, start.y)),
                    kurbo::PathEl::CurveTo(
                        kurbo::Point::new(cp1.x, cp1.y),
                        kurbo::Point::new(cp2.x, cp2.y),
                        kurbo::Point::new(end.pos.x, end.pos.y),
                    ),
                ],
            )
        }
    }
}

/// Systems that are related to trashing.
impl StrokeStore {
    /// Rebuild the slotmap with empty trash components with the keys returned from the stroke components.
    pub(crate) fn rebuild_trash_components_slotmap(&mut self) {
        self.trash_components = Arc::new(slotmap::SecondaryMap::new());
        self.stroke_components.keys().for_each(|key| {
            Arc::make_mut(&mut self.trash_components)
                .insert(key, Arc::new(TrashComponent::default()));
        });
    }

    /// Ability if trashing is supported.
    #[allow(unused)]
    pub(crate) fn can_trash(&self, key: StrokeKey) -> bool {
        self.trash_components.get(key).is_some()
    }

    pub(crate) fn trashed(&self, key: StrokeKey) -> Option<bool> {
        self.trash_components.get(key).map(|t| t.trashed)
    }

    pub(crate) fn set_trashed(&mut self, key: StrokeKey, trash: bool) {
        if let Some(trash_comp) = Arc::make_mut(&mut self.trash_components)
            .get_mut(key)
            .map(Arc::make_mut)
        {
            trash_comp.trashed = trash;
            self.update_chrono_to_last(key);
        }
    }

    pub(crate) fn set_trashed_keys(&mut self, keys: &[StrokeKey], trash: bool) {
        keys.iter().for_each(|&key| {
            self.set_selected(key, false);
            self.set_trashed(key, trash);
        });
    }

    pub(crate) fn trashed_keys_unordered(&self) -> Vec<StrokeKey> {
        self.stroke_components
            .keys()
            .filter(|&key| self.trashed(key).unwrap_or(false))
            .collect()
    }

    /// Removes all trashed strokes permanently from the store.
    #[allow(unused)]
    pub(crate) fn remove_trashed_strokes(&mut self) -> Vec<Stroke> {
        self.trashed_keys_unordered()
            .into_iter()
            .filter_map(|k| self.remove_stroke(k))
            .collect()
    }

    /// Trash strokes that collide with the given bounds.
    pub(crate) fn trash_colliding_strokes(
        &mut self,
        eraser_bounds: Aabb,
        _viewport: Aabb,
    ) -> WidgetFlags {
        let mut widget_flags = WidgetFlags::default();

        let center = eraser_bounds.center();
        let radius = eraser_bounds.half_extents().x.min(eraser_bounds.half_extents().y);
        let candidate_keys = self.key_tree.keys_intersecting_bounds(eraser_bounds);

        for key in candidate_keys {
            if self.trashed(key).unwrap_or(false) {
                continue;
            }

            let mut trash_current_stroke = false;

            if let Some(stroke) = self.stroke_components.get(key) {
                match stroke.as_ref() {
                    Stroke::BrushStroke(_) | Stroke::ShapeStroke(_) => {
                        // First check if eraser circle even intersects stroke bounds, avoiding unnecessary work
                        if circle_intersects_aabb(center, radius, &stroke.bounds()) {
                            for hitbox in stroke.hitboxes().into_iter() {
                                if circle_intersects_aabb(center, radius, &hitbox) {
                                    trash_current_stroke = true;

                                    break;
                                }
                            }
                        }
                    }
                    // Ignore other strokes when trashing with the Eraser
                    Stroke::TextStroke(_) | Stroke::VectorImage(_) | Stroke::BitmapImage(_) => {}
                }
            }

            if trash_current_stroke {
                self.set_trashed(key, true);
                widget_flags.store_modified = true;
                widget_flags.resize = true;
            }
        }

        widget_flags
    }

    /// Remove colliding stroke segments with the given bounds.
    /// The stroke is then split. Strokes that don't have segments are trashed completely.
    ///
    /// Returns the keys of all created or modified strokes.
    ///
    /// The returned strokes need to update their rendering.
    pub(crate) fn split_colliding_strokes(
        &mut self,
        eraser_bounds: Aabb,
        _viewport: Aabb,
    ) -> (Vec<StrokeKey>, WidgetFlags) {
        let mut widget_flags = WidgetFlags::default();
        let mut modified_keys = vec![];
        let mut new_strokes: Vec<(Stroke, StrokeLayer)> = vec![];

        let center = eraser_bounds.center();
        let radius = eraser_bounds.half_extents().x.min(eraser_bounds.half_extents().y);
        let candidate_keys = self.key_tree.keys_intersecting_bounds(eraser_bounds);

        for key in candidate_keys {
            if self.trashed(key).unwrap_or(false) {
                continue;
            }

            let Some(stroke_ref) = self.stroke_components.get(key) else {
                continue;
            };
            let Some(chrono_comp) = self.chrono_components.get(key) else {
                continue;
            };
            let layer = chrono_comp.layer;
            let stroke_bounds = stroke_ref.bounds();

            if !circle_intersects_aabb(center, radius, &stroke_bounds) {
                continue;
            }

            let mut trash_current_stroke = false;
            let mut replacement_path: Option<PenPath> = None;
            let mut stroke_modified = false;

            match stroke_ref.as_ref() {
                Stroke::BrushStroke(brushstroke) => {
                    let half_w = brushstroke.style.stroke_width() * 0.5;
                    let mut hits = brushstroke
                        .path
                        .hittest(&eraser_bounds, half_w)
                        .into_iter()
                        .filter(|&idx| {
                            let seg_start = if idx == 0 {
                                brushstroke.path.start.pos
                            } else {
                                brushstroke.path.segments[idx - 1].end().pos
                            };
                            circle_intersects_segment(
                                center,
                                radius + half_w,
                                seg_start,
                                &brushstroke.path.segments[idx],
                            )
                        });

                    if let Some(first_hit) = hits.next() {
                        let mut split = Vec::new();
                        let mut prev = first_hit;
                        for hit in hits {
                            let split_slice = &brushstroke.path.segments[prev..hit];

                            // skip splits that don't have at least two segments (one's end as path start, one additional)
                            if split_slice.len() > 1 {
                                split.push(split_slice.to_vec());
                            }

                            prev = hit;
                        }

                        // Catch the last
                        let last_split = &brushstroke.path.segments[prev..];
                        if last_split.len() > 1 {
                            split.push(last_split.to_vec());
                        }

                        for next_split in split {
                            let mut next_split_iter = next_split.into_iter();
                            let next_start = next_split_iter.next().unwrap().end();

                            new_strokes.push((
                                Stroke::BrushStroke(BrushStroke::from_penpath(
                                    PenPath::new_w_segments(next_start, next_split_iter),
                                    brushstroke.style.clone(),
                                )),
                                layer,
                            ));
                        }

                        let first_split = &brushstroke.path.segments[..first_hit];
                        // Modify the original stroke at the end.
                        // We keep the start, so we only need at least one segment
                        if !first_split.is_empty() {
                            replacement_path = Some(PenPath::new_w_segments(
                                brushstroke.path.start,
                                first_split.to_vec(),
                            ));
                        } else {
                            trash_current_stroke = true;
                        }

                        stroke_modified = true;
                    }
                }
                Stroke::ShapeStroke(_) => {
                    if stroke_ref
                        .hitboxes()
                        .iter()
                        .any(|hitbox_elem| circle_intersects_aabb(center, radius, hitbox_elem))
                    {
                        trash_current_stroke = true;
                        stroke_modified = true;
                    }
                }
                // Ignore other strokes when trashing with the Eraser
                Stroke::TextStroke(_) | Stroke::VectorImage(_) | Stroke::BitmapImage(_) => {}
            }

            if let Some(new_path) = replacement_path
                && let Some(stroke) = Arc::make_mut(&mut self.stroke_components)
                    .get_mut(key)
                    .map(Arc::make_mut)
            {
                if let Stroke::BrushStroke(brushstroke) = stroke {
                    brushstroke.replace_path(new_path);
                }
                self.key_tree.update_with_key(key, stroke.bounds());
            }

            if trash_current_stroke {
                self.set_trashed(key, true);
                widget_flags.store_modified = true;
                widget_flags.resize = true;
            } else if stroke_modified {
                modified_keys.push(key);
            }
        }

        modified_keys.append(
            &mut new_strokes
                .into_iter()
                .map(|(new_stroke, layer)| self.insert_stroke(new_stroke, Some(layer)))
                .collect(),
        );

        if !modified_keys.is_empty() {
            widget_flags.store_modified = true;
            widget_flags.resize = true;
        }

        (modified_keys, widget_flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rnote_compose::penpath::Element;
    use rnote_compose::style::Style;
    use rnote_compose::style::smooth::SmoothOptions;

    fn make_line_brushstroke(points: &[(f64, f64)], stroke_width: f64) -> Stroke {
        let mut iter = points.iter().copied();
        let (sx, sy) = iter.next().unwrap();
        let start = Element::new(Vector2::new(sx, sy), 0.5);
        let segments = iter.map(|(x, y)| Segment::LineTo {
            end: Element::new(Vector2::new(x, y), 0.5),
        });
        let mut opts = SmoothOptions::default();
        opts.stroke_width = stroke_width;
        Stroke::BrushStroke(BrushStroke::from_penpath(
            PenPath::new_w_segments(start, segments),
            Style::Smooth(opts),
        ))
    }

    #[test]
    fn eraser_trash_uses_circle_not_square_corners() {
        let mut store = StrokeStore::default();
        let eraser_bounds = Aabb::from_half_extents(Vector2::ZERO, Vector2::splat(20.0));
        let viewport = Aabb::from_half_extents(Vector2::ZERO, Vector2::splat(100.0));

        // Corner stroke lies inside [-20, 20]^2 square, but outside radius-20 circle
        // (distance from origin at (17, 17) is ~24.04 > 20 + 1).
        let corner_key = store.insert_stroke(
            make_line_brushstroke(&[(17.0, 17.0), (18.0, 17.0)], 2.0),
            None,
        );
        let inside_key = store.insert_stroke(
            make_line_brushstroke(&[(-5.0, 0.0), (5.0, 0.0)], 2.0),
            None,
        );

        let wf = store.trash_colliding_strokes(eraser_bounds, viewport);
        assert!(wf.store_modified);
        assert_eq!(store.trashed(corner_key), Some(false));
        assert_eq!(store.trashed(inside_key), Some(true));
    }

    #[test]
    fn eraser_split_uses_circle_not_square_corners() {
        let mut store = StrokeStore::default();
        let eraser_bounds = Aabb::from_half_extents(Vector2::ZERO, Vector2::splat(20.0));
        let viewport = Aabb::from_half_extents(Vector2::ZERO, Vector2::splat(100.0));

        let corner_key = store.insert_stroke(
            make_line_brushstroke(&[(16.5, 17.5), (17.5, 17.5), (18.5, 17.5)], 2.0),
            None,
        );
        let inside_key = store.insert_stroke(
            make_line_brushstroke(
                &[
                    (-40.0, 0.0),
                    (-25.0, 0.0),
                    (-5.0, 0.0),
                    (5.0, 0.0),
                    (25.0, 0.0),
                    (40.0, 0.0),
                ],
                2.0,
            ),
            None,
        );

        let (modified, wf) = store.split_colliding_strokes(eraser_bounds, viewport);
        assert!(wf.store_modified);
        assert!(!modified.contains(&corner_key));
        assert_eq!(store.trashed(corner_key), Some(false));
        assert!(modified.contains(&inside_key));
        assert_eq!(store.trashed(inside_key), Some(false));
    }

    #[test]
    fn circle_intersects_huge_span_bezier_terminates_quickly() {
        let center = Vector2::new(0.0, 0.0);
        let radius = 10.0;
        let start = Vector2::new(0.0, 100.0);
        let quad = Segment::QuadBezTo {
            cp: Vector2::new(5e8, 1e9),
            end: Element::new(Vector2::new(1e9, 100.0), 0.5),
        };
        let cubic = Segment::CubBezTo {
            cp1: Vector2::new(2.5e8, 1e9),
            cp2: Vector2::new(7.5e8, -1e9),
            end: Element::new(Vector2::new(1e9, 100.0), 0.5),
        };

        let t0 = std::time::Instant::now();
        assert!(!circle_intersects_segment(center, radius, start, &quad));
        assert!(!circle_intersects_segment(center, radius, start, &cubic));

        let nan_quad = Segment::QuadBezTo {
            cp: Vector2::new(f64::NAN, 0.0),
            end: Element::new(Vector2::new(10.0, 0.0), 0.5),
        };
        assert!(!circle_intersects_segment(center, radius, start, &nan_quad));
        assert!(!circle_intersects_segment(
            Vector2::new(f64::INFINITY, 0.0),
            radius,
            start,
            &quad,
        ));
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
    }
}
