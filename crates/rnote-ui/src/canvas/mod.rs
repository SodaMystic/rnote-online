// Modules
mod canvaslayout;
pub(crate) mod imexport;
mod input;

// Re-exports
pub(crate) use canvaslayout::RnCanvasLayout;
pub(crate) use input::reject_pointer_input;

// Imports
use crate::boxed::WidgetFlagsBoxed;
use crate::{RnAppWindow, config, env};
use chrono::prelude::*;
use futures::StreamExt;
use gettextrs::gettext;
use gtk4::{
    Adjustment, DropTarget, EventControllerKey, EventControllerLegacy, EventControllerMotion,
    IMMulticontext, PropagationPhase, Scrollable, ScrollablePolicy, ScrolledWindow, Widget, gdk,
    gio, glib, glib::clone, graphene, prelude::*, subclass::prelude::*,
};
use notify::EventKind;
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify_debouncer_full::notify;
use once_cell::sync::Lazy;
use p2d::bounding_volume::{Aabb, BoundingVolume};
use p2d::math::Vector2;
use rnote_compose::Color;
use rnote_compose::ext::AabbExt;
use rnote_compose::penevent::PenState;
use rnote_engine::ext::GraphenePointExt;
use rnote_engine::ext::GrapheneRectExt;
use rnote_engine::pens::PenStyle;
use rnote_engine::pens::pensconfig::brushconfig::BrushStyle;
use rnote_engine::pens::pensconfig::shaperconfig::ShaperStyle;
use rnote_engine::{Engine, WidgetFlags};
use std::cell::{Cell, Ref, RefCell, RefMut};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

pub(super) struct AiCaptureState {
    start: Option<Vector2>,
    current: Option<Vector2>,
    on_done: Rc<dyn Fn(Option<AiCapturedRegion>)>,
}

impl std::fmt::Debug for AiCaptureState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiCaptureState")
            .field("start", &self.start)
            .field("current", &self.current)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AiCapturedRegion {
    pub(crate) png_bytes: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) extracted_text: Option<String>,
}
use tracing::{debug, error, warn};
use uuid::Uuid;

#[derive(Debug, Default)]
struct Connections {
    hadjustment: Option<glib::SignalHandlerId>,
    vadjustment: Option<glib::SignalHandlerId>,
    hadjustment_upper: Option<glib::SignalHandlerId>,
    vadjustment_upper: Option<glib::SignalHandlerId>,
    tab_page_output_file: Option<glib::Binding>,
    tab_page_unsaved_changes: Option<glib::Binding>,
    tab_page_invalidate_thumbnail: Option<glib::SignalHandlerId>,
    appwindow_output_file: Option<glib::SignalHandlerId>,
    appwindow_scalefactor: Option<glib::SignalHandlerId>,
    appwindow_save_in_progress: Option<glib::SignalHandlerId>,
    appwindow_unsaved_changes: Option<glib::SignalHandlerId>,
    appwindow_touch_drawing: Option<glib::Binding>,
    appwindow_show_drawing_cursor: Option<glib::Binding>,
    appwindow_regular_cursor: Option<glib::Binding>,
    appwindow_drawing_cursor: Option<glib::Binding>,
    appwindow_drop_target: Option<glib::SignalHandlerId>,
    appwindow_handle_widget_flags: Option<glib::SignalHandlerId>,
}

mod imp {
    use super::*;

    #[derive(Debug)]
    pub(crate) struct RnCanvas {
        pub(super) id: Uuid,
        pub(super) timestamp: DateTime<Utc>,
        pub(super) connections: RefCell<Connections>,
        pub(crate) hadjustment: RefCell<Option<Adjustment>>,
        pub(crate) vadjustment: RefCell<Option<Adjustment>>,
        pub(crate) workaround_kinetic_scrolling_pending: Cell<bool>,
        pub(crate) hscroll_policy: Cell<ScrollablePolicy>,
        pub(crate) vscroll_policy: Cell<ScrollablePolicy>,
        pub(crate) regular_cursor_icon_name: RefCell<String>,
        pub(crate) regular_cursor: RefCell<gdk::Cursor>,
        pub(crate) drawing_cursor_icon_name: RefCell<String>,
        pub(crate) drawing_cursor: RefCell<gdk::Cursor>,
        pub(crate) invisible_cursor: RefCell<gdk::Cursor>,
        pub(crate) pointer_controller: EventControllerLegacy,
        pub(crate) key_controller: EventControllerKey,
        pub(crate) key_controller_im_context: IMMulticontext,
        pub(crate) drop_target: DropTarget,
        pub(crate) drawing_cursor_enabled: Cell<bool>,
        pub(crate) cursor_surface_pos: Cell<Option<Vector2>>,
        pub(crate) online_pointer_down: Cell<bool>,
        pub(super) ai_capture: RefCell<Option<AiCaptureState>>,
        pub(super) flashcard_zone: Cell<Option<Aabb>>,

        pub(crate) engine: RefCell<Engine>,
        pub(crate) online_session: RefCell<Option<crate::collaboration::OnlineSession>>,
        pub(crate) engine_task_handler_handle: RefCell<Option<glib::JoinHandle<()>>>,
        pub(crate) animation_callback_id: RefCell<Option<gtk4::TickCallbackId>>,

        pub(crate) output_file: RefCell<Option<gio::File>>,
        pub(crate) output_file_watcher_task: RefCell<Option<glib::JoinHandle<()>>>,
        pub(crate) output_file_modified_toast_singleton: glib::WeakRef<adw::Toast>,
        pub(crate) locked_tool_toast_singleton: glib::WeakRef<adw::Toast>,
        pub(crate) output_file_expect_write: Cell<bool>,
        pub(crate) save_in_progress: Cell<bool>,
        pub(crate) unsaved_changes: Cell<bool>,
        pub(crate) empty: Cell<bool>,
        pub(crate) touch_drawing: Cell<bool>,
        pub(crate) show_drawing_cursor: Cell<bool>,
        pub(crate) text_input_enabled: Cell<bool>,

        pub(crate) last_export_dir: RefCell<Option<gio::File>>,
    }

