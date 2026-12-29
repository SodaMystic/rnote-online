mod anki_html;
mod grading;
mod import;

pub(crate) use grading::Flashcard;

use super::panel::render_markdown_into;
use crate::{RnAppWindow, RnCanvas, localsettings};
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gio, glib, glib::clone};
use p2d::bounding_volume::Aabb;
use rnote_engine::store::StrokeKey;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const HUD_WIDTH_PX: i32 = 376;
const ANSWER_CAPTURE_MAX_PX: u32 = 1600;

pub(crate) fn setup_action(window: &RnAppWindow) {
    let action = gio::SimpleAction::new("flashcards", None);
    action.connect_activate(clone!(
        #[weak]
        window,
        move |_, _| toggle_hud(&window)
    ));
    window.add_action(&action);
}

fn toggle_hud(window: &RnAppWindow) {
    if let Some(existing) = window.imp().flashcard_hud.borrow().as_ref().cloned() {
        if existing.is_open() {
            existing.close();
        } else {
            existing.open();
        }
        return;
    }

    let hud = FlashcardHud::new(window);
    window
        .overlays()
        .toolbar_overlay()
        .add_overlay(&hud.root);
    window
        .imp()
        .flashcard_hud
        .replace(Some(hud.clone()));
    hud.open();
}

pub(crate) struct FlashcardHud {
    window: glib::WeakRef<RnAppWindow>,
    root: gtk4::Box,
    body_revealer: gtk4::Revealer,
    collapse_btn: gtk4::Button,
    title_label: gtk4::Label,
    add_btn: gtk4::Button,
    import_btn: gtk4::Button,
    delete_btn: gtk4::Button,

    question_card: gtk4::Box,
    question_box: gtk4::Box,
    zone_controls: gtk4::Box,
    auto_clear_check: gtk4::CheckButton,
    text_toggle_btn: gtk4::ToggleButton,
    text_answer_revealer: gtk4::Revealer,
    typed_answer: gtk4::TextView,

    action_row: gtk4::Box,
    reveal_btn: gtk4::Button,
    check_btn: gtk4::Button,
    next_btn: gtk4::Button,

    status_label: gtk4::Label,
    result_box: gtk4::Box,
    score_label: gtk4::Label,
    feedback_box: gtk4::Box,
    reference_box: gtk4::Box,

    cards: RefCell<Vec<Flashcard>>,
    index: Cell<usize>,
    open: Cell<bool>,
    collapsed: Cell<bool>,
    latex_font_size: Cell<u32>,
    pending: RefCell<Option<Arc<AtomicBool>>>,
    zone_canvas: RefCell<Option<glib::WeakRef<RnCanvas>>>,
    baseline_keys: RefCell<HashSet<StrokeKey>>,
}

impl fmt::Debug for FlashcardHud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlashcardHud")
            .field("open", &self.open.get())
            .field("index", &self.index.get())
            .field("cards_len", &self.cards.borrow().len())
            .finish()
    }
}

impl FlashcardHud {
    fn new(window: &RnAppWindow) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(0)
            .halign(gtk4::Align::End)
            .valign(gtk4::Align::Center)
            .hexpand(false)
            .vexpand(false)
            .margin_top(72)
            .margin_bottom(72)
            .margin_start(18)
            .margin_end(18)
            .width_request(HUD_WIDTH_PX)
            .visible(false)
            .css_classes(["flashcard-hud"])
            .build();

        // Header bar
        let header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(4)
            .css_classes(["flashcard-hud-header"])
            .build();

        let header_icon = gtk4::Image::builder()
            .icon_name("view-paged-symbolic")
            .css_classes(["dim-label"])
            .build();

        let title_label = gtk4::Label::builder()
            .label("Карточки")
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build();

        let add_btn = icon_button("list-add-symbolic", "Добавить карточку");
        let import_btn = icon_button("document-open-symbolic", "Импорт из Anki / Obsidian");
        let delete_btn = icon_button("user-trash-symbolic", "Удалить текущую карточку");
        let collapse_btn = icon_button("pan-up-symbolic", "Свернуть / развернуть");
        let close_btn = icon_button("window-close-symbolic", "Закрыть карточки");

        header.append(&header_icon);
        header.append(&title_label);
        header.append(&add_btn);
        header.append(&import_btn);
        header.append(&delete_btn);
        header.append(&collapse_btn);
        header.append(&close_btn);
        root.append(&header);

