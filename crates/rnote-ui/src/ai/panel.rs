use super::context::{self, ContextMode};
use super::latex;
use super::markdown::{self, MdBlock, TableAlign};
use super::provider::{
    self, AiProviderKind, AiProviderProfile, ChatRequest, ChatSource, ProviderMessage,
    ReasoningEffort, StreamChunk,
};
use super::store::{self, ChatMessage, ChatThread, DEFAULT_THREAD_ID, DEFAULT_THREAD_TITLE};
use crate::collaboration::{
    self, ChatEvent, active_room_url, can_manage_chat_thread, local_author_info,
};
use crate::{RnAppWindow, RnCanvas, localsettings};
use adw::prelude::*;
use futures::StreamExt;
use futures::channel::mpsc;
use gtk4::{gdk, glib, glib::clone, pango};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_OPENAI_URL: &str = "https://api.openai.com/v1";
const DEFAULT_GEMINI_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const MAX_HISTORY_MESSAGES: usize = 20;
const STREAM_THROTTLE_MS: u64 = 70;

const CONTEXT_LABELS: &[&str] = &["Без", "Документ"];
const NEW_THREAD_TITLE: &str = "Новый чат";

fn context_mode_from_index(idx: u32) -> ContextMode {
    match idx {
        1 => ContextMode::Document,
        _ => ContextMode::None,
    }
}

fn context_kind_label(kind: &str) -> Option<&'static str> {
    match kind {
        "selection" => Some("Выделение"),
        "document" => Some("Документ"),
        _ => None,
    }
}

fn reasoning_from_index(idx: u32) -> ReasoningEffort {
    ReasoningEffort::all()
        .get(idx as usize)
        .copied()
        .unwrap_or(ReasoningEffort::Auto)
}

fn reasoning_to_index(effort: ReasoningEffort) -> u32 {
    ReasoningEffort::all()
        .iter()
        .position(|e| *e == effort)
        .unwrap_or(0) as u32
}

fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn format_timestamp(ts: i64) -> String {
    let secs = if ts > 10_000_000_000 { ts / 1000 } else { ts };
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

fn format_thread_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let secs = if ts > 10_000_000_000 { ts / 1000 } else { ts };
    let Some(dt) =
        chrono::DateTime::from_timestamp(secs, 0).map(|d| d.with_timezone(&chrono::Local))
    else {
        return String::new();
    };
    let today = chrono::Local::now().date_naive();
    if dt.date_naive() == today {
        dt.format("%H:%M").to_string()
    } else {
        dt.format("%d.%m").to_string()
    }
}

fn sort_threads_newest_first(threads: &mut [ChatThread]) {
    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
}

fn normalize_thread_id(thread_id: &str) -> String {
    let trimmed = thread_id.trim();
    if trimmed.is_empty() {
        DEFAULT_THREAD_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn save_or_delete_threads(key: &str, threads: &[ChatThread]) {
    if threads.is_empty() {
        let _ = store::delete_thread_storage(key);
    } else {
        let _ = store::save_threads(key, threads);
    }
}

fn make_default_profiles() -> (Vec<AiProviderProfile>, String) {
    let openai = AiProviderProfile::default();
    let gemini = AiProviderProfile::default_gemini();
    let active_id = openai.id.clone();
    (vec![openai, gemini], active_id)
}

fn load_profiles_state() -> (Vec<AiProviderProfile>, String) {
    let (raw_profiles, saved_active) = localsettings::load_ai_profiles_raw();
    let mut profiles = Vec::new();
    for val in raw_profiles {
        if let Ok(profile) = serde_json::from_value::<AiProviderProfile>(val) {
            profiles.push(profile);
        }
    }
    if profiles.is_empty() {
        return make_default_profiles();
    }
    let active_id = saved_active
        .filter(|id| profiles.iter().any(|p| p.id == *id))
        .unwrap_or_else(|| profiles[0].id.clone());
    (profiles, active_id)
}

fn save_profiles_state(profiles: &[AiProviderProfile], active_id: &str) {
    let serialized: Vec<serde_json::Value> = profiles
        .iter()
        .filter_map(|p| serde_json::to_value(p).ok())
        .collect();
    localsettings::save_ai_profiles_raw(serialized, Some(active_id.to_owned()));
}

fn build_string_dropdown(items: &[&str], enable_search: bool) -> gtk4::DropDown {
    let model = gtk4::StringList::new(items);
    let dd = gtk4::DropDown::new(Some(model), None::<gtk4::Expression>);
    if enable_search {
        let expr = gtk4::PropertyExpression::new(
            gtk4::StringObject::static_type(),
            None::<gtk4::Expression>,
            "string",
        );
        dd.set_expression(Some(&expr));
        dd.set_enable_search(true);
    }
    dd
}

fn generate_thread_owner_pair() -> (String, String) {
    let key = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
    (key, hash)
}

thread_local! {
    static TEXT_FONT_CSS_PROVIDER: RefCell<Option<gtk4::CssProvider>> = const { RefCell::new(None) };
}

fn apply_text_font_css(text_size: u32) {
    TEXT_FONT_CSS_PROVIDER.with(|slot| {
        let mut slot = slot.borrow_mut();
        let provider = slot.get_or_insert_with(|| {
            let p = gtk4::CssProvider::new();
            if let Some(display) = gdk::Display::default() {
                gtk4::style_context_add_provider_for_display(
                    &display,
                    &p,
                    gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
                );
            }
            p
        });
        provider.load_from_string(&format!(
            ".ai-chat-body-text {{ font-size: {text_size}px; }}"
        ));
    });
}

fn make_rich_label(markup: &str) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["ai-chat-body-text"])
        .build();
    if super::markdown::is_valid_gtk_label_markup(markup) {
        label.set_markup(markup);
    } else {
        label.set_text(markup);
    }
    label.connect_activate_link(|_, uri| {
        if is_safe_http_url(uri) {
            let _ = open::that_detached(uri);
        }
        glib::Propagation::Stop
    });
    label
}

fn make_code_block(
    window: &glib::WeakRef<RnAppWindow>,
    lang: Option<&str>,
    code: &str,
) -> gtk4::Box {
    let container = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .css_classes(["ai-code-box"])
        .hexpand(true)
        .build();

    let header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .css_classes(["ai-code-header"])
        .build();

    let lang_label = gtk4::Label::builder()
        .label(lang.unwrap_or("code"))
        .xalign(0.0)
        .hexpand(true)
        .css_classes(["dim-label", "caption"])
        .build();

    let copy_btn = gtk4::Button::builder()
        .icon_name("edit-copy-symbolic")
        .label("Копировать")
        .css_classes(["flat", "ai-inline-btn"])
        .tooltip_text("Копировать код")
        .build();
    let code_owned = code.to_owned();
    let weak_win = window.clone();
    copy_btn.connect_clicked(move |_| {
        if let Some(win) = weak_win.upgrade() {
            win.clipboard().set_text(&code_owned);
            win.overlays()
                .dispatch_toast_text("Код скопирован", Some(Duration::from_secs(2)));
        }
    });

    header.append(&lang_label);
    header.append(&copy_btn);

    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Never)
        .hexpand(true)
        .build();

    let code_label = gtk4::Label::builder()
        .label(code)
        .xalign(0.0)
        .selectable(true)
        .margin_start(10)
        .margin_end(10)
        .margin_top(8)
        .margin_bottom(8)
        .css_classes(["monospace", "ai-code-text"])
        .build();
    scroller.set_child(Some(&code_label));

    container.append(&header);
    container.append(&scroller);
    container
}

fn make_display_math_block(
    window: &glib::WeakRef<RnAppWindow>,
    tex: &str,
    latex_font_size: u32,
) -> gtk4::Widget {
    let is_dark = adw::StyleManager::default().is_dark();
    let fg = if is_dark {
        [0.95, 0.95, 0.96, 1.0]
    } else {
        [0.12, 0.12, 0.14, 1.0]
    };
    let Some((tex_img, log_w, log_h)) =
        latex::render_display_math_texture(tex, fg, latex_font_size as f64, 2.0)
    else {
        return make_rich_label(&latex::latex_inline_to_pango(tex)).upcast();
    };

    let overlay = gtk4::Overlay::builder()
        .css_classes(["ai-math-block"])
        .hexpand(true)
        .build();

    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .min_content_height(log_h + 12)
        .hexpand(true)
        .build();

    let inner = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .hexpand(true)
        .margin_start(12)
        .margin_end(12)
        .margin_top(6)
        .margin_bottom(6)
        .build();

    let pic = gtk4::Picture::builder()
        .paintable(&tex_img)
        .content_fit(gtk4::ContentFit::Contain)
        .can_shrink(false)
        .width_request(log_w)
        .height_request(log_h)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .build();
    inner.append(&pic);
    scroller.set_child(Some(&inner));
    overlay.set_child(Some(&scroller));

    let copy_btn = gtk4::Button::builder()
        .icon_name("edit-copy-symbolic")
        .css_classes(["flat", "circular", "ai-inline-btn", "ai-math-copy-btn"])
        .tooltip_text("Копировать LaTeX")
        .halign(gtk4::Align::End)
        .valign(gtk4::Align::Start)
        .margin_top(2)
        .margin_end(2)
        .build();
    let tex_owned = tex.trim().to_owned();
    let weak_win = window.clone();
    copy_btn.connect_clicked(move |_| {
        if let Some(win) = weak_win.upgrade() {
            win.clipboard().set_text(&tex_owned);
            win.overlays()
                .dispatch_toast_text("LaTeX скопирован", Some(Duration::from_secs(2)));
        }
    });
    overlay.add_overlay(&copy_btn);
    overlay.upcast()
}

fn align_to_xalign(align: TableAlign) -> f32 {
    match align {
        TableAlign::Left => 0.0,
        TableAlign::Center => 0.5,
        TableAlign::Right => 1.0,
    }
}

fn align_to_justify(align: TableAlign) -> gtk4::Justification {
    match align {
        TableAlign::Left => gtk4::Justification::Left,
        TableAlign::Center => gtk4::Justification::Center,
        TableAlign::Right => gtk4::Justification::Right,
    }
}

fn make_table_cell(
    markup: &str,
    align: TableAlign,
    is_header: bool,
    is_alt_row: bool,
    is_last_row: bool,
    wrap_text: bool,
) -> gtk4::Box {
    let mut classes = vec!["ai-table-cell"];
    if is_header {
        classes.push("ai-table-header");
    } else if is_alt_row {
        classes.push("ai-table-row-alt");
    }
    if !is_header && !is_last_row {
        classes.push("ai-table-row-sep");
    }
    let cell = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .hexpand(true)
        .css_classes(classes)
        .build();

    let label = make_rich_label(markup);
    label.set_xalign(align_to_xalign(align));
    label.set_justify(align_to_justify(align));
    label.set_valign(gtk4::Align::Center);
    label.set_wrap(wrap_text);
    if wrap_text {
        label.set_natural_wrap_mode(gtk4::NaturalWrapMode::None);
    }
    cell.append(&label);
    cell
}

fn make_table_block(
    headers: &[String],
    alignments: &[TableAlign],
    rows: &[Vec<String>],
) -> gtk4::Widget {
    let col_count = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if col_count == 0 {
        return gtk4::Box::new(gtk4::Orientation::Horizontal, 0).upcast();
    }
    let wrap_text = col_count <= 4;

    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Never)
        .propagate_natural_height(true)
        .hexpand(true)
        .overflow(gtk4::Overflow::Hidden)
        .css_classes(["ai-table-box"])
        .build();

    let grid = gtk4::Grid::builder()
        .row_spacing(0)
        .column_spacing(0)
        .hexpand(true)
        .css_classes(["ai-table-grid"])
        .build();

    let mut grid_row = 0i32;
    if !headers.is_empty() {
        for col in 0..col_count {
            let markup = headers.get(col).map(String::as_str).unwrap_or("");
            let align = alignments.get(col).copied().unwrap_or(TableAlign::Left);
            let cell = make_table_cell(markup, align, true, false, false, wrap_text);
            grid.attach(&cell, col as i32, grid_row, 1, 1);
        }
        grid_row += 1;
    }

    let last_idx = rows.len().saturating_sub(1);
    for (r_idx, row) in rows.iter().enumerate() {
        let is_alt_row = r_idx % 2 == 1;
        let is_last_row = r_idx == last_idx;
        for col in 0..col_count {
            let markup = row.get(col).map(String::as_str).unwrap_or("");
            let align = alignments.get(col).copied().unwrap_or(TableAlign::Left);
            let cell = make_table_cell(markup, align, false, is_alt_row, is_last_row, wrap_text);
            grid.attach(&cell, col as i32, grid_row, 1, 1);
        }
        grid_row += 1;
    }

    scroller.set_child(Some(&grid));
    scroller.upcast()
}

