mod anki_html;
mod grading;
mod import;

pub(crate) use grading::Flashcard;

use super::panel::render_markdown_into;
use crate::{RnAppWindow, localsettings};
use adw::prelude::*;
use gtk4::{gio, glib, glib::clone};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(crate) fn setup_action(window: &RnAppWindow) {
    let action = gio::SimpleAction::new("flashcards", None);
    action.connect_activate(clone!(
        #[weak]
        window,
        move |_, _| open(&window)
    ));
    window.add_action(&action);
}

fn open(window: &RnAppWindow) {
    let dialog = adw::Dialog::builder()
        .title("Карточки для повторения")
        .content_width(520)
        .content_height(550)
        .build();
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let add = gtk4::Button::with_label("Добавить карточку");
    let import = gtk4::Button::builder()
        .icon_name("document-open-symbolic")
        .tooltip_text("Импорт карточек")
        .build();
    header.pack_start(&add);
    header.pack_end(&import);
    toolbar.add_top_bar(&header);

    let stack = gtk4::Stack::new();
    let practice_page = page_box();
    let progress = text_label();
    progress.add_css_class("dim-label");
    let question = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let (answer_field, answer) = text_field("Ваш ответ", 120);
    let hint = text_label();
    hint.add_css_class("dim-label");
    hint.set_label("При проверке вопрос, эталон и ваш ответ отправляются выбранной модели ИИ.");
    let check = gtk4::Button::with_label("Проверить ответ");
    check.add_css_class("suggested-action");
    let next = gtk4::Button::with_label("Пропустить");
    let practice_actions = actions(&next, &check);
    let status = text_label();
    let score = text_label();
    score.add_css_class("title-1");
    let feedback = text_label();
    feedback.set_selectable(true);
    let reference = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let result = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    let reference_heading = text_label();
    reference_heading.set_label("Эталонный ответ");
    reference_heading.add_css_class("heading");
    result.append(&score);
    result.append(&feedback);
    result.append(&reference_heading);
    result.append(&reference);

    practice_page.append(&progress);
    practice_page.append(&question);
    practice_page.append(&answer_field);
    practice_page.append(&hint);
    practice_page.append(&practice_actions);
    practice_page.append(&status);
    practice_page.append(&result);
    stack.add_named(&scroll_page(&practice_page), Some("practice"));

    let editor_page = page_box();
    let (question_field, new_question) = text_field("Вопрос", 85);
    let (reference_field, new_reference) = text_field("Эталонный ответ", 120);
    let editor_status = text_label();
    let editor_hint = text_label();
    editor_hint.add_css_class("dim-label");
    editor_hint.set_label("Поддерживаются формулы LaTeX и блоки кода Markdown.");
    let cancel = gtk4::Button::with_label("Отмена");
    let save = gtk4::Button::with_label("Сохранить");
    save.add_css_class("suggested-action");
    editor_page.append(&question_field);
    editor_page.append(&reference_field);
    editor_page.append(&editor_hint);
    editor_page.append(&actions(&cancel, &save));
    editor_page.append(&editor_status);
    stack.add_named(&scroll_page(&editor_page), Some("editor"));

    let practice = Rc::new(Practice {
        window: window.downgrade(),
        cards: RefCell::new(localsettings::load_flashcards()),
        index: Cell::new(0),
        pending: RefCell::new(None),
        closed: Cell::new(false),
        latex_font_size: localsettings::load_ai_font_sizes().1,
        progress,
        question,
        answer_field,
        answer,
        hint,
        check,
        next,
        status,
        score,
        feedback,
        reference,
        result,
        add,
        import,
    });
    setup_import_page(&stack, &practice);
    stack.connect_visible_child_name_notify(clone!(
        #[weak]
        practice,
        move |stack| {
            let practicing = stack.visible_child_name().as_deref() == Some("practice");
            practice.add.set_visible(practicing);
            practice.import.set_visible(practicing);
        }
    ));
    practice.show_card();
    practice.answer.buffer().connect_changed(clone!(
        #[weak]
        practice,
        move |_| practice.update_check_button()
    ));
    practice.check.connect_clicked(clone!(
        #[weak]
        practice,
        move |_| practice.check_answer()
    ));
    practice.next.connect_clicked(clone!(
        #[weak]
        practice,
        move |_| practice.advance()
    ));
    practice.add.connect_clicked(clone!(
        #[weak]
        stack,
        #[weak]
        new_question,
        #[weak]
        new_reference,
        #[weak]
        editor_status,
        move |_| {
            new_question.buffer().set_text("");
            new_reference.buffer().set_text("");
            editor_status.set_label("");
            stack.set_visible_child_name("editor");
            new_question.grab_focus();
        }
    ));
    cancel.connect_clicked(clone!(
        #[weak]
        stack,
        move |_| stack.set_visible_child_name("practice")
    ));
    save.connect_clicked(clone!(
        #[weak]
        practice,
        #[weak]
        stack,
        move |_| {
            let card = Flashcard {
                question: read_text(&new_question),
                reference_answer: read_text(&new_reference),
            };
            if card.question.is_empty() || card.reference_answer.is_empty() {
                editor_status.set_label("Заполните вопрос и эталонный ответ.");
                return;
            }
            if let Err(err) = localsettings::add_flashcard(card) {
                editor_status.set_label(&format!("Не удалось сохранить карточку. {err}"));
                return;
            }
            practice.refresh_deck(localsettings::load_flashcards());
            stack.set_visible_child_name("practice");
        }
    ));

    dialog.connect_closed(move |_| {
        practice.closed.set(true);
        practice.cancel_check();
    });
    toolbar.set_content(Some(&stack));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(window));
}

