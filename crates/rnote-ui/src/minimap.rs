use crate::{RnCanvas, RnCanvasWrapper, localsettings};
use gettextrs::gettext;
use gtk4::{gdk, glib, glib::clone, graphene, gsk, prelude::*, subclass::prelude::*};
use p2d::{
    bounding_volume::{Aabb, BoundingVolume},
    math::Vector2,
};
use rnote_compose::{Color, shapes::Shapeable};
use rnote_engine::{
    Camera, Document, engine::StrokeContent, ext::GdkRGBAExt, store::chrono_comp::StrokeLayer,
    strokes::Stroke,
};
use std::{
    cell::{Cell, RefCell},
    time::Duration,
};

const DEFAULT_WIDTH: i32 = 176;
const MIN_WIDTH: i32 = 144;
const MAX_WIDTH: i32 = 360;
const ASPECT_H_OVER_W: f64 = 104.0 / 160.0;
const HEADER_HEIGHT: i32 = 30;
const CARD_CORNER_RADIUS: f32 = 11.0;

const PREVIEW_W: usize = 360;
const PREVIEW_H: usize = 234;
const PREVIEW_PADDING: f64 = 6.0;
const MAX_BRUSH_SAMPLES: usize = 160;

const PADDING: f64 = 8.0;
const VIEWPORT_MIN_SIZE: f64 = 6.0;
const REFRESH_INTERVAL: Duration = Duration::from_millis(100);
const CURSOR_REFRESH_MS: u64 = 100;
const SAVE_PREFS_DEBOUNCE: Duration = Duration::from_millis(400);

const GRIP_SIZE: f64 = 18.0;
const EDGE_MARGIN_TOP: i32 = 68;
const EDGE_MARGIN_BOTTOM: i32 = 66;
const EDGE_MARGIN_SIDE: i32 = 18;
const SCROLL_SCALE_STEP: f64 = 1.12;
const ZOOM_STEP_FACTOR: f64 = 1.25;

fn clamp_width(width: i32) -> i32 {
    if width <= 0 {
        DEFAULT_WIDTH
    } else {
        width.clamp(MIN_WIDTH, MAX_WIDTH)
    }
}