    impl Default for RnCanvas {
        fn default() -> Self {
            let pointer_controller = EventControllerLegacy::builder()
                .name("pointer_controller")
                .propagation_phase(PropagationPhase::Bubble)
                .build();

            let key_controller = EventControllerKey::builder()
                .name("key_controller")
                .propagation_phase(PropagationPhase::Capture)
                .build();

            let key_controller_im_context = IMMulticontext::new();

            let drop_target = DropTarget::builder()
                .name("canvas_drop_target")
                .propagation_phase(PropagationPhase::Capture)
                .actions(gdk::DragAction::COPY)
                .build();

            // the order here is important: first files, then text
            drop_target.set_types(&[gio::File::static_type(), glib::types::Type::STRING]);

            let regular_cursor_icon_name = String::from("cursor-dot-medium");
            let regular_cursor = gdk::Cursor::from_texture(
                &gdk::Texture::from_resource(
                    (String::from(config::APP_IDPATH)
                        + "icons/scalable/actions/cursor-dot-medium.svg")
                        .as_str(),
                ),
                32,
                32,
                gdk::Cursor::from_name("default", None).as_ref(),
            );
            let drawing_cursor_icon_name = String::from("cursor-dot-small");
            let drawing_cursor = gdk::Cursor::from_texture(
                &gdk::Texture::from_resource(
                    (String::from(config::APP_IDPATH)
                        + "icons/scalable/actions/cursor-dot-small.svg")
                        .as_str(),
                ),
                32,
                32,
                gdk::Cursor::from_name("default", None).as_ref(),
            );

            let invisible_cursor = gdk::Cursor::from_texture(
                &gdk::Texture::from_resource(
                    (String::from(config::APP_IDPATH)
                        + "icons/scalable/actions/cursor-invisible.svg")
                        .as_str(),
                ),
                32,
                32,
                gdk::Cursor::from_name("default", None).as_ref(),
            );

            let engine = Engine::default();

            Self {
                id: Uuid::new_v4(),
                timestamp: chrono::Utc::now(),
                connections: RefCell::new(Connections::default()),

                hadjustment: RefCell::new(None),
                vadjustment: RefCell::new(None),
                workaround_kinetic_scrolling_pending: Cell::new(false),
                hscroll_policy: Cell::new(ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(ScrollablePolicy::Minimum),
                regular_cursor: RefCell::new(regular_cursor),
                regular_cursor_icon_name: RefCell::new(regular_cursor_icon_name),
                drawing_cursor: RefCell::new(drawing_cursor),
                drawing_cursor_icon_name: RefCell::new(drawing_cursor_icon_name),
                invisible_cursor: RefCell::new(invisible_cursor),
                pointer_controller,
                key_controller,
                key_controller_im_context,
                drop_target,
                drawing_cursor_enabled: Cell::new(false),
                cursor_surface_pos: Cell::new(None),
                online_pointer_down: Cell::new(false),
                ai_capture: RefCell::new(None),
                flashcard_zone: Cell::new(None),

                engine: RefCell::new(engine),
                online_session: RefCell::new(None),
                engine_task_handler_handle: RefCell::new(None),
                animation_callback_id: RefCell::new(None),

                output_file: RefCell::new(None),
                output_file_watcher_task: RefCell::new(None),
                // is automatically updated whenever the output file changes.
                output_file_modified_toast_singleton: glib::WeakRef::new(),
                locked_tool_toast_singleton: glib::WeakRef::new(),
                output_file_expect_write: Cell::new(false),
                save_in_progress: Cell::new(false),
                unsaved_changes: Cell::new(false),
                empty: Cell::new(true),
                touch_drawing: Cell::new(false),
                show_drawing_cursor: Cell::new(false),
                text_input_enabled: Cell::new(false),

                last_export_dir: RefCell::new(None),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RnCanvas {
        const NAME: &'static str = "RnCanvas";
        type Type = super::RnCanvas;
        type ParentType = Widget;
        type Interfaces = (Scrollable,);

        fn class_init(klass: &mut Self::Class) {
            klass.set_layout_manager_type::<RnCanvasLayout>();
        }

        fn new() -> Self {
            Self::default()
        }
    }

    impl ObjectImpl for RnCanvas {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();

            obj.set_hexpand(false);
            obj.set_vexpand(false);
            // keyboard focus needed for typewriter
            obj.set_can_focus(true);
            obj.set_focusable(true);

            obj.set_cursor(Some(&*self.regular_cursor.borrow()));

            obj.add_controller(self.pointer_controller.clone());
            obj.add_controller(self.key_controller.clone());
            obj.add_controller(self.drop_target.clone());

            // receive and handle engine tasks
            let engine_task_handler_handle = glib::spawn_future_local(clone!(
                #[weak(rename_to=canvas)]
                obj,
                async move {
                    let Some(mut task_rx) = canvas.engine_mut().take_engine_tasks_rx() else {
                        error!(
                            "Installing the engine task handler failed, taken tasks_rx is None."
                        );
                        return;
                    };

                    const MAX_ENGINE_TASK_BATCH: usize = 64;
                    loop {
                        let Some(task) = task_rx.recv().await else {
                            break;
                        };
                        let (mut widget_flags, mut quit) =
                            canvas.engine_mut().handle_engine_task(task);
                        let mut handled = 1usize;

                        if !quit {
                            while handled < MAX_ENGINE_TASK_BATCH {
                                let Some(next_task) = task_rx.try_recv() else {
                                    break;
                                };
                                let (wf, next_quit) =
                                    canvas.engine_mut().handle_engine_task(next_task);
                                widget_flags |= wf;
                                handled += 1;
                                if next_quit {
                                    quit = true;
                                    break;
                                }
                            }
                        }

                        canvas.emit_handle_widget_flags(widget_flags);

                        if quit {
                            break;
                        }
                        if handled >= MAX_ENGINE_TASK_BATCH {
                            let mut yielded = false;
                            std::future::poll_fn(|cx| {
                                if yielded {
                                    std::task::Poll::Ready(())
                                } else {
                                    yielded = true;
                                    cx.waker().wake_by_ref();
                                    std::task::Poll::Pending
                                }
                            })
                            .await;
                        }
                    }
                }
            ));

            *self.engine_task_handler_handle.borrow_mut() = Some(engine_task_handler_handle);

            let animation_callback_id = obj.add_tick_callback(clone!(
                #[weak(rename_to=canvas)]
                obj,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move |_widget, _frame_clock| {
                    crate::collaboration::live::tick(&canvas);
                    if canvas.engine_mut().animation.process_frame() {
                        let optimize_epd = canvas.engine_ref().optimize_epd();
                        canvas.engine_mut().handle_animation_frame();

                        // if optimize_epd is enabled, we only redraw the canvas
                        // when no follow-up frame has been requested (i.e. the animation is done)
                        if !optimize_epd || !canvas.engine_ref().animation.frame_in_flight() {
                            canvas.queue_draw();
                        }
                    }

                    glib::ControlFlow::Continue
                }
            ));

            *self.animation_callback_id.borrow_mut() = Some(animation_callback_id);

            self.setup_input();
        }

        fn dispose(&self) {
            crate::collaboration::disconnect_on_dispose(&self.obj());
            self.obj().disconnect_connections();
            self.obj().abort_engine_task_handler();

            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }

        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: Lazy<Vec<glib::ParamSpec>> = Lazy::new(|| {
                vec![
                    // this is nullable, so it can be used to represent Option<gio::File>
                    glib::ParamSpecObject::builder::<gio::File>("output-file").build(),
                    glib::ParamSpecBoolean::builder("save-in-progress")
                        .default_value(false)
                        .build(),
                    glib::ParamSpecBoolean::builder("unsaved-changes")
                        .default_value(false)
                        .build(),
                    glib::ParamSpecBoolean::builder("empty")
                        .default_value(true)
                        .build(),
                    glib::ParamSpecBoolean::builder("touch-drawing")
                        .default_value(false)
                        .build(),
                    glib::ParamSpecBoolean::builder("show-drawing-cursor")
                        .default_value(true)
                        .build(),
                    glib::ParamSpecString::builder("regular-cursor")
                        .default_value(Some("cursor-dot-medium"))
                        .build(),
                    glib::ParamSpecString::builder("drawing-cursor")
                        .default_value(Some("cursor-dot-small"))
                        .build(),
                    // Scrollable properties
                    glib::ParamSpecOverride::for_interface::<Scrollable>("hscroll-policy"),
                    glib::ParamSpecOverride::for_interface::<Scrollable>("vscroll-policy"),
                    glib::ParamSpecOverride::for_interface::<Scrollable>("hadjustment"),
                    glib::ParamSpecOverride::for_interface::<Scrollable>("vadjustment"),
                ]
            });
            PROPERTIES.as_ref()
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "output-file" => self.output_file.borrow().to_value(),
                "save-in-progress" => self.save_in_progress.get().to_value(),
                "unsaved-changes" => self.unsaved_changes.get().to_value(),
                "empty" => self.empty.get().to_value(),
                "hadjustment" => self.hadjustment.borrow().to_value(),
                "vadjustment" => self.vadjustment.borrow().to_value(),
                "hscroll-policy" => self.hscroll_policy.get().to_value(),
                "vscroll-policy" => self.vscroll_policy.get().to_value(),
                "touch-drawing" => self.touch_drawing.get().to_value(),
                "show-drawing-cursor" => self.show_drawing_cursor.get().to_value(),
                "regular-cursor" => self.regular_cursor_icon_name.borrow().to_value(),
                "drawing-cursor" => self.drawing_cursor_icon_name.borrow().to_value(),
                _ => unimplemented!(),
            }
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            let obj = self.obj();

            match pspec.name() {
                "output-file" => {
                    let output_file = value
                        .get::<Option<gio::File>>()
                        .expect("The value needs to be of type `Option<gio::File>`");
                    self.output_file.replace(output_file);
                }
                "save-in-progress" => {
                    let save_in_progress: bool =
                        value.get().expect("The value needs to be of type `bool`");
                    self.save_in_progress.replace(save_in_progress);
                }
                "unsaved-changes" => {
                    let unsaved_changes: bool =
                        value.get().expect("The value needs to be of type `bool`");
                    self.unsaved_changes.replace(unsaved_changes);
                }
                "empty" => {
                    let empty: bool = value.get().expect("The value needs to be of type `bool`");
                    self.empty.replace(empty);
                    if empty {
                        obj.set_unsaved_changes(false);
                    }
                }
                "hadjustment" => {
                    let hadj = value.get().unwrap();
                    self.set_hadjustment_prop(hadj);
                }
                "hscroll-policy" => {
                    let hscroll_policy = value.get().unwrap();
                    self.hscroll_policy.replace(hscroll_policy);
                }
                "vadjustment" => {
                    let vadj = value.get().unwrap();
                    self.set_vadjustment_prop(vadj);
                }
                "vscroll-policy" => {
                    let vscroll_policy = value.get().unwrap();
                    self.vscroll_policy.replace(vscroll_policy);
                }
                "touch-drawing" => {
                    let touch_drawing: bool =
                        value.get().expect("The value needs to be of type `bool`");
                    self.touch_drawing.replace(touch_drawing);
                }
                "show-drawing-cursor" => {
                    let show_drawing_cursor: bool =
                        value.get().expect("The value needs to be of type `bool`");
                    self.show_drawing_cursor.replace(show_drawing_cursor);

                    if self.drawing_cursor_enabled.get() {
                        if show_drawing_cursor {
                            obj.set_cursor(Some(&*self.drawing_cursor.borrow()));
                        } else {
                            obj.set_cursor(Some(&*self.invisible_cursor.borrow()));
                        }
                    } else {
                        obj.set_cursor(Some(&*self.regular_cursor.borrow()));
                    }
                }
                "regular-cursor" => {
                    let icon_name = value.get().unwrap();
                    self.regular_cursor_icon_name.replace(icon_name);

                    let cursor = gdk::Cursor::from_texture(
                        &gdk::Texture::from_resource(
                            (String::from(config::APP_IDPATH)
                                + &format!(
                                    "icons/scalable/actions/{}.svg",
                                    self.regular_cursor_icon_name.borrow()
                                ))
                                .as_str(),
                        ),
                        32,
                        32,
                        gdk::Cursor::from_name("default", None).as_ref(),
                    );

                    self.regular_cursor.replace(cursor);

                    obj.set_cursor(Some(&*self.regular_cursor.borrow()));
                }
                "drawing-cursor" => {
                    let icon_name = value.get().unwrap();
                    self.drawing_cursor_icon_name.replace(icon_name);

                    let cursor = gdk::Cursor::from_texture(
                        &gdk::Texture::from_resource(
                            (String::from(config::APP_IDPATH)
                                + &format!(
                                    "icons/scalable/actions/{}.svg",
                                    self.drawing_cursor_icon_name.borrow()
                                ))
                                .as_str(),
                        ),
                        32,
                        32,
                        gdk::Cursor::from_name("default", None).as_ref(),
                    );

                    self.drawing_cursor.replace(cursor);
                }
                _ => unimplemented!(),
            }
        }

        fn signals() -> &'static [glib::subclass::Signal] {
            static SIGNALS: Lazy<Vec<glib::subclass::Signal>> = Lazy::new(|| {
                vec![
                    glib::subclass::Signal::builder("handle-widget-flags")
                        .param_types([WidgetFlagsBoxed::static_type()])
                        .build(),
                    glib::subclass::Signal::builder("invalidate-thumbnail").build(),
                ]
            });
            SIGNALS.as_ref()
        }
    }

    impl WidgetImpl for RnCanvas {
        // request_mode(), measure(), allocate() overrides happen in the CanvasLayout LayoutManager

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let obj = self.obj();

            let clip_bounds = if let Some(parent) = obj.parent() {
                Aabb::new_positive(
                    parent
                        .compute_point(&*obj, &graphene::Point::zero())
                        .unwrap()
                        .to_p2d_vec(),
                    Vector2::new(parent.width() as f64, parent.height() as f64),
                )
            } else {
                obj.bounds()
            };
            // push the clip
            snapshot.push_clip(&graphene::Rect::from_p2d_aabb(clip_bounds));

            let res = (|| -> anyhow::Result<()> {
                // Draw the entire engine
                self.engine
                    .borrow()
                    .draw_to_gtk_snapshot(snapshot, obj.bounds())?;
                crate::collaboration::live::draw(&obj, snapshot)?;
                obj.draw_flashcard_zone_overlay(snapshot, clip_bounds);
                if self.ai_capture.borrow().is_none() {
                    obj.draw_cursor_ring(snapshot);
                } else {
                    obj.draw_ai_capture_overlay(snapshot, clip_bounds);
                }
                Ok(())
            })();

            // pop the clip
            snapshot.pop();

