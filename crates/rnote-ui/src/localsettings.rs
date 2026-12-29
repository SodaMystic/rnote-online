//! Local JSON settings persistence (`~/.config/rnote-online/settings.json`).
//!
//! Used as a seamless fallback when the compiled GSettings schema is not installed
//! (e.g. when running `target/debug/rnote` directly without `meson`/Flatpak), and
//! also stores client-only online preferences such as the server history.

use crate::ai::flashcards::Flashcard;
use crate::{RnAppWindow, env};
use adw::prelude::*;
use gtk4::{gdk, glib, glib::clone, subclass::prelude::*};
use rnote_engine::{document::DocumentConfig, engine::EngineConfig, pens::PenMode};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
use tracing::{debug, error, warn};

const SETTINGS_DIR_NAME: &str = "rnote-online";
const SETTINGS_FILE_NAME: &str = "settings.json";
const ONLINE_SERVER_HISTORY_LIMIT: usize = 10;
pub(crate) const ONLINE_ROOM_HISTORY_LIMIT: usize = 15;
fn default_ai_text_font_size() -> u32 {
    DEFAULT_AI_TEXT_FONT_SIZE
}

fn default_ai_latex_font_size() -> u32 {
    DEFAULT_AI_LATEX_FONT_SIZE
}

const DEFAULT_AI_TEXT_FONT_SIZE: u32 = 13;
const DEFAULT_AI_LATEX_FONT_SIZE: u32 = 13;
const MIN_AI_TEXT_FONT_SIZE: u32 = 11;
const MAX_AI_TEXT_FONT_SIZE: u32 = 20;
const MIN_AI_LATEX_FONT_SIZE: u32 = 10;
const MAX_AI_LATEX_FONT_SIZE: u32 = 26;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocalRoomEntry {
    pub(crate) url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocalWorkspaceEntry {
    pub(crate) dir: String,
    pub(crate) icon: String,
    pub(crate) color: u32,
    pub(crate) name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct LocalSettings {
    pub(crate) window_width: i32,
    pub(crate) window_height: i32,
    pub(crate) is_maximized: bool,
    pub(crate) sidebar_show: bool,
    pub(crate) color_scheme: String,

    pub(crate) autosave: bool,
    pub(crate) autosave_interval_secs: u32,
    pub(crate) righthanded: bool,
    pub(crate) block_pinch_zoom: bool,
    pub(crate) touch_drawing: bool,
    pub(crate) respect_borders: bool,
    pub(crate) show_scrollbars: bool,
    pub(crate) inertial_scrolling: bool,
    pub(crate) regular_cursor: String,
    pub(crate) drawing_cursor: String,
    pub(crate) show_drawing_cursor: bool,
    pub(crate) lock_pen: bool,
    pub(crate) lock_eraser: bool,

    pub(crate) active_stroke_color: [f64; 4],
    pub(crate) active_fill_color: [f64; 4],
    pub(crate) colorpicker_colors: [[f64; 4]; 9],

    pub(crate) brush_widths: [f64; 3],
    pub(crate) shaper_widths: [f64; 3],
    pub(crate) eraser_widths: [f64; 3],

    pub(crate) selected_workspace_index: u32,
    pub(crate) workspace_list: Vec<LocalWorkspaceEntry>,

    pub(crate) engine_config: Option<EngineConfig>,
    pub(crate) document_config_preset: Option<DocumentConfig>,

    online_server_history: Vec<String>,
    #[serde(default)]
    online_room_history: Vec<LocalRoomEntry>,
    pub(crate) online_nickname: Option<String>,
    pub(crate) online_cursor_color: Option<String>,
    #[serde(default)]
    online_room_owner_keys: BTreeMap<String, String>,

    #[serde(default)]
    ai_profiles: Vec<serde_json::Value>,
    #[serde(default)]
    ai_active_profile_id: Option<String>,
    #[serde(default = "default_ai_text_font_size")]
    ai_text_font_size: u32,
    #[serde(default = "default_ai_latex_font_size")]
    ai_latex_font_size: u32,
    #[serde(default)]
    ai_thread_owner_keys: BTreeMap<String, String>,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    flashcards: Vec<Flashcard>,

    pub(crate) minimap_corner: String,
    pub(crate) minimap_width: i32,
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            window_width: -1,
            window_height: -1,
            is_maximized: false,
            sidebar_show: false,
            color_scheme: "default".to_owned(),

            autosave: true,
            autosave_interval_secs: 120,
            righthanded: true,
            block_pinch_zoom: false,
            touch_drawing: false,
            respect_borders: false,
            show_scrollbars: false,
            inertial_scrolling: true,
            regular_cursor: "cursor-dot-medium".to_owned(),
            drawing_cursor: "cursor-dot-small".to_owned(),
            show_drawing_cursor: true,
            lock_pen: false,
            lock_eraser: true,

            active_stroke_color: [0.0, 0.0, 0.0, 1.0],
            active_fill_color: [0.0, 0.0, 0.0, 0.0],
            colorpicker_colors: [
                [0.0, 0.0, 0.0, 1.0],
                [1.0, 1.0, 1.0, 1.0],
                [0.0, 0.0, 0.0, 0.0],
                [0.597, 0.753, 0.941, 1.0],
                [0.101, 0.371, 0.703, 1.0],
                [0.148, 0.632, 0.410, 1.0],
                [0.957, 0.757, 0.066, 1.0],
                [0.898, 0.378, 0.0, 1.0],
                [0.644, 0.113, 0.175, 1.0],
            ],

            brush_widths: [2.0, 6.0, 12.0],
            shaper_widths: [2.0, 6.0, 12.0],
            eraser_widths: [4.0, 9.0, 24.0],

            selected_workspace_index: 0,
            workspace_list: Vec::new(),

            engine_config: None,
            document_config_preset: None,

            online_server_history: Vec::new(),
            online_room_history: Vec::new(),
            online_nickname: None,
            online_cursor_color: None,
            online_room_owner_keys: BTreeMap::new(),

            ai_profiles: Vec::new(),
            ai_active_profile_id: None,
            ai_text_font_size: DEFAULT_AI_TEXT_FONT_SIZE,
            ai_latex_font_size: DEFAULT_AI_LATEX_FONT_SIZE,
            ai_thread_owner_keys: BTreeMap::new(),
            flashcards: Vec::new(),

            minimap_corner: "bottom-right".to_owned(),
            minimap_width: 160,
        }
    }
}