fn make_quote_block(markup: &str) -> gtk4::Box {
    let box_w = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .hexpand(true)
        .css_classes(["ai-quote-box"])
        .build();
    box_w.append(&make_rich_label(markup));
    box_w
}

fn make_rule_block() -> gtk4::Separator {
    gtk4::Separator::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .css_classes(["ai-md-rule"])
        .build()
}

pub(super) fn render_markdown_into(
    target: &gtk4::Box,
    window: &glib::WeakRef<RnAppWindow>,
    text: &str,
    latex_font_size: u32,
) {
    while let Some(child) = target.first_child() {
        target.remove(&child);
    }
    if text.is_empty() {
        return;
    }
    for block in markdown::parse_markdown_blocks(text) {
        match block {
            MdBlock::RichText(markup) => {
                target.append(&make_rich_label(&markup));
            }
            MdBlock::Code { lang, code } => {
                target.append(&make_code_block(window, lang.as_deref(), &code));
            }
            MdBlock::DisplayMath(tex) => {
                target.append(&make_display_math_block(window, &tex, latex_font_size));
            }
            MdBlock::Table {
                headers,
                alignments,
                rows,
            } => {
                target.append(&make_table_block(&headers, &alignments, &rows));
            }
            MdBlock::Quote(markup) => {
                target.append(&make_quote_block(&markup));
            }
            MdBlock::Rule => {
                target.append(&make_rule_block());
            }
        }
    }
}

fn make_author_dot(color_hex: &str) -> gtk4::DrawingArea {
    let rgba = gdk::RGBA::parse(color_hex).unwrap_or_else(|_| gdk::RGBA::new(0.21, 0.52, 0.89, 1.0));
    let dot = gtk4::DrawingArea::builder()
        .content_width(8)
        .content_height(8)
        .valign(gtk4::Align::Center)
        .build();
    dot.set_draw_func(move |_, cx, w, h| {
        let r = (w.min(h) as f64) * 0.5;
        cx.arc(w as f64 * 0.5, h as f64 * 0.5, r, 0.0, std::f64::consts::TAU);
        cx.set_source_rgba(
            rgba.red() as f64,
            rgba.green() as f64,
            rgba.blue() as f64,
            1.0,
        );
        let _ = cx.fill();
    });
    dot
}

fn make_assistant_avatar() -> adw::Avatar {
    adw::Avatar::builder()
        .size(22)
        .icon_name("starred-symbolic")
        .show_initials(false)
        .css_classes(["ai-assistant-avatar"])
        .valign(gtk4::Align::Center)
        .build()
}

fn render_sources_row(sources: &[ChatSource]) -> Option<gtk4::FlowBox> {
    let safe: Vec<&ChatSource> = sources
        .iter()
        .filter(|s| is_safe_http_url(&s.url))
        .collect();
    if safe.is_empty() {
        return None;
    }
    let flow = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .row_spacing(4)
        .column_spacing(4)
        .max_children_per_line(6)
        .hexpand(true)
        .build();
    for src in safe {
        let label = if src.title.trim().is_empty() {
            src.url.as_str()
        } else {
            src.title.as_str()
        };
        let short: String = label.chars().take(40).collect();
        let display = if label.chars().count() > 40 {
            format!("{short}…")
        } else {
            short
        };
        let btn = gtk4::Button::builder()
            .label(&display)
            .tooltip_text(&src.url)
            .css_classes(["ai-source-chip", "flat"])
            .build();
        let url_owned = src.url.clone();
        btn.connect_clicked(move |_| {
            if is_safe_http_url(&url_owned) {
                let _ = open::that_detached(&url_owned);
            }
        });
        flow.insert(&btn, -1);
    }
    Some(flow)
}

fn build_reasoning_expander(text: &str) -> (gtk4::Expander, gtk4::Label) {
    let label = gtk4::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .margin_top(4)
        .css_classes(["monospace", "dim-label", "caption"])
        .build();
    let expander = gtk4::Expander::builder()
        .label("Рассуждения")
        .child(&label)
        .css_classes(["ai-reasoning-expander"])
        .build();
    (expander, label)
}

fn build_message_card(
    window: &glib::WeakRef<RnAppWindow>,
    msg: &ChatMessage,
    latex_font_size: u32,
) -> gtk4::Box {
    let is_user = msg.role == "user";
    let row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(4)
        .hexpand(true)
        .css_classes([if is_user {
            "ai-msg-row-user"
        } else {
            "ai-msg-row-assistant"
        }])
        .margin_start(if is_user { 36 } else { 0 })
        .margin_end(if is_user { 0 } else { 20 })
        .build();

    // Quiet Adwaita meta row sitting ABOVE the bubble (Fractal / modern libadwaita style).
    let meta = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .margin_start(if is_user { 0 } else { 4 })
        .margin_end(if is_user { 4 } else { 0 })
        .halign(if is_user {
            gtk4::Align::End
        } else {
            gtk4::Align::Start
        })
        .build();

    let time_str = format_timestamp(msg.created_at);
    if is_user {
        if !time_str.is_empty() {
            meta.append(
                &gtk4::Label::builder()
                    .label(&time_str)
                    .css_classes(["ai-msg-time", "caption", "numeric"])
                    .build(),
            );
        }
        if let Some(ctx_label) = context_kind_label(&msg.context_kind) {
            meta.append(
                &gtk4::Label::builder()
                    .label(ctx_label)
                    .css_classes(["ai-msg-meta-badge"])
                    .build(),
            );
        }
        meta.append(
            &gtk4::Label::builder()
                .label(&msg.author)
                .css_classes(["ai-msg-author", "caption"])
                .build(),
        );
        let dot_color = if !msg.author_color.is_empty() {
            msg.author_color.as_str()
        } else {
            "#3584e4"
        };
        meta.append(&make_author_dot(dot_color));
    } else {
        meta.append(&make_assistant_avatar());
        meta.append(
            &gtk4::Label::builder()
                .label(&msg.author)
                .css_classes(["ai-msg-author", "caption"])
                .build(),
        );
        if let Some(model) = msg.model.as_deref().filter(|s| !s.trim().is_empty()) {
            meta.append(
                &gtk4::Label::builder()
                    .label(model)
                    .ellipsize(pango::EllipsizeMode::End)
                    .max_width_chars(22)
                    .css_classes(["ai-msg-meta-badge"])
                    .build(),
            );
        }
        if !time_str.is_empty() {
            meta.append(
                &gtk4::Label::builder()
                    .label(&time_str)
                    .css_classes(["ai-msg-time", "caption", "numeric"])
                    .build(),
            );
        }
    }
    row.append(&meta);

    let bubble = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .halign(if is_user {
            gtk4::Align::End
        } else {
            gtk4::Align::Fill
        })
        .css_classes([if is_user {
            "ai-msg-user"
        } else {
            "ai-msg-assistant"
        }])
        .build();

    if let Some(reasoning) = msg.reasoning.as_deref().filter(|s| !s.trim().is_empty()) {
        let (expander, _) = build_reasoning_expander(reasoning);
        bubble.append(&expander);
    }

    let body_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(6)
        .hexpand(!is_user)
        .build();
    render_markdown_into(&body_box, window, &msg.content, latex_font_size);
    bubble.append(&body_box);

    if let Some(sources_row) = render_sources_row(&msg.sources) {
        bubble.append(&sources_row);
    }

    row.append(&bubble);

    if !is_user && !msg.content.is_empty() {
        let actions = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(2)
            .halign(gtk4::Align::Start)
            .margin_start(4)
            .css_classes(["ai-msg-actions"])
            .build();
        let copy_btn = gtk4::Button::builder()
            .icon_name("edit-copy-symbolic")
            .label("Копировать")
            .css_classes(["flat", "ai-inline-btn"])
            .tooltip_text("Копировать ответ (Markdown)")
            .build();
        let raw_md = msg.content.clone();
        let weak_win = window.clone();
        copy_btn.connect_clicked(move |_| {
            if let Some(win) = weak_win.upgrade() {
                win.clipboard().set_text(&raw_md);
                win.overlays()
                    .dispatch_toast_text("Ответ скопирован", Some(Duration::from_secs(2)));
            }
        });
        actions.append(&copy_btn);
        row.append(&actions);
    }

    row
}

struct StreamingState {
    thread_key: String,
    thread_id: String,
    content: String,
    reasoning: String,
    sources: Vec<ChatSource>,
    dirty: bool,
    flush_scheduled: bool,
    card: gtk4::Box,
    reasoning_expander: gtk4::Expander,
    reasoning_label: gtk4::Label,
    body_box: gtk4::Box,
    sources_container: gtk4::Box,
    placeholder_label: gtk4::Label,
}

impl StreamingState {
    fn new(thread_key: String, thread_id: String, model: &str) -> Self {
        let card = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .hexpand(true)
            .margin_end(20)
            .css_classes(["ai-msg-row-assistant"])
            .build();

        let meta = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .margin_start(4)
            .build();
        meta.append(&make_assistant_avatar());
        meta.append(
            &gtk4::Label::builder()
                .label("AI")
                .css_classes(["ai-msg-author", "caption"])
                .build(),
        );
        if !model.is_empty() {
            meta.append(
                &gtk4::Label::builder()
                    .label(model)
                    .ellipsize(pango::EllipsizeMode::End)
                    .max_width_chars(22)
                    .css_classes(["ai-msg-meta-badge"])
                    .build(),
            );
        }
        let spinner = gtk4::Spinner::builder()
            .spinning(true)
            .valign(gtk4::Align::Center)
            .build();
        meta.append(&spinner);
        card.append(&meta);

        let bubble = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .css_classes(["ai-msg-assistant"])
            .build();

        let (reasoning_expander, reasoning_label) = build_reasoning_expander("");
        reasoning_expander.set_visible(false);
        bubble.append(&reasoning_expander);

        let placeholder_label = gtk4::Label::builder()
            .label("Печатает…")
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        bubble.append(&placeholder_label);

        let body_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .hexpand(true)
            .build();
        bubble.append(&body_box);

        let sources_container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .visible(false)
            .build();
        bubble.append(&sources_container);

        card.append(&bubble);

        Self {
            thread_key,
            thread_id,
            content: String::new(),
            reasoning: String::new(),
            sources: Vec::new(),
            dirty: false,
            flush_scheduled: false,
            card,
            reasoning_expander,
            reasoning_label,
            body_box,
            sources_container,
            placeholder_label,
        }
    }

    fn apply_chunk(&mut self, chunk: StreamChunk) {
        if !chunk.text_delta.is_empty() {
            self.content.push_str(&chunk.text_delta);
            self.dirty = true;
        }
        if !chunk.reasoning_delta.is_empty() {
            self.reasoning.push_str(&chunk.reasoning_delta);
            self.dirty = true;
        }
        for src in chunk.sources {
            if !src.url.trim().is_empty()
                && !self.sources.iter().any(|existing| existing.url == src.url)
            {
                self.sources.push(src);
                self.dirty = true;
            }
        }
    }

    fn flush_to_ui(&mut self, window: &glib::WeakRef<RnAppWindow>, latex_font_size: u32) {
        self.dirty = false;
        let has_content = !self.content.is_empty();
        let has_reasoning = !self.reasoning.is_empty();
        self.placeholder_label.set_visible(!has_content && !has_reasoning);

        if has_reasoning {
            self.reasoning_expander.set_visible(true);
            self.reasoning_label.set_text(&self.reasoning);
        }
        if has_content {
            render_markdown_into(&self.body_box, window, &self.content, latex_font_size);
        }
        while let Some(child) = self.sources_container.first_child() {
            self.sources_container.remove(&child);
        }
        if let Some(row) = render_sources_row(&self.sources) {
            self.sources_container.append(&row);
            self.sources_container.set_visible(true);
        } else {
            self.sources_container.set_visible(false);
        }
    }
}

pub(crate) struct AiChatController {
    window: glib::WeakRef<RnAppWindow>,
    root: gtk4::Box,
    status_badge: gtk4::Label,
    thread_menu_btn: gtk4::MenuButton,
    thread_menu_label: gtk4::Label,
    thread_menu_count: gtk4::Label,
    thread_popover: gtk4::Popover,
    thread_list_box: gtk4::Box,
    new_thread_btn: gtk4::Button,
    model_dropdown: gtk4::DropDown,
    refresh_models_btn: gtk4::Button,
    clear_btn: gtk4::Button,
    hint_banner: gtk4::Box,
    feed_scroller: gtk4::ScrolledWindow,
    feed_box: gtk4::Box,
    empty_state: adw::StatusPage,
    context_dropdown: gtk4::DropDown,
    region_capture_btn: gtk4::ToggleButton,
    region_preview_bar: gtk4::Box,
    region_preview_pic: gtk4::Picture,
    region_preview_label: gtk4::Label,
    region_preview_clear_btn: gtk4::Button,
    reasoning_dropdown: gtk4::DropDown,
    web_search_toggle: gtk4::ToggleButton,
    composer_view: gtk4::TextView,
    send_btn: gtk4::Button,