            if let Err(e) = res {
                error!("Snapshot canvas failed , Err: {e:?}");
            }
        }
    }

    impl ScrollableImpl for RnCanvas {}

    impl RnCanvas {
        fn setup_input(&self) {
            let obj = self.obj();

            obj.connect_has_focus_notify(|canvas| {
                if !canvas.has_focus() {
                    crate::collaboration::live::blur(canvas);
                }
            });
            obj.connect_unmap(crate::collaboration::live::blur);

            // Motion controller for live tool-size cursor ring
            let motion_controller = EventControllerMotion::builder()
                .name("cursor_ring_motion_controller")
                .propagation_phase(PropagationPhase::Capture)
                .build();
            motion_controller.connect_enter(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_, x, y| {
                    canvas
                        .imp()
                        .cursor_surface_pos
                        .set(Some(Vector2::new(x, y)));
                    if canvas.active_cursor_ring().is_some() {
                        canvas.queue_draw();
                    }
                }
            ));
            motion_controller.connect_motion(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_, x, y| {
                    let prev = canvas
                        .imp()
                        .cursor_surface_pos
                        .replace(Some(Vector2::new(x, y)));
                    let moved = prev
                        .map_or(true, |p| (p.x - x).abs() > 0.25 || (p.y - y).abs() > 0.25);
                    if moved && canvas.active_cursor_ring().is_some() {
                        canvas.queue_draw();
                    }
                }
            ));
            motion_controller.connect_leave(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_| {
                    let had_pos = canvas.imp().cursor_surface_pos.replace(None).is_some();
                    if had_pos && canvas.active_cursor_ring().is_some() {
                        canvas.queue_draw();
                    }
                }
            ));
            obj.add_controller(motion_controller);

            // Pointer controller
            let pen_state = Cell::new(PenState::Up);
            let stylus_active = Cell::new(false);
            self.pointer_controller.connect_event(clone!(
                #[strong]
                pen_state,
                #[strong]
                stylus_active,
                #[weak(rename_to=canvas)]
                obj,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, event| {
                    let (propagation, new_state, new_stylus_active) =
                        super::input::handle_pointer_controller_event(
                            &canvas,
                            event,
                            pen_state.get(),
                            stylus_active.get(),
                        );
                    pen_state.set(new_state);
                    canvas
                        .imp()
                        .online_pointer_down
                        .set(new_state == PenState::Down);
                    stylus_active.set(new_stylus_active);
                    propagation
                }
            ));

            // For unicode text the input is committed from the IM context, and won't trigger the key_pressed signal
            self.key_controller_im_context.connect_commit(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_cx, text| {
                    super::input::handle_imcontext_text_commit(&canvas, text);
                }
            ));

            // Key controller
            self.key_controller.connect_key_pressed(clone!(
                #[weak(rename_to=canvas)]
                obj,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, key, _raw, modifier| {
                    if key == gdk::Key::Escape && canvas.is_ai_region_capture_active() {
                        canvas.cancel_ai_region_capture();
                        return glib::Propagation::Stop;
                    }
                    super::input::handle_key_controller_key_pressed(&canvas, key, modifier)
                }
            ));

            // Dedicated AI region screenshot capture controllers (capture phase; never touches Rnote Selector)
            let ai_capture_drag = gtk4::GestureDrag::builder()
                .name("ai_capture_drag")
                .button(gdk::BUTTON_PRIMARY)
                .propagation_phase(PropagationPhase::Capture)
                .build();
            ai_capture_drag.connect_drag_begin(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |gesture, x, y| {
                    let mut guard = canvas.imp().ai_capture.borrow_mut();
                    if let Some(state) = guard.as_mut() {
                        let p = Vector2::new(x, y);
                        state.start = Some(p);
                        state.current = Some(p);
                        drop(guard);
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                        canvas.grab_focus();
                        canvas.queue_draw();
                    }
                }
            ));
            ai_capture_drag.connect_drag_update(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_, dx, dy| {
                    let mut guard = canvas.imp().ai_capture.borrow_mut();
                    if let Some(state) = guard.as_mut()
                        && let Some(start) = state.start
                    {
                        state.current = Some(start + Vector2::new(dx, dy));
                        drop(guard);
                        canvas.queue_draw();
                    }
                }
            ));
            ai_capture_drag.connect_drag_end(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_, dx, dy| {
                    let rect_opt = {
                        let mut guard = canvas.imp().ai_capture.borrow_mut();
                        let Some(state) = guard.as_mut() else {
                            return;
                        };
                        let Some(start) = state.start else {
                            return;
                        };
                        let end = start + Vector2::new(dx, dy);
                        let x0 = start.x.min(end.x);
                        let y0 = start.y.min(end.y);
                        let w = (end.x - start.x).abs();
                        let h = (end.y - start.y).abs();
                        Some(graphene::Rect::new(x0 as f32, y0 as f32, w as f32, h as f32))
                    };
                    if let Some(rect) = rect_opt {
                        canvas.finish_ai_region_capture(rect);
                    }
                }
            ));
            ai_capture_drag.connect_cancel(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_, _| {
                    if canvas.is_ai_region_capture_active() {
                        canvas.cancel_ai_region_capture();
                    }
                }
            ));
            obj.add_controller(ai_capture_drag);

            let ai_capture_cancel_click = gtk4::GestureClick::builder()
                .name("ai_capture_cancel_click")
                .button(gdk::BUTTON_SECONDARY)
                .propagation_phase(PropagationPhase::Capture)
                .build();
            ai_capture_cancel_click.connect_pressed(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |gesture, _, _, _| {
                    if canvas.is_ai_region_capture_active() {
                        gesture.set_state(gtk4::EventSequenceState::Claimed);
                        canvas.cancel_ai_region_capture();
                    }
                }
            ));
            obj.add_controller(ai_capture_cancel_click);

            self.key_controller.connect_key_released(clone!(
                #[weak(rename_to=canvas)]
                obj,
                move |_key_controller, key, _raw, modifier| {
                    super::input::handle_key_controller_key_released(&canvas, key, modifier)
                }
            ));
        }

        fn set_hadjustment_prop(&self, hadj: Option<Adjustment>) {
            let obj = self.obj();
            let scroller = obj
                .parent()
                .and_then(|parent| parent.downcast::<ScrolledWindow>().ok());

            let widget_size = obj.widget_size();
            let offset = obj.engine_ref().camera.offset();

            let (surface_mins, surface_maxs) = obj.engine_ref().camera_surface_mins_maxs();
            let adjustment_maxs =
                super::RnCanvas::surface_to_adjustment(surface_maxs, surface_mins);
            let adjustment_value = super::RnCanvas::surface_to_adjustment(offset, surface_mins);

            if let Some(signal_id) = self.connections.borrow_mut().hadjustment.take() {
                let old_adj = self.hadjustment.borrow().as_ref().unwrap().clone();
                old_adj.disconnect(signal_id);
            }
            if let Some(signal_id) = self.connections.borrow_mut().hadjustment_upper.take() {
                let old_adj = self.hadjustment.borrow().as_ref().unwrap().clone();
                old_adj.disconnect(signal_id);
            }

            if let Some(ref hadj) = hadj {
                let upper_signal_id = hadj.connect_notify_local(
                    Some("upper"),
                    clone!(
                        #[weak(rename_to=canvas)]
                        obj,
                        #[strong]
                        scroller,
                        move |_adj: &Adjustment, _| {
                            // restore kinetic scrolling after the canvas has been resized,
                            // workaround for https://gitlab.gnome.org/GNOME/gtk/-/issues/1494
                            canvas.workaround_restore_kinetic_scrolling(scroller.as_ref());
                        }
                    ),
                );

                let signal_id = hadj.connect_value_changed(clone!(
                    #[weak(rename_to=canvas)]
                    obj,
                    #[strong]
                    scroller,
                    move |hadj_signal| {
                        // Apply scroll input from adjustment to camera
                        let (surface_mins, _) = canvas.engine_ref().camera_surface_mins_maxs();
                        let offset = canvas.engine_ref().camera.offset();

                        let new_offset = Vector2::new(
                            super::RnCanvas::adjustment_to_surface(
                                hadj_signal.value(),
                                surface_mins.x,
                            ),
                            offset.y,
                        );

                        let widget_flags = canvas.engine_mut().camera_set_offset_expand(new_offset);

                        if widget_flags.resize {
                            // disable kinetic scrolling when the canvas is about to resize (i.e. when it was expanded),
                            // workaround for https://gitlab.gnome.org/GNOME/gtk/-/issues/1494
                            canvas.workaround_disable_kinetic_scrolling(scroller.as_ref());
                        }

                        canvas.emit_handle_widget_flags(widget_flags);
                    }
                ));

                self.connections.borrow_mut().hadjustment.replace(signal_id);
                self.connections
                    .borrow_mut()
                    .hadjustment_upper
                    .replace(upper_signal_id);
            }
            self.hadjustment.replace(hadj);

            obj.configure_adjustments(widget_size, adjustment_maxs, adjustment_value);
        }

        fn set_vadjustment_prop(&self, vadj: Option<Adjustment>) {
            let obj = self.obj();
            let scroller = obj
                .parent()
                .and_then(|parent| parent.downcast::<ScrolledWindow>().ok());

            let widget_size = obj.widget_size();
            let offset = obj.engine_ref().camera.offset();

            let (surface_mins, surface_maxs) = obj.engine_ref().camera_surface_mins_maxs();
            let adjustment_maxs =
                super::RnCanvas::surface_to_adjustment(surface_maxs, surface_mins);
            let adjustment_value = super::RnCanvas::surface_to_adjustment(offset, surface_mins);

            if let Some(signal_id) = self.connections.borrow_mut().vadjustment.take() {
                let old_adj = self.vadjustment.borrow().as_ref().unwrap().clone();
                old_adj.disconnect(signal_id);
            }
            if let Some(signal_id) = self.connections.borrow_mut().vadjustment_upper.take() {
                let old_adj = self.vadjustment.borrow().as_ref().unwrap().clone();
                old_adj.disconnect(signal_id);
            }

            if let Some(ref vadj) = vadj {
                let upper_signal_id = vadj.connect_notify_local(
                    Some("upper"),
                    clone!(
                        #[weak(rename_to=canvas)]
                        obj,
                        #[strong]
                        scroller,
                        move |_adj: &Adjustment, _| {
                            // restore kinetic scrolling after the canvas has been resized,
                            // workaround for https://gitlab.gnome.org/GNOME/gtk/-/issues/1494
                            canvas.workaround_restore_kinetic_scrolling(scroller.as_ref());
                        }
                    ),
                );

                let signal_id = vadj.connect_value_changed(clone!(
                    #[weak(rename_to=canvas)]
                    obj,
                    #[strong]
                    scroller,
                    move |vadj_signal| {
                        // Apply scroll input from adjustment to camera
                        let (surface_mins, _) = canvas.engine_ref().camera_surface_mins_maxs();
                        let offset = canvas.engine_ref().camera.offset();

                        let new_offset = Vector2::new(
                            offset.x,
                            super::RnCanvas::adjustment_to_surface(
                                vadj_signal.value(),
                                surface_mins.y,
                            ),
                        );

                        let widget_flags = canvas.engine_mut().camera_set_offset_expand(new_offset);

                        if widget_flags.resize {
                            // disable kinetic scrolling when the canvas is about to resize (i.e. when it was expanded),
                            // workaround for https://gitlab.gnome.org/GNOME/gtk/-/issues/1494
                            canvas.workaround_disable_kinetic_scrolling(scroller.as_ref());
                        }

                        canvas.emit_handle_widget_flags(widget_flags);
                    }
                ));

                self.connections.borrow_mut().vadjustment.replace(signal_id);
                self.connections
                    .borrow_mut()
                    .vadjustment_upper
                    .replace(upper_signal_id);
            }
            self.vadjustment.replace(vadj);

            obj.configure_adjustments(widget_size, adjustment_maxs, adjustment_value);
        }
    }
}