fn height_for_width(width: i32) -> i32 {
    ((f64::from(width) * ASPECT_H_OVER_W).round() as i32).max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MinimapCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

impl MinimapCorner {
    fn from_pref(s: &str) -> Self {
        match s {
            "top-left" => Self::TopLeft,
            "top-right" => Self::TopRight,
            "bottom-left" => Self::BottomLeft,
            "bottom-right" => Self::BottomRight,
            _ => Self::BottomRight,
        }
    }

    fn as_pref(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }

    fn apply_to(self, widget: &gtk4::Widget) {
        let (halign, valign, top, bottom, start, end) = match self {
            Self::TopLeft => (
                gtk4::Align::Start,
                gtk4::Align::Start,
                EDGE_MARGIN_TOP,
                0,
                EDGE_MARGIN_SIDE,
                0,
            ),
            Self::TopRight => (
                gtk4::Align::End,
                gtk4::Align::Start,
                EDGE_MARGIN_TOP,
                0,
                0,
                EDGE_MARGIN_SIDE,
            ),
            Self::BottomLeft => (
                gtk4::Align::Start,
                gtk4::Align::End,
                0,
                EDGE_MARGIN_BOTTOM,
                EDGE_MARGIN_SIDE,
                0,
            ),
            Self::BottomRight => (
                gtk4::Align::End,
                gtk4::Align::End,
                0,
                EDGE_MARGIN_BOTTOM,
                0,
                EDGE_MARGIN_SIDE,
            ),
        };
        widget.set_halign(halign);
        widget.set_valign(valign);
        widget.set_margin_top(top);
        widget.set_margin_bottom(bottom);
        widget.set_margin_start(start);
        widget.set_margin_end(end);
    }

    fn is_left(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomLeft)
    }

    fn is_top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopRight)
    }

    /// Inner corner rect inside the preview body for resize grip.
    fn resize_grip_rect(self, w: f64, h: f64, header_h: f64) -> graphene::Rect {
        let x = if self.is_left() { w - GRIP_SIZE } else { 0.0 };
        let y = if self.is_top() {
            (h - GRIP_SIZE).max(header_h)
        } else {
            header_h
        };
        graphene::Rect::new(x as f32, y as f32, GRIP_SIZE as f32, GRIP_SIZE as f32)
    }

    /// Outer top corner rect inside the preview body for the move/drag grip.
    fn move_grip_rect(self, w: f64, _h: f64, header_h: f64) -> graphene::Rect {
        let x = if self.is_left() { 0.0 } else { w - GRIP_SIZE };
        graphene::Rect::new(x as f32, header_h as f32, GRIP_SIZE as f32, GRIP_SIZE as f32)
    }

    fn resize_cursor_name(self) -> &'static str {
        match self {
            Self::TopLeft | Self::BottomRight => "nwse-resize",
            Self::TopRight | Self::BottomLeft => "nesw-resize",
        }
    }

    fn nearest(pos: Vector2, parent_size: Vector2) -> Self {
        let left = pos.x < parent_size.x * 0.5;
        let top = pos.y < parent_size.y * 0.5;
        match (top, left) {
            (true, true) => Self::TopLeft,
            (true, false) => Self::TopRight,
            (false, true) => Self::BottomLeft,
            (false, false) => Self::BottomRight,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MapTransform {
    doc_center: Vector2,
    map_center: Vector2,
    scale: f64,
}

impl MapTransform {
    fn fit(bounds: Aabb, size: Vector2, padding: f64) -> Self {
        Self::fit_in(bounds, Vector2::ZERO, size, padding)
    }

    fn fit_in(bounds: Aabb, origin: Vector2, size: Vector2, padding: f64) -> Self {
        let available = (size - Vector2::splat(2.0 * padding)).max(Vector2::ONE);
        let extents = bounds.extents();
        let safe_extents = Vector2::new(
            if extents.x.is_finite() {
                extents.x.max(1.0)
            } else {
                1.0
            },
            if extents.y.is_finite() {
                extents.y.max(1.0)
            } else {
                1.0
            },
        );
        let raw_scale = (available / safe_extents).min_element();
        let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
            raw_scale
        } else {
            1.0
        };
        Self {
            doc_center: bounds.center(),
            map_center: origin + size * 0.5,
            scale,
        }
    }

    fn map_point(self, doc: Vector2) -> Vector2 {
        self.map_center + (doc - self.doc_center) * self.scale
    }

    fn doc_point(self, map: Vector2) -> Vector2 {
        self.doc_center + (map - self.map_center) / self.scale
    }

    fn map_rect(self, bounds: Aabb, min_size: f64) -> graphene::Rect {
        let center = self.map_point(bounds.center());
        let size = (bounds.extents() * self.scale).max(Vector2::splat(min_size));
        let origin = center - size * 0.5;
        graphene::Rect::new(
            origin.x as f32,
            origin.y as f32,
            size.x as f32,
            size.y as f32,
        )
    }
}

#[derive(Debug)]
struct Preview {
    bounds: Aabb,
    texture_bounds: Aabb,
    texture: gdk::MemoryTexture,
}

#[derive(Debug, Clone, Copy)]
enum DragMode {
    Pan {
        center: Vector2,
        transform: MapTransform,
    },
    Move {
        start_local: Vector2,
        target_corner: MinimapCorner,
    },
    Resize {
        start_width: i32,
        corner: MinimapCorner,
    },
}

mod imp {
    use super::*;

    #[derive(Debug)]
    pub(crate) struct RnMinimap {
        pub(super) canvas: glib::WeakRef<RnCanvas>,
        pub(super) canvas_generation: Cell<u64>,
        pub(super) preview: RefCell<Option<Preview>>,
        pub(super) dirty: Cell<bool>,
        pub(super) rendering: Cell<bool>,
        pub(super) drag: Cell<Option<DragMode>>,
        pub(super) corner: Cell<MinimapCorner>,
        pub(super) width: Cell<i32>,
        pub(super) applied_initial_corner: Cell<bool>,
        pub(super) hovered: Cell<bool>,
        pub(super) pointer_pos: Cell<Option<Vector2>>,
        pub(super) has_peer_cursors: Cell<bool>,
        pub(super) cursor_timer: RefCell<Option<glib::SourceId>>,
        pub(super) save_prefs_source: RefCell<Option<glib::SourceId>>,
        pub(super) header_bar: gtk4::Box,
        pub(super) zoom_label_btn: gtk4::Button,
        pub(super) collapse_btn: gtk4::Button,
        pub(super) collapsed: Cell<bool>,
        pub(super) last_zoom_pct: Cell<Option<i32>>,
        pub(super) zoom_label_idle_queued: Cell<bool>,
    }

    impl Default for RnMinimap {
        fn default() -> Self {
            Self {
                canvas: glib::WeakRef::new(),
                canvas_generation: Cell::new(0),
                preview: RefCell::new(None),
                dirty: Cell::new(false),
                rendering: Cell::new(false),
                drag: Cell::new(None),
                corner: Cell::new(MinimapCorner::default()),
                width: Cell::new(DEFAULT_WIDTH),
                applied_initial_corner: Cell::new(false),
                hovered: Cell::new(false),
                pointer_pos: Cell::new(None),
                has_peer_cursors: Cell::new(false),
                cursor_timer: RefCell::new(None),
                save_prefs_source: RefCell::new(None),
                header_bar: gtk4::Box::new(gtk4::Orientation::Horizontal, 2),
                zoom_label_btn: gtk4::Button::with_label("100%"),
                collapse_btn: gtk4::Button::from_icon_name("go-previous-symbolic"),
                collapsed: Cell::new(false),
                last_zoom_pct: Cell::new(Some(100)),
                zoom_label_idle_queued: Cell::new(false),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RnMinimap {
        const NAME: &'static str = "RnMinimap";
        type Type = super::RnMinimap;
        type ParentType = gtk4::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk4::AccessibleRole::Group);
        }
    }

    impl ObjectImpl for RnMinimap {
        fn constructed(&self) {
            self.parent_constructed();
            let map = self.obj();
            let label = gettext("Minimap");
            let description = gettext(
                "Click or drag to pan, scroll or drag corner to resize, right-drag or Alt+drag to move.",
            );
            map.add_css_class("canvas-minimap");
            map.set_tooltip_text(Some(&description));
            map.update_property(&[
                gtk4::accessible::Property::Label(&label),
                gtk4::accessible::Property::Description(&description),
            ]);
            map.set_focusable(true);
            map.set_cursor_from_name(Some("grab"));

            let (corner_pref, width_pref) = localsettings::load_minimap_prefs();
            let corner = MinimapCorner::from_pref(&corner_pref);
            let width = clamp_width(width_pref);
            self.corner.set(corner);
            self.width.set(width);
            corner.apply_to(map.upcast_ref());

            // Primary drag: Alt+drag or move grip -> move & snap; resize grip -> resize; otherwise -> pan.
            let primary_drag = gtk4::GestureDrag::builder()
                .button(gdk::BUTTON_PRIMARY)
                .build();
            primary_drag.connect_drag_begin(clone!(
                #[weak]
                map,
                move |gesture, x, y| {
                    let pt = Vector2::new(x, y);
                    let alt = gesture
                        .current_event_state()
                        .contains(gdk::ModifierType::ALT_MASK);
                    let corner = map.imp().corner.get();
                    let w = f64::from(map.width());
                    let h = f64::from(map.height());
                    let header_h = f64::from(map.current_header_height());
                    let g_pt = graphene::Point::new(x as f32, y as f32);
                    let collapsed = map.imp().collapsed.get();

                    let claimed = if alt
                        || (!collapsed && corner.move_grip_rect(w, h, header_h).contains_point(&g_pt))
                    {
                        map.begin_move(pt)
                    } else if !collapsed
                        && corner.resize_grip_rect(w, h, header_h).contains_point(&g_pt)
                    {
                        map.begin_resize()
                    } else if !collapsed && y >= header_h {
                        map.begin_pan(pt)
                    } else {
                        false
                    };
                    if claimed {
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                    }
                }
            ));
            primary_drag.connect_drag_update(clone!(
                #[weak]
                map,
                move |_, dx, dy| map.update_drag(dx, dy)
            ));
            primary_drag.connect_drag_end(clone!(
                #[weak]
                map,
                move |_, dx, dy| map.end_drag(Some(Vector2::new(dx, dy)))
            ));
            primary_drag.connect_cancel(clone!(
                #[weak]
                map,
                move |_, _| map.end_drag(None)
            ));
            map.add_controller(primary_drag);

            // Secondary (right-button) drag anywhere on the minimap moves & snaps to corners.
            let secondary_drag = gtk4::GestureDrag::builder()
                .button(gdk::BUTTON_SECONDARY)
                .build();
            secondary_drag.connect_drag_begin(clone!(
                #[weak]
                map,
                move |gesture, x, y| {
                    if map.begin_move(Vector2::new(x, y)) {
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                    }
                }
            ));
            secondary_drag.connect_drag_update(clone!(
                #[weak]
                map,
                move |_, dx, dy| map.update_drag(dx, dy)
            ));
            secondary_drag.connect_drag_end(clone!(
                #[weak]
                map,
                move |_, dx, dy| map.end_drag(Some(Vector2::new(dx, dy)))
            ));
            secondary_drag.connect_cancel(clone!(
                #[weak]
                map,
                move |_, _| map.end_drag(None)
            ));
            map.add_controller(secondary_drag);

            // Scroll wheel resizes smoothly in [MIN_WIDTH, MAX_WIDTH].
            let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(clone!(
                #[weak]
                map,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _dx, dy| {
                    if dy == 0.0 {
                        return glib::Propagation::Proceed;
                    }
                    let cur = map.imp().width.get();
                    let factor = SCROLL_SCALE_STEP.powf((-dy).clamp(-2.0, 2.0));
                    let mut target = (f64::from(cur) * factor).round() as i32;
                    if target == cur {
                        target = if dy < 0.0 { cur + 1 } else { cur - 1 };
                    }
                    map.set_map_width(target, true);
                    glib::Propagation::Stop
                }
            ));
            map.add_controller(scroll);

            // Motion controller shows corner move/resize grips on hover and updates pointer cursor.
            let motion = gtk4::EventControllerMotion::new();
            motion.connect_enter(clone!(
                #[weak]
                map,
                move |_, x, y| {
                    map.imp().hovered.set(true);
                    map.imp().pointer_pos.set(Some(Vector2::new(x, y)));
                    map.update_hover_cursor();
                    map.queue_draw();
                }
            ));
            motion.connect_motion(clone!(
                #[weak]
                map,
                move |_, x, y| {
                    map.imp().pointer_pos.set(Some(Vector2::new(x, y)));
                    map.update_hover_cursor();
                    map.queue_draw();
                }
            ));
            motion.connect_leave(clone!(
                #[weak]
                map,
                move |_| {
                    map.imp().hovered.set(false);
                    map.imp().pointer_pos.set(None);
                    if map.imp().drag.get().is_none() {
                        let cursor = if map.imp().collapsed.get() {
                            "default"
                        } else {
                            "grab"
                        };
                        map.set_cursor_from_name(Some(cursor));
                    }
                    map.queue_draw();
                }
            ));
            map.add_controller(motion);

            let keys = gtk4::EventControllerKey::new();
            keys.connect_key_pressed(clone!(
                #[weak]
                map,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, key, _, _| {
                    let direction = match key {
                        gdk::Key::Left => -Vector2::X,
                        gdk::Key::Right => Vector2::X,
                        gdk::Key::Up => -Vector2::Y,
                        gdk::Key::Down => Vector2::Y,
                        _ => return glib::Propagation::Proceed,
                    };
                    if let Some(canvas) = map.imp().canvas.upgrade() {
                        let viewport = canvas.engine_ref().camera.viewport();
                        map.pan_to(viewport.center() + viewport.extents() * direction * 0.25);
                    }
                    glib::Propagation::Stop
                }
            ));
            map.add_controller(keys);

            self.header_bar.add_css_class("minimap-header");
            self.header_bar.add_css_class("has-divider");
            self.header_bar.set_cursor_from_name(Some("default"));

            let zoom_out_btn = gtk4::Button::builder()
                .icon_name("list-remove-symbolic")
                .tooltip_text("Уменьшить")
                .css_classes(["flat"])
                .focus_on_click(false)
                .hexpand(true)
                .build();
            zoom_out_btn.connect_clicked(clone!(
                #[weak]
                map,
                move |_| map.step_zoom(1.0 / ZOOM_STEP_FACTOR)
            ));

            self.zoom_label_btn
                .set_tooltip_text(Some("Сбросить масштаб (100%)"));
            self.zoom_label_btn.add_css_class("flat");
            self.zoom_label_btn.add_css_class("minimap-zoom-label");
            self.zoom_label_btn.set_focus_on_click(false);
            self.zoom_label_btn.connect_clicked(clone!(
                #[weak]
                map,
                move |_| map.reset_zoom()
            ));

            let zoom_in_btn = gtk4::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("Увеличить")
                .css_classes(["flat"])
                .focus_on_click(false)
                .hexpand(true)
                .build();
            zoom_in_btn.connect_clicked(clone!(
                #[weak]
                map,
                move |_| map.step_zoom(ZOOM_STEP_FACTOR)
            ));

            self.collapse_btn.set_tooltip_text(Some("Свернуть карту"));
            self.collapse_btn.add_css_class("flat");
            self.collapse_btn.set_focus_on_click(false);
            self.collapse_btn.connect_clicked(clone!(
                #[weak]
                map,
                move |_| map.toggle_collapsed()
            ));

            self.header_bar.append(&zoom_out_btn);
            self.header_bar.append(&self.zoom_label_btn);
            self.header_bar.append(&zoom_in_btn);
            self.header_bar.append(&self.collapse_btn);
            self.header_bar.set_parent(&*map);
        }

        fn dispose(&self) {
            self.obj().stop_cursor_timer();
            self.obj().cancel_scheduled_save_prefs();
            self.header_bar.unparent();
        }
    }

    impl WidgetImpl for RnMinimap {
        fn measure(&self, orientation: gtk4::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let (h_min_w, h_nat_w, _, _) =
                self.header_bar.measure(gtk4::Orientation::Horizontal, -1);
            let card_w = if self.collapsed.get() {
                h_nat_w.max(h_min_w).clamp(1, MAX_WIDTH)
            } else {
                clamp_width(self.width.get()).max(h_min_w).max(h_nat_w)
            };
            if orientation == gtk4::Orientation::Horizontal {
                (card_w, card_w, -1, -1)
            } else {
                let (h_min_h, h_nat_h, _, _) =
                    self.header_bar.measure(gtk4::Orientation::Vertical, card_w);
                let header_h = h_nat_h.max(h_min_h).max(HEADER_HEIGHT);
                let total_h = if self.collapsed.get() {
                    header_h
                } else {
                    header_h + height_for_width(card_w)
                };
                (total_h, total_h, -1, -1)
            }
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            if !self.header_bar.is_visible() {
                return;
            }
            let (h_min_h, h_nat_h, _, _) =
                self.header_bar.measure(gtk4::Orientation::Vertical, width);
            let header_h = h_nat_h.max(h_min_h).max(HEADER_HEIGHT).min(height.max(0));
            self.header_bar
                .size_allocate(&gtk4::Allocation::new(0, 0, width.max(0), header_h), baseline);
        }

        fn map(&self) {
            self.parent_map();
            let map = self.obj();
            if !self.applied_initial_corner.replace(true) {
                self.corner.get().apply_to(map.upcast_ref());
            }
            map.schedule_preview();
            map.start_cursor_timer();
        }

        fn unmap(&self) {
            let map = self.obj();
            map.stop_cursor_timer();
            map.end_drag(None);
            self.parent_unmap();
        }

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let map = self.obj();
            let Some(canvas) = self.canvas.upgrade() else {
                return;
            };
            let w = f64::from(map.width());
            let h = f64::from(map.height());
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let header_h = f64::from(map.current_header_height());
            let total_zoom = canvas.engine_ref().camera.total_zoom();
            map.schedule_zoom_label_sync(total_zoom);

            let full_rect = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
            let body_h = (h - header_h).max(0.0);

            if !self.collapsed.get() && body_h > 1.0 {
                let engine = canvas.engine_ref();
                let viewport = engine.camera.viewport();
                let document = &engine.document;
                let transform = match self.drag.get() {
                    Some(DragMode::Pan { transform, .. }) => transform,
                    _ => map.transform(document, viewport),
                };
                let paper = document.bounds();
                let paper_color = gdk::RGBA::from_compose_color(document.config.background.color);
                let paper_rect = transform.map_rect(paper, 1.0);
                let body_rect =
                    graphene::Rect::new(0.0, header_h as f32, w as f32, body_h as f32);
                let body_rounded = gsk::RoundedRect::new(
                    body_rect,
                    graphene::Size::zero(),
                    graphene::Size::zero(),
                    graphene::Size::new(CARD_CORNER_RADIUS, CARD_CORNER_RADIUS),
                    graphene::Size::new(CARD_CORNER_RADIUS, CARD_CORNER_RADIUS),
                );

                snapshot.push_rounded_clip(&body_rounded);
                snapshot.append_color(&paper_color, &paper_rect);

                if let Some(preview) = self.preview.borrow().as_ref() {
                    snapshot.push_clip(&paper_rect);
                    snapshot.append_texture(
                        &preview.texture,
                        &transform.map_rect(preview.texture_bounds, 0.0),
                    );
                    snapshot.pop();
                }

                let mut accent = adw::StyleManager::default().accent_color_rgba();
                let rect = transform.map_rect(viewport, VIEWPORT_MIN_SIZE);
                let vp_rounded = gsk::RoundedRect::from_rect(rect, 4.0);
                accent.set_alpha(0.11);
                snapshot.push_rounded_clip(&vp_rounded);
                snapshot.append_color(&accent, &rect);
                snapshot.pop();
                accent.set_alpha(0.75);
                snapshot.append_border(&vp_rounded, &[1.5; 4], &[accent; 4]);

                // Release borrow on engine before querying live peer cursors.
                drop(engine);

                let peers = crate::collaboration::live::peer_cursors(&canvas);
                self.has_peer_cursors.set(!peers.is_empty());
                for (doc_pos, rgba, alpha) in peers {
                    if !doc_pos.x.is_finite() || !doc_pos.y.is_finite() {
                        continue;
                    }
                    let a = (rgba[3] * alpha).clamp(0.0, 1.0) as f32;
                    if a <= 0.01 {
                        continue;
                    }
                    let mapped = transform.map_point(doc_pos);
                    let cx = mapped.x.clamp(4.0, (w - 4.0).max(4.0)) as f32;
                    let cy = mapped
                        .y
                        .clamp(header_h + 4.0, (h - 4.0).max(header_h + 4.0))
                        as f32;

                    let dot_r = 3.2_f32;
                    let ring_r = 4.6_f32;
                    let dot_rect =
                        graphene::Rect::new(cx - dot_r, cy - dot_r, dot_r * 2.0, dot_r * 2.0);
                    let ring_rect =
                        graphene::Rect::new(cx - ring_r, cy - ring_r, ring_r * 2.0, ring_r * 2.0);
                    let fill = gdk::RGBA::new(
                        rgba[0].clamp(0.0, 1.0) as f32,
                        rgba[1].clamp(0.0, 1.0) as f32,
                        rgba[2].clamp(0.0, 1.0) as f32,
                        a,
                    );
                    let ring = gdk::RGBA::new(1.0, 1.0, 1.0, a);
                    snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(dot_rect, dot_r));
                    snapshot.append_color(&fill, &dot_rect);
                    snapshot.pop();
                    snapshot.append_border(
                        &gsk::RoundedRect::from_rect(ring_rect, ring_r),
                        &[1.4; 4],
                        &[ring; 4],
                    );
                }

                let drag_mode = self.drag.get();
                if self.hovered.get()
                    || matches!(drag_mode, Some(DragMode::Move { .. } | DragMode::Resize { .. }))
                {
                    let corner = self.corner.get();
                    let pointer = self.pointer_pos.get();
                    let is_dark = adw::StyleManager::default().is_dark();
                    let fg_base = if is_dark { 1.0_f32 } else { 0.1_f32 };

                    let move_rect = corner.move_grip_rect(w, h, header_h);
                    let move_hot = matches!(drag_mode, Some(DragMode::Move { .. }))
                        || pointer.is_some_and(|p| {
                            move_rect.contains_point(&graphene::Point::new(p.x as f32, p.y as f32))
                        });
                    draw_move_grip(snapshot, &move_rect, fg_base, move_hot, accent);

                    let resize_rect = corner.resize_grip_rect(w, h, header_h);
                    let resize_hot = matches!(drag_mode, Some(DragMode::Resize { .. }))
                        || pointer.is_some_and(|p| {
                            resize_rect
                                .contains_point(&graphene::Point::new(p.x as f32, p.y as f32))
                        });
                    draw_resize_grip(snapshot, &resize_rect, corner, fg_base, resize_hot, accent);
                }

                snapshot.pop();
            }

            if let Some(DragMode::Move { target_corner, .. }) = self.drag.get() {
                let mut border_color = adw::StyleManager::default().accent_color_rgba();
                border_color.set_alpha(0.85);
                snapshot.append_border(
                    &gsk::RoundedRect::from_rect(full_rect, CARD_CORNER_RADIUS),
                    &[2.0; 4],
                    &[border_color; 4],
                );
                let dot_x = if target_corner.is_left() {
                    10.0_f32
                } else {
                    (w as f32 - 18.0).max(2.0)
                };
                let dot_y = if target_corner.is_top() {
                    10.0_f32
                } else {
                    (h as f32 - 18.0).max(2.0)
                };
                let badge = graphene::Rect::new(dot_x, dot_y, 8.0, 8.0);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(badge, 4.0));
                snapshot.append_color(&border_color, &badge);
                snapshot.pop();
            }

            map.snapshot_child(&self.header_bar, snapshot);
        }
    }
}