fn setup_import_page(stack: &gtk4::Stack, practice: &Rc<Practice>) {
    let page = page_box();
    let controls = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    let status = text_label();
    let back = gtk4::Button::with_label("К тренировке");
    for (format, title, description) in [
        (
            import::Format::Anki,
            "Выбрать экспорт Anki…",
            "В Anki выберите экспорт «Заметки в текстовом формате» (.txt). Первые два поля заметки станут вопросом и ответом.",
        ),
        (
            import::Format::Obsidian,
            "Выбрать заметки Obsidian…",
            "Выберите файлы .md с карточками Spaced Repetition. Поддерживаются стандартные разделители ::, :::, ? и ??.",
        ),
    ] {
        let label = text_label();
        label.set_label(description);
        let select = gtk4::Button::with_label(title);
        select.set_halign(gtk4::Align::Start);
        select.connect_clicked(clone!(
            #[weak]
            practice,
            #[weak]
            controls,
            #[weak]
            status,
            move |_| choose_import_files(&practice, format, &controls, &status)
        ));
        controls.append(&label);
        controls.append(&select);
    }
    back.connect_clicked(clone!(
        #[weak]
        stack,
        move |_| stack.set_visible_child_name("practice")
    ));
    back.set_halign(gtk4::Align::End);
    controls.append(&back);
    page.append(&controls);
    page.append(&status);
    stack.add_named(&scroll_page(&page), Some("import"));
    practice.import.connect_clicked(clone!(
        #[weak]
        stack,
        #[weak]
        status,
        move |_| {
            status.set_label("");
            stack.set_visible_child_name("import");
        }
    ));
}

fn choose_import_files(
    practice: &Rc<Practice>,
    format: import::Format,
    controls: &gtk4::Box,
    status: &gtk4::Label,
) {
    let Some(window) = practice.window.upgrade() else {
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
    let weak = Rc::downgrade(practice);
    let controls = controls.clone();
    let status = status.clone();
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
            let Some(practice) = weak.upgrade().filter(|practice| !practice.closed.get()) else {
                return Ok(());
            };
            if cards.is_empty() {
                status.set_label("В выбранных файлах не найдено карточек с вопросом и ответом.");
                return Ok(());
            }
            let found = cards.len();
            let (deck, added) = localsettings::import_flashcards(cards)?;
            practice.refresh_deck(deck);
            status.set_label(&format!(
                "Добавлено карточек: {added}. Пропущено дубликатов: {}.",
                found - added
            ));
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(err) = result {
            status.set_label(&format!("Не удалось импортировать карточки. {err:#}"));
        }
        controls.set_sensitive(true);
    });
}

struct Practice {
    window: glib::WeakRef<RnAppWindow>,
    cards: RefCell<Vec<Flashcard>>,
    index: Cell<usize>,
    pending: RefCell<Option<Arc<AtomicBool>>>,
    closed: Cell<bool>,
    latex_font_size: u32,
    progress: gtk4::Label,
    question: gtk4::Box,
    answer_field: gtk4::Box,
    answer: gtk4::TextView,
    hint: gtk4::Label,
    check: gtk4::Button,
    next: gtk4::Button,
    status: gtk4::Label,
    score: gtk4::Label,
    feedback: gtk4::Label,
    reference: gtk4::Box,
    result: gtk4::Box,
    add: gtk4::Button,
    import: gtk4::Button,
}

impl Practice {
    fn update_progress(&self) {
        self.progress.set_label(&format!(
            "Карточка {} из {}",
            self.index.get() + 1,
            self.cards.borrow().len()
        ));
    }