glib::wrapper! {
    pub(crate) struct RnCanvas(ObjectSubclass<imp::RnCanvas>)
        @extends Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Scrollable;
}

impl Default for RnCanvas {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
enum CursorRing {
    Brush {
        width: f64,
        color: Color,
        is_marker: bool,
    },
    Eraser {
        width: f64,
    },
    Shaper {
        width: f64,
        color: Color,
    },
}

pub(crate) static OUTPUT_FILE_NEW_TITLE: once_cell::sync::Lazy<String> =
    once_cell::sync::Lazy::new(|| gettext("New Document"));
pub(crate) static OUTPUT_FILE_NEW_SUBTITLE: once_cell::sync::Lazy<String> =
    once_cell::sync::Lazy::new(|| gettext("Draft"));

impl RnCanvas {
    // Sets the canvas zoom scroll step in % for one unit of the event controller delta
    pub(crate) const ZOOM_SCROLL_STEP: f64 = 0.1;

    pub(crate) fn new() -> Self {
        glib::Object::new()
    }

    #[allow(unused)]
    pub(crate) fn regular_cursor(&self) -> String {
        self.property::<String>("regular-cursor")
    }

    #[allow(unused)]
    pub(crate) fn set_regular_cursor(&self, regular_cursor: &str) {
        self.set_property("regular-cursor", regular_cursor.to_value());
    }

    #[allow(unused)]
    pub(crate) fn drawing_cursor(&self) -> String {
        self.property::<String>("drawing-cursor")
    }

    #[allow(unused)]
    pub(crate) fn set_drawing_cursor(&self, drawing_cursor: &str) {
        self.set_property("drawing-cursor", drawing_cursor.to_value());
    }

    #[allow(unused)]
    pub(crate) fn output_file(&self) -> Option<gio::File> {
        self.property::<Option<gio::File>>("output-file")
    }

    #[allow(unused)]
    /// Sets the internal output file of the canvas, note that this will
    /// cause the file watcher task to either be stopped if `output_file` is
    /// set to `None` or be replaced if set to `Some(...)`.
    pub(crate) fn set_output_file(&self, output_file: Option<gio::File>) {
        self.set_property("output-file", output_file.to_value());
    }

    #[allow(unused)]
    pub(crate) fn output_file_expect_write(&self) -> bool {
        self.imp().output_file_expect_write.get()
    }

    #[allow(unused)]
    pub(crate) fn set_output_file_expect_write(&self, expect_write: bool) {
        self.imp().output_file_expect_write.set(expect_write);
    }

    #[allow(unused)]
    pub(crate) fn save_in_progress(&self) -> bool {
        self.property::<bool>("save-in-progress")
    }

    #[allow(unused)]
    pub(crate) fn set_save_in_progress(&self, save_in_progress: bool) {
        if self.imp().save_in_progress.get() != save_in_progress {
            self.set_property("save-in-progress", save_in_progress.to_value());
        }
    }

    #[allow(unused)]
    pub(crate) fn unsaved_changes(&self) -> bool {
        self.property::<bool>("unsaved-changes")
    }

    #[allow(unused)]
    pub(crate) fn set_unsaved_changes(&self, unsaved_changes: bool) {
        if self.imp().unsaved_changes.get() != unsaved_changes {
            self.set_property("unsaved-changes", unsaved_changes.to_value());
        }
    }

    #[allow(unused)]
    pub(crate) fn empty(&self) -> bool {
        self.property::<bool>("empty")
    }

    #[allow(unused)]
    pub(crate) fn set_empty(&self, empty: bool) {
        if self.imp().empty.get() != empty {
            self.set_property("empty", empty.to_value());
        }
    }

    #[allow(unused)]
    pub(crate) fn touch_drawing(&self) -> bool {
        self.property::<bool>("touch-drawing")
    }

    #[allow(unused)]
    pub(crate) fn set_touch_drawing(&self, touch_drawing: bool) {
        if self.imp().touch_drawing.get() != touch_drawing {
            self.set_property("touch-drawing", touch_drawing.to_value());
        }
    }

    #[allow(unused)]
    pub(crate) fn show_drawing_cursor(&self) -> bool {
        self.property::<bool>("show-drawing-cursor")
    }

    #[allow(unused)]
    pub(crate) fn set_show_drawing_cursor(&self, show_drawing_cursor: bool) {
        if self.imp().show_drawing_cursor.get() != show_drawing_cursor {
            self.set_property("show-drawing-cursor", show_drawing_cursor.to_value());
        }
    }

    #[allow(unused)]
    pub(super) fn emit_handle_widget_flags(&self, mut widget_flags: WidgetFlags) {
        if self.is_online() {
            let recorded = crate::collaboration::flush_pending_collab_undo(self);
            if recorded || widget_flags.hide_undo.is_some() || widget_flags.hide_redo.is_some() {
                widget_flags.hide_undo = Some(!crate::collaboration::can_undo(self));
                widget_flags.hide_redo = Some(!crate::collaboration::can_redo(self));
            }
        }
        if widget_flags.store_modified {
            crate::collaboration::live::on_store_modified(self);
        }
        self.emit_by_name::<()>(
            "handle-widget-flags",
            &[&WidgetFlagsBoxed::from(widget_flags)],
        );
    }

    pub(super) fn emit_invalidate_thumbnail(&self) {
        self.emit_by_name::<()>("invalidate-thumbnail", &[]);
    }

    pub(crate) fn last_export_dir(&self) -> Option<gio::File> {
        self.imp().last_export_dir.borrow().clone()
    }

    pub(crate) fn set_last_export_dir(&self, dir: Option<gio::File>) {
        self.imp().last_export_dir.replace(dir);
    }

    pub(crate) fn is_online(&self) -> bool {
        self.imp().online_session.borrow().is_some()
    }

    pub(crate) fn canvas_layout_manager(&self) -> RnCanvasLayout {
        self.layout_manager()
            .and_downcast::<RnCanvasLayout>()
            .unwrap()
    }

    #[inline]
    pub(crate) fn surface_to_adjustment<T>(offset: T, surface_min: T) -> T
    where
        T: std::ops::Sub<Output = T>,
    {
        offset - surface_min
    }

    #[inline]
    pub(crate) fn adjustment_to_surface<T>(offset: T, surface_min: T) -> T
    where
        T: std::ops::Add<Output = T>,
    {
        offset + surface_min
    }

    pub(crate) fn configure_adjustments(
        &self,
        widget_size: Vector2,
        adjustment_upper: Vector2,
        adjustment_value: Vector2,
    ) {
        if let Some(hadj) = self.hadjustment() {
            hadj.configure(
                // This gets clamped to the lower and upper values
                adjustment_value[0],
                0.0,
                adjustment_upper[0].max(widget_size[0]),
                0.1 * widget_size[0],
                0.9 * widget_size[0],
                widget_size[0],
            )
        };

        if let Some(vadj) = self.vadjustment() {
            vadj.configure(
                // This gets clamped to the lower and upper values
                adjustment_value[1],
                0.0,
                adjustment_upper[1].max(widget_size[1]),
                0.1 * widget_size[1],
                0.9 * widget_size[1],
                widget_size[1],
            );
        }

        self.queue_resize();
    }

    pub(crate) fn workaround_disable_kinetic_scrolling(&self, scroller: Option<&ScrolledWindow>) {
        // Only intervene when kinetic scrolling is currently enabled.
        // If we disable it here, record that this workaround changed the state using the pending flag.
        if let Some(scroller) = scroller
            && scroller.is_kinetic_scrolling()
        {
            scroller.set_kinetic_scrolling(false);
            self.imp().workaround_kinetic_scrolling_pending.set(true);
        }
    }

    pub(crate) fn workaround_restore_kinetic_scrolling(&self, scroller: Option<&ScrolledWindow>) {
        // The pending flag is set to true only if we disabled kinetic scrolling before.
        // This avoids forcing kinetic scrolling on for scrollers that started with it being disabled.
        if self.imp().workaround_kinetic_scrolling_pending.get()
            && let Some(scroller) = scroller
        {
            scroller.set_kinetic_scrolling(true);
            self.imp().workaround_kinetic_scrolling_pending.set(false);
        }
    }

    pub(crate) fn widget_size(&self) -> Vector2 {
        Vector2::new(self.width() as f64, self.height() as f64)
    }

    /// Immutable borrow of the engine.
    pub(crate) fn engine_ref(&self) -> Ref<'_, Engine> {
        self.imp().engine.borrow()
    }