    profiles: RefCell<Vec<AiProviderProfile>>,
    active_profile_id: RefCell<String>,
    text_font_size: Cell<u32>,
    latex_font_size: Cell<u32>,
    doc_threads: RefCell<HashMap<String, Vec<ChatThread>>>,
    server_threads: RefCell<HashSet<(String, String)>>,
    draft_keys: RefCell<Vec<(glib::WeakRef<RnCanvas>, String)>>,
    current_thread_key: RefCell<Option<String>>,
    current_thread_id: RefCell<String>,
    syncing_controls: Cell<bool>,
    in_flight_cancel: RefCell<Option<Arc<AtomicBool>>>,
    streaming: RefCell<Option<Rc<RefCell<StreamingState>>>>,
    pending_region: RefCell<Option<crate::canvas::AiCapturedRegion>>,
}

impl fmt::Debug for AiChatController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiChatController")
            .field("active_profile_id", &self.active_profile_id.borrow())
            .field("current_thread_key", &self.current_thread_key.borrow())
            .field("current_thread_id", &self.current_thread_id.borrow())
            .field("streaming", &self.in_flight_cancel.borrow().is_some())
            .finish()
    }
}

impl AiChatController {
    pub(crate) fn new(appwindow: &RnAppWindow) -> Rc<Self> {
        let (profiles, active_profile_id) = load_profiles_state();
        let (text_font_size, latex_font_size) = localsettings::load_ai_font_sizes();
        apply_text_font_css(text_font_size);

        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .hexpand(true)
            .vexpand(true)
            .css_classes(["ai-chat-panel"])
            .build();

        // === Header bar ===
        let header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .css_classes(["ai-panel-header"])
            .build();

        let header_top = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .build();

        let title = gtk4::Label::builder()
            .label("ИИ-чат")
            .css_classes(["heading"])
            .xalign(0.0)
            .build();

        let status_badge = gtk4::Label::builder()
            .label("Локально")
            .css_classes(["ai-status-badge"])
            .valign(gtk4::Align::Center)
            .build();

        let top_spacer = gtk4::Box::builder().hexpand(true).build();

        let settings_btn = gtk4::Button::builder()
            .icon_name("emblem-system-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Настройки провайдеров ИИ")
            .build();

        let clear_btn = gtk4::Button::builder()
            .icon_name("user-trash-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Очистить чат")
            .build();

        header_top.append(&title);
        header_top.append(&status_badge);
        header_top.append(&top_spacer);
        header_top.append(&settings_btn);
        header_top.append(&clear_btn);

        // Thread switcher bar
        let header_threads = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(4)
            .build();

        let thread_menu_inner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .hexpand(true)
            .build();
        let thread_menu_icon = gtk4::Image::builder()
            .icon_name("chat-message-new-symbolic")
            .pixel_size(14)
            .css_classes(["dim-label"])
            .build();
        let thread_menu_label = gtk4::Label::builder()
            .label(DEFAULT_THREAD_TITLE)
            .ellipsize(pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .build();
        let thread_menu_count = gtk4::Label::builder()
            .css_classes(["ai-msg-meta-badge", "numeric"])
            .visible(false)
            .valign(gtk4::Align::Center)
            .build();
        let thread_menu_arrow = gtk4::Image::builder()
            .icon_name("pan-down-symbolic")
            .pixel_size(14)
            .css_classes(["dim-label"])
            .build();
        thread_menu_inner.append(&thread_menu_icon);
        thread_menu_inner.append(&thread_menu_label);
        thread_menu_inner.append(&thread_menu_count);
        thread_menu_inner.append(&thread_menu_arrow);

        let thread_popover_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .width_request(290)
            .build();
        let popover_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .margin_start(4)
            .margin_end(2)
            .build();
        let popover_title = gtk4::Label::builder()
            .label("История чатов")
            .css_classes(["heading", "caption"])
            .xalign(0.0)
            .hexpand(true)
            .build();
        let popover_new_btn = gtk4::Button::builder()
            .icon_name("list-add-symbolic")
            .label(NEW_THREAD_TITLE)
            .css_classes(["suggested-action", "ai-inline-btn"])
            .tooltip_text("Создать новый диалог")
            .build();
        popover_header.append(&popover_title);
        popover_header.append(&popover_new_btn);

        let popover_sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);

        let thread_list_scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .max_content_height(340)
            .propagate_natural_height(true)
            .build();
        let thread_list_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(2)
            .build();
        thread_list_scroller.set_child(Some(&thread_list_box));

        thread_popover_box.append(&popover_header);
        thread_popover_box.append(&popover_sep);
        thread_popover_box.append(&thread_list_scroller);

        let thread_popover = gtk4::Popover::builder()
            .child(&thread_popover_box)
            .has_arrow(true)
            .css_classes(["ai-thread-popover"])
            .build();

        let thread_menu_btn = gtk4::MenuButton::builder()
            .child(&thread_menu_inner)
            .popover(&thread_popover)
            .css_classes(["flat", "ai-thread-btn"])
            .hexpand(true)
            .tooltip_text("Переключить или управлять диалогами")
            .build();

        let new_thread_btn = gtk4::Button::builder()
            .icon_name("list-add-symbolic")
            .css_classes(["flat", "circular"])
            .tooltip_text("Новый диалог")
            .build();

        header_threads.append(&thread_menu_btn);
        header_threads.append(&new_thread_btn);

        let header_models = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(4)
            .build();

        let model_dropdown = build_string_dropdown(&[], true);
        model_dropdown.set_hexpand(true);
        model_dropdown.set_tooltip_text(Some("Выбор модели"));

        let refresh_models_btn = gtk4::Button::builder()
            .icon_name("view-refresh-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Обновить список моделей")
            .build();

        header_models.append(&model_dropdown);
        header_models.append(&refresh_models_btn);

        header.append(&header_top);
        header.append(&header_threads);
        header.append(&header_models);
        root.append(&header);

        // === Unconfigured hint banner ===
        let hint_banner = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_start(10)
            .margin_end(10)
            .margin_top(8)
            .css_classes(["ai-hint-banner"])
            .visible(false)
            .build();

        let hint_label = gtk4::Label::builder()
            .label("Укажите модель и API-ключ в настройках (ключ не обязателен для Ollama / LM Studio).")
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["caption"])
            .build();
        let hint_settings_btn = gtk4::Button::builder()
            .label("Настроить")
            .css_classes(["suggested-action"])
            .valign(gtk4::Align::Center)
            .build();
        hint_banner.append(&hint_label);
        hint_banner.append(&hint_settings_btn);
        root.append(&hint_banner);

        // === Message feed ===
        let feed_scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .build();

        let feed_outer = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .margin_start(12)
            .margin_end(12)
            .margin_top(14)
            .margin_bottom(14)
            .spacing(12)
            .build();

        let empty_state = adw::StatusPage::builder()
            .icon_name("chat-message-new-symbolic")
            .title("Спросите что-нибудь")
            .description("Выделите область кнопкой «Область» или подключите весь документ.")
            .css_classes(["compact", "ai-empty-state"])
            .vexpand(true)
            .build();

        let feed_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(14)
            .build();

        feed_outer.append(&empty_state);
        feed_outer.append(&feed_box);
        feed_scroller.set_child(Some(&feed_outer));
        root.append(&feed_scroller);

        // === Composer area ===
        let composer = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .css_classes(["ai-composer"])
            .build();

        let controls_row = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(4)
            .build();

        let region_capture_btn = gtk4::ToggleButton::builder()
            .icon_name("selection-mode-symbolic")
            .label("Область")
            .tooltip_text("Выделить область холста как скриншот (Esc — отмена)")
            .css_classes(["ai-region-capture-btn"])
            .build();

        let region_preview_bar = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .visible(false)
            .css_classes(["ai-region-preview"])
            .build();
        let region_preview_pic = gtk4::Picture::builder()
            .width_request(56)
            .height_request(38)
            .can_shrink(true)
            .content_fit(gtk4::ContentFit::Contain)
            .css_classes(["ai-region-thumb"])
            .build();
        let region_preview_label = gtk4::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .css_classes(["caption", "dim-label"])
            .build();
        let region_preview_clear_btn = gtk4::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Убрать прикреплённую область")
            .css_classes(["flat", "circular", "ai-inline-btn"])
            .build();
        region_preview_bar.append(&region_preview_pic);
        region_preview_bar.append(&region_preview_label);
        region_preview_bar.append(&region_preview_clear_btn);

        let context_dropdown = build_string_dropdown(CONTEXT_LABELS, false);
        context_dropdown.set_tooltip_text(Some("Дополнительный контекст документа"));
        context_dropdown.set_selected(0);

        let reasoning_labels: Vec<&str> =
            ReasoningEffort::all().iter().map(|r| r.as_label()).collect();
        let reasoning_dropdown = build_string_dropdown(&reasoning_labels, false);
        reasoning_dropdown.set_tooltip_text(Some("Уровень рассуждений"));

        let web_search_toggle = gtk4::ToggleButton::builder()
            .icon_name("web-browser-symbolic")
            .label("Поиск")
            .tooltip_text("Веб-поиск (Gemini Google Search / OpenAI web_search_options)")
            .css_classes(["flat", "ai-inline-toggle"])
            .build();

        controls_row.append(&region_capture_btn);
        controls_row.append(&context_dropdown);
        controls_row.append(&reasoning_dropdown);
        controls_row.append(&web_search_toggle);

        let input_frame = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .css_classes(["ai-composer-frame"])
            .build();

        let input_scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .min_content_height(44)
            .max_content_height(132)
            .hexpand(true)
            .propagate_natural_height(true)
            .build();

        let composer_view = gtk4::TextView::builder()
            .wrap_mode(gtk4::WrapMode::WordChar)
            .accepts_tab(false)
            .top_margin(6)
            .bottom_margin(6)
            .left_margin(6)
            .right_margin(6)
            .tooltip_text("Enter — отправить, Shift+Enter — новая строка")
            .build();
        composer_view.add_css_class("ai-composer-textview");
        input_scroller.set_child(Some(&composer_view));

        let send_btn = gtk4::Button::builder()
            .icon_name("go-up-symbolic")
            .css_classes(["suggested-action", "circular"])
            .valign(gtk4::Align::End)
            .margin_bottom(4)
            .tooltip_text("Отправить (Enter)")
            .build();

        input_frame.append(&input_scroller);
        input_frame.append(&send_btn);

        composer.append(&region_preview_bar);
        composer.append(&controls_row);
        composer.append(&input_frame);
        root.append(&composer);

        let controller = Rc::new(Self {
            window: appwindow.downgrade(),
            root,
            status_badge,
            thread_menu_btn,
            thread_menu_label,
            thread_menu_count,
            thread_popover,
            thread_list_box,
            new_thread_btn,
            model_dropdown,
            refresh_models_btn,
            clear_btn,
            hint_banner,
            feed_scroller,
            feed_box,
            empty_state,
            context_dropdown,
            region_capture_btn,
            region_preview_bar,
            region_preview_pic,
            region_preview_label,
            region_preview_clear_btn,
            reasoning_dropdown,
            web_search_toggle,
            composer_view,
            send_btn,

            profiles: RefCell::new(profiles),
            active_profile_id: RefCell::new(active_profile_id),
            text_font_size: Cell::new(text_font_size),
            latex_font_size: Cell::new(latex_font_size),
            doc_threads: RefCell::new(HashMap::new()),
            server_threads: RefCell::new(HashSet::new()),
            draft_keys: RefCell::new(Vec::new()),
            current_thread_key: RefCell::new(None),
            current_thread_id: RefCell::new(DEFAULT_THREAD_ID.to_owned()),
            syncing_controls: Cell::new(false),
            in_flight_cancel: RefCell::new(None),
            streaming: RefCell::new(None),
            pending_region: RefCell::new(None),
        });