glib::wrapper! {
    pub(crate) struct RnMinimap(ObjectSubclass<imp::RnMinimap>)
        @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl RnMinimap {
    pub(crate) fn set_canvas(&self, canvas: Option<&RnCanvas>) {
        let imp = self.imp();
        imp.canvas.set(canvas);
        imp.canvas_generation
            .set(imp.canvas_generation.get().wrapping_add(1));
        imp.preview.take();
        imp.has_peer_cursors.set(false);
        self.end_drag(None);
        self.set_sensitive(canvas.is_some());
        if let Some(canvas) = canvas {
            self.sync_zoom_label(canvas.engine_ref().camera.total_zoom());
        }
        self.queue_draw();
        self.start_cursor_timer();
        self.invalidate_content();
    }

    fn sync_zoom_label(&self, total_zoom: f64) {
        if !total_zoom.is_finite() {
            return;
        }
        let pct = (total_zoom * 100.0).round() as i32;
        let imp = self.imp();
        if imp.last_zoom_pct.replace(Some(pct)) != Some(pct) {
            imp.zoom_label_btn.set_label(&format!("{pct}%"));
        }
    }

    fn schedule_zoom_label_sync(&self, total_zoom: f64) {
        if !total_zoom.is_finite() {
            return;
        }
        let pct = (total_zoom * 100.0).round() as i32;
        let imp = self.imp();
        if imp.last_zoom_pct.get() == Some(pct) || imp.zoom_label_idle_queued.replace(true) {
            return;
        }
        let weak_map = self.downgrade();
        glib::idle_add_local_once(move || {
            let Some(map) = weak_map.upgrade() else {
                return;
            };
            map.imp().zoom_label_idle_queued.set(false);
            if let Some(canvas) = map.imp().canvas.upgrade() {
                map.sync_zoom_label(canvas.engine_ref().camera.total_zoom());
            }
        });
    }

    fn set_canvas_zoom(&self, target_zoom: f64) {
        let Some(canvas) = self.imp().canvas.upgrade() else {
            return;
        };
        if let Some(wrapper) = canvas
            .ancestor(RnCanvasWrapper::static_type())
            .and_downcast::<RnCanvasWrapper>()
        {
            wrapper.workaround_cancel_kinetic_scrolling_for_zoom();
        }
        let clamped = target_zoom.clamp(Camera::ZOOM_MIN, Camera::ZOOM_MAX);
        let flags = {
            let mut engine = canvas.engine_mut();
            let viewport_center = engine.camera.viewport_center();
            let mut flags = engine.zoom_w_timeout(clamped);
            flags |= engine.camera.set_viewport_center(viewport_center);
            flags
        };
        canvas.emit_handle_widget_flags(flags);
        self.sync_zoom_label(clamped);
        self.queue_draw();
    }

    fn step_zoom(&self, factor: f64) {
        let Some(canvas) = self.imp().canvas.upgrade() else {
            return;
        };
        let current = canvas.engine_ref().camera.total_zoom();
        self.set_canvas_zoom(current * factor);
    }

    fn current_header_height(&self) -> i32 {
        let allocated = self.imp().header_bar.height();
        if allocated > 0 {
            allocated
        } else {
            HEADER_HEIGHT
        }
    }

    fn toggle_collapsed(&self) {
        let imp = self.imp();
        let next = !imp.collapsed.get();
        imp.collapsed.set(next);
        if next {
            imp.header_bar.remove_css_class("has-divider");
            imp.collapse_btn.set_icon_name("go-next-symbolic");
            imp.collapse_btn.set_tooltip_text(Some("Развернуть карту"));
        } else {
            imp.header_bar.add_css_class("has-divider");
            imp.collapse_btn.set_icon_name("go-previous-symbolic");
            imp.collapse_btn.set_tooltip_text(Some("Свернуть карту"));
            self.schedule_preview();
        }
        self.start_cursor_timer();
        self.queue_resize();
        self.queue_draw();
    }

    fn reset_zoom(&self) {
        self.set_canvas_zoom(Camera::ZOOM_DEFAULT);
    }

    pub(crate) fn invalidate_content(&self) {
        self.imp().dirty.set(true);
        self.schedule_preview();
    }

    fn set_map_width(&self, width: i32, persist: bool) {
        let clamped = clamp_width(width);
        let changed = self.imp().width.replace(clamped) != clamped;
        if changed {
            self.queue_resize();
            self.queue_draw();
        }
        if persist {
            self.schedule_save_prefs();
        }
    }

    fn set_corner(&self, corner: MinimapCorner, persist: bool) {
        let changed = self.imp().corner.replace(corner) != corner;
        if changed {
            corner.apply_to(self.upcast_ref());
            self.queue_draw();
        }
        if persist {
            self.cancel_scheduled_save_prefs();
            localsettings::save_minimap_prefs(corner.as_pref(), self.imp().width.get());
        }
    }

    fn update_hover_cursor(&self) {
        if self.imp().drag.get().is_some() {
            return;
        }
        let Some(p) = self.imp().pointer_pos.get() else {
            self.set_cursor_from_name(Some("grab"));
            return;
        };
        let header_h = f64::from(self.current_header_height());
        if self.imp().collapsed.get() || p.y < header_h {
            self.set_cursor_from_name(Some("default"));
            return;
        }
        let corner = self.imp().corner.get();
        let w = f64::from(self.width());
        let h = f64::from(self.height());
        let g_pt = graphene::Point::new(p.x as f32, p.y as f32);
        let cursor = if corner.move_grip_rect(w, h, header_h).contains_point(&g_pt) {
            "move"
        } else if corner.resize_grip_rect(w, h, header_h).contains_point(&g_pt) {
            corner.resize_cursor_name()
        } else {
            "grab"
        };
        self.set_cursor_from_name(Some(cursor));
    }

    fn should_run_cursor_timer(&self) -> bool {
        self.is_mapped()
            && !self.imp().collapsed.get()
            && self.imp().canvas.upgrade().is_some_and(|c| c.is_online())
    }

    fn start_cursor_timer(&self) {
        if !self.should_run_cursor_timer() {
            self.stop_cursor_timer();
            return;
        }
        if self.imp().cursor_timer.borrow().is_some() {
            return;
        }
        let weak_map = self.downgrade();
        let id = glib::source::timeout_add_local(
            Duration::from_millis(CURSOR_REFRESH_MS),
            move || {
                let Some(map) = weak_map.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if !map.should_run_cursor_timer() {
                    map.imp().cursor_timer.borrow_mut().take();
                    return glib::ControlFlow::Break;
                }
                if let Some(canvas) = map.imp().canvas.upgrade() {
                    let total_zoom = canvas.engine_ref().camera.total_zoom();
                    map.sync_zoom_label(total_zoom);
                    let has_now = !crate::collaboration::live::peer_cursors(&canvas).is_empty();
                    let had = map.imp().has_peer_cursors.get();
                    if has_now || had {
                        map.queue_draw();
                    }
                }
                glib::ControlFlow::Continue
            },
        );
        self.imp().cursor_timer.replace(Some(id));
    }

    fn stop_cursor_timer(&self) {
        if let Some(id) = self.imp().cursor_timer.borrow_mut().take() {
            id.remove();
        }
    }

    fn cancel_scheduled_save_prefs(&self) {
        if let Some(id) = self.imp().save_prefs_source.borrow_mut().take() {
            id.remove();
        }
    }

    fn schedule_save_prefs(&self) {
        self.cancel_scheduled_save_prefs();
        let weak_map = self.downgrade();
        let id = glib::source::timeout_add_local_once(SAVE_PREFS_DEBOUNCE, move || {
            let Some(map) = weak_map.upgrade() else {
                return;
            };
            map.imp().save_prefs_source.borrow_mut().take();
            localsettings::save_minimap_prefs(
                map.imp().corner.get().as_pref(),
                map.imp().width.get(),
            );
        });
        self.imp().save_prefs_source.replace(Some(id));
    }

    fn schedule_preview(&self) {
        let imp = self.imp();
        if !self.is_mapped()
            || imp.collapsed.get()
            || !imp.dirty.get()
            || imp.canvas.upgrade().is_none()
            || imp.rendering.replace(true)
        {
            return;
        }
        let weak_map = self.downgrade();
        glib::spawn_future_local(async move {
            // Coalesce pen events and remote batches; only one preview can be running per window.
            glib::timeout_future(REFRESH_INTERVAL).await;
            let Some(map) = weak_map.upgrade() else {
                return;
            };
            let Some(canvas) = map.imp().canvas.upgrade().filter(|_| map.is_mapped()) else {
                map.imp().rendering.set(false);
                return;
            };
            let generation = map.imp().canvas_generation.get();
            map.imp().dirty.set(false);
            let content = canvas.engine_ref().extract_minimap_content();
            drop(canvas);
            drop(map);
            let rendered = blocking::unblock(move || render_preview(content)).await;
            if let Some(map) = weak_map.upgrade() {
                let imp = map.imp();
                imp.rendering.set(false);
                if imp.canvas_generation.get() == generation {
                    let preview = rendered.map(|(bounds, texture_bounds, rgba)| {
                        let bytes = glib::Bytes::from_owned(rgba);
                        let texture = gdk::MemoryTexture::new(
                            PREVIEW_W as i32,
                            PREVIEW_H as i32,
                            gdk::MemoryFormat::R8g8b8a8Premultiplied,
                            &bytes,
                            PREVIEW_W * 4,
                        );
                        Preview {
                            bounds,
                            texture_bounds,
                            texture,
                        }
                    });
                    imp.preview.replace(preview);
                    map.queue_draw();
                }
                map.schedule_preview();
            }
        });
    }

    fn bounds(&self, viewport: Aabb) -> Aabb {
        self.imp()
            .preview
            .borrow()
            .as_ref()
            .map_or(viewport, |preview| viewport.merged(&preview.bounds))
    }

    fn transform(&self, document: &Document, viewport: Aabb) -> MapTransform {
        let mut bounds = self.bounds(viewport);
        if document.config.layout.is_fixed_width() {
            bounds.merge(&document.bounds());
        }
        let header_h = f64::from(self.current_header_height());
        let body_h = (f64::from(self.height()) - header_h).max(1.0);
        MapTransform::fit_in(
            bounds,
            Vector2::new(0.0, header_h),
            Vector2::new(f64::from(self.width()), body_h),
            PADDING,
        )
    }

    fn nearest_corner_for_local(&self, local: Vector2) -> Option<MinimapCorner> {
        let parent = self.parent()?;
        let pw = f64::from(parent.width());
        let ph = f64::from(parent.height());
        if pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        let pt = self.compute_point(&parent, &graphene::Point::new(local.x as f32, local.y as f32))?;
        Some(MinimapCorner::nearest(
            Vector2::new(f64::from(pt.x()), f64::from(pt.y())),
            Vector2::new(pw, ph),
        ))
    }

    fn begin_pan(&self, point: Vector2) -> bool {
        let Some(canvas) = self.imp().canvas.upgrade() else {
            return false;
        };
        let (viewport, transform) = {
            let engine = canvas.engine_ref();
            let viewport = engine.camera.viewport();
            (viewport, self.transform(&engine.document, viewport))
        };
        let target = transform.doc_point(point);
        let inside = transform
            .map_rect(viewport, VIEWPORT_MIN_SIZE)
            .contains_point(&graphene::Point::new(point.x as f32, point.y as f32));
        let center = if inside { viewport.center() } else { target };
        // Keep the same document scale for the entire drag even as the viewport changes the overview bounds.
        self.imp()
            .drag
            .set(Some(DragMode::Pan { center, transform }));
        self.grab_focus();
        self.set_cursor_from_name(Some("grabbing"));
        if let Some(wrapper) = canvas
            .ancestor(RnCanvasWrapper::static_type())
            .and_downcast::<RnCanvasWrapper>()
        {
            wrapper.workaround_cancel_kinetic_scrolling_for_zoom();
        }
        if !inside {
            self.pan_to(center);
        }
        true
    }

    fn begin_move(&self, start_local: Vector2) -> bool {
        let target_corner = self
            .nearest_corner_for_local(start_local)
            .unwrap_or_else(|| self.imp().corner.get());
        self.imp().drag.set(Some(DragMode::Move {
            start_local,
            target_corner,
        }));
        self.set_opacity(0.75);
        self.set_cursor_from_name(Some("grabbing"));
        self.queue_draw();
        true
    }

    fn begin_resize(&self) -> bool {
        let corner = self.imp().corner.get();
        let start_width = self.imp().width.get();
        self.imp().drag.set(Some(DragMode::Resize {
            start_width,
            corner,
        }));
        self.set_cursor_from_name(Some(corner.resize_cursor_name()));
        self.queue_draw();
        true
    }

    fn update_drag(&self, dx: f64, dy: f64) {
        let Some(mode) = self.imp().drag.get() else {
            return;
        };
        match mode {
            DragMode::Pan { center, transform } => {
                self.pan_to(center + Vector2::new(dx, dy) / transform.scale);
            }
            DragMode::Move {
                start_local,
                target_corner,
            } => {
                let local = start_local + Vector2::new(dx, dy);
                if let Some(next_corner) = self.nearest_corner_for_local(local)
                    && next_corner != target_corner
                {
                    self.imp().drag.set(Some(DragMode::Move {
                        start_local,
                        target_corner: next_corner,
                    }));
                    self.queue_draw();
                }
            }
            DragMode::Resize {
                start_width,
                corner,
            } => {
                let sign_x = if corner.is_left() { 1.0 } else { -1.0 };
                let sign_y = if corner.is_top() { 1.0 } else { -1.0 };
                let delta = if (dx * sign_x).abs() >= (dy * sign_y).abs() {
                    dx * sign_x
                } else {
                    (dy * sign_y) / ASPECT_H_OVER_W
                };
                self.set_map_width((f64::from(start_width) + delta).round() as i32, false);
            }
        }
    }

    fn end_drag(&self, end_offset: Option<Vector2>) {
        let Some(mode) = self.imp().drag.take() else {
            return;
        };
        match mode {
            DragMode::Pan { .. } => {
                self.queue_draw();
            }
            DragMode::Move {
                start_local,
                target_corner,
            } => {
                self.set_opacity(1.0);
                let final_corner = end_offset
                    .and_then(|offset| self.nearest_corner_for_local(start_local + offset))
                    .unwrap_or(target_corner);
                self.set_corner(final_corner, true);
                self.queue_draw();
            }
            DragMode::Resize { .. } => {
                self.cancel_scheduled_save_prefs();
                localsettings::save_minimap_prefs(
                    self.imp().corner.get().as_pref(),
                    self.imp().width.get(),
                );
                self.queue_draw();
            }
        }
        self.update_hover_cursor();
    }

    fn pan_to(&self, center: Vector2) {
        let Some(canvas) = self.imp().canvas.upgrade() else {
            return;
        };
        let flags = {
            let mut engine = canvas.engine_mut();
            let offset = center * engine.camera.total_zoom() - engine.camera.size() * 0.5;
            engine.camera_set_offset(offset)
        };
        canvas.emit_handle_widget_flags(flags);
    }
}

fn draw_move_grip(
    snapshot: &gtk4::Snapshot,
    rect: &graphene::Rect,
    fg_base: f32,
    hot: bool,
    accent: gdk::RGBA,
) {
    let mut color = if hot {
        accent
    } else {
        gdk::RGBA::new(fg_base, fg_base, fg_base, 0.48)
    };
    if hot {
        color.set_alpha(0.92);
    }
    let start_x = rect.x() + 5.5;
    let start_y = rect.y() + 6.0;
    for row in 0..2 {
        for col in 0..3 {
            let dot = graphene::Rect::new(
                start_x + col as f32 * 4.0,
                start_y + row as f32 * 4.5,
                2.2,
                2.2,
            );
            snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(dot, 1.1));
            snapshot.append_color(&color, &dot);
            snapshot.pop();
        }
    }
}