    /// Mutable borrow of the engine.
    pub(crate) fn engine_mut(&self) -> RefMut<'_, Engine> {
        self.imp().engine.borrow_mut()
    }

    /// Abort the engine task handler.
    ///
    /// Because the installed engine task handler holds a reference to the canvas,
    /// this MUST be called when the widget is removed from the widget tree,
    /// it's instance should be destroyed and it's memory should be freed.
    pub(crate) fn abort_engine_task_handler(&self) {
        if let Some(h) = self.imp().engine_task_handler_handle.take() {
            h.abort();
        }
    }

    pub(crate) fn enable_text_input(&self, text_input: bool) {
        if self.imp().text_input_enabled.get() == text_input {
            return;
        }

        self.imp().text_input_enabled.set(text_input);

        if text_input {
            self.imp()
                .key_controller_im_context
                .set_client_widget(Some(self));

            self.imp()
                .key_controller
                .set_im_context(Some(&self.imp().key_controller_im_context));

            // if the canvas already has focus, the key controller won't emit focus-in event, so emit it manually
            if self.has_focus() {
                self.imp().key_controller_im_context.focus_in();
            }
        } else {
            // flush any pending composition before detaching
            self.imp().key_controller_im_context.reset();
            // Focus must be removed so that the IME context can unregister its window message filter.
            // On Windows, failing to do so causes a crash when switching from the Typewriter to the pen tool.
            self.imp().key_controller_im_context.focus_out();

            self.imp()
                .key_controller
                .set_im_context(None::<&IMMulticontext>);

            self.imp()
                .key_controller_im_context
                .set_client_widget(None::<&Widget>);
        }
    }

    /// Switches between the regular and the drawing cursor
    pub(crate) fn enable_drawing_cursor(&self, drawing_cursor: bool) {
        if drawing_cursor == self.imp().drawing_cursor_enabled.get() {
            return;
        };
        self.imp().drawing_cursor_enabled.set(drawing_cursor);

        if drawing_cursor {
            if self.imp().show_drawing_cursor.get() {
                self.set_cursor(Some(&*self.imp().drawing_cursor.borrow()));
            } else {
                self.set_cursor(Some(&*self.imp().invisible_cursor.borrow()));
            }
        } else {
            self.set_cursor(Some(&*self.imp().regular_cursor.borrow()));
        }
    }

    /// The document title for display. Can be used to get a string as the basename of the existing / a new save file.
    ///
    /// When there is no output-file, falls back to the collaboration room name or the "New document" string
    pub(crate) fn doc_title_display(&self) -> String {
        self.output_file()
            .map(|f| {
                f.basename()
                    .and_then(|t| Some(t.file_stem()?.to_string_lossy().to_string()))
                    .unwrap_or_else(|| gettext("- invalid file name -"))
            })
            .or_else(|| crate::collaboration::room_name(self))
            .unwrap_or_else(|| OUTPUT_FILE_NEW_TITLE.to_string())
    }

    fn active_cursor_ring(&self) -> Option<CursorRing> {
        let appwindow = self.root().and_downcast::<RnAppWindow>()?;
        let pen_style = self.engine_ref().current_pen_style_w_override();
        let engine_config = appwindow.engine_config();
        let config = engine_config.read();
        let pens_config = &config.pens_config;
        match pen_style {
            PenStyle::Brush => {
                let brush = &pens_config.brush_config;
                match brush.style {
                    BrushStyle::Marker => {
                        let mut color = brush.marker_options.stroke_color.unwrap_or(Color::BLACK);
                        color.a = brush.marker_opacity.clamp(
                            rnote_engine::pens::pensconfig::BrushConfig::MARKER_OPACITY_MIN,
                            rnote_engine::pens::pensconfig::BrushConfig::MARKER_OPACITY_MAX,
                        );
                        Some(CursorRing::Brush {
                            width: brush.marker_options.stroke_width,
                            color,
                            is_marker: true,
                        })
                    }
                    BrushStyle::Solid => Some(CursorRing::Brush {
                        width: brush.solid_options.stroke_width,
                        color: brush.solid_options.stroke_color.unwrap_or(Color::BLACK),
                        is_marker: false,
                    }),
                    BrushStyle::Textured => Some(CursorRing::Brush {
                        width: brush.textured_options.stroke_width,
                        color: brush.textured_options.stroke_color.unwrap_or(Color::BLACK),
                        is_marker: false,
                    }),
                }
            }
            PenStyle::Eraser => Some(CursorRing::Eraser {
                width: pens_config.eraser_config.width,
            }),
            PenStyle::Shaper => {
                let shaper = &pens_config.shaper_config;
                match shaper.style {
                    ShaperStyle::Smooth => Some(CursorRing::Shaper {
                        width: shaper.smooth_options.stroke_width,
                        color: shaper.smooth_options.stroke_color.unwrap_or(Color::BLACK),
                    }),
                    ShaperStyle::Rough => Some(CursorRing::Shaper {
                        width: shaper.rough_options.stroke_width,
                        color: shaper.rough_options.stroke_color.unwrap_or(Color::BLACK),
                    }),
                }
            }
            PenStyle::Selector | PenStyle::Typewriter | PenStyle::Tools => None,
        }
    }

    fn draw_cursor_ring(&self, snapshot: &gtk4::Snapshot) {
        let Some(pos) = self.imp().cursor_surface_pos.get() else {
            return;
        };
        let Some(ring) = self.active_cursor_ring() else {
            return;
        };
        let zoom = self.engine_ref().camera.total_zoom();
        let doc_width = match ring {
            CursorRing::Brush { width, .. }
            | CursorRing::Eraser { width }
            | CursorRing::Shaper { width, .. } => width,
        };
        if !doc_width.is_finite() || doc_width <= 0.0 || !zoom.is_finite() || zoom <= 0.0 {
            return;
        }
        let radius = (doc_width * zoom * 0.5).clamp(2.0, 300.0);
        let pad = 4.0;
        let rect = graphene::Rect::new(
            (pos.x - radius - pad).floor() as f32,
            (pos.y - radius - pad).floor() as f32,
            (radius * 2.0 + pad * 2.0).ceil() as f32,
            (radius * 2.0 + pad * 2.0).ceil() as f32,
        );
        let cx = snapshot.append_cairo(&rect);
        let tau = std::f64::consts::TAU;

        match ring {
            CursorRing::Brush {
                color, is_marker, ..
            } => {
                if is_marker {
                    cx.new_path();
                    cx.arc(pos.x, pos.y, radius, 0.0, tau);
                    cx.set_source_rgba(color.r, color.g, color.b, 0.22);
                    let _ = cx.fill();
                }
                // Dark outer halo for light backgrounds + contrasting inner ring for dark backgrounds.
                cx.new_path();
                cx.arc(pos.x, pos.y, radius + 0.75, 0.0, tau);
                cx.set_source_rgba(0.0, 0.0, 0.0, 0.55);
                cx.set_line_width(1.6);
                let _ = cx.stroke();

                let lum = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
                cx.new_path();
                cx.arc(pos.x, pos.y, radius, 0.0, tau);
                if lum < 0.25 {
                    cx.set_source_rgba(1.0, 1.0, 1.0, 0.85);
                } else {
                    cx.set_source_rgba(color.r, color.g, color.b, 0.90);
                }
                cx.set_line_width(1.2);
                let _ = cx.stroke();
            }
            CursorRing::Shaper { color, .. } => {
                cx.new_path();
                cx.arc(pos.x, pos.y, radius + 0.75, 0.0, tau);
                cx.set_source_rgba(0.0, 0.0, 0.0, 0.55);
                cx.set_line_width(1.6);
                let _ = cx.stroke();

                let lum = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
                cx.new_path();
                cx.arc(pos.x, pos.y, radius, 0.0, tau);
                if lum < 0.25 {
                    cx.set_source_rgba(1.0, 1.0, 1.0, 0.85);
                } else {
                    cx.set_source_rgba(color.r, color.g, color.b, 0.90);
                }
                cx.set_line_width(1.2);
                let _ = cx.stroke();
            }
            CursorRing::Eraser { .. } => {
                cx.new_path();
                cx.arc(pos.x, pos.y, radius, 0.0, tau);
                cx.set_source_rgba(1.0, 1.0, 1.0, 0.10);
                let _ = cx.fill();

                cx.set_dash(&[4.0, 3.0], 0.0);
                cx.new_path();
                cx.arc(pos.x, pos.y, radius + 0.75, 0.0, tau);
                cx.set_source_rgba(0.0, 0.0, 0.0, 0.65);
                cx.set_line_width(1.8);
                let _ = cx.stroke();

                cx.new_path();
                cx.arc(pos.x, pos.y, radius, 0.0, tau);
                cx.set_source_rgba(1.0, 1.0, 1.0, 0.92);
                cx.set_line_width(1.2);
                let _ = cx.stroke();
                cx.set_dash(&[], 0.0);
            }
        }
    }

    pub(crate) fn is_ai_region_capture_active(&self) -> bool {
        self.imp().ai_capture.borrow().is_some()
    }

    pub(crate) fn begin_ai_region_capture(
        &self,
        on_done: impl Fn(Option<AiCapturedRegion>) + 'static,
    ) {
        if let Some(prev) = self.imp().ai_capture.replace(Some(AiCaptureState {
            start: None,
            current: None,
            on_done: Rc::new(on_done),
        })) {
            (prev.on_done)(None);
        }
        self.set_cursor_from_name(Some("crosshair"));
        self.grab_focus();
        self.queue_draw();
    }

    pub(crate) fn cancel_ai_region_capture(&self) {
        let Some(state) = self.imp().ai_capture.take() else {
            return;
        };
        let regular = self.imp().regular_cursor.borrow().clone();
        self.set_cursor(Some(&regular));
        self.queue_draw();
        (state.on_done)(None);
    }

    fn finish_ai_region_capture(&self, rect: graphene::Rect) {
        let Some(state) = self.imp().ai_capture.take() else {
            return;
        };
        let regular = self.imp().regular_cursor.borrow().clone();
        self.set_cursor(Some(&regular));
        self.queue_draw();

        if rect.width() < 8.0 || rect.height() < 8.0 {
            (state.on_done)(None);
            return;
        }
        match self.capture_surface_rect_png(rect, 2048) {
            Ok(region) => (state.on_done)(Some(region)),
            Err(err) => {
                error!("Failed to capture AI region screenshot: {err:?}");
                (state.on_done)(None);
            }
        }
    }

    /// Renders the exact local canvas appearance (paper, grid, colors, images, strokes)
    /// for `rect` in canvas surface coordinates into a PNG byte buffer.
    pub(crate) fn capture_surface_rect_png(
        &self,
        rect: graphene::Rect,
        max_px: u32,
    ) -> anyhow::Result<AiCapturedRegion> {
        let canvas_bounds = self.bounds();
        let clamped_x0 = f64::from(rect.x()).max(canvas_bounds.mins.x);
        let clamped_y0 = f64::from(rect.y()).max(canvas_bounds.mins.y);
        let clamped_x1 = f64::from(rect.x() + rect.width()).min(canvas_bounds.maxs.x);
        let clamped_y1 = f64::from(rect.y() + rect.height()).min(canvas_bounds.maxs.y);
        let w = (clamped_x1 - clamped_x0).max(1.0);
        let h = (clamped_y1 - clamped_y0).max(1.0);
        let capture_rect =
            graphene::Rect::new(clamped_x0 as f32, clamped_y0 as f32, w as f32, h as f32);

        let snap = gtk4::Snapshot::new();
        let extracted_text = {
            let engine = self.imp().engine.borrow();
            engine.draw_to_gtk_snapshot(&snap, canvas_bounds)?;
            // Extract text from any TextStrokes intersecting the captured region.
            use rnote_compose::shapes::Shapeable;
            let surface_aabb = Aabb::new_positive(
                Vector2::new(clamped_x0, clamped_y0),
                Vector2::new(clamped_x1, clamped_y1),
            );
            let doc_rect = engine.camera.transform_inv_bounds(surface_aabb);
            let mut texts = Vec::new();
            for layered in engine.extract_document_content().strokes {
                if let rnote_engine::strokes::Stroke::TextStroke(ts) = layered.stroke.as_ref()
                    && ts.bounds().intersects(&doc_rect)
                {
                    let trimmed = ts.text.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_owned());
                    }
                }
            }
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        };

        let node = snap
            .to_node()
            .ok_or_else(|| anyhow::anyhow!("Пустой узел рендера холста"))?;
        let renderer = self
            .native()
            .and_then(|n| n.renderer())
            .ok_or_else(|| anyhow::anyhow!("Рендерер GTK недоступен"))?;
        let texture = renderer.render_texture(&node, Some(&capture_rect));
        let raw_png = texture.save_to_png_bytes().to_vec();

        let (final_png, out_w, out_h) = {
            let img = image::load_from_memory_with_format(&raw_png, image::ImageFormat::Png)?;
            if img.width() > max_px || img.height() > max_px {
                let resized =
                    img.resize(max_px, max_px, image::imageops::FilterType::Lanczos3);
                let mut buf = std::io::Cursor::new(Vec::new());
                resized.write_to(&mut buf, image::ImageFormat::Png)?;
                (buf.into_inner(), resized.width(), resized.height())
            } else {
                (raw_png, img.width(), img.height())
            }
        };

        Ok(AiCapturedRegion {
            png_bytes: final_png,
            width: out_w,
            height: out_h,
            extracted_text,
        })
    }

    pub(crate) fn set_flashcard_zone(&self, zone: Option<Aabb>) {
        self.imp().flashcard_zone.set(zone);
        self.queue_draw();
    }

    pub(crate) fn flashcard_zone(&self) -> Option<Aabb> {
        self.imp().flashcard_zone.get()
    }

    /// Computes a comfortable default document-space answer zone in the visible viewport,
    /// positioned to avoid overlapping the right-centered flashcard HUD and top/bottom toolbars.
    pub(crate) fn compute_default_flashcard_zone(&self, right_reserved_px: f64) -> Option<Aabb> {
        let bounds = self.bounds();
        let w = bounds.extents().x;
        let h = bounds.extents().y;
        if w < 64.0 || h < 64.0 {
            return None;
        }

        let top_reserved = 88.0;
        let bottom_reserved = 96.0;
        let left_pad = 84.0;
        let hud_gap = 28.0;
        let avail_left_w = w - right_reserved_px - hud_gap - left_pad;

        let (x0, y0, box_w, box_h) = if avail_left_w >= 320.0 {
            let avail_h = (h - top_reserved - bottom_reserved).max(160.0);
            let bw = (avail_left_w * 0.86).clamp(300.0, 740.0).min(avail_left_w);
            let bh = (avail_h * 0.72).clamp(220.0, 480.0).min(avail_h);
            let x = left_pad + (avail_left_w - bw) * 0.5;
            let y = top_reserved + (avail_h - bh) * 0.5;
            (x, y, bw, bh)
        } else {
            let avail_w = (w - 64.0).max(160.0);
            let avail_h = (h - top_reserved - bottom_reserved).max(160.0);
            let bw = (avail_w * 0.72).clamp(240.0, 620.0).min(avail_w);
            let bh = (avail_h * 0.62).clamp(180.0, 400.0).min(avail_h);
            let x = 32.0 + (avail_w - bw) * 0.5;
            let y = top_reserved + (avail_h - bh) * 0.5;
            (x, y, bw, bh)
        };

        let surface_aabb = Aabb::new_positive(
            Vector2::new(bounds.mins.x + x0, bounds.mins.y + y0),
            Vector2::new(bounds.mins.x + x0 + box_w, bounds.mins.y + y0 + box_h),
        );
        Some(self.engine_ref().camera.transform_inv_bounds(surface_aabb))
    }

    /// Computes a spacious document-space answer zone centered in the current viewport.
    pub(crate) fn compute_centered_flashcard_zone(&self) -> Option<Aabb> {
        let bounds = self.bounds();
        let w = bounds.extents().x;
        let h = bounds.extents().y;
        if w < 64.0 || h < 64.0 {
            return None;
        }
        let bw = (w * 0.62).clamp(280.0, 740.0).min((w - 48.0).max(64.0));
        let bh = (h * 0.54).clamp(200.0, 480.0).min((h - 140.0).max(64.0));
        let cx = bounds.mins.x + w * 0.5;
        let cy = bounds.mins.y + h * 0.5;
        let surface_aabb = Aabb::new_positive(
            Vector2::new(cx - bw * 0.5, cy - bh * 0.5),
            Vector2::new(cx + bw * 0.5, cy + bh * 0.5),
        );
        Some(self.engine_ref().camera.transform_inv_bounds(surface_aabb))
    }

    pub(crate) fn flashcard_zone_stroke_keys(
        &self,
        zone: Aabb,
    ) -> Vec<rnote_engine::store::StrokeKey> {
        self.engine_ref().stroke_keys_intersecting_bounds(zone)
    }

    /// Captures the exact WYSIWYG canvas rendering of a document-space rectangle
    /// (excluding the dashed flashcard zone overlay).
    pub(crate) fn capture_doc_rect_png(
        &self,
        doc_rect: Aabb,
        max_px: u32,
    ) -> anyhow::Result<AiCapturedRegion> {
        let surface_aabb = self.engine_ref().camera.transform_bounds(doc_rect);
        let canvas_bounds = self.bounds();
        let vis_x0 = surface_aabb.mins.x.max(canvas_bounds.mins.x);
        let vis_y0 = surface_aabb.mins.y.max(canvas_bounds.mins.y);
        let vis_x1 = surface_aabb.maxs.x.min(canvas_bounds.maxs.x);
        let vis_y1 = surface_aabb.maxs.y.min(canvas_bounds.maxs.y);
        if vis_x1 - vis_x0 < 16.0 || vis_y1 - vis_y0 < 16.0 {
            return Err(anyhow::anyhow!(
                "Поле ответа вне экрана — вернитесь к нему или нажмите «Поле сюда»."
            ));
        }
        self.capture_surface_rect_png(graphene::Rect::from_p2d_aabb(surface_aabb), max_px)
    }

    fn draw_flashcard_zone_overlay(&self, snapshot: &gtk4::Snapshot, clip_bounds: Aabb) {
        let Some(doc_zone) = self.imp().flashcard_zone.get() else {
            return;
        };
        let surface_zone = self.engine_ref().camera.transform_bounds(doc_zone);
        if !surface_zone.intersects(&clip_bounds) {
            return;
        }
        let x = surface_zone.mins.x;
        let y = surface_zone.mins.y;
        let w = surface_zone.extents().x;
        let h = surface_zone.extents().y;
        if w < 6.0 || h < 6.0 {
            return;
        }

        let accent = adw::StyleManager::default().accent_color_rgba();
        let ar = f64::from(accent.red());
        let ag = f64::from(accent.green());
        let ab = f64::from(accent.blue());
        let clip_rect = graphene::Rect::from_p2d_aabb(clip_bounds);
        let cx = snapshot.append_cairo(&clip_rect);

        let r = 12.0_f64.min(w * 0.25).min(h * 0.25);
        let tau = std::f64::consts::TAU;
        let trace_rounded = |cx: &cairo::Context, rx: f64, ry: f64, rw: f64, rh: f64, rr: f64| {
            cx.new_path();
            cx.arc(rx + rr, ry + rr, rr, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
            cx.arc(rx + rw - rr, ry + rr, rr, 1.5 * std::f64::consts::PI, tau);
            cx.arc(rx + rw - rr, ry + rh - rr, rr, 0.0, 0.5 * std::f64::consts::PI);
            cx.arc(rx + rr, ry + rh - rr, rr, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
            cx.close_path();
        };

        // Subtle translucent tint so paper and grid stay clear.
        trace_rounded(&cx, x, y, w, h, r);
        cx.set_source_rgba(ar, ag, ab, 0.035);
        let _ = cx.fill();

        // Soft contrast halo under dashed accent border so it reads on both dark and light paper.
        cx.set_dash(&[8.0, 6.0], 0.0);
        trace_rounded(&cx, x, y, w, h, r);
        cx.set_source_rgba(1.0, 1.0, 1.0, 0.32);
        cx.set_line_width(3.0);
        let _ = cx.stroke();

        trace_rounded(&cx, x, y, w, h, r);
        cx.set_source_rgba(ar, ag, ab, 0.85);
        cx.set_line_width(1.8);
        let _ = cx.stroke();
        cx.set_dash(&[], 0.0);

        // Compact corner badge labeling the answer zone.
        if w >= 120.0 && h >= 44.0 {
            let label = "Поле ответа — пишите от руки";
            cx.set_font_size(11.5);
            if let Ok(ext) = cx.text_extents(label) {
                let bw = ext.width() + 16.0;
                let bh = ext.height() + 10.0;
                if bw + 16.0 <= w {
                    let bx = x + 12.0;
                    let by = (y - bh * 0.5).max(clip_bounds.mins.y + 4.0);
                    let br = (bh * 0.5).min(8.0);
                    trace_rounded(&cx, bx, by, bw, bh, br);
                    cx.set_source_rgba(ar, ag, ab, 0.92);
                    let _ = cx.fill();

                    cx.set_source_rgba(1.0, 1.0, 1.0, 0.98);
                    cx.move_to(bx + 8.0, by + bh - 5.5);
                    let _ = cx.show_text(label);
                }
            }
        }
    }

    fn draw_ai_capture_overlay(&self, snapshot: &gtk4::Snapshot, clip_bounds: Aabb) {
        let guard = self.imp().ai_capture.borrow();
        let Some(state) = guard.as_ref() else {
            return;
        };
        let accent = adw::StyleManager::default().accent_color_rgba();
        let ar = f64::from(accent.red());
        let ag = f64::from(accent.green());
        let ab = f64::from(accent.blue());
        let clip_rect = graphene::Rect::from_p2d_aabb(clip_bounds);
        let cx = snapshot.append_cairo(&clip_rect);

        if let (Some(start), Some(curr)) = (state.start, state.current) {
            let x = start.x.min(curr.x);
            let y = start.y.min(curr.y);
            let w = (curr.x - start.x).abs();
            let h = (curr.y - start.y).abs();

            // Dim outside the dragged region using even-odd fill rule.
            cx.new_path();
            cx.rectangle(
                clip_bounds.mins.x,
                clip_bounds.mins.y,
                clip_bounds.extents().x,
                clip_bounds.extents().y,
            );
            cx.rectangle(x, y, w, h);
            cx.set_fill_rule(cairo::FillRule::EvenOdd);
            cx.set_source_rgba(0.0, 0.0, 0.0, 0.24);
            let _ = cx.fill();

            if w >= 1.0 && h >= 1.0 {
                // Semi-transparent accent fill inside the region.
                cx.new_path();
                cx.rectangle(x, y, w, h);
                cx.set_source_rgba(ar, ag, ab, 0.16);
                let _ = cx.fill();

                // Subtle contrast halo under dashed accent border for any background.
                cx.set_dash(&[6.0, 4.0], 0.0);
                cx.new_path();
                cx.rectangle(x, y, w, h);
                cx.set_source_rgba(1.0, 1.0, 1.0, 0.65);
                cx.set_line_width(3.2);
                let _ = cx.stroke();

                cx.new_path();
                cx.rectangle(x, y, w, h);
                cx.set_source_rgba(ar, ag, ab, 0.96);
                cx.set_line_width(2.0);
                let _ = cx.stroke();
                cx.set_dash(&[], 0.0);

                // Compact dimension badge below bottom-right corner.
                let label = format!("{} × {} px", w.round() as i32, h.round() as i32);
                cx.set_font_size(11.0);
                if let Ok(ext) = cx.text_extents(&label) {
                    let bw = ext.width() + 12.0;
                    let bh = ext.height() + 8.0;
                    let bx = (x + w - bw).max(clip_bounds.mins.x + 6.0);
                    let mut by = y + h + 6.0;
                    if by + bh > clip_bounds.maxs.y - 6.0 {
                        by = (y - bh - 6.0).max(clip_bounds.mins.y + 6.0);
                    }
                    let r = 5.0;
                    let tau = std::f64::consts::TAU;
                    cx.new_path();
                    cx.arc(bx + r, by + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
                    cx.arc(bx + bw - r, by + r, r, 1.5 * std::f64::consts::PI, tau);
                    cx.arc(bx + bw - r, by + bh - r, r, 0.0, 0.5 * std::f64::consts::PI);
                    cx.arc(bx + r, by + bh - r, r, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
                    cx.close_path();
                    cx.set_source_rgba(ar, ag, ab, 0.92);
                    let _ = cx.fill();

                    cx.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                    cx.move_to(bx + 6.0, by + bh - 5.0);
                    let _ = cx.show_text(&label);
                }
            }
        } else {
            // Subtle veil + hint while awaiting first drag.
            cx.new_path();
            cx.rectangle(
                clip_bounds.mins.x,
                clip_bounds.mins.y,
                clip_bounds.extents().x,
                clip_bounds.extents().y,
            );
            cx.set_source_rgba(ar, ag, ab, 0.05);
            let _ = cx.fill();
        }
    }

    /// The document folder path for display. To get the actual path, use output-file
    ///
    /// When there is no output-file, falls back to the "Draft" string
    pub(crate) fn doc_folderpath_display(&self) -> String {
        self.output_file()
            .map(|f| {
                f.parent()
                    .and_then(|p| Some(p.path()?.display().to_string()))
                    .unwrap_or_else(|| gettext("- invalid folder path -"))
            })
            .unwrap_or_else(|| OUTPUT_FILE_NEW_SUBTITLE.to_string())
    }

    /// The name of the file that should be used when the document is saved as draft.
    pub(crate) fn draft_file_name(&self) -> String {
        let imp = self.imp();
        format!(
            "{}-draft-{}.rnote",
            imp.timestamp.format("%Y-%m-%dT%H_%M_%S"),
            imp.id
        )
    }

    pub(crate) fn clear_output_file_watcher(&self) {
        if let Some(handle) = self.imp().output_file_watcher_task.take() {
            handle.abort();
        }
    }

    pub(crate) fn dismiss_output_file_modified_toast(&self) {
        if let Some(output_file_modified_toast) =
            self.imp().output_file_modified_toast_singleton.upgrade()
        {
            output_file_modified_toast.dismiss();
        }
    }

    pub(crate) fn create_output_file_watcher(&self, file: &gio::File, appwindow: &RnAppWindow) {
        let dispatch_toast_reload_modified_file = |appwindow: &RnAppWindow, canvas: &RnCanvas| {
            canvas.set_unsaved_changes(true);

            appwindow.overlays().dispatch_toast_w_button_singleton(
                &gettext("Opened file was modified on disk"),
                &gettext("Reload"),
                clone!(
                    #[weak]
                    canvas,
                    #[weak]
                    appwindow,
                    move |_reload_toast| {
                        glib::spawn_future_local(clone!(
                            #[weak]
                            appwindow,
                            async move {
                                appwindow.overlays().progressbar_start_pulsing();

                                if let Err(e) = canvas.reload_from_disk().await {
                                    error!("Failed to reload current output file, Err: {e:?}");
                                    appwindow.overlays().dispatch_toast_error(&gettext(
                                        "Reloading .rnote file from disk failed",
                                    ));
                                    appwindow.overlays().progressbar_abort();
                                } else {
                                    appwindow.overlays().progressbar_finish();
                                    canvas.emit_invalidate_thumbnail();
                                }
                            }
                        ));
                    }
                ),
                None,
                &canvas.imp().output_file_modified_toast_singleton,
            );
        };

        let event_handler = move |appwindow: &RnAppWindow,
                                  canvas: &RnCanvas,
                                  event: notify_debouncer_full::DebouncedEvent,
                                  file_path: &Path| {
            debug!(?event, expect_write=?canvas.output_file_expect_write(), msg="output file parent directory watcher event received");

            match event.kind {
                EventKind::Create(_create_kind) => {}
                EventKind::Modify(ModifyKind::Data(_data_change)) => {
                    let Some(event_path) = event.paths.first() else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, event_path).unwrap_or(false) {
                        return;
                    }
                    if canvas.output_file_expect_write() {
                        // While writing is in progress, multiple modify events might occur.
                        return;
                    }
                    dispatch_toast_reload_modified_file(appwindow, canvas);
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                    let (Some(from_path), Some(to_path)) =
                        (event.paths.first(), event.paths.get(1))
                    else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, from_path).unwrap_or(false) {
                        return;
                    }
                    // Only when the new path is known we can update the output file
                    canvas.set_output_file(Some(gio::File::for_path(to_path)));
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                    let Some(event_path) = event.paths.first() else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, event_path).unwrap_or(false) {
                        return;
                    }
                    dispatch_toast_reload_modified_file(appwindow, canvas);
                }
                EventKind::Modify(ModifyKind::Name(_)) => {
                    let Some(event_path) = event.paths.first() else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, event_path).unwrap_or(false) {
                        return;
                    }
                    if canvas.output_file_expect_write() {
                        // On macOS, atomic file saving sometimes leads to receiving two `Modify(Name(Any))` events instead
                        // of one `Modify(Name(From))` event followed by a `Modify(Name(To))` event. Thus, the debouncer
                        // cannot correctly interpret these as part of an atomic save and will cause issues (too long to
                        // explain here in detail unfortunately). See https://github.com/flxzt/rnote/pull/1678 for more info.
                        return;
                    }
                    canvas.set_unsaved_changes(true);
                    canvas.set_output_file(None);
                    appwindow.overlays().dispatch_toast_text(
                        &gettext("Opened file was renamed or moved."),
                        crate::overlays::TEXT_TOAST_TIMEOUT_DEFAULT,
                    );
                }
                EventKind::Remove(_remove_kind) => {
                    let Some(event_path) = event.paths.first() else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, event_path).unwrap_or(false) {
                        return;
                    }
                    if canvas.output_file_expect_write() {
                        // Atomic save operations replace the file by temporarily removing or overwriting
                        // the original file's data/metadata, generating a Remove event. We should ignore these.
                        return;
                    }
                    canvas.set_unsaved_changes(true);
                    canvas.set_output_file(None);
                    appwindow.overlays().dispatch_toast_text(
                        &gettext("Opened file was removed."),
                        crate::overlays::TEXT_TOAST_TIMEOUT_DEFAULT,
                    );
                }
                EventKind::Access(AccessKind::Close(AccessMode::Write)) => {
                    let Some(event_path) = event.paths.first() else {
                        return;
                    };
                    if !crate::utils::paths_abs_eq(file_path, event_path).unwrap_or(false) {
                        return;
                    }
                    if canvas.output_file_expect_write() {
                        // Own file writing has finished
                        canvas.set_output_file_expect_write(false);
                    }
                }
                _ => {}
            }
        };

        let new_watcher_task = glib::spawn_future_local(glib::clone!(
            #[strong]
            file,
            #[weak(rename_to=canvas)]
            self,
            #[weak]
            appwindow,
            async move {
                let (tx, mut rx) = futures::channel::mpsc::unbounded();
                let Some(file_path) = file.path() else {
                    warn!("Can't create watcher for file that has no path");
                    return;
                };
                let Some(parent_path) = file_path.parent() else {
                    warn!("Can't create watcher for file that has no parent directory");
                    return;
                };

                let mut debouncer = match notify_debouncer_full::new_debouncer(
                    Duration::from_millis(1000),
                    None,
                    move |res| {
                        if let Err(e) = tx.unbounded_send(res) {
                            error!(
                                "File watcher reported change, but failed to send it through channel. Err: {e:?}"
                            );
                        }
                    },
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        error!("Failed to create file watcher, Err: {e:?}");
                        return;
                    }
                };
                if let Err(e) = debouncer.watch(parent_path, notify::RecursiveMode::NonRecursive) {
                    error!(
                        "Failed to start watching directory '{}', Err: {e:?}",
                        parent_path.display()
                    );
                }
                debug!(
                    "Started watching directory '{}', targetting the file '{:?}'",
                    parent_path.display(),
                    file_path.file_name().map(|f| f.display())
                );
                while let Some(res) = rx.next().await {
                    match res {
                        Ok(events) => {
                            for event in events {
                                event_handler(&appwindow, &canvas, event, &file_path);
                            }
                        }
                        Err(e) => error!("File watcher sent error message, Err: {e:?}"),
                    }
                }
            }
        ));

        if let Some(old_watcher_task) = self
            .imp()
            .output_file_watcher_task
            .borrow_mut()
            .replace(new_watcher_task)
        {
            old_watcher_task.abort();
        }
    }

    /// Replaces and installs a new file monitor when there is an output file present
    fn reinstall_output_file_watcher(&self, appwindow: &RnAppWindow) {
        if let Some(output_file) = self.output_file() {
            self.create_output_file_watcher(&output_file, appwindow);
        } else {
            self.clear_output_file_watcher();
        }
    }

    /// Initializes for the given appwindow. Usually `init()` is only called once, but since this widget can be moved between appwindows through tabs,
    /// this function also disconnects and replaces all existing old connections
    pub(crate) fn init_reconnect(&self, appwindow: &RnAppWindow) {
        // initialize file watcher, needed when the tab is moved to another window and is re-initializing
        self.reinstall_output_file_watcher(appwindow);

        let appwindow_output_file = self.connect_notify_local(
            Some("output-file"),
            clone!(
                #[weak]
                appwindow,
                move |canvas, _pspec| {
                    if let Some(output_file) = canvas.output_file() {
                        canvas.create_output_file_watcher(&output_file, &appwindow);
                    } else {
                        canvas.clear_output_file_watcher();
                        canvas.dismiss_output_file_modified_toast();
                    }
                    appwindow.refresh_titles(canvas);
                }
            ),
        );

        // set scale factor initially
        let _ = self
            .engine_mut()
            .set_scale_factor(self.scale_factor() as f64);
        // and connect
        let appwindow_scalefactor =
            self.connect_notify_local(Some("scale-factor"), move |canvas, _pspec| {
                let widget_flags = canvas
                    .engine_mut()
                    .set_scale_factor(canvas.scale_factor() as f64);
                canvas.emit_handle_widget_flags(widget_flags);
            });

        // Reset
        let appwindow_save_in_progress = self.connect_notify_local(
            Some("save-in-progress"),
            clone!(
                #[weak]
                appwindow,
                move |canvas, _| {
                    if canvas.save_in_progress() {
                        appwindow.set_save_in_progress(true);
                    } else if !appwindow.tabs_any_saves_in_progress() {
                        appwindow.set_save_in_progress(false);
                    }
                }
            ),
        );

        // Update titles when there are changes
        let appwindow_unsaved_changes = self.connect_notify_local(
            Some("unsaved-changes"),
            clone!(
                #[weak]
                appwindow,
                move |canvas, _| {
                    appwindow.refresh_titles(canvas);
                }
            ),
        );

        // one per-appwindow property for touch-drawing
        let appwindow_touch_drawing = appwindow
            .bind_property("touch-drawing", self, "touch-drawing")
            .sync_create()
            .build();

        // bind cursors
        let appwindow_regular_cursor = appwindow
            .sidebar()
            .settings_panel()
            .general_regular_cursor_picker()
            .bind_property("picked", self, "regular-cursor")
            .transform_to(|_, v: Option<String>| v)
            .sync_create()
            .build();

        let appwindow_drawing_cursor = appwindow
            .sidebar()
            .settings_panel()
            .general_drawing_cursor_picker()
            .bind_property("picked", self, "drawing-cursor")
            .transform_to(|_, v: Option<String>| v)
            .sync_create()
            .build();

        // bind show-drawing-cursor
        let appwindow_show_drawing_cursor = appwindow
            .sidebar()
            .settings_panel()
            .general_show_drawing_cursor_row()
            .bind_property("active", self, "show-drawing-cursor")
            .sync_create()
            .build();

        // Drop Target
        let appwindow_drop_target = self.imp().drop_target.connect_drop(clone!(
            #[weak(rename_to=canvas)]
            self,
            #[weak]
            appwindow,
            #[upgrade_or]
            false,
            move |_, value, x, y| {
                let pos = canvas
                    .engine_ref()
                    .camera
                    .transform()
                    .inverse()
                    .transform_point2(Vector2::new(x, y));
                let mut accept_drop = false;

                if value.is::<gio::File>() {
                    // In some scenarios, get() can fail with `UnexpectedNone` even though is() returned true, e.g. when dealing with trashed files.
                    match value.get::<gio::File>() {
                        Ok(file) => {
                            glib::spawn_future_local(clone!(
                                #[weak]
                                appwindow,
                                async move {
                                    appwindow.open_file_w_dialogs(file, Some(pos), true).await;
                                }
                            ));
                            accept_drop = true;
                        }
                        Err(e) => {
                            error!("Failed to get dropped in file, Err: {e:?}");
                            appwindow
                                .overlays()
                                .dispatch_toast_error(&gettext("Inserting file failed"));
                        }
                    };
                } else if value.is::<String>() {
                    match canvas.load_in_text(value.get::<String>().unwrap(), Some(pos)) {
                        Ok(_) => {
                            accept_drop = true;
                        }
                        Err(e) => {
                            error!("Failed to insert dropped in text, Err: {e:?}");
                            appwindow
                                .overlays()
                                .dispatch_toast_error(&gettext("Inserting text failed"));
                        }
                    };
                }

                accept_drop
            }
        ));

        // handle widget flags
        let appwindow_handle_widget_flags = self.connect_local(
            "handle-widget-flags",
            false,
            clone!(
                #[weak(rename_to=canvas)]
                self,
                #[weak]
                appwindow,
                #[upgrade_or]
                None,
                move |args| {
                    // first argument is the widget, second is widget flags
                    let widget_flags = args[1].get::<WidgetFlagsBoxed>().unwrap().inner();

                    appwindow.handle_widget_flags(widget_flags, &canvas);
                    None
                }
            ),
        );

        // Replace connections
        let mut connections = self.imp().connections.borrow_mut();
        if let Some(old) = connections
            .appwindow_output_file
            .replace(appwindow_output_file)
        {
            self.disconnect(old);
        }
        if let Some(old) = connections
            .appwindow_scalefactor
            .replace(appwindow_scalefactor)
        {
            self.disconnect(old);
        }
        if let Some(old) = connections
            .appwindow_save_in_progress
            .replace(appwindow_save_in_progress)
        {
            self.disconnect(old);
        }
        if let Some(old) = connections
            .appwindow_unsaved_changes
            .replace(appwindow_unsaved_changes)
        {
            self.disconnect(old);
        }
        if let Some(old) = connections
            .appwindow_touch_drawing
            .replace(appwindow_touch_drawing)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .appwindow_show_drawing_cursor
            .replace(appwindow_show_drawing_cursor)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .appwindow_regular_cursor
            .replace(appwindow_regular_cursor)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .appwindow_drawing_cursor
            .replace(appwindow_drawing_cursor)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .appwindow_drop_target
            .replace(appwindow_drop_target)
        {
            self.imp().drop_target.disconnect(old);
        }
        if let Some(old) = connections
            .appwindow_handle_widget_flags
            .replace(appwindow_handle_widget_flags)
        {
            self.disconnect(old);
        }

        let widget_flags = self
            .engine_mut()
            .install_config(appwindow.engine_config(), env::pkg_data_dir().ok());
        appwindow.handle_widget_flags(widget_flags, self);
    }

    /// Disconnect all connections with references to external objects
    /// to prepare moving the widget to another appwindow or closing it,
    /// when it is inside a tab page.
    pub(crate) fn disconnect_connections(&self) {
        self.clear_output_file_watcher();

        let mut connections = self.imp().connections.borrow_mut();
        if let Some(old) = connections.appwindow_output_file.take() {
            self.disconnect(old);
        }
        if let Some(old) = connections.appwindow_scalefactor.take() {
            self.disconnect(old);
        }
        if let Some(old) = connections.appwindow_save_in_progress.take() {
            self.disconnect(old);
        }
        if let Some(old) = connections.appwindow_unsaved_changes.take() {
            self.disconnect(old);
        }
        if let Some(old) = connections.appwindow_touch_drawing.take() {
            old.unbind();
        }
        if let Some(old) = connections.appwindow_show_drawing_cursor.take() {
            old.unbind();
        }
        if let Some(old) = connections.appwindow_regular_cursor.take() {
            old.unbind();
        }
        if let Some(old) = connections.appwindow_drawing_cursor.take() {
            old.unbind();
        }
        if let Some(old) = connections.appwindow_drop_target.take() {
            self.imp().drop_target.disconnect(old);
        }
        if let Some(old) = connections.appwindow_handle_widget_flags.take() {
            self.disconnect(old);
        }

        // tab page connections
        if let Some(old) = connections.tab_page_output_file.take() {
            old.unbind();
        }
        if let Some(old) = connections.tab_page_unsaved_changes.take() {
            old.unbind();
        }
        if let Some(old) = connections.tab_page_invalidate_thumbnail.take() {
            self.disconnect(old);
        }
    }

    /// When the widget is the child of a tab page, we want to connect their titles, icons, ..
    ///
    /// disconnects existing connections to old tab pages.
    pub(crate) fn connect_to_tab_page(&self, page: &adw::TabPage) {
        // update the tab title whenever the canvas output file changes
        let tab_page_output_file = self
            .bind_property("output-file", page, "title")
            .sync_create()
            .transform_to(|b, _output_file: Option<gio::File>| {
                Some(
                    b.source()?
                        .downcast::<RnCanvas>()
                        .unwrap()
                        .doc_title_display(),
                )
            })
            .build();

        // display unsaved changes as icon
        let tab_page_unsaved_changes = self
            .bind_property("unsaved-changes", page, "icon")
            .transform_to(|_, from: bool| {
                Some(from.then_some(gio::ThemedIcon::new("dot-symbolic")))
            })
            .sync_create()
            .build();

        // handle invalidating cached thumbnail in the tabs overview panel
        let tab_page_invalidate_thumbnail = self.connect_local(
            "invalidate-thumbnail",
            false,
            clone!(
                #[weak]
                page,
                #[upgrade_or]
                None,
                move |_| {
                    page.invalidate_thumbnail();
                    None
                }
            ),
        );

        let mut connections = self.imp().connections.borrow_mut();
        if let Some(old) = connections
            .tab_page_output_file
            .replace(tab_page_output_file)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .tab_page_unsaved_changes
            .replace(tab_page_unsaved_changes)
        {
            old.unbind();
        }
        if let Some(old) = connections
            .tab_page_invalidate_thumbnail
            .replace(tab_page_invalidate_thumbnail)
        {
            self.disconnect(old);
        }
    }

    pub(crate) fn bounds(&self) -> Aabb {
        Aabb::new_positive(
            Vector2::ZERO,
            Vector2::new(self.width() as f64, self.height() as f64),
        )
    }
}
