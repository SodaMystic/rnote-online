use super::provider::ChatSource;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) const MAX_CHAT_MESSAGES: usize = 200;
pub(crate) const DEFAULT_THREAD_ID: &str = "default";
pub(crate) const DEFAULT_THREAD_TITLE: &str = "Основной чат";
pub(crate) const MAX_CHAT_THREADS: usize = 50;

const CHAT_STORE_VERSION: u32 = 2;
const AUTO_TITLE_MAX_CHARS: usize = 40;
const APP_DIR_NAME: &str = "rnote-online";
const AI_CHATS_DIR_NAME: &str = "ai_chats";

fn default_context_kind() -> String {
    "none".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatMessage {
    pub id: String,
    pub role: String,
    pub author: String,
    #[serde(default)]
    pub author_color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_context_kind")]
    pub context_kind: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ChatSource>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatThread {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
}

impl ChatThread {
    pub(crate) fn new(id: impl Into<String>, title: impl Into<String>, now: i64) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
        }
    }

    pub(crate) fn default_thread(now: i64) -> Self {
        Self::new(DEFAULT_THREAD_ID, DEFAULT_THREAD_TITLE, now)
    }
}

pub(crate) fn auto_title_from_prompt(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or("").trim();
    let collapsed = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return DEFAULT_THREAD_TITLE.to_owned();
    }
    if collapsed.chars().count() > AUTO_TITLE_MAX_CHARS {
        let mut title: String = collapsed.chars().take(AUTO_TITLE_MAX_CHARS).collect();
        let trimmed_len = title.trim_end().len();
        title.truncate(trimmed_len);
        title.push('…');
        title
    } else {
        collapsed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ChatStoreFile {
    version: u32,
    #[serde(default)]
    threads: Vec<ChatThread>,
}

#[derive(Serialize)]
struct ChatStoreFileRef<'a> {
    version: u32,
    threads: &'a [ChatThread],
}

pub(crate) fn chat_storage_key(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn chats_dir() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => std::env::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Не удалось определить домашнюю директорию"))?
            .join(".config"),
    };
    Ok(base.join(APP_DIR_NAME).join(AI_CHATS_DIR_NAME))
}

fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn thread_path_in(dir: &Path, raw_key: &str) -> PathBuf {
    dir.join(format!("{}.json", chat_storage_key(raw_key)))
}

fn normalize_messages(messages: &mut Vec<ChatMessage>) {
    messages.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    if messages.len() > MAX_CHAT_MESSAGES {
        let excess = messages.len() - MAX_CHAT_MESSAGES;
        messages.drain(..excess);
    }
}

fn trim_threads(threads: &mut Vec<ChatThread>) {
    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
    while threads.len() > MAX_CHAT_THREADS {
        if let Some(pos) = threads.iter().rposition(|t| t.id != DEFAULT_THREAD_ID) {
            threads.remove(pos);
        } else {
            threads.pop();
        }
    }
}

fn load_threads_from_dir(dir: &Path, raw_key: &str) -> Vec<ChatThread> {
    let path = thread_path_in(dir, raw_key);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    if let Ok(mut store) = serde_json::from_str::<ChatStoreFile>(&raw)
        && store.version == CHAT_STORE_VERSION
    {
        for thread in &mut store.threads {
            normalize_messages(&mut thread.messages);
        }
        trim_threads(&mut store.threads);
        return store.threads;
    }
    if let Ok(mut messages) = serde_json::from_str::<Vec<ChatMessage>>(&raw) {
        if messages.is_empty() {
            return Vec::new();
        }
        normalize_messages(&mut messages);
        let created_at = messages.first().map(|m| m.created_at).unwrap_or(0);
        let updated_at = messages.last().map(|m| m.created_at).unwrap_or(created_at);
        return vec![ChatThread {
            id: DEFAULT_THREAD_ID.to_owned(),
            title: DEFAULT_THREAD_TITLE.to_owned(),
            created_at,
            updated_at,
            messages,
        }];
    }
    Vec::new()
}