fn draw_resize_grip(
    snapshot: &gtk4::Snapshot,
    rect: &graphene::Rect,
    corner: MinimapCorner,
    fg_base: f32,
    hot: bool,
    accent: gdk::RGBA,
) {
    let mut color = if hot {
        accent
    } else {
        gdk::RGBA::new(fg_base, fg_base, fg_base, 0.48)
    };
    if hot {
        color.set_alpha(0.92);
    }
    // 3-dot triangular diagonal grip anchored toward the inner corner.
    let anchor_right = corner.is_left();
    let anchor_bottom = corner.is_top();
    let bx = if anchor_right {
        rect.x() + rect.width() - 6.5
    } else {
        rect.x() + 4.0
    };
    let by = if anchor_bottom {
        rect.y() + rect.height() - 6.5
    } else {
        rect.y() + 4.0
    };
    let sx = if anchor_right { -1.0_f32 } else { 1.0_f32 };
    let sy = if anchor_bottom { -1.0_f32 } else { 1.0_f32 };
    for (i, j) in [(0, 0), (1, 0), (0, 1), (2, 0), (1, 1), (0, 2)] {
        let dot = graphene::Rect::new(bx + sx * i as f32 * 3.8, by + sy * j as f32 * 3.8, 2.1, 2.1);
        snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(dot, 1.05));
        snapshot.append_color(&color, &dot);
        snapshot.pop();
    }
}