    fn show_card(&self) {
        let cards = self.cards.borrow();
        let card = cards.get(self.index.get());
        let has_card = card.is_some();
        self.progress.set_visible(has_card);
        render_markdown_into(
            &self.question,
            &self.window,
            match card {
                Some(card) => &card.question,
                None if cards.is_empty() => "Добавьте или импортируйте карточки",
                None => "Тренировка завершена",
            },
            self.latex_font_size,
        );
        if has_card {
            self.update_progress();
        }
        self.answer.buffer().set_text("");
        self.answer.set_editable(true);
        self.answer_field.set_visible(has_card);
        self.hint.set_visible(has_card);
        self.check.set_visible(has_card);
        self.next.set_visible(!cards.is_empty());
        self.next.set_label(if has_card {
            "Пропустить"
        } else {
            "Повторить колоду"
        });
        self.status.set_visible(false);
        self.result.set_visible(false);
        self.update_check_button();
    }

    fn update_check_button(&self) {
        let idle = self.pending.borrow().is_none();
        self.check.set_sensitive(idle && !read_text(&self.answer).is_empty());
        self.add.set_sensitive(idle);
        self.import.set_sensitive(idle);
    }

    fn advance(&self) {
        self.cancel_check();
        let index = self.index.get();
        self.index.set(if index < self.cards.borrow().len() {
            index + 1
        } else {
            0
        });
        self.show_card();
        if self.answer_field.is_visible() {
            self.answer.grab_focus();
        }
    }

    fn cancel_check(&self) {
        if let Some(cancel) = self.pending.borrow_mut().take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn check_answer(self: &Rc<Self>) {
        let cards = self.cards.borrow();
        let Some(card) = cards.get(self.index.get()) else {
            return;
        };
        let submitted_answer = read_text(&self.answer);
        if submitted_answer.is_empty() || self.pending.borrow().is_some() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(profile) = window.ai_profile() else {
            return;
        };
        self.status.set_visible(true);
        if profile.selected_model.trim().is_empty() {
            self.status
                .set_label("Выберите модель в настройках панели ИИ, чтобы проверять ответы.");
            return;
        }

        let card = card.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.replace(Some(cancel.clone()));
        self.update_check_button();
        self.answer.set_editable(false);
        self.status.set_label("ИИ проверяет ответ…");

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let request_cancel = cancel.clone();
            let result = blocking::unblock(move || {
                grading::check(profile, card, submitted_answer, request_cancel)
            })
            .await;
            if let Some(practice) = weak.upgrade()
                && !cancel.load(Ordering::Relaxed)
            {
                practice.finish_check(result);
            }
        });
    }

    fn finish_check(&self, result: anyhow::Result<grading::Grade>) {
        self.pending.take();
        self.update_check_button();
        match result {
            Ok(grade) => {
                let cards = self.cards.borrow();
                let card = &cards[self.index.get()];
                self.status.set_visible(false);
                self.check.set_visible(false);
                self.next.set_label("Дальше");
                self.score.set_label(&format!("{}%", grade.score));
                self.feedback.set_label(&grade.feedback);
                render_markdown_into(
                    &self.reference,
                    &self.window,
                    &card.reference_answer,
                    self.latex_font_size,
                );
                self.result.set_visible(true);
                self.next.grab_focus();
            }
            Err(err) => {
                self.status
                    .set_label(&format!("Не удалось проверить ответ. {err}"));
                self.answer.set_editable(true);
            }
        }
    }

    fn refresh_deck(&self, cards: Vec<Flashcard>) {
        let needs_card = self.index.get() >= self.cards.borrow().len();
        self.cards.replace(cards);
        if needs_card {
            self.show_card();
        } else {
            self.update_progress();
        }
    }
}

fn page_box() -> gtk4::Box {
    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    page.set_margin_top(20);
    page.set_margin_bottom(20);
    page.set_margin_start(20);
    page.set_margin_end(20);
    page
}

fn scroll_page(page: &gtk4::Box) -> gtk4::ScrolledWindow {
    gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .child(page)
        .build()
}

fn text_label() -> gtk4::Label {
    gtk4::Label::builder()
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .build()
}

fn text_field(title: &str, height: i32) -> (gtk4::Box, gtk4::TextView) {
    let view = gtk4::TextView::builder()
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let label = text_label();
    label.set_label(title);
    label.set_mnemonic_widget(Some(&view));
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_height(height)
        .has_frame(true)
        .child(&view)
        .build();
    let field = gtk4::Box::new(gtk4::Orientation::Vertical, 5);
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

fn actions(secondary: &gtk4::Button, primary: &gtk4::Button) -> gtk4::Box {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    row.set_halign(gtk4::Align::End);
    row.append(secondary);
    row.append(primary);
    row
}