fn save_threads_to_dir(dir: &Path, raw_key: &str, threads: &[ChatThread]) -> anyhow::Result<()> {
    ensure_private_dir(dir).context("Не удалось создать папку истории ИИ-чатов")?;
    let target = thread_path_in(dir, raw_key);
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        chat_storage_key(raw_key),
        uuid::Uuid::new_v4()
    ));

    let payload = serde_json::to_vec_pretty(&ChatStoreFileRef {
        version: CHAT_STORE_VERSION,
        threads,
    })
    .context("Ошибка сериализации чатов")?;

    let write_res = (|| -> anyhow::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .context("Не удалось создать временный файл чата")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o077 != 0 {
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
        }
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target).context("Не удалось сохранить файл чата")?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

fn delete_thread_storage_in_dir(dir: &Path, raw_key: &str) -> anyhow::Result<()> {
    let target = thread_path_in(dir, raw_key);
    match fs::remove_file(&target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("Не удалось удалить историю чата"),
    }
}

pub(crate) fn load_threads(raw_key: &str) -> Vec<ChatThread> {
    match chats_dir() {
        Ok(dir) => load_threads_from_dir(&dir, raw_key),
        Err(_) => Vec::new(),
    }
}

pub(crate) fn save_threads(raw_key: &str, threads: &[ChatThread]) -> anyhow::Result<()> {
    let dir = chats_dir()?;
    save_threads_to_dir(&dir, raw_key, threads)
}

pub(crate) fn delete_thread_storage(raw_key: &str) -> anyhow::Result<()> {
    let dir = chats_dir()?;
    delete_thread_storage_in_dir(&dir, raw_key)
}

pub(crate) fn merge_threads(
    target: &mut Vec<ChatThread>,
    incoming: impl IntoIterator<Item = ChatThread>,
) -> bool {
    let before = target.clone();

    for mut inc in incoming {
        if inc.id.trim().is_empty() {
            continue;
        }
        if let Some(existing) = target.iter_mut().find(|t| t.id == inc.id) {
            let _ = merge_messages(&mut existing.messages, inc.messages);

            let existing_is_default = existing.title.trim().is_empty()
                || existing.title.trim() == DEFAULT_THREAD_TITLE;
            let inc_trimmed = inc.title.trim();
            let inc_is_default = inc_trimmed.is_empty() || inc_trimmed == DEFAULT_THREAD_TITLE;
            if !inc_trimmed.is_empty()
                && (inc.updated_at > existing.updated_at
                    || (inc.updated_at == existing.updated_at && !inc_is_default)
                    || (existing_is_default && !inc_is_default))
            {
                existing.title = inc_trimmed.to_owned();
            }

            existing.updated_at = existing.updated_at.max(inc.updated_at);
            if existing.created_at == 0 {
                existing.created_at = inc.created_at;
            } else if inc.created_at != 0 {
                existing.created_at = existing.created_at.min(inc.created_at);
            }
        } else {
            normalize_messages(&mut inc.messages);
            target.push(inc);
        }
    }

    trim_threads(target);
    *target != before
}