        // Collapsible body
        let body_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(10)
            .margin_top(10)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();

        let question_card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .css_classes(["flashcard-question-card"])
            .build();
        let question_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        question_card.append(&question_box);
        body_inner.append(&question_card);

        // On-canvas answer zone controls
        let zone_controls = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .build();

        let zone_btn_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .build();

        let move_zone_btn = gtk4::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("find-location-symbolic")
                    .label("Поле сюда")
                    .build(),
            )
            .tooltip_text("Перенести поле для рукописного ответа в центр экрана")
            .css_classes(["flat", "flashcard-mini-btn"])
            .build();
        let clear_zone_btn = gtk4::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("edit-clear-symbolic")
                    .label("Очистить")
                    .build(),
            )
            .tooltip_text("Очистить штрихи в поле ответа (можно отменить Ctrl+Z)")
            .css_classes(["flat", "flashcard-mini-btn"])
            .build();
        let text_toggle_btn = gtk4::ToggleButton::builder()
            .icon_name("insert-text-symbolic")
            .tooltip_text("Показать текстовое поле для ответа с клавиатуры")
            .css_classes(["flat", "flashcard-mini-btn"])
            .build();

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        zone_btn_row.append(&move_zone_btn);
        zone_btn_row.append(&clear_zone_btn);
        zone_btn_row.append(&spacer);
        zone_btn_row.append(&text_toggle_btn);

        let auto_clear_check = gtk4::CheckButton::builder()
            .label("Очищать поле при переходе")
            .active(true)
            .css_classes(["caption", "dim-label"])
            .build();

        let (text_field_box, typed_answer) = compact_text_field("Дополнительный текстовый ответ", 68);
        let text_answer_revealer = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::SlideDown)
            .reveal_child(false)
            .child(&text_field_box)
            .build();

        zone_controls.append(&zone_btn_row);
        zone_controls.append(&auto_clear_check);
        zone_controls.append(&text_answer_revealer);
        body_inner.append(&zone_controls);

        // Action row
        let action_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .build();

        let reveal_btn = gtk4::Button::builder()
            .label("Эталон")
            .tooltip_text("Показать эталонный ответ без проверки ИИ")
            .build();
        let check_btn = gtk4::Button::builder()
            .label("Проверить ИИ")
            .tooltip_text("Отправить снимок поля ответа модели ИИ для оценки")
            .css_classes(["suggested-action"])
            .hexpand(true)
            .build();
        let next_btn = gtk4::Button::builder()
            .label("Пропустить")
            .build();

        action_row.append(&reveal_btn);
        action_row.append(&check_btn);
        action_row.append(&next_btn);
        body_inner.append(&action_row);

        let status_label = text_label();
        status_label.add_css_class("caption");
        status_label.add_css_class("dim-label");
        status_label.set_visible(false);
        body_inner.append(&status_label);

        // Result box
        let result_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .visible(false)
            .css_classes(["flashcard-result-box"])
            .build();

        let score_label = gtk4::Label::builder()
            .halign(gtk4::Align::Start)
            .css_classes(["flashcard-score"])
            .build();

        let feedback_box = gtk4::Box::new(gtk4::Orientation::Vertical, 4);

        let reference_heading = text_label();
        reference_heading.set_label("Эталонный ответ");
        reference_heading.add_css_class("caption-heading");
        reference_heading.add_css_class("dim-label");

        let reference_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);

        result_box.append(&score_label);
        result_box.append(&feedback_box);
        result_box.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        result_box.append(&reference_heading);
        result_box.append(&reference_box);
        body_inner.append(&result_box);

        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(480)
            .child(&body_inner)
            .build();

        let body_revealer = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::SlideDown)
            .reveal_child(true)
            .child(&scroller)
            .build();
        root.append(&body_revealer);

        let hud = Rc::new(Self {
            window: window.downgrade(),
            root,
            body_revealer,
            collapse_btn,
            title_label,
            add_btn,
            import_btn,
            delete_btn,
            question_card,
            question_box,
            zone_controls,
            auto_clear_check,
            text_toggle_btn,
            text_answer_revealer,
            typed_answer,
            action_row,
            reveal_btn,
            check_btn,
            next_btn,
            status_label,
            result_box,
            score_label,
            feedback_box,
            reference_box,
            cards: RefCell::new(Vec::new()),
            index: Cell::new(0),
            open: Cell::new(false),
            collapsed: Cell::new(false),
            latex_font_size: Cell::new(localsettings::load_ai_font_sizes().1),
            pending: RefCell::new(None),
            zone_canvas: RefCell::new(None),
            baseline_keys: RefCell::new(HashSet::new()),
        });

        // Wire signals
        hud.collapse_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.toggle_collapsed()
        ));
        close_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.close()
        ));
        hud.add_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.open_add_dialog()
        ));
        hud.import_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.open_import_dialog()
        ));
        hud.delete_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.delete_current_card()
        ));
        move_zone_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.reposition_zone_centered()
        ));
        clear_zone_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.clear_answer_zone(false)
        ));
        hud.text_toggle_btn.connect_toggled(clone!(
            #[weak]
            hud,
            move |btn| {
                let active = btn.is_active();
                hud.text_answer_revealer.set_reveal_child(active);
                if active {
                    hud.typed_answer.grab_focus();
                } else {
                    hud.focus_active_canvas();
                }
            }
        ));
        hud.reveal_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.reveal_reference()
        ));
        hud.check_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.check_answer()
        ));
        hud.next_btn.connect_clicked(clone!(
            #[weak]
            hud,
            move |_| hud.advance()
        ));

        // Keep the right-centered HUD clear of any right-side drawers or floating toolbars.
        let schedule_offset_update = |hud: &Rc<FlashcardHud>| {
            hud.update_right_offset();
            let weak = Rc::downgrade(hud);
            glib::idle_add_local_once(move || {
                if let Some(hud) = weak.upgrade() {
                    hud.update_right_offset();
                }
            });
        };

        let ai_split = window.ai_split_view();
        ai_split.connect_show_sidebar_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));
        ai_split.connect_collapsed_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));

        let main_split = window.split_view();
        main_split.connect_show_sidebar_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));
        main_split.connect_collapsed_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));
        main_split.connect_sidebar_position_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));

        let pen_sidebar_box = window.overlays().sidebar_box();
        pen_sidebar_box.connect_visible_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));
        pen_sidebar_box.connect_halign_notify(clone!(
            #[weak]
            hud,
            move |_| schedule_offset_update(&hud)
        ));

        window.connect_notify_local(
            Some("righthanded"),
            clone!(
                #[weak]
                hud,
                move |_, _| schedule_offset_update(&hud)
            ),
        );

        hud
    }

    fn update_right_offset(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        const BASE_MARGIN_END: i32 = 18;
        let mut extra_end: i32 = 0;

        // Floating pen-settings toolbar inside RnOverlays sits at right-center in left-handed mode.
        let pen_sidebar_box = window.overlays().sidebar_box();
        if pen_sidebar_box.is_visible() && pen_sidebar_box.halign() == gtk4::Align::End {
            let box_w = pen_sidebar_box.width();
            let effective_w = if box_w > 0 {
                box_w
            } else {
                pen_sidebar_box.preferred_size().1.width().max(56)
            };
            extra_end += effective_w + pen_sidebar_box.margin_end() + 12;
        }

        // When AdwOverlaySplitView is NOT collapsed, it shrinks RnOverlays automatically,
        // so our `halign: End` HUD moves smoothly with the drawer. When collapsed, the drawer
        // overlays RnOverlays, so we shift `margin_end` by the drawer's overlaid width.
        let ai_split = window.ai_split_view();
        if ai_split.is_collapsed() && ai_split.shows_sidebar() {
            let sidebar_w = ai_split
                .sidebar()
                .map(|w| w.width())
                .filter(|&w| w > 0)
                .unwrap_or(340);
            extra_end = extra_end.max(sidebar_w);
        }

        let main_split = window.split_view();
        if main_split.is_collapsed()
            && main_split.shows_sidebar()
            && main_split.sidebar_position() == gtk4::PackType::End
        {
            let sidebar_w = main_split
                .sidebar()
                .map(|w| w.width())
                .filter(|&w| w > 0)
                .unwrap_or(360);
            extra_end = extra_end.max(sidebar_w);
        }

        let overlay_w = window.overlays().toolbar_overlay().width();
        let max_extra = if overlay_w > 0 {
            (overlay_w - HUD_WIDTH_PX - BASE_MARGIN_END - 12).max(0)
        } else {
            extra_end
        };
        self.root
            .set_margin_end(BASE_MARGIN_END + extra_end.min(max_extra));
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.get()
    }

    pub(crate) fn open(self: &Rc<Self>) {
        self.open.set(true);
        self.collapsed.set(false);
        self.body_revealer.set_reveal_child(true);
        self.collapse_btn.set_icon_name("pan-up-symbolic");
        self.latex_font_size
            .set(localsettings::load_ai_font_sizes().1);
        self.cards.replace(localsettings::load_flashcards());
        let len = self.cards.borrow().len();
        if self.index.get() > len {
            self.index.set(0);
        }
        self.root.set_visible(true);
        self.update_right_offset();
        self.show_card();
        self.ensure_zone_on_active_canvas(false);
        self.focus_active_canvas();
    }

    pub(crate) fn close(&self) {
        self.cancel_check();
        self.open.set(false);
        self.root.set_visible(false);
        self.detach_zone();
        self.focus_active_canvas();
    }

    pub(crate) fn on_active_canvas_changed(self: &Rc<Self>, canvas: Option<&RnCanvas>) {
        if !self.open.get() {
            return;
        }
        self.detach_zone();
        let has_card = self.cards.borrow().get(self.index.get()).is_some();
        if has_card && let Some(canvas) = canvas {
            self.attach_default_zone(canvas);
        }
    }

    fn toggle_collapsed(&self) {
        let next = !self.collapsed.get();
        self.collapsed.set(next);
        self.body_revealer.set_reveal_child(!next);
        self.collapse_btn.set_icon_name(if next {
            "pan-down-symbolic"
        } else {
            "pan-up-symbolic"
        });
        if next {
            self.focus_active_canvas();
        }
    }

    fn active_canvas(&self) -> Option<RnCanvas> {
        self.window.upgrade()?.active_tab_canvas()
    }

    fn focus_active_canvas(&self) {
        if let Some(canvas) = self.active_canvas() {
            canvas.grab_focus();
        }
    }

    fn detach_zone(&self) {
        if let Some(prev) = self.zone_canvas.borrow_mut().take().and_then(|w| w.upgrade()) {
            prev.set_flashcard_zone(None);
        }
        self.baseline_keys.borrow_mut().clear();
    }

    fn attach_zone(&self, canvas: &RnCanvas, zone: Aabb) {
        if let Some(prev) = self.zone_canvas.borrow().as_ref().and_then(|w| w.upgrade())
            && prev != *canvas
        {
            prev.set_flashcard_zone(None);
        }
        canvas.set_flashcard_zone(Some(zone));
        let existing: HashSet<StrokeKey> = canvas
            .flashcard_zone_stroke_keys(zone)
            .into_iter()
            .collect();
        self.baseline_keys.replace(existing);
        self.zone_canvas.replace(Some(canvas.downgrade()));
    }

    fn attach_default_zone(&self, canvas: &RnCanvas) {
        let right_reserved = f64::from(HUD_WIDTH_PX + self.root.margin_end());
        if let Some(zone) = canvas.compute_default_flashcard_zone(right_reserved) {
            self.attach_zone(canvas, zone);
        }
    }

    fn ensure_zone_on_active_canvas(&self, recenter: bool) {
        let has_card = self.cards.borrow().get(self.index.get()).is_some();
        if !has_card {
            self.detach_zone();
            return;
        }
        let Some(canvas) = self.active_canvas() else {
            return;
        };
        let same_canvas = self
            .zone_canvas
            .borrow()
            .as_ref()
            .and_then(|w| w.upgrade())
            .is_some_and(|c| c == canvas);
        if !recenter && same_canvas && canvas.flashcard_zone().is_some() {
            // Refresh baseline keys so new card only tracks strokes drawn for this card.
            if let Some(zone) = canvas.flashcard_zone() {
                let existing: HashSet<StrokeKey> = canvas
                    .flashcard_zone_stroke_keys(zone)
                    .into_iter()
                    .collect();
                self.baseline_keys.replace(existing);
            }
            return;
        }
        if recenter {
            if let Some(zone) = canvas.compute_centered_flashcard_zone() {
                self.attach_zone(&canvas, zone);
            }
        } else {
            self.attach_default_zone(&canvas);
        }
    }

    fn reposition_zone_centered(&self) {
        self.ensure_zone_on_active_canvas(true);
        self.status_label.set_visible(false);
        self.focus_active_canvas();
    }

    fn clear_answer_zone(&self, only_new: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(canvas) = self.active_canvas() else {
            return;
        };
        let Some(zone) = canvas.flashcard_zone() else {
            return;
        };
        let all_keys = canvas.flashcard_zone_stroke_keys(zone);
        if all_keys.is_empty() {
            self.focus_active_canvas();
            return;
        }
        let baseline = self.baseline_keys.borrow();
        let new_keys: Vec<StrokeKey> = all_keys
            .iter()
            .copied()
            .filter(|k| !baseline.contains(k))
            .collect();
        drop(baseline);

        let to_trash = if only_new {
            new_keys
        } else if !new_keys.is_empty() {
            new_keys
        } else {
            // User explicitly clicked Clear when only pre-existing strokes are inside the zone.
            self.baseline_keys.borrow_mut().clear();
            all_keys
        };

        if !to_trash.is_empty() {
            let widget_flags = canvas.engine_mut().trash_strokes_by_keys(&to_trash);
            window.handle_widget_flags(widget_flags, &canvas);
        }
        self.focus_active_canvas();
    }

    fn update_header(&self) {
        let cards = self.cards.borrow();
        if let Some(_card) = cards.get(self.index.get()) {
            self.title_label.set_label(&format!(
                "Карточка {} из {}",
                self.index.get() + 1,
                cards.len()
            ));
        } else {
            self.title_label.set_label("Карточки");
        }
    }

    fn show_card(&self) {
        let cards = self.cards.borrow();
        let card = cards.get(self.index.get());
        let has_card = card.is_some();

        self.update_header();
        self.delete_btn.set_visible(has_card);
        self.question_card.set_visible(true);
        render_markdown_into(
            &self.question_box,
            &self.window,
            match card {
                Some(card) => &card.question,
                None if cards.is_empty() => {
                    "Колода пуста.\n\nНажмите **+** чтобы создать карточку, или иконку папки для импорта из **Anki** / **Obsidian**."
                }
                None => "**Тренировка завершена!**\n\nВсе карточки колоды пройдены.",
            },
            self.latex_font_size.get(),
        );

        self.typed_answer.buffer().set_text("");
        self.typed_answer.set_editable(true);
        self.text_toggle_btn.set_active(false);
        self.text_answer_revealer.set_reveal_child(false);

        self.zone_controls.set_visible(has_card);
        self.action_row.set_visible(!cards.is_empty());
        self.reveal_btn.set_visible(has_card);
        self.check_btn.set_visible(has_card);
        self.check_btn.set_label("Проверить ИИ");
        self.next_btn.set_visible(!cards.is_empty());
        self.next_btn.set_label(if has_card {
            "Пропустить"
        } else {
            "Повторить колоду"
        });

        self.status_label.set_visible(false);
        self.result_box.set_visible(false);
        self.update_controls_sensitivity();
        drop(cards);

        if has_card {
            self.ensure_zone_on_active_canvas(false);
        } else {
            self.detach_zone();
        }
    }

    fn update_controls_sensitivity(&self) {
        let idle = self.pending.borrow().is_none();
        self.check_btn.set_sensitive(idle);
        self.reveal_btn.set_sensitive(idle);
        self.add_btn.set_sensitive(idle);
        self.import_btn.set_sensitive(idle);
        self.delete_btn.set_sensitive(idle);
    }

    fn cancel_check(&self) {
        if let Some(cancel) = self.pending.borrow_mut().take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn advance(&self) {
        self.cancel_check();
        if self.auto_clear_check.is_active() {
            self.clear_answer_zone(true);
        }
        let len = self.cards.borrow().len();
        let index = self.index.get();
        self.index.set(if index < len { index + 1 } else { 0 });
        self.show_card();
        self.focus_active_canvas();
    }

    fn reveal_reference(&self) {
        let cards = self.cards.borrow();
        let Some(card) = cards.get(self.index.get()) else {
            return;
        };
        self.status_label.set_visible(false);
        self.score_label.set_visible(false);
        render_markdown_into(&self.feedback_box, &self.window, "", self.latex_font_size.get());
        self.feedback_box.set_visible(false);
        render_markdown_into(
            &self.reference_box,
            &self.window,
            &card.reference_answer,
            self.latex_font_size.get(),
        );
        self.result_box.set_visible(true);
        self.reveal_btn.set_visible(false);
        self.next_btn.set_label("Дальше");
    }

    fn check_answer(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let card = {
            let cards = self.cards.borrow();
            let Some(card) = cards.get(self.index.get()) else {
                return;
            };
            card.clone()
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(profile) = window.ai_profile() else {
            self.show_status("Панель ИИ ещё не инициализирована.");
            return;
        };
        if profile.selected_model.trim().is_empty() {
            self.show_status("Выберите модель в настройках панели ИИ, чтобы проверять ответы.");
            return;
        }

        let typed_text = read_text(&self.typed_answer);
        let mut handwritten_png: Option<Vec<u8>> = None;
        let mut extracted_canvas_text: Option<String> = None;

        if let Some(canvas) = self.active_canvas() {
            if let Some(zone) = canvas.flashcard_zone() {
                let has_strokes = !canvas.flashcard_zone_stroke_keys(zone).is_empty();
                if has_strokes {
                    match canvas.capture_doc_rect_png(zone, ANSWER_CAPTURE_MAX_PX) {
                        Ok(region) => {
                            handwritten_png = Some(region.png_bytes);
                            extracted_canvas_text = region.extracted_text;
                        }
                        Err(err) => {
                            self.show_status(&err.to_string());
                            return;
                        }
                    }
                }
            } else if typed_text.is_empty() {
                self.ensure_zone_on_active_canvas(false);
                self.show_status("Напишите ответ от руки в поле на холсте (или нажмите «Текст»).");
                return;
            }
        }

        let combined_text = combine_optional_texts(extracted_canvas_text, typed_text);
        if handwritten_png.is_none() && combined_text.is_none() {
            self.show_status(
                "Поле ответа пустое — напишите ответ от руки в рамке на холсте или введите текст.",
            );
            return;
        }

        let submission = grading::AnswerSubmission {
            handwritten_png,
            text: combined_text,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.replace(Some(cancel.clone()));
        self.update_controls_sensitivity();
        self.typed_answer.set_editable(false);
        self.show_status("ИИ проверяет рукописный ответ…");

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let request_cancel = cancel.clone();
            let result = blocking::unblock(move || {
                grading::check(profile, card, submission, request_cancel)
            })
            .await;
            if let Some(hud) = weak.upgrade()
                && !cancel.load(Ordering::Relaxed)
                && hud.open.get()
            {
                hud.finish_check(result);
            }
        });
    }

    fn finish_check(&self, result: anyhow::Result<grading::Grade>) {
        self.pending.take();
        self.update_controls_sensitivity();
        self.typed_answer.set_editable(true);

        match result {
            Ok(grade) => {
                let cards = self.cards.borrow();
                let Some(card) = cards.get(self.index.get()) else {
                    return;
                };
                self.status_label.set_visible(false);
                self.reveal_btn.set_visible(false);
                self.check_btn.set_label("Проверить снова");
                self.next_btn.set_label("Дальше");

                self.score_label.set_label(&format!("Оценка: {}%", grade.score));
                self.score_label.remove_css_class("flashcard-score-good");
                self.score_label.remove_css_class("flashcard-score-mid");
                self.score_label.remove_css_class("flashcard-score-bad");
                self.score_label.add_css_class(if grade.score >= 80 {
                    "flashcard-score-good"
                } else if grade.score >= 50 {
                    "flashcard-score-mid"
                } else {
                    "flashcard-score-bad"
                });
                self.score_label.set_visible(true);

                render_markdown_into(
                    &self.feedback_box,
                    &self.window,
                    &grade.feedback,
                    self.latex_font_size.get(),
                );
                self.feedback_box.set_visible(true);

                render_markdown_into(
                    &self.reference_box,
                    &self.window,
                    &card.reference_answer,
                    self.latex_font_size.get(),
                );
                self.result_box.set_visible(true);
            }
            Err(err) => {
                self.show_status(&format!("Не удалось проверить ответ. {err}"));
            }
        }
    }

    fn show_status(&self, msg: &str) {
        self.status_label.set_label(msg);
        self.status_label.set_visible(true);
    }

    fn refresh_deck(&self, cards: Vec<Flashcard>) {
        let needs_card = self.index.get() >= self.cards.borrow().len();
        self.cards.replace(cards);
        if self.index.get() > self.cards.borrow().len() {
            self.index.set(0);
        }
        if needs_card {
            self.show_card();
        } else {
            self.update_header();
        }
    }

    fn delete_current_card(&self) {
        let idx = self.index.get();
        if idx >= self.cards.borrow().len() {
            return;
        }
        self.cancel_check();
        match localsettings::remove_flashcard(idx) {
            Ok(updated) => {
                if !updated.is_empty() && idx >= updated.len() {
                    self.index.set(updated.len() - 1);
                } else if updated.is_empty() {
                    self.index.set(0);
                }
                self.cards.replace(updated);
                self.show_card();
            }
            Err(err) => {
                self.show_status(&format!("Не удалось удалить карточку. {err}"));
            }
        }
    }

    fn open_add_dialog(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = adw::Dialog::builder()
            .title("Новая карточка")
            .content_width(460)
            .content_height(420)
            .build();
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        toolbar.add_top_bar(&header);

        let page = dialog_page_box();
        let (question_field, new_question) = compact_text_field("Вопрос", 90);
        let (reference_field, new_reference) = compact_text_field("Эталонный ответ", 120);
        let hint = text_label();
        hint.add_css_class("dim-label");
        hint.add_css_class("caption");
        hint.set_label("Поддерживаются формулы LaTeX ($...$, $$...$$), таблицы и блоки кода Markdown.");
        let status = text_label();

        let cancel = gtk4::Button::with_label("Отмена");
        let save = gtk4::Button::with_label("Сохранить");
        save.add_css_class("suggested-action");

        let btn_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        btn_row.set_halign(gtk4::Align::End);
        btn_row.append(&cancel);
        btn_row.append(&save);

        page.append(&question_field);
        page.append(&reference_field);
        page.append(&hint);
        page.append(&btn_row);
        page.append(&status);

        cancel.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));
        save.connect_clicked(clone!(
            #[weak(rename_to = hud)]
            self,
            #[weak]
            dialog,
            #[weak]
            new_question,
            #[weak]
            new_reference,
            #[weak]
            status,
            move |_| {
                let card = Flashcard {
                    question: read_text(&new_question),
                    reference_answer: read_text(&new_reference),
                };
                if card.question.is_empty() || card.reference_answer.is_empty() {
                    status.set_label("Заполните вопрос и эталонный ответ.");
                    return;
                }
                if let Err(err) = localsettings::add_flashcard(card) {
                    status.set_label(&format!("Не удалось сохранить карточку. {err}"));
                    return;
                }
                hud.refresh_deck(localsettings::load_flashcards());
                dialog.close();
            }
        ));

        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&page)
            .build();
        toolbar.set_content(Some(&scroller));
        dialog.set_child(Some(&toolbar));
        dialog.present(Some(&window));
        new_question.grab_focus();
    }

    fn open_import_dialog(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = adw::Dialog::builder()
            .title("Импорт карточек")
            .content_width(460)
            .content_height(340)
            .build();
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        toolbar.add_top_bar(&header);

        let page = dialog_page_box();
        let controls = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        let status = text_label();
        let closed = Rc::new(Cell::new(false));

        for (format, title, description) in [
            (
                import::Format::Anki,
                "Выбрать экспорт Anki…",
                "В Anki выберите экспорт «Заметки в текстовом формате» (.txt/.tsv). Первые два поля станут вопросом и ответом.",
            ),
            (
                import::Format::Obsidian,
                "Выбрать заметки Obsidian…",
                "Выберите файлы .md с карточками Spaced Repetition. Поддерживаются разделители ::, :::, ? и ??.",
            ),
        ] {
            let label = text_label();
            label.set_label(description);
            let select = gtk4::Button::with_label(title);
            select.set_halign(gtk4::Align::Start);
            select.connect_clicked(clone!(
                #[weak(rename_to = hud)]
                self,
                #[weak]
                controls,
                #[weak]
                status,
                #[strong]
                closed,
                move |_| choose_import_files(&hud, format, &controls, &status, &closed)
            ));
            controls.append(&label);
            controls.append(&select);
        }

        let done = gtk4::Button::with_label("Готово");
        done.set_halign(gtk4::Align::End);
        done.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));
        controls.append(&done);

        page.append(&controls);
        page.append(&status);

        dialog.connect_closed(move |_| {
            closed.set(true);
        });

        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&page)
            .build();
        toolbar.set_content(Some(&scroller));
        dialog.set_child(Some(&toolbar));
        dialog.present(Some(&window));
    }
}