        controller.sync_controls_from_active_profile();
        controller.connect_signals(&settings_btn, &hint_settings_btn, &popover_new_btn);
        controller.refresh_context();
        super::register_controller(&controller);
        controller
    }

    pub(crate) fn root(&self) -> &gtk4::Box {
        &self.root
    }

    pub(crate) fn focus_composer(&self) {
        self.composer_view.grab_focus();
    }

    pub(crate) fn cancel_streaming(&self) {
        if let Some(cancel) = self.in_flight_cancel.borrow().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn connect_signals(
        self: &Rc<Self>,
        settings_btn: &gtk4::Button,
        hint_settings_btn: &gtk4::Button,
        popover_new_btn: &gtk4::Button,
    ) {
        let ctrl = self.clone();
        settings_btn.connect_clicked(move |_| ctrl.open_settings_dialog());

        let ctrl = self.clone();
        hint_settings_btn.connect_clicked(move |_| ctrl.open_settings_dialog());

        let ctrl = self.clone();
        self.new_thread_btn
            .connect_clicked(move |_| ctrl.create_new_thread());

        let ctrl = self.clone();
        popover_new_btn.connect_clicked(move |_| {
            ctrl.thread_popover.popdown();
            ctrl.create_new_thread();
        });

        let ctrl = self.clone();
        self.thread_popover
            .connect_show(move |_| ctrl.rebuild_thread_popover());

        let weak_ctrl = Rc::downgrade(self);
        adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(ctrl) = weak_ctrl.upgrade() {
                if ctrl.current_thread_key.borrow().is_some() {
                    ctrl.render_messages();
                }
                if let Some(st) = ctrl.streaming.borrow().as_ref() {
                    st.borrow_mut()
                        .flush_to_ui(&ctrl.window, ctrl.latex_font_size.get());
                }
            }
        });

        let ctrl = self.clone();
        self.refresh_models_btn
            .connect_clicked(move |_| ctrl.refresh_models());

        let ctrl = self.clone();
        self.clear_btn.connect_clicked(move |_| ctrl.confirm_clear());

        let ctrl = self.clone();
        self.model_dropdown.connect_selected_notify(move |dd| {
            if ctrl.syncing_controls.get() {
                return;
            }
            let Some(item) = dd
                .selected_item()
                .and_then(|o| o.downcast::<gtk4::StringObject>().ok())
            else {
                return;
            };
            let selected = item.string().to_string();
            ctrl.update_active_profile(|p| {
                p.selected_model = selected;
            });
            ctrl.update_hint_banner();
        });

        let ctrl = self.clone();
        self.region_capture_btn.connect_toggled(move |btn| {
            if ctrl.syncing_controls.get() {
                return;
            }
            let Some(canvas) = ctrl.active_canvas() else {
                ctrl.syncing_controls.set(true);
                btn.set_active(false);
                ctrl.syncing_controls.set(false);
                return;
            };
            if btn.is_active() {
                let ctrl_done = ctrl.clone();
                canvas.begin_ai_region_capture(move |captured| {
                    ctrl_done.syncing_controls.set(true);
                    ctrl_done.region_capture_btn.set_active(false);
                    ctrl_done.syncing_controls.set(false);
                    if let Some(region) = captured {
                        ctrl_done.set_pending_region(Some(region));
                        ctrl_done.focus_composer();
                    }
                });
            } else if canvas.is_ai_region_capture_active() {
                canvas.cancel_ai_region_capture();
            }
        });

        let ctrl = self.clone();
        self.region_preview_clear_btn.connect_clicked(move |_| {
            ctrl.set_pending_region(None);
        });

        let ctrl = self.clone();
        self.reasoning_dropdown.connect_selected_notify(move |dd| {
            if ctrl.syncing_controls.get() {
                return;
            }
            let effort = reasoning_from_index(dd.selected());
            ctrl.update_active_profile(|p| {
                p.reasoning_effort = effort;
            });
        });

        let ctrl = self.clone();
        self.web_search_toggle.connect_toggled(move |btn| {
            if ctrl.syncing_controls.get() {
                return;
            }
            let enabled = btn.is_active();
            ctrl.update_active_profile(|p| {
                p.web_search_enabled = enabled;
            });
        });

        let ctrl = self.clone();
        self.send_btn.connect_clicked(move |_| {
            if ctrl.in_flight_cancel.borrow().is_some() {
                ctrl.cancel_streaming();
            } else {
                ctrl.send_prompt();
            }
        });

        let key_ctrl = gtk4::EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let ctrl = self.clone();
        key_ctrl.connect_key_pressed(move |_, keyval, _, state| {
            if matches!(keyval, gdk::Key::Return | gdk::Key::KP_Enter)
                && !state.contains(gdk::ModifierType::SHIFT_MASK)
                && !state.contains(gdk::ModifierType::CONTROL_MASK)
            {
                if ctrl.in_flight_cancel.borrow().is_none() {
                    ctrl.send_prompt();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.composer_view.add_controller(key_ctrl);
    }

    fn set_pending_region(&self, region: Option<crate::canvas::AiCapturedRegion>) {
        if let Some(ref reg) = region {
            let bytes = glib::Bytes::from(&reg.png_bytes);
            if let Ok(tex) = gdk::Texture::from_bytes(&bytes) {
                self.region_preview_pic.set_paintable(Some(&tex));
            }
            let mut label = format!("Область {}×{} px", reg.width, reg.height);
            if reg.extracted_text.is_some() {
                label.push_str(" + текст");
            }
            self.region_preview_label.set_label(&label);
            self.region_preview_bar.set_visible(true);
        } else {
            self.region_preview_pic.set_paintable(gdk::Paintable::NONE);
            self.region_preview_label.set_label("");
            self.region_preview_bar.set_visible(false);
        }
        *self.pending_region.borrow_mut() = region;
    }

    pub(crate) fn active_profile(&self) -> AiProviderProfile {
        let profiles = self.profiles.borrow();
        let active_id = self.active_profile_id.borrow();
        profiles
            .iter()
            .find(|p| p.id == *active_id)
            .or_else(|| profiles.first())
            .cloned()
            .unwrap_or_default()
    }

    fn update_active_profile(&self, f: impl FnOnce(&mut AiProviderProfile)) {
        let active_id = self.active_profile_id.borrow().clone();
        let mut profiles = self.profiles.borrow_mut();
        if let Some(profile) = profiles.iter_mut().find(|p| p.id == active_id) {
            f(profile);
            save_profiles_state(&profiles, &active_id);
        }
    }

    fn sync_controls_from_active_profile(&self) {
        self.syncing_controls.set(true);
        let profile = self.active_profile();

        let mut models = profile.cached_models.clone();
        let selected_trimmed = profile.selected_model.trim();
        if !selected_trimmed.is_empty() && !models.iter().any(|m| m == selected_trimmed) {
            models.insert(0, selected_trimmed.to_owned());
        }
        let str_refs: Vec<&str> = models.iter().map(String::as_str).collect();
        let list = gtk4::StringList::new(&str_refs);
        self.model_dropdown.set_model(Some(&list));
        if let Some(pos) = models.iter().position(|m| m == selected_trimmed) {
            self.model_dropdown.set_selected(pos as u32);
        } else if !models.is_empty() {
            self.model_dropdown.set_selected(0);
        }
        self.model_dropdown.set_sensitive(!models.is_empty());

        self.reasoning_dropdown
            .set_selected(reasoning_to_index(profile.reasoning_effort));
        self.web_search_toggle
            .set_active(profile.web_search_enabled);

        self.syncing_controls.set(false);
        self.update_hint_banner();
    }

    fn update_hint_banner(&self) {
        let profile = self.active_profile();
        let needs_model = profile.selected_model.trim().is_empty();
        self.hint_banner.set_visible(needs_model);
    }

    fn set_streaming_ui(&self, streaming: bool) {
        if streaming {
            self.send_btn.set_icon_name("media-playback-stop-symbolic");
            self.send_btn.remove_css_class("suggested-action");
            self.send_btn.add_css_class("destructive-action");
            self.send_btn.set_tooltip_text(Some("Остановить генерацию"));
        } else {
            self.send_btn.set_icon_name("go-up-symbolic");
            self.send_btn.remove_css_class("destructive-action");
            self.send_btn.add_css_class("suggested-action");
            self.send_btn.set_tooltip_text(Some("Отправить (Enter)"));
        }
    }

    fn active_canvas(&self) -> Option<RnCanvas> {
        self.window.upgrade().and_then(|w| w.active_tab_canvas())
    }

    fn draft_key_for_canvas(&self, canvas: &RnCanvas) -> String {
        let mut keys = self.draft_keys.borrow_mut();
        keys.retain(|(weak, _)| weak.upgrade().is_some());
        if let Some((_, key)) = keys.iter().find(|(weak, _)| weak.upgrade().as_ref() == Some(canvas))
        {
            return key.clone();
        }
        let key = format!("draft:{}", uuid::Uuid::new_v4());
        keys.push((canvas.downgrade(), key.clone()));
        key
    }

    fn existing_draft_key_for_canvas(&self, canvas: &RnCanvas) -> Option<String> {
        let keys = self.draft_keys.borrow();
        keys.iter()
            .find(|(weak, _)| weak.upgrade().as_ref() == Some(canvas))
            .map(|(_, key)| key.clone())
    }

    fn thread_key_for_canvas(&self, canvas: &RnCanvas) -> String {
        if let Some(url) = active_room_url(canvas) {
            return url;
        }
        if let Some(path) = canvas.output_file().and_then(|f| f.path()) {
            let file_key = format!("file:{}", path.display());
            if let Some(draft_key) = self.existing_draft_key_for_canvas(canvas) {
                let mut docs = self.doc_threads.borrow_mut();
                if !docs.contains_key(&file_key)
                    && let Some(draft_threads) = docs.remove(&draft_key)
                    && draft_threads.iter().any(|t| !t.messages.is_empty())
                    && store::load_threads(&file_key).is_empty()
                {
                    let _ = store::save_threads(&file_key, &draft_threads);
                    let _ = store::delete_thread_storage(&draft_key);
                    docs.insert(file_key.clone(), draft_threads);
                }
            }
            return file_key;
        }
        self.draft_key_for_canvas(canvas)
    }

    fn ensure_doc_loaded(&self, key: &str) {
        let mut docs = self.doc_threads.borrow_mut();
        if !docs.contains_key(key) {
            let mut loaded = store::load_threads(key);
            sort_threads_newest_first(&mut loaded);
            docs.insert(key.to_owned(), loaded);
        }
    }

    fn sync_current_thread_id_for_doc(&self, doc_key: &str) -> bool {
        let current_id = self.current_thread_id.borrow().clone();
        let next_id = {
            let docs = self.doc_threads.borrow();
            match docs.get(doc_key) {
                Some(threads) if !threads.is_empty() => {
                    if threads.iter().any(|t| t.id == current_id) {
                        current_id.clone()
                    } else {
                        threads[0].id.clone()
                    }
                }
                _ => DEFAULT_THREAD_ID.to_owned(),
            }
        };
        if next_id != current_id {
            *self.current_thread_id.borrow_mut() = next_id;
            true
        } else {
            false
        }
    }

    fn refresh_thread_switcher(&self) {
        let current_key = self.current_thread_key.borrow().clone();
        let current_id = self.current_thread_id.borrow().clone();
        let (title, count) = if let Some(key) = current_key.as_deref() {
            let docs = self.doc_threads.borrow();
            if let Some(thread) = docs
                .get(key)
                .and_then(|list| list.iter().find(|t| t.id == current_id))
            {
                let t = thread.title.trim();
                let title = if t.is_empty() {
                    if thread.id == DEFAULT_THREAD_ID {
                        DEFAULT_THREAD_TITLE.to_owned()
                    } else {
                        NEW_THREAD_TITLE.to_owned()
                    }
                } else {
                    t.to_owned()
                };
                (title, thread.messages.len())
            } else {
                let fallback = if current_id == DEFAULT_THREAD_ID {
                    DEFAULT_THREAD_TITLE
                } else {
                    NEW_THREAD_TITLE
                };
                (fallback.to_owned(), 0)
            }
        } else {
            (DEFAULT_THREAD_TITLE.to_owned(), 0)
        };

        self.thread_menu_label.set_label(&title);
        if count > 0 {
            self.thread_menu_count.set_label(&count.to_string());
            self.thread_menu_count.set_visible(true);
        } else {
            self.thread_menu_count.set_visible(false);
        }
        self.update_clear_button();
    }

    fn update_clear_button(&self) {
        let Some(canvas) = self.active_canvas() else {
            self.clear_btn.set_sensitive(false);
            self.clear_btn
                .set_tooltip_text(Some("Нет открытого документа"));
            return;
        };
        let current_tid = self.current_thread_id.borrow().clone();
        let can_manage = can_manage_chat_thread(&canvas, &current_tid);
        self.clear_btn.set_sensitive(can_manage);
        self.clear_btn.set_tooltip_text(Some(if can_manage {
            "Очистить этот чат"
        } else {
            "Очистить чат может только его создатель"
        }));
    }

    fn rebuild_thread_popover(self: &Rc<Self>) {
        while let Some(child) = self.thread_list_box.first_child() {
            self.thread_list_box.remove(&child);
        }

        let Some(doc_key) = self.current_thread_key.borrow().clone() else {
            let empty = gtk4::Label::builder()
                .label("Нет открытого документа")
                .css_classes(["dim-label", "caption"])
                .margin_top(8)
                .margin_bottom(8)
                .build();
            self.thread_list_box.append(&empty);
            return;
        };

        let active_canvas = self.active_canvas();
        let current_id = self.current_thread_id.borrow().clone();

        let snapshot: Vec<(String, String, usize, i64)> = {
            let docs = self.doc_threads.borrow();
            docs.get(&doc_key)
                .map(|list| {
                    list.iter()
                        .map(|t| {
                            let title = if t.title.trim().is_empty() {
                                if t.id == DEFAULT_THREAD_ID {
                                    DEFAULT_THREAD_TITLE.to_owned()
                                } else {
                                    NEW_THREAD_TITLE.to_owned()
                                }
                            } else {
                                t.title.trim().to_owned()
                            };
                            (t.id.clone(), title, t.messages.len(), t.updated_at)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        if snapshot.is_empty() {
            let empty = gtk4::Label::builder()
                .label("Пока нет сохранённых диалогов")
                .css_classes(["dim-label", "caption"])
                .margin_top(8)
                .margin_bottom(8)
                .build();
            self.thread_list_box.append(&empty);
            return;
        }

        for (tid, title, msg_count, updated_at) in snapshot {
            let is_active = tid == current_id;
            let row = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(2)
                .css_classes(if is_active {
                    vec!["ai-thread-row", "active"]
                } else {
                    vec!["ai-thread-row"]
                })
                .build();

            let select_btn = gtk4::Button::builder()
                .css_classes(["flat", "ai-thread-row-btn"])
                .hexpand(true)
                .build();
            let select_inner = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(6)
                .build();
            let check = gtk4::Image::builder()
                .icon_name("object-select-symbolic")
                .pixel_size(14)
                .opacity(if is_active { 1.0 } else { 0.0 })
                .css_classes(["ai-thread-check"])
                .build();
            let title_label = gtk4::Label::builder()
                .label(&title)
                .ellipsize(pango::EllipsizeMode::End)
                .max_width_chars(22)
                .xalign(0.0)
                .hexpand(true)
                .build();
            select_inner.append(&check);
            select_inner.append(&title_label);
            if msg_count > 0 {
                select_inner.append(
                    &gtk4::Label::builder()
                        .label(msg_count.to_string())
                        .css_classes(["ai-msg-meta-badge", "numeric"])
                        .valign(gtk4::Align::Center)
                        .build(),
                );
            }
            let ts_str = format_thread_timestamp(updated_at);
            if !ts_str.is_empty() {
                select_inner.append(
                    &gtk4::Label::builder()
                        .label(&ts_str)
                        .css_classes(["ai-msg-time", "caption", "numeric"])
                        .valign(gtk4::Align::Center)
                        .build(),
                );
            }
            select_btn.set_child(Some(&select_inner));

            let ctrl_sel = self.clone();
            let tid_sel = tid.clone();
            select_btn.connect_clicked(move |_| {
                ctrl_sel.thread_popover.popdown();
                if *ctrl_sel.current_thread_id.borrow() != tid_sel {
                    *ctrl_sel.current_thread_id.borrow_mut() = tid_sel.clone();
                    ctrl_sel.refresh_thread_switcher();
                    ctrl_sel.render_messages();
                }
            });

            let rename_btn = gtk4::Button::builder()
                .icon_name("document-edit-symbolic")
                .css_classes(["flat", "circular", "ai-inline-btn"])
                .tooltip_text("Переименовать чат")
                .valign(gtk4::Align::Center)
                .build();
            let ctrl_ren = self.clone();
            let key_ren = doc_key.clone();
            let tid_ren = tid.clone();
            let title_ren = title.clone();
            rename_btn.connect_clicked(move |_| {
                ctrl_ren.thread_popover.popdown();
                ctrl_ren.prompt_rename_thread(key_ren.clone(), tid_ren.clone(), title_ren.clone());
            });

            let can_delete = active_canvas
                .as_ref()
                .is_some_and(|c| can_manage_chat_thread(c, &tid));
            let delete_btn = gtk4::Button::builder()
                .icon_name("user-trash-symbolic")
                .css_classes(["flat", "circular", "ai-inline-btn", "flat-destructive-action"])
                .sensitive(can_delete)
                .tooltip_text(if can_delete {
                    "Удалить чат"
                } else {
                    "Удалить чат может только его создатель"
                })
                .valign(gtk4::Align::Center)
                .build();
            let ctrl_del = self.clone();
            let key_del = doc_key.clone();
            let tid_del = tid.clone();
            let title_del = title.clone();
            delete_btn.connect_clicked(move |_| {
                ctrl_del.thread_popover.popdown();
                ctrl_del.confirm_delete_thread(key_del.clone(), tid_del.clone(), title_del.clone());
            });

            row.append(&select_btn);
            row.append(&rename_btn);
            row.append(&delete_btn);
            self.thread_list_box.append(&row);
        }
    }

    fn create_new_thread(self: &Rc<Self>) {
        let Some(canvas) = self.active_canvas() else {
            return;
        };
        let doc_key = self.thread_key_for_canvas(&canvas);
        self.ensure_doc_loaded(&doc_key);

        let now = chrono::Utc::now().timestamp();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let thread = ChatThread::new(thread_id.clone(), NEW_THREAD_TITLE, now);
        {
            let mut docs = self.doc_threads.borrow_mut();
            let list = docs.entry(doc_key.clone()).or_default();
            list.push(thread.clone());
            sort_threads_newest_first(list);
            save_or_delete_threads(&doc_key, list);
        }
        if let Some(url) = active_room_url(&canvas)
            && let Ok(mut val) = serde_json::to_value(&thread)
        {
            let (owner_key, owner_hash) = generate_thread_owner_pair();
            localsettings::save_ai_thread_owner_key(&url, &thread.id, &owner_key);
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "owner_hash".to_owned(),
                    serde_json::Value::String(owner_hash),
                );
            }
            collaboration::create_room_chat_thread(&canvas, val);
            self.server_threads
                .borrow_mut()
                .insert((url, thread.id.clone()));
        }

        *self.current_thread_key.borrow_mut() = Some(doc_key);
        *self.current_thread_id.borrow_mut() = thread_id;
        self.refresh_thread_switcher();
        self.render_messages();
        self.focus_composer();
    }

    fn prompt_rename_thread(
        self: &Rc<Self>,
        doc_key: String,
        thread_id: String,
        current_title: String,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let entry = gtk4::Entry::builder()
            .text(&current_title)
            .activates_default(true)
            .placeholder_text("Название чата")
            .build();
        entry.select_region(0, -1);

        let dialog = adw::AlertDialog::builder()
            .heading("Переименовать чат")
            .extra_child(&entry)
            .build();
        dialog.add_responses(&[("cancel", "Отмена"), ("rename", "Сохранить")]);
        dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("rename"));
        dialog.set_close_response("cancel");
        dialog.connect_map(clone!(
            #[weak]
            entry,
            move |_| {
                entry.grab_focus();
            }
        ));

        let ctrl = self.clone();
        glib::spawn_future_local(async move {
            let response = dialog.choose_future(Some(&window)).await;
            if response != "rename" {
                return;
            }
            let new_title = entry.text().trim().to_owned();
            if new_title.is_empty() {
                return;
            }
            let changed = {
                let mut docs = ctrl.doc_threads.borrow_mut();
                if let Some(list) = docs.get_mut(&doc_key)
                    && let Some(thread) = list.iter_mut().find(|t| t.id == thread_id)
                    && thread.title != new_title
                {
                    thread.title = new_title.clone();
                    thread.updated_at = thread.updated_at.max(chrono::Utc::now().timestamp());
                    sort_threads_newest_first(list);
                    save_or_delete_threads(&doc_key, list);
                    true
                } else {
                    false
                }
            };
            if changed {
                if ctrl.current_thread_key.borrow().as_deref() == Some(doc_key.as_str()) {
                    ctrl.refresh_thread_switcher();
                }
                if let Some(canvas) = ctrl.active_canvas()
                    && ctrl.thread_key_for_canvas(&canvas) == doc_key
                    && active_room_url(&canvas).is_some()
                {
                    collaboration::rename_room_chat_thread(&canvas, &thread_id, &new_title);
                }
            }
        });
    }

    fn confirm_delete_thread(
        self: &Rc<Self>,
        doc_key: String,
        thread_id: String,
        title: String,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(canvas) = self.active_canvas() else {
            return;
        };
        if !can_manage_chat_thread(&canvas, &thread_id) {
            window.overlays().dispatch_toast_text(
                "Удалить чат может только его создатель",
                Some(Duration::from_secs(4)),
            );
            return;
        }
        let is_online = active_room_url(&canvas).is_some();
        let body = if is_online {
            format!("Чат «{title}» будет удалён для всех участников комнаты.")
        } else {
            format!("Чат «{title}» будет удалён с этого устройства.")
        };

        let dialog = adw::AlertDialog::builder()
            .heading("Удалить чат?")
            .body(&body)
            .build();
        dialog.add_responses(&[("cancel", "Отмена"), ("delete", "Удалить")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let ctrl = self.clone();
        let weak_canvas = canvas.downgrade();
        glib::spawn_future_local(async move {
            let response = dialog.choose_future(Some(&window)).await;
            if response != "delete" {
                return;
            }
            let next_tid = {
                let mut docs = ctrl.doc_threads.borrow_mut();
                if let Some(list) = docs.get_mut(&doc_key) {
                    list.retain(|t| t.id != thread_id);
                    save_or_delete_threads(&doc_key, list);
                    list.first()
                        .map(|t| t.id.clone())
                        .unwrap_or_else(|| DEFAULT_THREAD_ID.to_owned())
                } else {
                    DEFAULT_THREAD_ID.to_owned()
                }
            };
            if ctrl.current_thread_key.borrow().as_deref() == Some(doc_key.as_str()) {
                if *ctrl.current_thread_id.borrow() == thread_id {
                    *ctrl.current_thread_id.borrow_mut() = next_tid;
                    ctrl.render_messages();
                }
                ctrl.refresh_thread_switcher();
            }
            if let Some(canvas) = weak_canvas.upgrade()
                && active_room_url(&canvas).is_some()
            {
                collaboration::delete_room_chat_thread(&canvas, &thread_id);
            }
        });
    }

    pub(crate) fn refresh_context(&self) {
        let Some(canvas) = self.active_canvas() else {
            self.status_badge.set_label("Локально");
            self.status_badge.remove_css_class("online");
            self.thread_menu_btn.set_sensitive(false);
            self.new_thread_btn.set_sensitive(false);
            self.clear_btn.set_sensitive(false);
            self.clear_btn
                .set_tooltip_text(Some("Нет открытого документа"));
            *self.current_thread_key.borrow_mut() = None;
            *self.current_thread_id.borrow_mut() = DEFAULT_THREAD_ID.to_owned();
            self.refresh_thread_switcher();
            self.render_messages();
            return;
        };

        self.thread_menu_btn.set_sensitive(true);
        self.new_thread_btn.set_sensitive(true);

        let is_online = active_room_url(&canvas).is_some();
        if is_online {
            self.status_badge.set_label("Комната");
            self.status_badge.add_css_class("online");
        } else {
            self.status_badge.set_label("Локально");
            self.status_badge.remove_css_class("online");
        }

        let new_key = self.thread_key_for_canvas(&canvas);
        let key_changed = self.current_thread_key.borrow().as_deref() != Some(new_key.as_str());
        if key_changed {
            self.ensure_doc_loaded(&new_key);
            *self.current_thread_key.borrow_mut() = Some(new_key.clone());
            self.sync_current_thread_id_for_doc(&new_key);
            self.refresh_thread_switcher();
            self.render_messages();
        } else {
            self.update_clear_button();
        }
    }

    pub(crate) fn handle_chat_event(&self, canvas: &RnCanvas, event: &ChatEvent) {
        let doc_key = self.thread_key_for_canvas(canvas);
        self.ensure_doc_loaded(&doc_key);
        let is_current_doc = self.current_thread_key.borrow().as_deref() == Some(doc_key.as_str());
        let current_tid = self.current_thread_id.borrow().clone();

        let (changed, rerender_feed, switch_to_tid) = match event {
            ChatEvent::ThreadsSnapshot(raw_threads) => {
                let parsed: Vec<ChatThread> = raw_threads
                    .iter()
                    .filter_map(|v| serde_json::from_value::<ChatThread>(v.clone()).ok())
                    .collect();
                {
                    let mut st = self.server_threads.borrow_mut();
                    for t in &parsed {
                        st.insert((doc_key.clone(), t.id.clone()));
                    }
                }
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let changed = store::merge_threads(list, parsed);
                if changed {
                    save_or_delete_threads(&doc_key, list);
                }
                let next_tid = if is_current_doc
                    && !list.is_empty()
                    && !list.iter().any(|t| t.id == current_tid)
                {
                    Some(list[0].id.clone())
                } else {
                    None
                };
                (changed || next_tid.is_some(), changed || next_tid.is_some(), next_tid)
            }
            ChatEvent::Snapshot(items) => {
                let parsed: Vec<ChatMessage> = items
                    .iter()
                    .filter_map(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                    .collect();
                if parsed.is_empty() {
                    return;
                }
                self.server_threads
                    .borrow_mut()
                    .insert((doc_key.clone(), DEFAULT_THREAD_ID.to_owned()));
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let now = parsed
                    .first()
                    .map(|m| m.created_at)
                    .unwrap_or_else(|| chrono::Utc::now().timestamp());
                let changed = if let Some(thread) =
                    list.iter_mut().find(|t| t.id == DEFAULT_THREAD_ID)
                {
                    let c = store::merge_messages(&mut thread.messages, parsed);
                    if c && let Some(last) = thread.messages.last() {
                        thread.updated_at = thread.updated_at.max(last.created_at);
                    }
                    c
                } else {
                    let mut thread = ChatThread::default_thread(now);
                    let _ = store::merge_messages(&mut thread.messages, parsed);
                    if let Some(last) = thread.messages.last() {
                        thread.updated_at = thread.updated_at.max(last.created_at);
                    }
                    list.push(thread);
                    true
                };
                if changed {
                    sort_threads_newest_first(list);
                    save_or_delete_threads(&doc_key, list);
                }
                (changed, changed && current_tid == DEFAULT_THREAD_ID, None)
            }
            ChatEvent::ThreadCreated(raw_thread) => {
                let Ok(thread) = serde_json::from_value::<ChatThread>(raw_thread.clone()) else {
                    return;
                };
                self.server_threads
                    .borrow_mut()
                    .insert((doc_key.clone(), thread.id.clone()));
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let changed = store::merge_threads(list, [thread]);
                if changed {
                    save_or_delete_threads(&doc_key, list);
                }
                (changed, false, None)
            }
            ChatEvent::ThreadRenamed { thread_id, title } => {
                let trimmed = title.trim();
                if trimmed.is_empty() {
                    return;
                }
                let tid = normalize_thread_id(thread_id);
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let changed = if let Some(thread) = list.iter_mut().find(|t| t.id == tid)
                    && thread.title != trimmed
                {
                    thread.title = trimmed.to_owned();
                    save_or_delete_threads(&doc_key, list);
                    true
                } else {
                    false
                };
                (changed, false, None)
            }
            ChatEvent::ThreadDeleted { thread_id } => {
                let tid = normalize_thread_id(thread_id);
                self.server_threads
                    .borrow_mut()
                    .remove(&(doc_key.clone(), tid.clone()));
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let before = list.len();
                list.retain(|t| t.id != tid);
                let changed = list.len() != before;
                if changed {
                    save_or_delete_threads(&doc_key, list);
                }
                let next_tid = if is_current_doc && current_tid == tid {
                    Some(
                        list.first()
                            .map(|t| t.id.clone())
                            .unwrap_or_else(|| DEFAULT_THREAD_ID.to_owned()),
                    )
                } else {
                    None
                };
                let rerender = next_tid.is_some();
                (changed || rerender, rerender, next_tid)
            }
            ChatEvent::Message { thread_id, message } => {
                let Ok(msg) = serde_json::from_value::<ChatMessage>(message.clone()) else {
                    return;
                };
                let tid = normalize_thread_id(thread_id);
                self.server_threads
                    .borrow_mut()
                    .insert((doc_key.clone(), tid.clone()));
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                let msg_ts = msg.created_at;
                let changed = if let Some(thread) = list.iter_mut().find(|t| t.id == tid) {
                    let c = store::merge_messages(&mut thread.messages, [msg]);
                    if c {
                        thread.updated_at = thread.updated_at.max(msg_ts);
                    }
                    c
                } else {
                    let fallback_title = if tid == DEFAULT_THREAD_ID {
                        DEFAULT_THREAD_TITLE.to_owned()
                    } else if msg.role == "user" {
                        store::auto_title_from_prompt(&msg.content)
                    } else {
                        NEW_THREAD_TITLE.to_owned()
                    };
                    let mut thread = ChatThread::new(tid.clone(), fallback_title, msg_ts);
                    let _ = store::merge_messages(&mut thread.messages, [msg]);
                    list.push(thread);
                    true
                };
                if changed {
                    sort_threads_newest_first(list);
                    save_or_delete_threads(&doc_key, list);
                }
                (changed, changed && tid == current_tid, None)
            }
            ChatEvent::Cleared { thread_id } => {
                let mut docs = self.doc_threads.borrow_mut();
                let list = docs.entry(doc_key.clone()).or_default();
                match thread_id {
                    Some(raw_tid) => {
                        let tid = normalize_thread_id(raw_tid);
                        if let Some(thread) = list.iter_mut().find(|t| t.id == tid) {
                            thread.messages.clear();
                            save_or_delete_threads(&doc_key, list);
                            (true, tid == current_tid, None)
                        } else {
                            (false, false, None)
                        }
                    }
                    None => {
                        self.server_threads.borrow_mut().retain(|(k, _)| k != &doc_key);
                        list.clear();
                        let _ = store::delete_thread_storage(&doc_key);
                        let next_tid = if is_current_doc && current_tid != DEFAULT_THREAD_ID {
                            Some(DEFAULT_THREAD_ID.to_owned())
                        } else {
                            None
                        };
                        (true, true, next_tid)
                    }
                }
            }
        };

        if let Some(next_tid) = switch_to_tid {
            *self.current_thread_id.borrow_mut() = next_tid;
        }
        if is_current_doc && changed {
            self.refresh_thread_switcher();
            if rerender_feed {
                self.render_messages();
            }
        }
    }

    fn render_messages(&self) {
        while let Some(child) = self.feed_box.first_child() {
            self.feed_box.remove(&child);
        }

        let current_key = self.current_thread_key.borrow().clone();
        let current_tid = self.current_thread_id.borrow().clone();
        let active_stream_card = self
            .streaming
            .borrow()
            .as_ref()
            .filter(|s| {
                let st = s.borrow();
                st.thread_key == current_key.as_deref().unwrap_or("")
                    && st.thread_id == current_tid
            })
            .map(|s| s.borrow().card.clone());

        let latex_font_size = self.latex_font_size.get();
        let msg_count = if let Some(key) = current_key.as_deref() {
            let docs = self.doc_threads.borrow();
            if let Some(messages) = docs
                .get(key)
                .and_then(|list| list.iter().find(|t| t.id == current_tid))
                .map(|t| &t.messages)
            {
                for msg in messages {
                    self.feed_box
                        .append(&build_message_card(&self.window, msg, latex_font_size));
                }
                messages.len()
            } else {
                0
            }
        } else {
            0
        };

        if let Some(card) = &active_stream_card {
            if let Some(parent) = card.parent()
                && let Ok(parent_box) = parent.downcast::<gtk4::Box>()
            {
                parent_box.remove(card);
            }
            self.feed_box.append(card);
        }

        self.empty_state
            .set_visible(msg_count == 0 && active_stream_card.is_none());
        self.scroll_to_bottom();
    }

    fn scroll_to_bottom(&self) {
        let scroller = self.feed_scroller.clone();
        glib::idle_add_local_once(move || {
            let adj = scroller.vadjustment();
            adj.set_value((adj.upper() - adj.page_size()).max(0.0));
        });
    }

    fn append_local_message(
        &self,
        doc_key: &str,
        thread_id: &str,
        auto_title: Option<&str>,
        owner_hash: Option<&str>,
        msg: ChatMessage,
        sync_canvas: Option<&RnCanvas>,
    ) {
        self.ensure_doc_loaded(doc_key);
        let tid = normalize_thread_id(thread_id);
        let (changed, renamed_title) = {
            let mut docs = self.doc_threads.borrow_mut();
            let list = docs.entry(doc_key.to_owned()).or_default();
            let msg_ts = msg.created_at;
            let mut renamed = None;
            let changed = if let Some(thread) = list.iter_mut().find(|t| t.id == tid) {
                let is_first_user_msg = msg.role == "user"
                    && !thread.messages.iter().any(|m| m.role == "user");
                if is_first_user_msg
                    && let Some(new_title) = auto_title
                    && (thread.title.trim().is_empty() || thread.title.trim() == NEW_THREAD_TITLE)
                {
                    thread.title = new_title.to_owned();
                    renamed = Some(new_title.to_owned());
                }
                let c = store::merge_messages(&mut thread.messages, [msg.clone()]);
                if c || renamed.is_some() {
                    thread.updated_at = thread.updated_at.max(msg_ts);
                }
                c || renamed.is_some()
            } else {
                let title = if let Some(t) = auto_title {
                    renamed = Some(t.to_owned());
                    t.to_owned()
                } else if tid == DEFAULT_THREAD_ID {
                    DEFAULT_THREAD_TITLE.to_owned()
                } else {
                    NEW_THREAD_TITLE.to_owned()
                };
                let mut thread = ChatThread::new(tid.clone(), title, msg_ts);
                let _ = store::merge_messages(&mut thread.messages, [msg.clone()]);
                list.push(thread);
                true
            };
            if changed {
                sort_threads_newest_first(list);
                save_or_delete_threads(doc_key, list);
            }
            (changed, renamed)
        };
        if changed && self.current_thread_key.borrow().as_deref() == Some(doc_key) {
            self.refresh_thread_switcher();
            if *self.current_thread_id.borrow() == tid {
                self.render_messages();
            }
        }
        if let Some(canvas) = sync_canvas
            && active_room_url(canvas).is_some()
            && let Ok(json_val) = serde_json::to_value(&msg)
        {
            collaboration::send_chat_message(
                canvas,
                &tid,
                renamed_title.as_deref(),
                owner_hash,
                json_val,
            );
            if let Some(title) = renamed_title.as_deref() {
                collaboration::rename_room_chat_thread(canvas, &tid, title);
            }
        }
    }

    fn history_for_request(&self, doc_key: &str, thread_id: &str) -> Vec<ProviderMessage> {
        let docs = self.doc_threads.borrow();
        let Some(messages) = docs
            .get(doc_key)
            .and_then(|list| list.iter().find(|t| t.id == thread_id))
            .map(|t| &t.messages)
        else {
            return Vec::new();
        };
        let start = messages.len().saturating_sub(MAX_HISTORY_MESSAGES);
        messages[start..]
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .map(|m| ProviderMessage {
                role: m.role.clone(),
                content: m.content.clone(),
            })
            .collect()
    }

    fn send_prompt(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(canvas) = window.active_tab_canvas() else {
            return;
        };
        if self.in_flight_cancel.borrow().is_some() {
            return;
        }

        let buf = self.composer_view.buffer();
        let (start, end) = buf.bounds();
        let prompt = buf.text(&start, &end, false).trim().to_owned();
        if prompt.is_empty() {
            return;
        }

        let profile = self.active_profile();
        if profile.selected_model.trim().is_empty() {
            window.overlays().dispatch_toast_error(
                "Сначала выберите модель в настройках ИИ",
            );
            self.open_settings_dialog();
            return;
        }

        let attached_region = self.pending_region.borrow_mut().take();
        if attached_region.is_some() {
            self.region_preview_pic.set_paintable(gdk::Paintable::NONE);
            self.region_preview_label.set_label("");
            self.region_preview_bar.set_visible(false);
        }

        let (context_kind, image_pngs, extracted_text) = if let Some(region) = attached_region {
            ("selection", vec![region.png_bytes], region.extracted_text)
        } else {
            let mode = context_mode_from_index(self.context_dropdown.selected());
            let exported = if mode != ContextMode::None {
                match context::extract_context(&canvas.engine_ref(), mode) {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        window
                            .overlays()
                            .dispatch_toast_error(&format!("Не удалось собрать контекст: {err}"));
                        return;
                    }
                }
            } else {
                context::ExportedContext::default()
            };
            (mode.as_wire(), exported.png_images, exported.extracted_text)
        };

        buf.set_text("");

        let thread_key = self.thread_key_for_canvas(&canvas);
        if self.current_thread_key.borrow().as_deref() != Some(thread_key.as_str()) {
            self.ensure_doc_loaded(&thread_key);
            *self.current_thread_key.borrow_mut() = Some(thread_key.clone());
            self.sync_current_thread_id_for_doc(&thread_key);
        }
        let thread_id = self.current_thread_id.borrow().clone();

        let auto_title = {
            let docs = self.doc_threads.borrow();
            let needs_title = docs
                .get(&thread_key)
                .and_then(|list| list.iter().find(|t| t.id == thread_id))
                .is_some_and(|t| {
                    !t.messages.iter().any(|m| m.role == "user")
                        && (t.title.trim().is_empty() || t.title.trim() == NEW_THREAD_TITLE)
                });
            needs_title.then(|| store::auto_title_from_prompt(&prompt))
        };

        let owner_hash = if let Some(url) = active_room_url(&canvas) {
            let existing_msg_count = {
                let docs = self.doc_threads.borrow();
                docs.get(&thread_key)
                    .and_then(|list| list.iter().find(|t| t.id == thread_id))
                    .map(|t| t.messages.len())
                    .unwrap_or(0)
            };
            let known_on_server = self
                .server_threads
                .borrow()
                .contains(&(url.clone(), thread_id.clone()));
            if existing_msg_count == 0
                && !known_on_server
                && localsettings::load_ai_thread_owner_key(&url, &thread_id).is_none()
                && !can_manage_chat_thread(&canvas, &thread_id)
            {
                let (key, hash) = generate_thread_owner_pair();
                localsettings::save_ai_thread_owner_key(&url, &thread_id, &key);
                self.server_threads
                    .borrow_mut()
                    .insert((url, thread_id.clone()));
                Some(hash)
            } else {
                None
            }
        } else {
            None
        };

        let (author, author_color) = local_author_info(&canvas);
        let user_msg = ChatMessage {
            id: uuid::Uuid::new_v4().to_string(),
            role: "user".to_owned(),
            author,
            author_color,
            model: None,
            context_kind: context_kind.to_owned(),
            content: prompt,
            reasoning: None,
            sources: Vec::new(),
            created_at: chrono::Utc::now().timestamp(),
        };
        self.append_local_message(
            &thread_key,
            &thread_id,
            auto_title.as_deref(),
            owner_hash.as_deref(),
            user_msg,
            Some(&canvas),
        );

        let history = self.history_for_request(&thread_key, &thread_id);
        let cancel = Arc::new(AtomicBool::new(false));
        *self.in_flight_cancel.borrow_mut() = Some(cancel.clone());
        self.set_streaming_ui(true);

        let stream_state = Rc::new(RefCell::new(StreamingState::new(
            thread_key.clone(),
            thread_id.clone(),
            profile.selected_model.trim(),
        )));
        *self.streaming.borrow_mut() = Some(stream_state.clone());
        self.render_messages();

        let (tx, mut rx) = mpsc::unbounded::<StreamChunk>();
        let model_name = profile.selected_model.trim().to_owned();
        let req = ChatRequest {
            profile,
            messages: history,
            image_pngs,
            extracted_text,
            cancel,
        };

        let ctrl = self.clone();
        let weak_canvas = canvas.downgrade();
        let stream_for_rx = stream_state.clone();
        let thread_key_rx = thread_key.clone();
        let thread_id_rx = thread_id.clone();
        glib::spawn_future_local(async move {
            while let Some(chunk) = rx.next().await {
                let should_schedule = {
                    let mut st = stream_for_rx.borrow_mut();
                    st.apply_chunk(chunk);
                    if st.dirty && !st.flush_scheduled {
                        st.flush_scheduled = true;
                        true
                    } else {
                        false
                    }
                };
                if should_schedule {
                    let st_ref = stream_for_rx.clone();
                    let ctrl_ref = ctrl.clone();
                    let key_ref = thread_key_rx.clone();
                    let tid_ref = thread_id_rx.clone();
                    glib::timeout_add_local_once(
                        Duration::from_millis(STREAM_THROTTLE_MS),
                        move || {
                            let mut st = st_ref.borrow_mut();
                            st.flush_scheduled = false;
                            if st.dirty {
                                st.flush_to_ui(&ctrl_ref.window, ctrl_ref.latex_font_size.get());
                                if ctrl_ref.current_thread_key.borrow().as_deref()
                                    == Some(key_ref.as_str())
                                    && *ctrl_ref.current_thread_id.borrow() == tid_ref
                                {
                                    ctrl_ref.scroll_to_bottom();
                                }
                            }
                        },
                    );
                }
            }
        });

        let ctrl = self.clone();
        glib::spawn_future_local(async move {
            let result = blocking::unblock(move || {
                provider::send_chat_streaming(req, move |chunk| {
                    let _ = tx.unbounded_send(chunk);
                })
            })
            .await;

            // Finalize UI state before adding final message
            stream_state
                .borrow_mut()
                .flush_to_ui(&ctrl.window, ctrl.latex_font_size.get());
            *ctrl.streaming.borrow_mut() = None;
            *ctrl.in_flight_cancel.borrow_mut() = None;
            ctrl.set_streaming_ui(false);

            match result {
                Ok(resp) => {
                    if let Some(note) = resp.note.as_deref()
                        && let Some(win) = ctrl.window.upgrade()
                    {
                        win.overlays()
                            .dispatch_toast_text(note, Some(Duration::from_secs(5)));
                    }
                    if !resp.content.is_empty() || resp.reasoning.is_some() {
                        let assistant_msg = ChatMessage {
                            id: uuid::Uuid::new_v4().to_string(),
                            role: "assistant".to_owned(),
                            author: "AI".to_owned(),
                            author_color: "#26a269".to_owned(),
                            model: Some(model_name),
                            context_kind: "none".to_owned(),
                            content: resp.content,
                            reasoning: resp.reasoning,
                            sources: resp.sources,
                            created_at: chrono::Utc::now().timestamp(),
                        };
                        let canvas_opt = weak_canvas.upgrade();
                        ctrl.append_local_message(
                            &thread_key,
                            &thread_id,
                            None,
                            None,
                            assistant_msg,
                            canvas_opt.as_ref(),
                        );
                    } else {
                        ctrl.render_messages();
                    }
                }
                Err(err) => {
                    ctrl.render_messages();
                    if let Some(win) = ctrl.window.upgrade() {
                        win.overlays()
                            .dispatch_toast_error(&format!("Ошибка ИИ: {err}"));
                    }
                }
            }
        });
    }

    fn refresh_models(self: &Rc<Self>) {
        let profile = self.active_profile();
        let profile_id = profile.id.clone();
        let kind = profile.kind;
        let base_url = profile.base_url.clone();
        let api_key = profile.api_key.clone();

        self.refresh_models_btn.set_sensitive(false);
        let ctrl = self.clone();
        glib::spawn_future_local(async move {
            let res = blocking::unblock(move || provider::fetch_models(kind, &base_url, &api_key))
                .await;
            ctrl.refresh_models_btn.set_sensitive(true);
            match res {
                Ok(models) => {
                    let count = models.len();
                    {
                        let mut profiles = ctrl.profiles.borrow_mut();
                        let active_id = ctrl.active_profile_id.borrow().clone();
                        if let Some(p) = profiles.iter_mut().find(|p| p.id == profile_id) {
                            p.cached_models = models;
                            if p.selected_model.trim().is_empty()
                                || (!p.cached_models.is_empty()
                                    && !p.cached_models.iter().any(|m| m == p.selected_model.trim()))
                            {
                                if let Some(first) = p.cached_models.first() {
                                    p.selected_model = first.clone();
                                }
                            }
                            save_profiles_state(&profiles, &active_id);
                        }
                    }
                    ctrl.sync_controls_from_active_profile();
                    if let Some(win) = ctrl.window.upgrade() {
                        win.overlays().dispatch_toast_text(
                            &format!("Загружено моделей: {count}"),
                            Some(Duration::from_secs(3)),
                        );
                    }
                }
                Err(err) => {
                    if let Some(win) = ctrl.window.upgrade() {
                        win.overlays()
                            .dispatch_toast_error(&format!("Не удалось загрузить модели: {err}"));
                    }
                }
            }
        });
    }

    fn confirm_clear(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(canvas) = window.active_tab_canvas() else {
            return;
        };
        let target_tid = self.current_thread_id.borrow().clone();
        if !can_manage_chat_thread(&canvas, &target_tid) {
            window.overlays().dispatch_toast_text(
                "Очистить чат может только его создатель",
                Some(Duration::from_secs(4)),
            );
            return;
        }
        let is_online = active_room_url(&canvas).is_some();
        let body = if is_online {
            "Сообщения текущего чата будут очищены для всех участников комнаты."
        } else {
            "Сообщения текущего чата будут удалены с этого устройства."
        };

        let dialog = adw::AlertDialog::builder()
            .heading("Очистить текущий чат?")
            .body(body)
            .build();
        dialog.add_responses(&[("cancel", "Отмена"), ("clear", "Очистить")]);
        dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let ctrl = self.clone();
        let weak_canvas = canvas.downgrade();
        glib::spawn_future_local(async move {
            let response = dialog.choose_future(Some(&window)).await;
            if response != "clear" {
                return;
            }
            let Some(canvas) = weak_canvas.upgrade() else {
                return;
            };
            if active_room_url(&canvas).is_some() {
                collaboration::clear_room_chat(&canvas, Some(&target_tid));
            } else {
                let key = ctrl.thread_key_for_canvas(&canvas);
                {
                    let mut docs = ctrl.doc_threads.borrow_mut();
                    if let Some(list) = docs.get_mut(&key)
                        && let Some(thread) = list.iter_mut().find(|t| t.id == target_tid)
                    {
                        thread.messages.clear();
                        save_or_delete_threads(&key, list);
                    }
                }
                if ctrl.current_thread_key.borrow().as_deref() == Some(key.as_str()) {
                    ctrl.refresh_thread_switcher();
                    if *ctrl.current_thread_id.borrow() == target_tid {
                        ctrl.render_messages();
                    }
                }
            }
        });
    }

    fn open_settings_dialog(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };

        let draft_profiles = Rc::new(RefCell::new(self.profiles.borrow().clone()));
        let draft_active_id = Rc::new(RefCell::new(self.active_profile_id.borrow().clone()));
        let syncing = Rc::new(Cell::new(false));

        let dialog = adw::Dialog::builder()
            .title("Настройки ИИ")
            .content_width(480)
            .content_height(640)
            .build();

        let toolbar_view = adw::ToolbarView::new();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let cancel_btn = gtk4::Button::builder().label("Отмена").build();
        let save_btn = gtk4::Button::builder()
            .label("Сохранить")
            .css_classes(["suggested-action"])
            .build();
        header.pack_start(&cancel_btn);
        header.pack_end(&save_btn);
        toolbar_view.add_top_bar(&header);

        let page = adw::PreferencesPage::new();

        // Group 1: Profiles
        let profile_group = adw::PreferencesGroup::builder()
            .title("Профили")
            .build();
        let profile_combo = adw::ComboRow::builder().title("Активный профиль").build();
        let profile_actions_row = adw::ActionRow::builder()
            .title("Управление профилями")
            .build();
        let add_profile_btn = gtk4::Button::builder()
            .icon_name("list-add-symbolic")
            .label("Добавить")
            .valign(gtk4::Align::Center)
            .build();
        let del_profile_btn = gtk4::Button::builder()
            .icon_name("user-trash-symbolic")
            .css_classes(["flat", "destructive-action"])
            .tooltip_text("Удалить профиль")
            .valign(gtk4::Align::Center)
            .build();
        let actions_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk4::Align::Center)
            .build();
        actions_box.append(&add_profile_btn);
        actions_box.append(&del_profile_btn);
        profile_actions_row.add_suffix(&actions_box);
        profile_group.add(&profile_combo);
        profile_group.add(&profile_actions_row);
        page.add(&profile_group);

        // Group 2: Connection
        let conn_group = adw::PreferencesGroup::builder()
            .title("Подключение")
            .description("Ключ хранится только локально (0600) и не отправляется на сервер.")
            .build();
        let name_row = adw::EntryRow::builder().title("Название").build();
        let kind_row = adw::ComboRow::builder()
            .title("Тип API")
            .model(&gtk4::StringList::new(&["OpenAI-compatible", "Gemini"]))
            .build();
        let base_url_row = adw::EntryRow::builder().title("Base URL").build();
        let api_key_row = adw::PasswordEntryRow::builder().title("API-ключ").build();
        conn_group.add(&name_row);
        conn_group.add(&kind_row);
        conn_group.add(&base_url_row);
        conn_group.add(&api_key_row);
        page.add(&conn_group);

        // Group 3: Model
        let model_group = adw::PreferencesGroup::builder().title("Модель").build();
        let model_entry_row = adw::EntryRow::builder()
            .title("ID модели (можно ввести вручную)")
            .build();
        let fetch_row = adw::ActionRow::builder()
            .title("Список моделей")
            .subtitle("Загружается через API провайдера")
            .build();
        let fetch_btn = gtk4::Button::builder()
            .icon_name("view-refresh-symbolic")
            .label("Загрузить модели")
            .valign(gtk4::Align::Center)
            .build();
        fetch_row.add_suffix(&fetch_btn);
        let model_pick_row = adw::ComboRow::builder()
            .title("Выбрать из загруженных")
            .build();
        model_group.add(&model_entry_row);
        model_group.add(&fetch_row);
        model_group.add(&model_pick_row);
        page.add(&model_group);

        // Group 4: Defaults
        let defaults_group = adw::PreferencesGroup::builder()
            .title("Поведение по умолчанию")
            .build();
        let reasoning_labels: Vec<&str> =
            ReasoningEffort::all().iter().map(|r| r.as_label()).collect();
        let reasoning_row = adw::ComboRow::builder()
            .title("Рассуждения")
            .model(&gtk4::StringList::new(&reasoning_labels))
            .build();
        let web_search_row = adw::SwitchRow::builder()
            .title("Веб-поиск по умолчанию")
            .subtitle("Gemini Google Search / OpenAI web_search_options")
            .build();
        defaults_group.add(&reasoning_row);
        defaults_group.add(&web_search_row);

        let sys_prompt_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(4)
            .margin_top(12)
            .build();
        let sys_prompt_header = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(6)
            .build();
        let sys_prompt_label = gtk4::Label::builder()
            .label("Системный промпт")
            .xalign(0.0)
            .hexpand(true)
            .valign(gtk4::Align::Center)
            .css_classes(["heading", "caption"])
            .build();
        let sys_prompt_reset_btn = gtk4::Button::builder()
            .label("Сбросить")
            .css_classes(["flat", "ai-inline-btn"])
            .tooltip_text("Восстановить системный промпт по умолчанию")
            .valign(gtk4::Align::Center)
            .build();
        sys_prompt_header.append(&sys_prompt_label);
        sys_prompt_header.append(&sys_prompt_reset_btn);
        let sys_prompt_scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .min_content_height(92)
            .max_content_height(160)
            .css_classes(["card"])
            .build();
        let sys_prompt_view = gtk4::TextView::builder()
            .wrap_mode(gtk4::WrapMode::WordChar)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(10)
            .right_margin(10)
            .build();
        sys_prompt_scroller.set_child(Some(&sys_prompt_view));
        sys_prompt_box.append(&sys_prompt_header);
        sys_prompt_box.append(&sys_prompt_scroller);
        defaults_group.add(&sys_prompt_box);
        page.add(&defaults_group);

        // Group 5: Chat appearance
        let appearance_group = adw::PreferencesGroup::builder()
            .title("Оформление чата")
            .build();
        let text_size_row = adw::SpinRow::with_range(11.0, 20.0, 1.0);
        text_size_row.set_title("Размер текста (px)");
        text_size_row.set_value(self.text_font_size.get() as f64);
        text_size_row.set_numeric(true);
        let latex_size_row = adw::SpinRow::with_range(10.0, 26.0, 1.0);
        latex_size_row.set_title("Размер формул LaTeX (px)");
        latex_size_row.set_value(self.latex_font_size.get() as f64);
        latex_size_row.set_numeric(true);
        appearance_group.add(&text_size_row);
        appearance_group.add(&latex_size_row);
        page.add(&appearance_group);

        sys_prompt_reset_btn.connect_clicked(clone!(
            #[weak]
            sys_prompt_view,
            move |_| {
                sys_prompt_view
                    .buffer()
                    .set_text(provider::DEFAULT_SYSTEM_PROMPT);
            }
        ));

        toolbar_view.set_content(Some(&page));
        dialog.set_child(Some(&toolbar_view));

        let save_fields_into_draft = {
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let name_row = name_row.clone();
            let kind_row = kind_row.clone();
            let base_url_row = base_url_row.clone();
            let api_key_row = api_key_row.clone();
            let model_entry_row = model_entry_row.clone();
            let reasoning_row = reasoning_row.clone();
            let web_search_row = web_search_row.clone();
            let sys_prompt_view = sys_prompt_view.clone();
            Rc::new(move || {
                let id = draft_active_id.borrow().clone();
                let mut profiles = draft_profiles.borrow_mut();
                if let Some(p) = profiles.iter_mut().find(|p| p.id == id) {
                    let name = name_row.text().trim().to_owned();
                    p.name = if name.is_empty() {
                        "Профиль".to_owned()
                    } else {
                        name
                    };
                    p.kind = if kind_row.selected() == 1 {
                        AiProviderKind::Gemini
                    } else {
                        AiProviderKind::OpenAiCompatible
                    };
                    p.base_url = base_url_row.text().trim().to_owned();
                    p.api_key = api_key_row.text().trim().to_owned();
                    p.selected_model = model_entry_row.text().trim().to_owned();
                    p.reasoning_effort = reasoning_from_index(reasoning_row.selected());
                    p.web_search_enabled = web_search_row.is_active();
                    let buf = sys_prompt_view.buffer();
                    let (start, end) = buf.bounds();
                    p.system_prompt = buf.text(&start, &end, false).trim().to_owned();
                }
            })
        };

        let populate_from_draft = {
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let syncing = syncing.clone();
            let profile_combo = profile_combo.clone();
            let del_profile_btn = del_profile_btn.clone();
            let name_row = name_row.clone();
            let kind_row = kind_row.clone();
            let base_url_row = base_url_row.clone();
            let api_key_row = api_key_row.clone();
            let model_entry_row = model_entry_row.clone();
            let model_pick_row = model_pick_row.clone();
            let reasoning_row = reasoning_row.clone();
            let web_search_row = web_search_row.clone();
            let sys_prompt_view = sys_prompt_view.clone();
            Rc::new(move || {
                syncing.set(true);
                let profiles = draft_profiles.borrow();
                let active_id = draft_active_id.borrow().clone();
                let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
                let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
                profile_combo.set_model(Some(&gtk4::StringList::new(&name_refs)));
                let active_idx = profiles
                    .iter()
                    .position(|p| p.id == active_id)
                    .unwrap_or(0);
                profile_combo.set_selected(active_idx as u32);
                del_profile_btn.set_sensitive(profiles.len() > 1);

                if let Some(p) = profiles.get(active_idx) {
                    name_row.set_text(&p.name);
                    kind_row.set_selected(match p.kind {
                        AiProviderKind::OpenAiCompatible => 0,
                        AiProviderKind::Gemini => 1,
                    });
                    base_url_row.set_text(&p.base_url);
                    api_key_row.set_text(&p.api_key);
                    model_entry_row.set_text(&p.selected_model);

                    let model_refs: Vec<&str> =
                        p.cached_models.iter().map(String::as_str).collect();
                    model_pick_row.set_model(Some(&gtk4::StringList::new(&model_refs)));
                    model_pick_row.set_sensitive(!p.cached_models.is_empty());
                    if let Some(mpos) = p
                        .cached_models
                        .iter()
                        .position(|m| m == p.selected_model.trim())
                    {
                        model_pick_row.set_selected(mpos as u32);
                    }

                    reasoning_row.set_selected(reasoning_to_index(p.reasoning_effort));
                    web_search_row.set_active(p.web_search_enabled);
                    sys_prompt_view.buffer().set_text(&p.system_prompt);
                }
                syncing.set(false);
            })
        };

        populate_from_draft();

        // Switch profile
        {
            let syncing = syncing.clone();
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let save_fields = save_fields_into_draft.clone();
            let populate = populate_from_draft.clone();
            profile_combo.connect_selected_notify(move |combo| {
                if syncing.get() {
                    return;
                }
                save_fields();
                let idx = combo.selected() as usize;
                let next_id = draft_profiles
                    .borrow()
                    .get(idx)
                    .map(|p| p.id.clone());
                if let Some(id) = next_id {
                    *draft_active_id.borrow_mut() = id;
                    populate();
                }
            });
        }

        // Add profile
        {
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let save_fields = save_fields_into_draft.clone();
            let populate = populate_from_draft.clone();
            add_profile_btn.connect_clicked(move |_| {
                save_fields();
                let mut new_profile = AiProviderProfile::default();
                let n = draft_profiles.borrow().len() + 1;
                new_profile.name = format!("Профиль {n}");
                let new_id = new_profile.id.clone();
                draft_profiles.borrow_mut().push(new_profile);
                *draft_active_id.borrow_mut() = new_id;
                populate();
            });
        }

        // Delete profile
        {
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let populate = populate_from_draft.clone();
            del_profile_btn.connect_clicked(move |_| {
                let mut profiles = draft_profiles.borrow_mut();
                if profiles.len() <= 1 {
                    return;
                }
                let id = draft_active_id.borrow().clone();
                profiles.retain(|p| p.id != id);
                let next = profiles[0].id.clone();
                drop(profiles);
                *draft_active_id.borrow_mut() = next;
                populate();
            });
        }

        // Auto-fill default Base URL when switching provider kind
        {
            let syncing = syncing.clone();
            let base_url_row = base_url_row.clone();
            kind_row.connect_selected_notify(move |combo| {
                if syncing.get() {
                    return;
                }
                let current = base_url_row.text().trim().trim_end_matches('/').to_owned();
                if combo.selected() == 1 {
                    if current.is_empty() || current == DEFAULT_OPENAI_URL {
                        base_url_row.set_text(DEFAULT_GEMINI_URL);
                    }
                } else if current.is_empty() || current == DEFAULT_GEMINI_URL {
                    base_url_row.set_text(DEFAULT_OPENAI_URL);
                }
            });
        }

        // Sync selected model from combo to entry
        {
            let syncing = syncing.clone();
            let model_entry_row = model_entry_row.clone();
            model_pick_row.connect_selected_notify(move |combo| {
                if syncing.get() {
                    return;
                }
                if let Some(item) = combo
                    .selected_item()
                    .and_then(|o| o.downcast::<gtk4::StringObject>().ok())
                {
                    model_entry_row.set_text(&item.string());
                }
            });
        }

        // Fetch models inside dialog
        {
            let save_fields = save_fields_into_draft.clone();
            let populate = populate_from_draft.clone();
            let draft_profiles = draft_profiles.clone();
            let draft_active_id = draft_active_id.clone();
            let fetch_row = fetch_row.clone();
            let kind_row = kind_row.clone();
            let base_url_row = base_url_row.clone();
            let api_key_row = api_key_row.clone();
            fetch_btn.connect_clicked(move |btn| {
                save_fields();
                let kind = if kind_row.selected() == 1 {
                    AiProviderKind::Gemini
                } else {
                    AiProviderKind::OpenAiCompatible
                };
                let base_url = base_url_row.text().trim().to_owned();
                let api_key = api_key_row.text().trim().to_owned();
                let target_id = draft_active_id.borrow().clone();
                btn.set_sensitive(false);
                fetch_row.set_subtitle("Загрузка…");

                let btn = btn.clone();
                let fetch_row = fetch_row.clone();
                let draft_profiles = draft_profiles.clone();
                let populate = populate.clone();
                glib::spawn_future_local(async move {
                    let res = blocking::unblock(move || {
                        provider::fetch_models(kind, &base_url, &api_key)
                    })
                    .await;
                    btn.set_sensitive(true);
                    match res {
                        Ok(models) => {
                            let count = models.len();
                            {
                                let mut profiles = draft_profiles.borrow_mut();
                                if let Some(p) = profiles.iter_mut().find(|p| p.id == target_id) {
                                    p.cached_models = models;
                                    if p.selected_model.trim().is_empty()
                                        && let Some(first) = p.cached_models.first()
                                    {
                                        p.selected_model = first.clone();
                                    }
                                }
                            }
                            fetch_row.set_subtitle(&format!("Загружено моделей: {count}"));
                            populate();
                        }
                        Err(err) => {
                            fetch_row.set_subtitle(&format!("Ошибка: {err}"));
                        }
                    }
                });
            });
        }

        // Cancel
        cancel_btn.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));

        // Save
        let ctrl = self.clone();
        save_btn.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| {
                save_fields_into_draft();
                let new_profiles = draft_profiles.borrow().clone();
                let new_active = draft_active_id.borrow().clone();
                save_profiles_state(&new_profiles, &new_active);
                let new_text_size = (text_size_row.value().round() as u32).clamp(11, 20);
                let new_latex_size = (latex_size_row.value().round() as u32).clamp(10, 26);
                localsettings::save_ai_font_sizes(new_text_size, new_latex_size);
                ctrl.text_font_size.set(new_text_size);
                ctrl.latex_font_size.set(new_latex_size);
                apply_text_font_css(new_text_size);
                *ctrl.profiles.borrow_mut() = new_profiles;
                *ctrl.active_profile_id.borrow_mut() = new_active;
                ctrl.sync_controls_from_active_profile();
                ctrl.render_messages();
                if let Some(st) = ctrl.streaming.borrow().as_ref() {
                    st.borrow_mut().flush_to_ui(&ctrl.window, new_latex_size);
                }
                dialog.close();
                if let Some(win) = ctrl.window.upgrade() {
                    win.overlays().dispatch_toast_text(
                        "Настройки ИИ сохранены",
                        Some(Duration::from_secs(3)),
                    );
                }
            }
        ));

        dialog.present(Some(&window));
    }
}