impl LocalSettings {
    fn remember_online_server(&mut self, server_url: &str) -> bool {
        if self.online_server_history.first().map(String::as_str) == Some(server_url) {
            return false;
        }
        self.online_server_history.retain(|url| url != server_url);
        self.online_server_history.insert(0, server_url.to_owned());
        self.online_server_history
            .truncate(ONLINE_SERVER_HISTORY_LIMIT);
        true
    }

    fn remember_online_room(&mut self, url: &str, name: Option<&str>) -> bool {
        let url = url.trim();
        if url.is_empty() {
            return false;
        }
        let normalized_name = name.map(str::trim).filter(|s| !s.is_empty());
        let resolved_name = match self.online_room_history.iter().position(|e| e.url == url) {
            Some(0) => {
                let entry = &mut self.online_room_history[0];
                if let Some(new_name) = normalized_name
                    && entry.name.as_deref() != Some(new_name)
                {
                    entry.name = Some(new_name.to_owned());
                    return true;
                }
                return false;
            }
            Some(idx) => {
                let prev = self.online_room_history.remove(idx);
                normalized_name.map(str::to_owned).or(prev.name)
            }
            None => normalized_name.map(str::to_owned),
        };
        self.online_room_history.insert(
            0,
            LocalRoomEntry {
                url: url.to_owned(),
                name: resolved_name,
            },
        );
        self.online_room_history
            .truncate(ONLINE_ROOM_HISTORY_LIMIT);
        true
    }
}

fn rgba_to_array(c: gdk::RGBA) -> [f64; 4] {
    [
        c.red() as f64,
        c.green() as f64,
        c.blue() as f64,
        c.alpha() as f64,
    ]
}

fn array_to_rgba(a: [f64; 4]) -> gdk::RGBA {
    gdk::RGBA::new(a[0] as f32, a[1] as f32, a[2] as f32, a[3] as f32)
}

pub(crate) fn settings_file_path() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => std::env::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Unable to retrieve home dir for local settings"))?
            .join(".config"),
    };
    Ok(base.join(SETTINGS_DIR_NAME).join(SETTINGS_FILE_NAME))
}

fn ensure_settings_dir(path: &Path) -> anyhow::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        if fs::metadata(parent)?.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8], sync: bool) -> anyhow::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

