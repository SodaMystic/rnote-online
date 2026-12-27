use crate::{RnCanvas, RnCanvasWrapper};
use gettextrs::gettext;
use gtk4::{gdk, glib, glib::clone, graphene, gsk, prelude::*, subclass::prelude::*};
use p2d::{
    bounding_volume::{Aabb, BoundingVolume},
    math::Vector2,
};
use piet::RenderContext;
use rnote_compose::{Color, Style, shapes::Shapeable};
use rnote_engine::{Document, Image, engine::StrokeContent, ext::GdkRGBAExt, strokes::Stroke};
use std::{
    cell::{Cell, RefCell},
    time::Duration,
};

const WIDTH: i32 = 160;
const HEIGHT: i32 = 104;
const PADDING: f64 = 7.0;
const VIEWPORT_MIN_SIZE: f64 = 5.0;
const REFRESH_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy)]
struct MapTransform {
    doc_center: Vector2,
    map_center: Vector2,
    scale: f64,
}

impl MapTransform {
    fn fit(bounds: Aabb, size: Vector2, padding: f64) -> Self {
        let available = (size - Vector2::splat(2.0 * padding)).max(Vector2::ONE);
        let scale = (available / bounds.extents().max(Vector2::ONE)).min_element();
        Self {
            doc_center: bounds.center(),
            map_center: size * 0.5,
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
    texture: gdk::MemoryTexture,
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    center: Vector2,
    transform: MapTransform,
}

mod imp {
    use super::*;

    #[derive(Debug, Default)]
    pub(crate) struct RnMinimap {
        pub(super) canvas: glib::WeakRef<RnCanvas>,
        pub(super) canvas_generation: Cell<u64>,
        pub(super) preview: RefCell<Option<Preview>>,
        pub(super) dirty: Cell<bool>,
        pub(super) rendering: Cell<bool>,
        pub(super) drag: Cell<Option<Drag>>,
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
            let description =
                gettext("Click to move the view, or pan by dragging or pressing the arrow keys.");
            map.add_css_class("canvas-minimap");
            map.set_tooltip_text(Some(&description));
            map.update_property(&[
                gtk4::accessible::Property::Label(&label),
                gtk4::accessible::Property::Description(&description),
            ]);
            map.set_focusable(true);
            map.set_cursor_from_name(Some("grab"));

            let drag = gtk4::GestureDrag::builder()
                .button(gdk::BUTTON_PRIMARY)
                .build();
            drag.connect_drag_begin(clone!(
                #[weak]
                map,
                move |gesture, x, y| {
                    if map.begin_drag(Vector2::new(x, y)) {
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                    }
                }
            ));
            drag.connect_drag_update(clone!(
                #[weak]
                map,
                move |_, x, y| {
                    if let Some(drag) = map.imp().drag.get() {
                        map.pan_to(drag.center + Vector2::new(x, y) / drag.transform.scale);
                    }
                }
            ));
            drag.connect_drag_end(clone!(
                #[weak]
                map,
                move |_, _, _| map.end_drag()
            ));
            drag.connect_cancel(clone!(
                #[weak]
                map,
                move |_, _| map.end_drag()
            ));
            map.add_controller(drag);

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
        }
    }

    impl WidgetImpl for RnMinimap {
        fn measure(&self, orientation: gtk4::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let size = if orientation == gtk4::Orientation::Horizontal {
                WIDTH
            } else {
                HEIGHT
            };
            (size, size, -1, -1)
        }

        fn map(&self) {
            self.parent_map();
            self.obj().schedule_preview();
        }

        fn unmap(&self) {
            self.obj().end_drag();
            self.parent_unmap();
        }

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let map = self.obj();
            let Some(canvas) = self.canvas.upgrade() else {
                return;
            };
            let engine = canvas.engine_ref();
            let viewport = engine.camera.viewport();
            let document = &engine.document;
            let transform = self
                .drag
                .get()
                .map_or_else(|| map.transform(document, viewport), |drag| drag.transform);
            let paper = document.bounds();
            let paper_color = gdk::RGBA::from_compose_color(document.config.background.color);
            let paper_rect = transform.map_rect(paper, 1.0);
            snapshot.push_clip(&graphene::Rect::new(
                0.0,
                0.0,
                map.width() as f32,
                map.height() as f32,
            ));
            snapshot.append_color(&paper_color, &paper_rect);

            if let Some(preview) = self.preview.borrow().as_ref() {
                snapshot.push_clip(&paper_rect);
                snapshot.append_texture(&preview.texture, &transform.map_rect(preview.bounds, 0.0));
                snapshot.pop();
            }

            let mut accent = adw::StyleManager::default().accent_color_rgba();
            let rect = transform.map_rect(viewport, VIEWPORT_MIN_SIZE);
            accent.set_alpha(0.13);
            snapshot.append_color(&accent, &rect);
            accent.set_alpha(1.0);
            snapshot.append_border(
                &gsk::RoundedRect::from_rect(rect, 2.0),
                &[2.0; 4],
                &[accent; 4],
            );
            snapshot.pop();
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
        self.end_drag();
        self.set_sensitive(canvas.is_some());
        self.queue_draw();
        self.invalidate_content();
    }

    pub(crate) fn invalidate_content(&self) {
        self.imp().dirty.set(true);
        self.schedule_preview();
    }

    fn schedule_preview(&self) {
        let imp = self.imp();
        if !self.is_mapped()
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
            let result = blocking::unblock(move || render_preview(content)).await;
            if let Some(map) = weak_map.upgrade() {
                let imp = map.imp();
                imp.rendering.set(false);
                if imp.canvas_generation.get() == generation {
                    match result.and_then(|preview| {
                        preview
                            .map(|(bounds, image)| {
                                Ok(Preview {
                                    bounds,
                                    texture: image.to_memtexture()?,
                                })
                            })
                            .transpose()
                    }) {
                        Ok(preview) => {
                            imp.preview.replace(preview);
                        }
                        Err(error) => tracing::warn!("Failed to draw minimap: {error:#}"),
                    }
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
        MapTransform::fit(
            bounds,
            Vector2::new(f64::from(self.width()), f64::from(self.height())),
            PADDING,
        )
    }

    fn begin_drag(&self, point: Vector2) -> bool {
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
        self.imp().drag.set(Some(Drag { center, transform }));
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

    fn end_drag(&self) {
        if self.imp().drag.take().is_some() {
            self.queue_draw();
        }
        self.set_cursor_from_name(Some("grab"));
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

fn render_preview(content: StrokeContent) -> anyhow::Result<Option<(Aabb, Image)>> {
    let Some(bounds) = content.bounds() else {
        return Ok(None);
    };
    // Reserve a few pixels around the marks so even a very thin or short stroke stays visible.
    let scale = MapTransform::fit(
        bounds,
        Vector2::new(f64::from(WIDTH), f64::from(HEIGHT)),
        3.0,
    )
    .scale;
    let bounds = bounds.loosened(2.0 / scale);
    let size = (bounds.extents() * scale).ceil();
    let image = Image::gen_with_piet(
        |cx| {
            // Image::gen_with_piet adds one logical pixel to each side of the target bounds.
            cx.transform(
                kurbo::Affine::scale(scale)
                    * kurbo::Affine::translate((-bounds.mins.x, -bounds.mins.y)),
            );
            let style = piet::StrokeStyle::new()
                .line_cap(piet::LineCap::Round)
                .line_join(piet::LineJoin::Round);
            // Use simplified silhouettes for the overview; importing large images or using
            // textured brushes should not require re-rendering them at full detail here.
            for layered in &content.strokes {
                match layered.stroke.as_ref() {
                    Stroke::BrushStroke(stroke) if stroke.path.segments.is_empty() => {
                        if let Some(color) = stroke.style.stroke_color() {
                            let pos = stroke.path.start.pos;
                            let radius = (stroke.style.stroke_width() * 0.5).max(0.8 / scale);
                            cx.fill(
                                kurbo::Circle::new((pos.x, pos.y), radius),
                                &piet::Color::from(color),
                            );
                        }
                    }
                    Stroke::BrushStroke(stroke) => {
                        draw_shape(cx, &stroke.outline_path(), &stroke.style, &style, scale)
                    }
                    Stroke::ShapeStroke(stroke) => {
                        draw_shape(cx, &stroke.outline_path(), &stroke.style, &style, scale)
                    }
                    Stroke::TextStroke(stroke) => {
                        cx.fill(
                            stroke.outline_path(),
                            &piet::Color::from(stroke.text_style.color),
                        );
                    }
                    image @ (Stroke::BitmapImage(_) | Stroke::VectorImage(_)) => {
                        cx.fill(
                            image.outline_path(),
                            &piet::Color::from(Color::new(0.41, 0.48, 0.62, 0.65)),
                        );
                    }
                }
            }
            Ok(())
        },
        Aabb::new(Vector2::ZERO, size),
        2.0,
    )?;
    let texture_bounds = Aabb::new(
        bounds.mins - Vector2::splat(1.0 / scale),
        bounds.mins + (size + Vector2::ONE) / scale,
    );
    Ok(Some((texture_bounds, image)))
}

fn draw_shape(
    cx: &mut impl RenderContext,
    path: &kurbo::BezPath,
    style: &Style,
    line: &piet::StrokeStyle,
    scale: f64,
) {
    if let Some(color) = style.fill_color() {
        cx.fill(path, &piet::Color::from(color));
    }
    if let Some(color) = style.stroke_color() {
        cx.stroke_styled(
            path,
            &piet::Color::from(color),
            style.stroke_width().max(1.5 / scale),
            line,
        );
    }
}