fn choose_import_files(
    hud: &Rc<FlashcardHud>,
    format: import::Format,
    controls: &gtk4::Box,
    status: &gtk4::Label,
    dialog_closed: &Rc<Cell<bool>>,
) {
    let Some(window) = hud.window.upgrade() else {
        return;
    };
    let filter = gtk4::FileFilter::new();
    let (title, extensions): (_, &[_]) = match format {
        import::Format::Anki => ("Текстовый экспорт Anki", &["txt", "tsv"]),
        import::Format::Obsidian => ("Заметки Obsidian", &["md", "markdown"]),
    };
    filter.set_name(Some(title));
    for extension in extensions {
        filter.add_suffix(extension);
    }
    let filters = gio::ListStore::new::<gtk4::FileFilter>();
    filters.append(&filter);
    let picker = gtk4::FileDialog::builder()
        .title(title)
        .filters(&filters)
        .build();
    controls.set_sensitive(false);
    status.set_label("");
    let weak = Rc::downgrade(hud);
    let controls = controls.clone();
    let status = status.clone();
    let dialog_closed = dialog_closed.clone();
    glib::spawn_future_local(async move {
        let result = async {
            let files = match picker.open_multiple_future(Some(&window)).await {
                Ok(files) => files,
                Err(err)
                    if err.matches(gtk4::DialogError::Dismissed)
                        || err.matches(gtk4::DialogError::Cancelled) =>
                {
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            };
            let paths = files
                .iter::<gio::File>()
                .map(|file| {
                    file?.path()
                        .ok_or_else(|| anyhow::anyhow!("Выберите локальный файл"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            status.set_label("Читаем карточки…");
            let cards = blocking::unblock(move || import::read_files(format, paths)).await?;
            let Some(hud) = weak.upgrade() else {
                return Ok(());
            };
            if cards.is_empty() {
                if !dialog_closed.get() {
                    status.set_label("В выбранных файлах не найдено карточек с вопросом и ответом.");
                }
                return Ok(());
            }
            let found = cards.len();
            let (deck, added) = localsettings::import_flashcards(cards)?;
            hud.refresh_deck(deck);
            if !dialog_closed.get() {
                status.set_label(&format!(
                    "Добавлено карточек: {added}. Пропущено дубликатов: {}.",
                    found - added
                ));
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(err) = result
            && !dialog_closed.get()
        {
            status.set_label(&format!("Не удалось импортировать карточки. {err:#}"));
        }
        if !dialog_closed.get() {
            controls.set_sensitive(true);
        }
    });
}

fn combine_optional_texts(canvas_text: Option<String>, typed_text: String) -> Option<String> {
    let canvas_part = canvas_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let typed_part = (!typed_text.trim().is_empty()).then_some(typed_text.trim());
    match (canvas_part, typed_part) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a.to_owned()),
        (None, Some(b)) => Some(b.to_owned()),
        (None, None) => None,
    }
}

fn icon_button(icon_name: &str, tooltip: &str) -> gtk4::Button {
    gtk4::Button::builder()
        .icon_name(icon_name)
        .tooltip_text(tooltip)
        .css_classes(["flat", "circular", "flashcard-header-btn"])
        .build()
}

fn dialog_page_box() -> gtk4::Box {
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    page.set_margin_top(18);
    page.set_margin_bottom(18);
    page.set_margin_start(18);
    page.set_margin_end(18);
    page
}

fn text_label() -> gtk4::Label {
    gtk4::Label::builder()
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .build()
}

fn compact_text_field(title: &str, height: i32) -> (gtk4::Box, gtk4::TextView) {
    let view = gtk4::TextView::builder()
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(8)
        .right_margin(8)
        .build();
    let label = text_label();
    label.set_label(title);
    label.add_css_class("caption");
    label.add_css_class("dim-label");
    label.set_mnemonic_widget(Some(&view));
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_height(height)
        .has_frame(true)
        .child(&view)
        .build();
    let field = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    field.append(&label);
    field.append(&scroller);
    (field, view)
}

fn read_text(view: &gtk4::TextView) -> String {
    let buffer = view.buffer();
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), false)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::combine_optional_texts;

    #[test]
    fn combines_canvas_and_typed_texts_cleanly() {
        assert_eq!(combine_optional_texts(None, "   ".to_owned()), None);
        assert_eq!(
            combine_optional_texts(Some("  x = 2 ".to_owned()), "".to_owned()).as_deref(),
            Some("x = 2")
        );
        assert_eq!(
            combine_optional_texts(None, "  cos x ".to_owned()).as_deref(),
            Some("cos x")
        );
        assert_eq!(
            combine_optional_texts(Some("A".to_owned()), "B".to_owned()).as_deref(),
            Some("A\n\nB")
        );
    }
}