fn safe_bounds(content: &StrokeContent) -> Option<Aabb> {
    let bounds = content.bounds()?;
    if !bounds.mins.x.is_finite()
        || !bounds.mins.y.is_finite()
        || !bounds.maxs.x.is_finite()
        || !bounds.maxs.y.is_finite()
    {
        return None;
    }
    Some(Aabb::new(
        Vector2::new(
            bounds.mins.x.min(bounds.maxs.x),
            bounds.mins.y.min(bounds.maxs.y),
        ),
        Vector2::new(
            bounds.mins.x.max(bounds.maxs.x),
            bounds.mins.y.max(bounds.maxs.y),
        ),
    ))
}

fn color_to_rgba(color: Color, alpha_scale: f64) -> [f64; 4] {
    [
        color.r.clamp(0.0, 1.0),
        color.g.clamp(0.0, 1.0),
        color.b.clamp(0.0, 1.0),
        (color.a * alpha_scale).clamp(0.0, 1.0),
    ]
}

struct RasterCanvas {
    width: usize,
    height: usize,
    /// Premultiplied RGBA8 pixels, row-major.
    pixels: Vec<u8>,
}

impl RasterCanvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![0u8; width * height * 4],
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: usize, y: usize, sr: f32, sg: f32, sb: f32, sa: f32) {
        if sa <= 0.0 {
            return;
        }
        let idx = (y * self.width + x) * 4;
        let inv = 1.0 - sa;
        let dr = self.pixels[idx] as f32 / 255.0;
        let dg = self.pixels[idx + 1] as f32 / 255.0;
        let db = self.pixels[idx + 2] as f32 / 255.0;
        let da = self.pixels[idx + 3] as f32 / 255.0;
        self.pixels[idx] = ((sr * sa + dr * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        self.pixels[idx + 1] = ((sg * sa + dg * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        self.pixels[idx + 2] = ((sb * sa + db * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        self.pixels[idx + 3] = ((sa + da * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }

    fn stamp_dot(&mut self, cx: f64, cy: f64, radius: f64, color: [f64; 4]) {
        self.stroke_segment(cx, cy, cx, cy, radius, color);
    }

    fn stroke_segment(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        radius: f64,
        color: [f64; 4],
    ) {
        if !x0.is_finite()
            || !y0.is_finite()
            || !x1.is_finite()
            || !y1.is_finite()
            || !radius.is_finite()
            || radius <= 0.0
        {
            return;
        }
        let sa = color[3].clamp(0.0, 1.0) as f32;
        if sa <= 0.004 {
            return;
        }
        let sr = color[0].clamp(0.0, 1.0) as f32;
        let sg = color[1].clamp(0.0, 1.0) as f32;
        let sb = color[2].clamp(0.0, 1.0) as f32;

        let r = radius.clamp(0.35, 3.0);
        let aa = 0.75;
        let r_outer = r + aa;
        let r_outer_sq = r_outer * r_outer;

        let bx0 = (x0.min(x1) - r_outer - 1.0).floor().max(0.0) as usize;
        let by0 = (y0.min(y1) - r_outer - 1.0).floor().max(0.0) as usize;
        let bx1 = ((x0.max(x1) + r_outer + 1.0).ceil() as isize).clamp(0, self.width as isize)
            as usize;
        let by1 = ((y0.max(y1) + r_outer + 1.0).ceil() as isize).clamp(0, self.height as isize)
            as usize;
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }

        let dx = x1 - x0;
        let dy = y1 - y0;
        let seg_len_sq = dx * dx + dy * dy;

        for y in by0..by1 {
            let py = y as f64 + 0.5;
            for x in bx0..bx1 {
                let px = x as f64 + 0.5;
                let dist_sq = if seg_len_sq <= 1e-6 {
                    let vx = px - x0;
                    let vy = py - y0;
                    vx * vx + vy * vy
                } else {
                    let t = (((px - x0) * dx + (py - y0) * dy) / seg_len_sq).clamp(0.0, 1.0);
                    let qx = x0 + dx * t;
                    let qy = y0 + dy * t;
                    let vx = px - qx;
                    let vy = py - qy;
                    vx * vx + vy * vy
                };
                if dist_sq >= r_outer_sq {
                    continue;
                }
                let dist = dist_sq.sqrt();
                let cov = ((r_outer - dist) / aa).clamp(0.0, 1.0) as f32;
                self.blend_pixel(x, y, sr, sg, sb, sa * cov);
            }
        }
    }

    fn stamp_rect(&mut self, x_min: f64, y_min: f64, x_max: f64, y_max: f64, color: [f64; 4]) {
        if !x_min.is_finite() || !y_min.is_finite() || !x_max.is_finite() || !y_max.is_finite() {
            return;
        }
        let (x_min, x_max) = (x_min.min(x_max), x_min.max(x_max));
        let (y_min, y_max) = (y_min.min(y_max), y_min.max(y_max));
        let sa = color[3].clamp(0.0, 1.0) as f32;
        if sa <= 0.004 {
            return;
        }
        let sr = color[0].clamp(0.0, 1.0) as f32;
        let sg = color[1].clamp(0.0, 1.0) as f32;
        let sb = color[2].clamp(0.0, 1.0) as f32;

        let (x0f, x1f) = if x_max - x_min < 1.0 {
            let mid = (x_min + x_max) * 0.5;
            (mid - 0.5, mid + 0.5)
        } else {
            (x_min, x_max)
        };
        let (y0f, y1f) = if y_max - y_min < 1.0 {
            let mid = (y_min + y_max) * 0.5;
            (mid - 0.5, mid + 0.5)
        } else {
            (y_min, y_max)
        };

        let x0 = x0f.floor().max(0.0) as usize;
        let y0 = y0f.floor().max(0.0) as usize;
        let x1 = (x1f.ceil() as isize).clamp(0, self.width as isize) as usize;
        let y1 = (y1f.ceil() as isize).clamp(0, self.height as isize) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        for y in y0..y1 {
            for x in x0..x1 {
                self.blend_pixel(x, y, sr, sg, sb, sa);
            }
        }
    }

    fn stroke_rect(&mut self, x_min: f64, y_min: f64, x_max: f64, y_max: f64, color: [f64; 4]) {
        if !x_min.is_finite() || !y_min.is_finite() || !x_max.is_finite() || !y_max.is_finite() {
            return;
        }
        let (x_min, x_max) = (x_min.min(x_max), x_min.max(x_max));
        let (y_min, y_max) = (y_min.min(y_max), y_min.max(y_max));
        let sa = color[3].clamp(0.0, 1.0) as f32;
        if sa <= 0.004 {
            return;
        }
        let sr = color[0].clamp(0.0, 1.0) as f32;
        let sg = color[1].clamp(0.0, 1.0) as f32;
        let sb = color[2].clamp(0.0, 1.0) as f32;

        let x0 = x_min.floor().max(0.0) as usize;
        let y0 = y_min.floor().max(0.0) as usize;
        let x1 = (x_max.ceil() as isize).clamp(0, self.width as isize) as usize;
        let y1 = (y_max.ceil() as isize).clamp(0, self.height as isize) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if x1 - x0 <= 2 || y1 - y0 <= 2 {
            self.stamp_rect(x_min, y_min, x_max, y_max, color);
            return;
        }
        for x in x0..x1 {
            self.blend_pixel(x, y0, sr, sg, sb, sa);
            self.blend_pixel(x, y1 - 1, sr, sg, sb, sa);
        }
        for y in (y0 + 1)..(y1 - 1) {
            self.blend_pixel(x0, y, sr, sg, sb, sa);
            self.blend_pixel(x1 - 1, y, sr, sg, sb, sa);
        }
    }
}

/// Fast crisp raster preview directly into a premultiplied RGBA8 buffer.
/// Returns `(content_bounds, texture_bounds, rgba_bytes)`.
fn render_preview(content: StrokeContent) -> Option<(Aabb, Aabb, Vec<u8>)> {
    if content.strokes.is_empty() {
        return None;
    }
    let bounds = safe_bounds(&content)?;
    let size = Vector2::new(PREVIEW_W as f64, PREVIEW_H as f64);
    let transform = MapTransform::fit(bounds, size, PREVIEW_PADDING);
    let mut raster = RasterCanvas::new(PREVIEW_W, PREVIEW_H);

    for layered in &content.strokes {
        match layered.stroke.as_ref() {
            Stroke::BrushStroke(stroke) => {
                let Some(color) = stroke.style.stroke_color() else {
                    continue;
                };
                let is_highlighter = layered.layer == StrokeLayer::Highlighter || color.a < 0.99;
                let max_r = if is_highlighter { 2.4 } else { 1.15 };
                let min_r = if is_highlighter { 0.8 } else { 0.42 };
                let radius = (stroke.style.stroke_width() * 0.5 * transform.scale).clamp(min_r, max_r);
                let alpha_scale = if is_highlighter { 0.65 } else { 0.78 };
                let rgba = color_to_rgba(color, alpha_scale);
                let segments = &stroke.path.segments;
                if segments.is_empty() {
                    let p = transform.map_point(stroke.path.start.pos);
                    raster.stamp_dot(p.x, p.y, radius.max(0.55), color_to_rgba(color, 0.9));
                } else {
                    let mut prev = transform.map_point(stroke.path.start.pos);
                    let len = segments.len();
                    let stride = len.div_ceil(MAX_BRUSH_SAMPLES).max(1);
                    let mut last_idx = None;
                    for (idx, seg) in segments.iter().enumerate().step_by(stride) {
                        let curr = transform.map_point(seg.end().pos);
                        raster.stroke_segment(prev.x, prev.y, curr.x, curr.y, radius, rgba);
                        prev = curr;
                        last_idx = Some(idx);
                    }
                    if last_idx != Some(len - 1) {
                        let curr = transform.map_point(segments[len - 1].end().pos);
                        raster.stroke_segment(prev.x, prev.y, curr.x, curr.y, radius, rgba);
                    }
                }
            }
            Stroke::ShapeStroke(stroke) => {
                let b = stroke.bounds();
                let min_p = transform.map_point(b.mins);
                let max_p = transform.map_point(b.maxs);
                if let Some(fill) = stroke.style.fill_color() {
                    raster.stamp_rect(min_p.x, min_p.y, max_p.x, max_p.y, color_to_rgba(fill, 0.55));
                }
                if let Some(stroke_color) = stroke.style.stroke_color() {
                    raster.stroke_rect(
                        min_p.x,
                        min_p.y,
                        max_p.x,
                        max_p.y,
                        color_to_rgba(stroke_color, 0.72),
                    );
                }
            }
            Stroke::TextStroke(stroke) => {
                let b = stroke.bounds();
                let min_p = transform.map_point(b.mins);
                let max_p = transform.map_point(b.maxs);
                raster.stamp_rect(
                    min_p.x,
                    min_p.y,
                    max_p.x,
                    max_p.y,
                    color_to_rgba(stroke.text_style.color, 0.45),
                );
            }
            image @ (Stroke::BitmapImage(_) | Stroke::VectorImage(_)) => {
                let b = image.bounds();
                let min_p = transform.map_point(b.mins);
                let max_p = transform.map_point(b.maxs);
                raster.stamp_rect(
                    min_p.x,
                    min_p.y,
                    max_p.x,
                    max_p.y,
                    [0.54, 0.57, 0.62, 0.42],
                );
                raster.stroke_rect(
                    min_p.x,
                    min_p.y,
                    max_p.x,
                    max_p.y,
                    [0.54, 0.57, 0.62, 0.60],
                );
            }
        }
    }

    let doc_min = transform.doc_point(Vector2::ZERO);
    let doc_max = transform.doc_point(size);
    let texture_bounds = Aabb::new(doc_min, doc_max);
    Some((bounds, texture_bounds, raster.pixels))
}