fn load_from_path(path: &Path) -> LocalSettings {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<LocalSettings>(&raw) {
            Ok(settings) => {
                debug!("Loaded local settings from '{}'", path.display());
                settings
            }
            Err(err) => {
                let mut bak_name = path.file_name().unwrap_or_default().to_os_string();
                bak_name.push(".bak");
                let bak_path = path.with_file_name(bak_name);
                match write_private_file(&bak_path, raw.as_bytes(), false) {
                    Ok(()) => warn!(
                        "Failed to parse local settings '{}', backed up to '{}' and using defaults: {err:?}",
                        path.display(),
                        bak_path.display()
                    ),
                    Err(bak_err) => warn!(
                        "Failed to parse local settings '{}' (and failed to back up to '{}': {bak_err:?}), using defaults: {err:?}",
                        path.display(),
                        bak_path.display()
                    ),
                }
                LocalSettings::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LocalSettings::default(),
        Err(err) => {
            warn!(
                "Failed to read local settings '{}', using defaults: {err:?}",
                path.display()
            );
            LocalSettings::default()
        }
    }
}

fn save_to_path(path: &Path, settings: &LocalSettings) -> anyhow::Result<()> {
    ensure_settings_dir(path)?;
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(settings)?;
    write_private_file(&tmp, &json, true)?;
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn lock_settings(path: &Path) -> anyhow::Result<fs::File> {
    ensure_settings_dir(path)?;
    // The lock must survive replacement of the JSON file by a settings writer.
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock = opts.open(path.with_extension("lock"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if lock.metadata()?.permissions().mode() & 0o077 != 0 {
            lock.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    lock.lock()?;
    Ok(lock)
}

fn update_local_settings(update: impl FnOnce(&mut LocalSettings) -> bool) -> anyhow::Result<()> {
    let path = settings_file_path()?;
    let _lock = lock_settings(&path)?;
    let mut settings = load_from_path(&path);
    if update(&mut settings) {
        save_to_path(&path, &settings)?;
    }
    Ok(())
}

pub(crate) fn load_flashcards() -> Vec<Flashcard> {
    settings_file_path()
        .map(|path| load_from_path(&path).flashcards)
        .unwrap_or_default()
}

pub(crate) fn add_flashcard(card: Flashcard) -> anyhow::Result<()> {
    update_local_settings(move |settings| {
        settings.flashcards.push(card);
        true
    })
}

pub(crate) fn remove_flashcard(index: usize) -> anyhow::Result<Vec<Flashcard>> {
    let mut updated = Vec::new();
    update_local_settings(|settings| {
        if index < settings.flashcards.len() {
            settings.flashcards.remove(index);
            updated = settings.flashcards.clone();
            true
        } else {
            updated = settings.flashcards.clone();
            false
        }
    })?;
    Ok(updated)
}

pub(crate) fn import_flashcards(cards: Vec<Flashcard>) -> anyhow::Result<(Vec<Flashcard>, usize)> {
    let mut result = (Vec::new(), 0);
    update_local_settings(|settings| {
        let deck = &mut settings.flashcards;
        let old_len = deck.len();
        let mut seen: HashSet<_> = deck.iter().collect();
        let mut added = Vec::new();
        for card in &cards {
            if seen.insert(card) {
                added.push(card.clone());
            }
        }
        deck.extend(added);
        result = (deck.clone(), deck.len() - old_len);
        result.1 > 0
    })?;
    Ok(result)
}

pub(crate) fn load_online_server_history() -> Vec<String> {
    let Ok(path) = settings_file_path() else {
        return Vec::new();
    };
    load_from_path(&path).online_server_history
}

pub(crate) fn remember_online_server(server_url: &str) {
    if let Err(err) = update_local_settings(|settings| settings.remember_online_server(server_url))
    {
        warn!("Failed to persist online server history: {err:?}");
    }
}

pub(crate) fn load_online_room_history() -> Vec<LocalRoomEntry> {
    let Ok(path) = settings_file_path() else {
        return Vec::new();
    };
    load_from_path(&path).online_room_history
}

pub(crate) fn remember_online_room(url: &str, name: Option<&str>) {
    if let Err(err) = update_local_settings(|settings| settings.remember_online_room(url, name)) {
        warn!("Failed to persist online room history: {err:?}");
    }
}

pub(crate) fn load_online_nickname() -> Option<String> {
    let path = settings_file_path().ok()?;
    load_from_path(&path)
        .online_nickname
        .filter(|s| !s.trim().is_empty())
}

pub(crate) fn save_online_nickname(nickname: Option<&str>) {
    let normalized = nickname.map(str::trim).filter(|s| !s.is_empty());
    if let Err(err) = update_local_settings(|settings| {
        if settings.online_nickname.as_deref() == normalized {
            return false;
        }
        settings.online_nickname = normalized.map(str::to_owned);
        true
    }) {
        warn!("Failed to persist online nickname: {err:?}");
    }
}

pub(crate) fn load_online_cursor_color() -> Option<String> {
    let path = settings_file_path().ok()?;
    load_from_path(&path)
        .online_cursor_color
        .filter(|s| !s.trim().is_empty())
}

pub(crate) fn save_online_cursor_color(color: Option<&str>) {
    let normalized = color.map(str::trim).filter(|s| !s.is_empty());
    if let Err(err) = update_local_settings(|settings| {
        if settings.online_cursor_color.as_deref() == normalized {
            return false;
        }
        settings.online_cursor_color = normalized.map(str::to_owned);
        true
    }) {
        warn!("Failed to persist online cursor color: {err:?}");
    }
}

pub(crate) fn load_ai_profiles_raw() -> (Vec<serde_json::Value>, Option<String>) {
    let Ok(path) = settings_file_path() else {
        return (Vec::new(), None);
    };
    let settings = load_from_path(&path);
    (settings.ai_profiles, settings.ai_active_profile_id)
}

pub(crate) fn save_ai_profiles_raw(
    profiles: Vec<serde_json::Value>,
    active_id: Option<String>,
) {
    if let Err(err) = update_local_settings(|settings| {
        if settings.ai_profiles == profiles && settings.ai_active_profile_id == active_id {
            return false;
        }
        settings.ai_profiles = profiles;
        settings.ai_active_profile_id = active_id;
        true
    }) {
        warn!("Failed to persist AI profiles: {err:?}");
    }
}

pub(crate) fn save_online_room_owner_key(url: &str, owner_key: &str) {
    let url = url.trim().trim_end_matches('/');
    let owner_key = owner_key.trim();
    if url.is_empty() || owner_key.is_empty() {
        return;
    }
    if let Err(err) = update_local_settings(|settings| {
        if settings.online_room_owner_keys.get(url).map(String::as_str) == Some(owner_key) {
            return false;
        }
        settings
            .online_room_owner_keys
            .insert(url.to_owned(), owner_key.to_owned());
        true
    }) {
        warn!("Failed to persist online room owner key: {err:?}");
    }
}

pub(crate) fn load_online_room_owner_key(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    let path = settings_file_path().ok()?;
    load_from_path(&path)
        .online_room_owner_keys
        .get(url)
        .cloned()
        .filter(|s| !s.trim().is_empty())
}

fn clamp_ai_text_font_size(size: u32) -> u32 {
    if size == 0 {
        DEFAULT_AI_TEXT_FONT_SIZE
    } else {
        size.clamp(MIN_AI_TEXT_FONT_SIZE, MAX_AI_TEXT_FONT_SIZE)
    }
}

fn clamp_ai_latex_font_size(size: u32) -> u32 {
    if size == 0 {
        DEFAULT_AI_LATEX_FONT_SIZE
    } else {
        size.clamp(MIN_AI_LATEX_FONT_SIZE, MAX_AI_LATEX_FONT_SIZE)
    }
}

fn ai_thread_owner_map_key(room_url: &str, thread_id: &str) -> Option<String> {
    let url = room_url.trim().trim_end_matches('/');
    let tid = thread_id.trim();
    if url.is_empty() || tid.is_empty() {
        return None;
    }
    Some(format!("{url}#{tid}"))
}

pub(crate) fn load_ai_font_sizes() -> (u32, u32) {
    let Ok(path) = settings_file_path() else {
        return (DEFAULT_AI_TEXT_FONT_SIZE, DEFAULT_AI_LATEX_FONT_SIZE);
    };
    let settings = load_from_path(&path);
    (
        clamp_ai_text_font_size(settings.ai_text_font_size),
        clamp_ai_latex_font_size(settings.ai_latex_font_size),
    )
}

pub(crate) fn save_ai_font_sizes(text_size: u32, latex_size: u32) {
    let text_size = clamp_ai_text_font_size(text_size);
    let latex_size = clamp_ai_latex_font_size(latex_size);
    if let Err(err) = update_local_settings(|settings| {
        if settings.ai_text_font_size == text_size && settings.ai_latex_font_size == latex_size {
            return false;
        }
        settings.ai_text_font_size = text_size;
        settings.ai_latex_font_size = latex_size;
        true
    }) {
        warn!("Failed to persist AI font sizes: {err:?}");
    }
}

pub(crate) fn save_ai_thread_owner_key(room_url: &str, thread_id: &str, owner_key: &str) {
    let Some(key) = ai_thread_owner_map_key(room_url, thread_id) else {
        return;
    };
    let owner_key = owner_key.trim();
    if owner_key.is_empty() {
        return;
    }
    if let Err(err) = update_local_settings(|settings| {
        if settings.ai_thread_owner_keys.get(&key).map(String::as_str) == Some(owner_key) {
            return false;
        }
        settings
            .ai_thread_owner_keys
            .insert(key, owner_key.to_owned());
        true
    }) {
        warn!("Failed to persist AI thread owner key: {err:?}");
    }
}

pub(crate) fn load_ai_thread_owner_key(room_url: &str, thread_id: &str) -> Option<String> {
    let key = ai_thread_owner_map_key(room_url, thread_id)?;
    let path = settings_file_path().ok()?;
    load_from_path(&path)
        .ai_thread_owner_keys
        .get(&key)
        .cloned()
        .filter(|s| !s.trim().is_empty())
}

pub(crate) fn remove_ai_thread_owner_key(room_url: &str, thread_id: &str) {
    let Some(key) = ai_thread_owner_map_key(room_url, thread_id) else {
        return;
    };
    if let Err(err) = update_local_settings(|settings| {
        settings.ai_thread_owner_keys.remove(&key).is_some()
    }) {
        warn!("Failed to remove AI thread owner key: {err:?}");
    }
}

pub(crate) fn load_minimap_prefs() -> (String, i32) {
    let Ok(path) = settings_file_path() else {
        return ("bottom-right".to_owned(), 160);
    };
    let settings = load_from_path(&path);
    (settings.minimap_corner, settings.minimap_width)
}

pub(crate) fn save_minimap_prefs(corner: &str, width: i32) {
    if let Err(err) = update_local_settings(|settings| {
        if settings.minimap_corner == corner && settings.minimap_width == width {
            return false;
        }
        settings.minimap_corner = corner.to_owned();
        settings.minimap_width = width;
        true
    }) {
        warn!("Failed to persist minimap preferences: {err:?}");
    }
}

impl RnAppWindow {
    pub(crate) fn load_local_settings(&self) -> anyhow::Result<()> {
        let path = settings_file_path()?;
        let s = load_from_path(&path);

        if s.is_maximized {
            self.maximize();
        } else if s.window_width > 0 && s.window_height > 0 {
            self.set_default_size(s.window_width, s.window_height);
        }

        self.split_view().set_show_sidebar(s.sidebar_show);
        self.app()
            .activate_action("color-scheme", Some(&s.color_scheme.to_variant()));

        self.set_autosave(s.autosave);
        self.set_autosave_interval_secs(s.autosave_interval_secs);
        self.set_righthanded(s.righthanded);
        self.set_block_pinch_zoom(s.block_pinch_zoom);
        self.set_touch_drawing(s.touch_drawing);
        self.set_respect_borders(s.respect_borders);
        self.set_lock_pen_state(PenMode::Pen, s.lock_pen);
        self.set_lock_pen_state(PenMode::Eraser, s.lock_eraser);

        let sp = self.sidebar().settings_panel();
        sp.general_show_scrollbars_row()
            .set_active(s.show_scrollbars);
        sp.general_inertial_scrolling_row()
            .set_active(s.inertial_scrolling);
        sp.general_regular_cursor_picker()
            .set_picked(Some(s.regular_cursor));
        sp.general_drawing_cursor_picker()
            .set_picked(Some(s.drawing_cursor));
        sp.general_show_drawing_cursor_row()
            .set_active(s.show_drawing_cursor);

        let cp = self.overlays().colorpicker();
        cp.set_stroke_color(array_to_rgba(s.active_stroke_color));
        cp.set_fill_color(array_to_rgba(s.active_fill_color));
        let setters = [
            cp.setter_1(),
            cp.setter_2(),
            cp.setter_3(),
            cp.setter_4(),
            cp.setter_5(),
            cp.setter_6(),
            cp.setter_7(),
            cp.setter_8(),
            cp.setter_9(),
        ];
        for (setter, color) in setters.into_iter().zip(s.colorpicker_colors) {
            setter.set_color(array_to_rgba(color));
        }

        let brush_wp = self.overlays().penssidebar().brush_page().stroke_width_picker();
        brush_wp.setter_1().set_stroke_width(s.brush_widths[0]);
        brush_wp.setter_2().set_stroke_width(s.brush_widths[1]);
        brush_wp.setter_3().set_stroke_width(s.brush_widths[2]);

        let shaper_wp = self.overlays().penssidebar().shaper_page().stroke_width_picker();
        shaper_wp.setter_1().set_stroke_width(s.shaper_widths[0]);
        shaper_wp.setter_2().set_stroke_width(s.shaper_widths[1]);
        shaper_wp.setter_3().set_stroke_width(s.shaper_widths[2]);

        let eraser_wp = self.overlays().penssidebar().eraser_page().stroke_width_picker();
        eraser_wp.setter_1().set_stroke_width(s.eraser_widths[0]);
        eraser_wp.setter_2().set_stroke_width(s.eraser_widths[1]);
        eraser_wp.setter_3().set_stroke_width(s.eraser_widths[2]);

        if !s.workspace_list.is_empty() {
            self.sidebar()
                .workspacebrowser()
                .workspacesbar()
                .load_from_local_vec(&s.workspace_list, s.selected_workspace_index);
        }

        if let Some(engine_config) = s.engine_config {
            self.engine_config().load_values(engine_config);
        }
        if let Some(doc_preset) = s.document_config_preset {
            self.imp().document_config_preset.replace(doc_preset);
        }
        if let Some(canvas) = self.active_tab_canvas() {
            let widget_flags = canvas
                .engine_mut()
                .install_config(self.engine_config(), env::pkg_data_dir().ok());
            self.handle_widget_flags(widget_flags, &canvas);
        }

        Ok(())
    }

    pub(crate) fn save_local_settings(&self) -> anyhow::Result<()> {
        let path = settings_file_path()?;
        let _lock = lock_settings(&path)?;
        // Preserve fields managed outside AppWindow, including online preferences.
        let mut s = load_from_path(&path);

        s.is_maximized = self.is_maximized();
        if !s.is_maximized && self.width() > 0 && self.height() > 0 {
            s.window_width = self.width();
            s.window_height = self.height();
        }
        s.sidebar_show = self.split_view().shows_sidebar();
        s.color_scheme = match self.app().style_manager().color_scheme() {
            adw::ColorScheme::Default => "default",
            adw::ColorScheme::ForceLight => "force-light",
            adw::ColorScheme::ForceDark => "force-dark",
            _ => "default",
        }
        .to_owned();

        s.autosave = self.autosave();
        s.autosave_interval_secs = self.autosave_interval_secs();
        s.righthanded = self.righthanded();
        s.block_pinch_zoom = self.block_pinch_zoom();
        s.touch_drawing = self.touch_drawing();
        s.respect_borders = self.respect_borders();
        s.lock_pen = self.lock_pen_state(PenMode::Pen);
        s.lock_eraser = self.lock_pen_state(PenMode::Eraser);

        let sp = self.sidebar().settings_panel();
        s.show_scrollbars = sp.general_show_scrollbars_row().is_active();
        s.inertial_scrolling = sp.general_inertial_scrolling_row().is_active();
        if let Some(picked) = sp.general_regular_cursor_picker().picked() {
            s.regular_cursor = picked;
        }
        if let Some(picked) = sp.general_drawing_cursor_picker().picked() {
            s.drawing_cursor = picked;
        }
        s.show_drawing_cursor = sp.general_show_drawing_cursor_row().is_active();

        let cp = self.overlays().colorpicker();
        s.active_stroke_color = rgba_to_array(cp.stroke_color());
        s.active_fill_color = rgba_to_array(cp.fill_color());
        s.colorpicker_colors = [
            rgba_to_array(cp.setter_1().color()),
            rgba_to_array(cp.setter_2().color()),
            rgba_to_array(cp.setter_3().color()),
            rgba_to_array(cp.setter_4().color()),
            rgba_to_array(cp.setter_5().color()),
            rgba_to_array(cp.setter_6().color()),
            rgba_to_array(cp.setter_7().color()),
            rgba_to_array(cp.setter_8().color()),
            rgba_to_array(cp.setter_9().color()),
        ];

        let brush_wp = self.overlays().penssidebar().brush_page().stroke_width_picker();
        s.brush_widths = [
            brush_wp.setter_1().stroke_width(),
            brush_wp.setter_2().stroke_width(),
            brush_wp.setter_3().stroke_width(),
        ];

        let shaper_wp = self.overlays().penssidebar().shaper_page().stroke_width_picker();
        s.shaper_widths = [
            shaper_wp.setter_1().stroke_width(),
            shaper_wp.setter_2().stroke_width(),
            shaper_wp.setter_3().stroke_width(),
        ];

        let eraser_wp = self.overlays().penssidebar().eraser_page().stroke_width_picker();
        s.eraser_widths = [
            eraser_wp.setter_1().stroke_width(),
            eraser_wp.setter_2().stroke_width(),
            eraser_wp.setter_3().stroke_width(),
        ];

        let (entries, selected) = self
            .sidebar()
            .workspacebrowser()
            .workspacesbar()
            .save_to_local_vec();
        s.workspace_list = entries;
        s.selected_workspace_index = selected;

        s.engine_config = Some(self.engine_config().read().clone());
        s.document_config_preset = Some(self.document_config_preset_ref().clone());

        save_to_path(&path, &s)
    }

    pub(crate) fn setup_periodic_local_save(&self) {
        if let Some(removed_id) = self
            .imp()
            .periodic_configsave_source_id
            .borrow_mut()
            .replace(glib::source::timeout_add_seconds_local(
                Self::PERIODIC_CONFIGSAVE_INTERVAL,
                clone!(
                    #[weak(rename_to=appwindow)]
                    self,
                    #[upgrade_or]
                    glib::ControlFlow::Break,
                    move || {
                        if let Err(e) = appwindow.save_local_settings() {
                            error!("Saving local settings in periodic save task failed, Err: {e:?}");
                        }
                        glib::ControlFlow::Continue
                    }
                ),
            ))
        {
            removed_id.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rnote_compose::penevent::ShortcutKey;
    use rnote_engine::pens::PenStyle;
    use rnote_engine::pens::shortcuts::{ShortcutAction, ShortcutMode};

    #[test]
    fn roundtrip_and_preserves_stylus_shortcuts_and_server_history() {
        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);

        let mut engine_cfg = EngineConfig::default();
        engine_cfg.pens_config.register_shortcut(
            ShortcutKey::StylusSecondaryButton,
            ShortcutAction::ChangePenStyle {
                style: PenStyle::Selector,
                mode: ShortcutMode::Disabled,
            },
        );

        let s = LocalSettings {
            window_width: 1280,
            window_height: 800,
            is_maximized: true,
            righthanded: false,
            brush_widths: [1.5, 4.5, 10.0],
            engine_config: Some(engine_cfg),
            online_server_history: vec!["https://example.org".to_owned()],
            workspace_list: vec![LocalWorkspaceEntry {
                dir: "/tmp".to_owned(),
                icon: "folder-symbolic".to_owned(),
                color: 12345,
                name: "Test".to_owned(),
            }],
            selected_workspace_index: 0,
            ..Default::default()
        };

        save_to_path(&path, &s).unwrap();
        let loaded = load_from_path(&path);

        assert_eq!(loaded.window_width, 1280);
        assert_eq!(loaded.window_height, 800);
        assert!(loaded.is_maximized);
        assert!(!loaded.righthanded);
        assert_eq!(loaded.brush_widths, [1.5, 4.5, 10.0]);
        assert_eq!(loaded.online_server_history, s.online_server_history);
        assert_eq!(loaded.workspace_list, s.workspace_list);
        assert_eq!(
            loaded
                .engine_config
                .unwrap()
                .pens_config
                .get_shortcut_action(ShortcutKey::StylusSecondaryButton),
            Some(ShortcutAction::ChangePenStyle {
                style: PenStyle::Selector,
                mode: ShortcutMode::Disabled,
            })
        );

        // Corrupt file falls back cleanly to defaults without panicking.
        fs::write(&path, b"{not json").unwrap();
        let fallback = load_from_path(&path);
        assert_eq!(fallback.color_scheme, "default");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_history_starts_empty_with_legacy_settings_and_keeps_unique_recent_servers() {
        // A legacy URL records an attempt, which may not have connected successfully.
        let mut settings: LocalSettings = serde_json::from_str(
            r#"{"online_server_url":"https://example.org","online_nickname":"Alice"}"#,
        )
        .unwrap();
        assert!(settings.online_server_history.is_empty());
        assert_eq!(settings.online_nickname.as_deref(), Some("Alice"));

        let servers: Vec<_> = (0..=ONLINE_SERVER_HISTORY_LIMIT)
            .map(|index| format!("https://server-{index}.example.org"))
            .collect();
        for url in &servers {
            assert!(settings.remember_online_server(url));
        }
        let mut expected: Vec<_> = servers[1..].iter().rev().cloned().collect();
        assert_eq!(settings.online_server_history, expected);

        assert!(settings.remember_online_server(&servers[1]));
        assert!(!settings.remember_online_server(&servers[1]));
        expected.rotate_right(1);
        assert_eq!(settings.online_server_history, expected);
    }

    #[test]
    fn minimap_prefs_default_for_legacy_settings_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-minimap-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);

        let legacy: LocalSettings = serde_json::from_str(r#"{"sidebar_show":true}"#).unwrap();
        assert_eq!(legacy.minimap_corner, "bottom-right");
        assert_eq!(legacy.minimap_width, 160);

        let s = LocalSettings {
            minimap_corner: "top-left".to_owned(),
            minimap_width: 240,
            ..Default::default()
        };
        save_to_path(&path, &s).unwrap();
        let loaded = load_from_path(&path);
        assert_eq!(loaded.minimap_corner, "top-left");
        assert_eq!(loaded.minimap_width, 240);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_history_defaults_for_legacy_settings_deduplicates_updates_name_and_truncates() {
        let mut settings: LocalSettings =
            serde_json::from_str(r#"{"online_server_history":["https://example.org"]}"#).unwrap();
        assert!(settings.online_room_history.is_empty());

        let url = |i: usize| format!("https://example.org/rooms/room-{i:032}");
        assert!(!settings.remember_online_room("   ", Some("Ignored")));

        assert!(settings.remember_online_room(&url(0), Some("Lecture 1")));
        assert_eq!(settings.online_room_history.len(), 1);
        assert_eq!(
            settings.online_room_history[0].name.as_deref(),
            Some("Lecture 1")
        );

        // Same URL at index 0 with empty/None name is a no-op and preserves existing name.
        assert!(!settings.remember_online_room(&url(0), None));
        assert!(!settings.remember_online_room(&url(0), Some("   ")));
        assert_eq!(
            settings.online_room_history[0].name.as_deref(),
            Some("Lecture 1")
        );

        // Same URL at index 0 with new name updates in place.
        assert!(settings.remember_online_room(&url(0), Some("Lecture 1 (Updated)")));
        assert_eq!(settings.online_room_history.len(), 1);
        assert_eq!(
            settings.online_room_history[0].name.as_deref(),
            Some("Lecture 1 (Updated)")
        );

        // Fill past the limit; oldest entry is evicted.
        for i in 1..=ONLINE_ROOM_HISTORY_LIMIT {
            assert!(settings.remember_online_room(&url(i), None));
        }
        assert_eq!(settings.online_room_history.len(), ONLINE_ROOM_HISTORY_LIMIT);
        assert_eq!(settings.online_room_history[0].url, url(ONLINE_ROOM_HISTORY_LIMIT));
        assert!(
            settings
                .online_room_history
                .iter()
                .all(|e| e.url != url(0))
        );

        // Re-adding an existing entry moves it to front and updates name if non-empty.
        let target = url(3);
        assert!(settings.remember_online_room(&target, Some("Board 3")));
        assert_eq!(settings.online_room_history.len(), ONLINE_ROOM_HISTORY_LIMIT);
        assert_eq!(settings.online_room_history[0].url, target);
        assert_eq!(
            settings.online_room_history[0].name.as_deref(),
            Some("Board 3")
        );

        // Re-adding another entry after it moves it back with None preserving its name.
        let other = url(5);
        assert!(settings.remember_online_room(&other, None));
        assert!(settings.remember_online_room(&target, None));
        assert_eq!(settings.online_room_history[0].url, target);
        assert_eq!(
            settings.online_room_history[0].name.as_deref(),
            Some("Board 3")
        );
    }

    #[test]
    fn corrupt_settings_are_backed_up_to_bak_file() {
        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-backup-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);
        let bak_path = dir.join("settings.json.bak");
        let corrupt = b"{corrupt json with room token secret";

        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, corrupt).unwrap();

        let fallback = load_from_path(&path);
        assert_eq!(fallback.color_scheme, "default");
        assert_eq!(fs::read(&bak_path).unwrap(), corrupt);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode();
            assert_eq!(bak_mode & 0o077, 0);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn settings_files_and_dir_have_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-perms-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);
        let tmp_path = path.with_extension("json.tmp");
        let lock_path = path.with_extension("lock");

        // Pre-create with overly permissive modes to confirm existing paths are tightened.
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&tmp_path, b"stale").unwrap();
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&lock_path, b"").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();

        let _lock = lock_settings(&path).unwrap();
        save_to_path(&path, &LocalSettings::default()).unwrap();

        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode();
        let file_mode = fs::metadata(&path).unwrap().permissions().mode();
        let lock_mode = fs::metadata(&lock_path).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o077, 0);
        assert_eq!(file_mode & 0o077, 0);
        assert_eq!(lock_mode & 0o077, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_profiles_and_room_owner_keys_default_for_legacy_settings_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-ai-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);

        let legacy: LocalSettings = serde_json::from_str(r#"{"sidebar_show":false}"#).unwrap();
        assert!(legacy.ai_profiles.is_empty());
        assert!(legacy.ai_active_profile_id.is_none());
        assert!(legacy.online_room_owner_keys.is_empty());

        let profile = serde_json::json!({
            "id": "openai-main",
            "name": "OpenAI",
            "api_key": "sk-test-secret",
        });
        let room_url = "https://example.org/rooms/abcdefghijklmnopqrstuvwxyz0123456789";
        let mut owner_keys = BTreeMap::new();
        owner_keys.insert(room_url.to_owned(), "owner-secret-123".to_owned());

        let s = LocalSettings {
            ai_profiles: vec![profile.clone()],
            ai_active_profile_id: Some("openai-main".to_owned()),
            online_room_owner_keys: owner_keys,
            ..Default::default()
        };
        save_to_path(&path, &s).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o077, 0);
        }

        let loaded = load_from_path(&path);
        assert_eq!(loaded.ai_profiles, vec![profile]);
        assert_eq!(loaded.ai_active_profile_id.as_deref(), Some("openai-main"));
        assert_eq!(
            loaded.online_room_owner_keys.get(room_url).map(String::as_str),
            Some("owner-secret-123")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_font_sizes_and_thread_owner_keys_defaults_clamping_roundtrip_and_perms() {
        let dir = std::env::temp_dir().join(format!(
            "rnote-local-settings-ai-fonts-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join(SETTINGS_FILE_NAME);

        // Legacy JSON missing the new fields gets defaults.
        let legacy: LocalSettings = serde_json::from_str(r#"{"sidebar_show":false}"#).unwrap();
        assert_eq!(legacy.ai_text_font_size, 13);
        assert_eq!(legacy.ai_latex_font_size, 13);
        assert!(legacy.ai_thread_owner_keys.is_empty());

        // Legacy JSON with 0 falls back to defaults; out-of-range values clamp cleanly.
        assert_eq!(clamp_ai_text_font_size(0), 13);
        assert_eq!(clamp_ai_text_font_size(5), 11);
        assert_eq!(clamp_ai_text_font_size(99), 20);
        assert_eq!(clamp_ai_latex_font_size(0), 13);
        assert_eq!(clamp_ai_latex_font_size(4), 10);
        assert_eq!(clamp_ai_latex_font_size(99), 26);

        let map_key = ai_thread_owner_map_key(" https://example.org/rooms/abc/ ", " thread-1 ")
            .unwrap();
        assert_eq!(map_key, "https://example.org/rooms/abc#thread-1");
        assert!(ai_thread_owner_map_key("   ", "thread-1").is_none());
        assert!(ai_thread_owner_map_key("https://example.org/rooms/abc", "  ").is_none());

        let mut thread_keys = BTreeMap::new();
        thread_keys.insert(map_key.clone(), "thread-owner-secret".to_owned());
        let s = LocalSettings {
            ai_text_font_size: clamp_ai_text_font_size(16),
            ai_latex_font_size: clamp_ai_latex_font_size(19),
            ai_thread_owner_keys: thread_keys,
            ..Default::default()
        };
        save_to_path(&path, &s).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o077, 0);
        }

        let loaded = load_from_path(&path);
        assert_eq!(loaded.ai_text_font_size, 16);
        assert_eq!(loaded.ai_latex_font_size, 19);
        assert_eq!(
            loaded.ai_thread_owner_keys.get(&map_key).map(String::as_str),
            Some("thread-owner-secret")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