pub(crate) fn merge_messages(
    target: &mut Vec<ChatMessage>,
    incoming: impl IntoIterator<Item = ChatMessage>,
) -> bool {
    let before = target.clone();
    let mut seen: HashSet<String> = target.iter().map(|m| m.id.clone()).collect();

    for msg in incoming {
        if seen.insert(msg.id.clone()) {
            target.push(msg);
        }
    }

    normalize_messages(target);

    *target != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_msg(id: &str, created_at: i64, content: &str) -> ChatMessage {
        ChatMessage {
            id: id.to_owned(),
            role: "user".to_owned(),
            author: "Tester".to_owned(),
            author_color: "#3584e4".to_owned(),
            model: None,
            context_kind: "none".to_owned(),
            content: content.to_owned(),
            reasoning: None,
            sources: Vec::new(),
            created_at,
        }
    }

    #[test]
    fn storage_key_is_safe_lowercase_sha256() {
        let key = chat_storage_key("../../etc/passwd?room=wss://secret.example/r1");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(!key.contains('/'));
        assert!(!key.contains(".."));
        assert_eq!(key, chat_storage_key("../../etc/passwd?room=wss://secret.example/r1"));
        assert_ne!(key, chat_storage_key("other-room"));
    }

    #[test]
    fn auto_title_collapses_whitespace_and_truncates() {
        assert_eq!(auto_title_from_prompt(""), DEFAULT_THREAD_TITLE);
        assert_eq!(auto_title_from_prompt("   \n  "), DEFAULT_THREAD_TITLE);
        assert_eq!(
            auto_title_from_prompt("  Привет   мир\nвторая строка  "),
            "Привет мир"
        );
        let long = "а".repeat(50);
        let titled = auto_title_from_prompt(&long);
        assert!(titled.ends_with('…'));
        assert_eq!(titled.chars().count(), AUTO_TITLE_MAX_CHARS + 1);
    }

    #[test]
    fn save_load_threads_roundtrip_and_unix_perms() {
        let dir = std::env::temp_dir().join(format!("rnote-ai-store-test-{}", uuid::Uuid::new_v4()));
        let key = "wss://example.com/room/42";
        let t1 = ChatThread {
            id: "t1".to_owned(),
            title: "Первый тред".to_owned(),
            created_at: 10,
            updated_at: 20,
            messages: vec![make_msg("m1", 10, "Первый"), make_msg("m2", 20, "Второй")],
        };
        let t2 = ChatThread {
            id: DEFAULT_THREAD_ID.to_owned(),
            title: DEFAULT_THREAD_TITLE.to_owned(),
            created_at: 5,
            updated_at: 30,
            messages: vec![make_msg("m0", 5, "Старт")],
        };

        save_threads_to_dir(&dir, key, &[t1.clone(), t2.clone()]).unwrap();
        let path = thread_path_in(&dir, key);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // Verify v2 envelope on disk.
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], 2);
        assert_eq!(parsed["threads"].as_array().unwrap().len(), 2);

        // Loaded newest-first.
        assert_eq!(load_threads_from_dir(&dir, key), vec![t2, t1]);
        delete_thread_storage_in_dir(&dir, key).unwrap();
        assert!(load_threads_from_dir(&dir, key).is_empty());
        // Deleting again is a no-op.
        delete_thread_storage_in_dir(&dir, key).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_threads_migrates_legacy_flat_messages() {
        let dir = std::env::temp_dir().join(format!("rnote-ai-legacy-test-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let key = "doc:/tmp/notes.rnote";
        let legacy_msgs = vec![
            make_msg("m2", 200, "Второй"),
            make_msg("m1", 100, "Первый"),
        ];
        fs::write(
            thread_path_in(&dir, key),
            serde_json::to_vec(&legacy_msgs).unwrap(),
        )
        .unwrap();

        let migrated = load_threads_from_dir(&dir, key);
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].id, DEFAULT_THREAD_ID);
        assert_eq!(migrated[0].title, DEFAULT_THREAD_TITLE);
        assert_eq!(migrated[0].created_at, 100);
        assert_eq!(migrated[0].updated_at, 200);
        assert_eq!(
            migrated[0].messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m1", "m2"]
        );

        // Empty legacy file yields no threads.
        fs::write(thread_path_in(&dir, key), "[]").unwrap();
        assert!(load_threads_from_dir(&dir, key).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_threads_merges_messages_preserves_titles_sorts_and_caps() {
        let mut target = vec![
            ChatThread {
                id: "t-old".to_owned(),
                title: "Старый".to_owned(),
                created_at: 100,
                updated_at: 150,
                messages: vec![make_msg("a", 100, "hi")],
            },
            ChatThread {
                id: DEFAULT_THREAD_ID.to_owned(),
                title: DEFAULT_THREAD_TITLE.to_owned(),
                created_at: 10,
                updated_at: 50,
                messages: vec![make_msg("d1", 10, "base")],
            },
        ];

        assert!(merge_threads(
            &mut target,
            vec![
                ChatThread {
                    id: "t-old".to_owned(),
                    title: "Обновлённый".to_owned(),
                    created_at: 80,
                    updated_at: 200,
                    messages: vec![make_msg("a", 100, "dup"), make_msg("b", 200, "new")],
                },
                ChatThread {
                    id: DEFAULT_THREAD_ID.to_owned(),
                    title: "Математика".to_owned(),
                    created_at: 20,
                    updated_at: 40,
                    messages: vec![make_msg("d2", 40, "extra")],
                },
                ChatThread {
                    id: "t-new".to_owned(),
                    title: "Новый".to_owned(),
                    created_at: 300,
                    updated_at: 300,
                    messages: vec![],
                },
            ]
        ));

        let ids: Vec<&str> = target.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["t-new", "t-old", DEFAULT_THREAD_ID]);
        assert_eq!(target[1].title, "Обновлённый");
        assert_eq!(target[1].created_at, 80);
        assert_eq!(target[1].updated_at, 200);
        assert_eq!(target[1].messages.len(), 2);
        // Existing default title replaced by custom incoming title even with older timestamp.
        assert_eq!(target[2].title, "Математика");
        assert_eq!(target[2].created_at, 10);
        assert_eq!(target[2].updated_at, 50);
        assert_eq!(target[2].messages.len(), 2);

        // Older default title must NOT overwrite custom title.
        assert!(!merge_threads(
            &mut target,
            vec![ChatThread {
                id: "t-old".to_owned(),
                title: DEFAULT_THREAD_TITLE.to_owned(),
                created_at: 90,
                updated_at: 200,
                messages: vec![make_msg("a", 100, "dup")],
            }]
        ));
        assert_eq!(target[1].title, "Обновлённый");

        // Capping preserves default thread and keeps newest non-default threads.
        let many = (0..(MAX_CHAT_THREADS + 10))
            .map(|i| ChatThread::new(format!("many-{i:03}"), format!("T{i}"), 1000 + i as i64))
            .collect::<Vec<_>>();
        assert!(merge_threads(&mut target, many));
        assert_eq!(target.len(), MAX_CHAT_THREADS);
        assert!(target.iter().any(|t| t.id == DEFAULT_THREAD_ID));
        assert_eq!(target[0].id, format!("many-{:03}", MAX_CHAT_THREADS + 9));
    }

    #[test]
    fn merge_messages_dedups_sorts_and_caps() {
        let mut target = vec![make_msg("b", 20, "second"), make_msg("a", 10, "first")];
        assert!(merge_messages(
            &mut target,
            vec![
                make_msg("a", 10, "duplicate"),
                make_msg("c", 15, "middle"),
            ]
        ));
        let ids: Vec<&str> = target.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "c", "b"]);
        assert_eq!(target[0].content, "first");

        // Merging identical messages again reports no change.
        assert!(!merge_messages(&mut target, vec![make_msg("c", 15, "middle")]));

        // Exceeding MAX_CHAT_MESSAGES drops oldest messages.
        let many = (0..(MAX_CHAT_MESSAGES + 15))
            .map(|i| make_msg(&format!("msg-{i:04}"), 100 + i as i64, "hi"))
            .collect::<Vec<_>>();
        assert!(merge_messages(&mut target, many));
        assert_eq!(target.len(), MAX_CHAT_MESSAGES);
        assert_eq!(target.first().unwrap().id, "msg-0015");
        assert_eq!(target.last().unwrap().id, format!("msg-{:04}", MAX_CHAT_MESSAGES + 14));
    }
}
