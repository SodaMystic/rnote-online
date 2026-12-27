use anyhow::{Context, anyhow};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const MODELS_TIMEOUT_SECS: u64 = 20;
const CHAT_CONNECT_TIMEOUT_SECS: u64 = 15;
const CHAT_READ_TIMEOUT_SECS: u64 = 180;
const MAX_ERROR_BODY_CHARS: usize = 500;
const MAX_GEMINI_MODEL_PAGES: usize = 10;

pub(crate) const DEFAULT_SYSTEM_PROMPT: &str = "Ты — умный, точный и лаконичный ассистент, встроенный в заметки Rnote.\n\
Помогай пользователю разбирать конспекты, задачи, схемы, код и прикреплённые изображения холста.\n\
Правила оформления:\n\
- ВСЕГДА записывай любые формулы, переменные, индексы, степени, дроби, корни, греческие буквы, суммы, интегралы и математические символы строго в LaTeX (`$...$` для строчных формул, `$$...$$` для вынесенных формул). НИКОГДА не заменяй их юникод-символами вроде ², ₁, ∑, ∫, →, ≤, ≥, ×, α, π в тексте.\n\
- Для структурированных ответов используй Markdown: заголовки, списки, цитаты, блоки кода с указанием языка и таблицы (GFM `| ... | ... |`) для сравнений и сводок.\n\
- Объясняй по шагам и по делу, без лишней воды. Отвечай на языке пользователя (по умолчанию — русский).";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) enum AiProviderKind {
    #[default]
    OpenAiCompatible,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) enum ReasoningEffort {
    #[default]
    Auto,
    Off,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    pub(crate) fn as_label(&self) -> &'static str {
        match self {
            Self::Auto => "Авто",
            Self::Off => "Выкл",
            Self::Low => "Низкий",
            Self::Medium => "Средний",
            Self::High => "Высокий",
        }
    }

    pub(crate) fn all() -> &'static [Self] {
        &[Self::Auto, Self::Off, Self::Low, Self::Medium, Self::High]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AiProviderProfile {
    pub id: String,
    pub name: String,
    pub kind: AiProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub selected_model: String,
    #[serde(default)]
    pub cached_models: Vec<String>,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub web_search_enabled: bool,
}

impl Default for AiProviderProfile {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: "OpenAI-compatible".to_owned(),
            kind: AiProviderKind::OpenAiCompatible,
            base_url: DEFAULT_OPENAI_BASE_URL.to_owned(),
            api_key: String::new(),
            selected_model: String::new(),
            cached_models: Vec::new(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            reasoning_effort: ReasoningEffort::Auto,
            web_search_enabled: false,
        }
    }
}

impl AiProviderProfile {
    pub fn default_gemini() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Gemini".to_owned(),
            kind: AiProviderKind::Gemini,
            base_url: DEFAULT_GEMINI_BASE_URL.to_owned(),
            api_key: String::new(),
            selected_model: String::new(),
            cached_models: Vec::new(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
            reasoning_effort: ReasoningEffort::Auto,
            web_search_enabled: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatSource {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StreamChunk {
    pub text_delta: String,
    pub reasoning_delta: String,
    pub sources: Vec<ChatSource>,
}

#[derive(Debug, Clone)]
pub(crate) struct ChatRequest {
    pub profile: AiProviderProfile,
    pub messages: Vec<ProviderMessage>,
    pub image_pngs: Vec<Vec<u8>>,
    pub extracted_text: Option<String>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub(crate) struct ChatResponse {
    pub content: String,
    pub reasoning: Option<String>,
    pub sources: Vec<ChatSource>,
    pub note: Option<String>,
}

fn ensure_scheme_and_trim(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    }
}

fn path_ends_with_version(path: &str) -> bool {
    let Some(last) = path.trim_end_matches('/').rsplit('/').next() else {
        return false;
    };
    if let Some(rest) = last.strip_prefix('v') {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    } else {
        false
    }
}

pub(crate) fn normalize_openai_base_url(raw: &str) -> String {
    let with_scheme = ensure_scheme_and_trim(raw);
    if with_scheme.is_empty() {
        return DEFAULT_OPENAI_BASE_URL.to_owned();
    }

    if let Ok(mut parsed) = url::Url::parse(&with_scheme) {
        let path = parsed.path().trim_end_matches('/').to_owned();
        if !path_ends_with_version(&path) {
            let new_path = if path.is_empty() {
                "/v1".to_owned()
            } else {
                format!("{path}/v1")
            };
            parsed.set_path(&new_path);
        } else {
            parsed.set_path(&path);
        }
        return parsed.as_str().trim_end_matches('/').to_owned();
    }

    if path_ends_with_version(&with_scheme) {
        with_scheme
    } else {
        format!("{with_scheme}/v1")
    }
}

pub(crate) fn normalize_gemini_base_url(raw: &str) -> String {
    let with_scheme = ensure_scheme_and_trim(raw);
    if with_scheme.is_empty() {
        return DEFAULT_GEMINI_BASE_URL.to_owned();
    }

    let has_gemini_version = |path: &str| {
        let p = path.trim_end_matches('/');
        p.ends_with("/v1beta") || p.ends_with("/v1")
    };

    if let Ok(mut parsed) = url::Url::parse(&with_scheme) {
        let path = parsed.path().trim_end_matches('/').to_owned();
        if !has_gemini_version(&path) {
            let new_path = if path.is_empty() {
                "/v1beta".to_owned()
            } else {
                format!("{path}/v1beta")
            };
            parsed.set_path(&new_path);
        } else {
            parsed.set_path(&path);
        }
        return parsed.as_str().trim_end_matches('/').to_owned();
    }

    if has_gemini_version(&with_scheme) {
        with_scheme
    } else {
        format!("{with_scheme}/v1beta")
    }
}

fn truncate_error_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let snippet: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{snippet}…")
    } else {
        snippet
    }
}

fn format_http_error(status: u16, body: &str) -> String {
    let snippet = truncate_error_body(body);
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

fn merge_sources(target: &mut Vec<ChatSource>, incoming: impl IntoIterator<Item = ChatSource>) {
    for src in incoming {
        let url = src.url.trim();
        if url.is_empty() {
            continue;
        }
        if !target.iter().any(|existing| existing.url == url) {
            let title = if src.title.trim().is_empty() {
                url.to_owned()
            } else {
                src.title.trim().to_owned()
            };
            target.push(ChatSource {
                title,
                url: url.to_owned(),
            });
        }
    }
}

pub(crate) fn fetch_models(
    kind: AiProviderKind,
    base_url: &str,
    api_key: &str,
) -> anyhow::Result<Vec<String>> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(MODELS_TIMEOUT_SECS))
        .timeout_read(Duration::from_secs(MODELS_TIMEOUT_SECS))
        .build();
    let api_key = api_key.trim();

    let mut models = match kind {
        AiProviderKind::OpenAiCompatible => {
            let url = format!("{}/models", normalize_openai_base_url(base_url));
            let mut request = agent.get(&url);
            if !api_key.is_empty() {
                request = request.set("Authorization", &format!("Bearer {api_key}"));
            }
            let response = match request.call() {
                Ok(resp) => resp,
                Err(ureq::Error::Status(status, resp)) => {
                    let body = resp.into_string().unwrap_or_default();
                    return Err(anyhow!(
                        "Не удалось получить список моделей: {}",
                        format_http_error(status, &body)
                    ));
                }
                Err(ureq::Error::Transport(err)) => {
                    return Err(anyhow!("Ошибка сети при запросе моделей: {err}"));
                }
            };
            let json_body: Value = response
                .into_json()
                .context("Некорректный JSON в ответе /models")?;
            parse_openai_models(&json_body)
        }
        AiProviderKind::Gemini => {
            let base = normalize_gemini_base_url(base_url);
            let mut collected = Vec::new();
            let mut page_token: Option<String> = None;

            for _ in 0..MAX_GEMINI_MODEL_PAGES {
                let mut parsed_url = url::Url::parse(&format!("{base}/models"))
                    .context("Некорректный URL Gemini API")?;
                if let Some(token) = page_token.as_deref() {
                    parsed_url.query_pairs_mut().append_pair("pageToken", token);
                }

                let mut request = agent.get(parsed_url.as_str());
                if !api_key.is_empty() {
                    request = request.set("x-goog-api-key", api_key);
                }
                let response = match request.call() {
                    Ok(resp) => resp,
                    Err(ureq::Error::Status(status, resp)) => {
                        let body = resp.into_string().unwrap_or_default();
                        return Err(anyhow!(
                            "Не удалось получить список моделей Gemini: {}",
                            format_http_error(status, &body)
                        ));
                    }
                    Err(ureq::Error::Transport(err)) => {
                        return Err(anyhow!("Ошибка сети при запросе моделей Gemini: {err}"));
                    }
                };
                let json_body: Value = response
                    .into_json()
                    .context("Некорректный JSON в ответе Gemini /models")?;
                collected.extend(parse_gemini_models(&json_body));

                page_token = json_body
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if page_token.is_none() {
                    break;
                }
            }

            collected
        }
    };

    models.sort();
    models.dedup();
    Ok(models)
}

fn parse_openai_models(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_gemini_models(body: &Value) -> Vec<String> {
    body.get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| {
            item.get("supportedGenerationMethods")
                .and_then(Value::as_array)
                .is_some_and(|methods| {
                    methods
                        .iter()
                        .any(|m| m.as_str() == Some("generateContent"))
                })
        })
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .map(|name| name.strip_prefix("models/").unwrap_or(name).trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn compose_text_with_context(base: &str, extracted_text: Option<&str>) -> String {
    let Some(extra) = extracted_text.map(str::trim).filter(|s| !s.is_empty()) else {
        return base.to_owned();
    };
    if base.trim().is_empty() {
        format!("Текст с холста:\n{extra}")
    } else {
        format!("{base}\n\nТекст с холста:\n{extra}")
    }
}

fn build_openai_payload(
    req: &ChatRequest,
    include_reasoning: bool,
    include_web_search: bool,
) -> Value {
    let mut messages = Vec::new();
    let system_prompt = req.profile.system_prompt.trim();
    if !system_prompt.is_empty() {
        messages.push(json!({
            "role": "system",
            "content": system_prompt,
        }));
    }

    let last_user_idx = req.messages.iter().rposition(|m| m.role == "user");
    let has_attachments = !req.image_pngs.is_empty()
        || req
            .extracted_text
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());

    for (idx, msg) in req.messages.iter().enumerate() {
        let is_target_user = last_user_idx == Some(idx) && has_attachments;
        if is_target_user {
            let combined_text = compose_text_with_context(&msg.content, req.extracted_text.as_deref());
            if req.image_pngs.is_empty() {
                messages.push(json!({
                    "role": msg.role,
                    "content": combined_text,
                }));
            } else {
                let mut parts = Vec::with_capacity(req.image_pngs.len() + 1);
                if !combined_text.is_empty() {
                    parts.push(json!({
                        "type": "text",
                        "text": combined_text,
                    }));
                }
                for png in &req.image_pngs {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:image/png;base64,{b64}")
                        }
                    }));
                }
                messages.push(json!({
                    "role": msg.role,
                    "content": parts,
                }));
            }
        } else {
            messages.push(json!({
                "role": msg.role,
                "content": msg.content,
            }));
        }
    }

    if last_user_idx.is_none() && has_attachments {
        let combined_text = compose_text_with_context("", req.extracted_text.as_deref());
        if req.image_pngs.is_empty() {
            messages.push(json!({
                "role": "user",
                "content": combined_text,
            }));
        } else {
            let mut parts = Vec::with_capacity(req.image_pngs.len() + 1);
            if !combined_text.is_empty() {
                parts.push(json!({
                    "type": "text",
                    "text": combined_text,
                }));
            }
            for png in &req.image_pngs {
                let b64 = base64::engine::general_purpose::STANDARD.encode(png);
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:image/png;base64,{b64}")
                    }
                }));
            }
            messages.push(json!({
                "role": "user",
                "content": parts,
            }));
        }
    }

    let mut payload = json!({
        "model": req.profile.selected_model.trim(),
        "messages": messages,
        "stream": true,
    });

    if include_reasoning && let Some(obj) = payload.as_object_mut() {
        let effort = match req.profile.reasoning_effort {
            ReasoningEffort::Low => Some("low"),
            ReasoningEffort::Medium => Some("medium"),
            ReasoningEffort::High => Some("high"),
            ReasoningEffort::Auto | ReasoningEffort::Off => None,
        };
        if let Some(effort) = effort {
            obj.insert("reasoning_effort".to_owned(), Value::String(effort.to_owned()));
        }
    }

    if include_web_search
        && req.profile.web_search_enabled
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert(
            "web_search_options".to_owned(),
            json!({ "search_context_size": "medium" }),
        );
    }

    payload
}

fn build_gemini_payload(
    req: &ChatRequest,
    include_thinking: bool,
    include_web_search: bool,
) -> Value {
    let mut contents = Vec::new();
    let mut system_parts = Vec::new();

    if !req.profile.system_prompt.trim().is_empty() {
        system_parts.push(req.profile.system_prompt.trim().to_owned());
    }

    let last_user_idx = req
        .messages
        .iter()
        .rposition(|m| m.role != "assistant" && m.role != "system");
    let has_attachments = !req.image_pngs.is_empty()
        || req
            .extracted_text
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());

    for (idx, msg) in req.messages.iter().enumerate() {
        if msg.role == "system" {
            if !msg.content.trim().is_empty() {
                system_parts.push(msg.content.trim().to_owned());
            }
            continue;
        }
        let role = if msg.role == "assistant" {
            "model"
        } else {
            "user"
        };
        let mut parts = Vec::new();
        if last_user_idx == Some(idx) && has_attachments {
            let combined_text =
                compose_text_with_context(&msg.content, req.extracted_text.as_deref());
            if !combined_text.is_empty() {
                parts.push(json!({ "text": combined_text }));
            }
            for png in &req.image_pngs {
                let b64 = base64::engine::general_purpose::STANDARD.encode(png);
                parts.push(json!({
                    "inline_data": {
                        "mime_type": "image/png",
                        "data": b64,
                    }
                }));
            }
        } else {
            parts.push(json!({ "text": msg.content }));
        }
        contents.push(json!({
            "role": role,
            "parts": parts,
        }));
    }

    if last_user_idx.is_none() && has_attachments {
        let mut parts = Vec::new();
        let combined_text = compose_text_with_context("", req.extracted_text.as_deref());
        if !combined_text.is_empty() {
            parts.push(json!({ "text": combined_text }));
        }
        for png in &req.image_pngs {
            let b64 = base64::engine::general_purpose::STANDARD.encode(png);
            parts.push(json!({
                "inline_data": {
                    "mime_type": "image/png",
                    "data": b64,
                }
            }));
        }
        contents.push(json!({
            "role": "user",
            "parts": parts,
        }));
    }

    let mut payload = json!({
        "contents": contents,
    });

    if let Some(obj) = payload.as_object_mut() {
        if !system_parts.is_empty() {
            obj.insert(
                "systemInstruction".to_owned(),
                json!({
                    "parts": [{ "text": system_parts.join("\n\n") }]
                }),
            );
        }

        if include_thinking {
            let budget = match req.profile.reasoning_effort {
                ReasoningEffort::Off => Some(0),
                ReasoningEffort::Low => Some(1024),
                ReasoningEffort::Medium => Some(8192),
                ReasoningEffort::High => Some(24576),
                ReasoningEffort::Auto => None,
            };
            if let Some(budget) = budget {
                obj.insert(
                    "generationConfig".to_owned(),
                    json!({
                        "thinkingConfig": {
                            "thinkingBudget": budget
                        }
                    }),
                );
            }
        }

        if include_web_search && req.profile.web_search_enabled {
            obj.insert("tools".to_owned(), json!([{ "google_search": {} }]));
        }
    }

    payload
}

fn extract_openai_annotations(container: &Value, sources: &mut Vec<ChatSource>) {
    let Some(annotations) = container.get("annotations").and_then(Value::as_array) else {
        return;
    };
    for ann in annotations {
        let Some(citation) = ann.get("url_citation") else {
            continue;
        };
        if let Some(url) = citation.get("url").and_then(Value::as_str) {
            let title = citation
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(url);
            sources.push(ChatSource {
                title: title.to_owned(),
                url: url.to_owned(),
            });
        }
    }
}

fn parse_openai_json_chunk(value: &Value) -> StreamChunk {
    let mut chunk = StreamChunk::default();
    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return chunk;
    };

    if let Some(delta) = choice.get("delta") {
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            chunk.text_delta.push_str(text);
        }
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning").and_then(Value::as_str))
        {
            chunk.reasoning_delta.push_str(reasoning);
        }
        extract_openai_annotations(delta, &mut chunk.sources);
    }

    if let Some(message) = choice.get("message") {
        if chunk.text_delta.is_empty()
            && let Some(text) = message.get("content").and_then(Value::as_str)
        {
            chunk.text_delta.push_str(text);
        }
        if chunk.reasoning_delta.is_empty()
            && let Some(reasoning) = message
                .get("reasoning_content")
                .and_then(Value::as_str)
                .or_else(|| message.get("reasoning").and_then(Value::as_str))
        {
            chunk.reasoning_delta.push_str(reasoning);
        }
        extract_openai_annotations(message, &mut chunk.sources);
    }

    chunk
}

fn parse_gemini_json_chunk(value: &Value) -> StreamChunk {
    let mut chunk = StreamChunk::default();
    let items: Vec<&Value> = if let Some(arr) = value.as_array() {
        arr.iter().collect()
    } else {
        vec![value]
    };

    for item in items {
        let Some(candidate) = item
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            continue;
        };

        if let Some(parts) = candidate
            .get("content")
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                let Some(text) = part.get("text").and_then(Value::as_str) else {
                    continue;
                };
                let is_thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
                if is_thought {
                    chunk.reasoning_delta.push_str(text);
                } else {
                    chunk.text_delta.push_str(text);
                }
            }
        }

        if let Some(chunks) = candidate
            .get("groundingMetadata")
            .and_then(|gm| gm.get("groundingChunks"))
            .and_then(Value::as_array)
        {
            for gc in chunks {
                let Some(web) = gc.get("web") else {
                    continue;
                };
                if let Some(url) = web.get("uri").and_then(Value::as_str) {
                    let title = web.get("title").and_then(Value::as_str).unwrap_or(url);
                    chunk.sources.push(ChatSource {
                        title: title.to_owned(),
                        url: url.to_owned(),
                    });
                }
            }
        }
    }

    chunk
}

fn finalize_response(
    content: String,
    reasoning: String,
    sources: Vec<ChatSource>,
    note: Option<String>,
    cancelled: bool,
) -> anyhow::Result<ChatResponse> {
    let reasoning_opt = (!reasoning.is_empty()).then_some(reasoning);
    if cancelled && content.is_empty() && reasoning_opt.is_none() {
        return Err(anyhow!("Запрос отменён"));
    }
    let note = if cancelled {
        match note {
            Some(existing) => Some(format!("{existing}; генерация остановлена")),
            None => Some("Генерация остановлена".to_owned()),
        }
    } else {
        note
    };
    Ok(ChatResponse {
        content,
        reasoning: reasoning_opt,
        sources,
        note,
    })
}

fn read_streaming_response(
    response: ureq::Response,
    cancel: &AtomicBool,
    parse_value: impl Fn(&Value) -> StreamChunk,
    mut on_chunk: impl FnMut(StreamChunk),
    note: Option<String>,
) -> anyhow::Result<ChatResponse> {
    let content_type = response
        .header("content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_sse = content_type.contains("text/event-stream");

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut sources = Vec::new();
    let mut cancelled = false;

    let mut apply_chunk = |chunk: StreamChunk| {
        if chunk.text_delta.is_empty()
            && chunk.reasoning_delta.is_empty()
            && chunk.sources.is_empty()
        {
            return;
        }
        content.push_str(&chunk.text_delta);
        reasoning.push_str(&chunk.reasoning_delta);
        merge_sources(&mut sources, chunk.sources.clone());
        on_chunk(chunk);
    };

    if is_sse {
        let mut reader = BufReader::new(response.into_reader());
        let mut line = String::new();
        loop {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            line.clear();
            let bytes = reader
                .read_line(&mut line)
                .context("Ошибка чтения потокового ответа")?;
            if bytes == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            let Some(data) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let payload = data.trim();
            if payload.is_empty() {
                continue;
            }
            if payload == "[DONE]" {
                break;
            }
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                apply_chunk(parse_value(&value));
            }
        }
    } else {
        let body = response
            .into_string()
            .context("Ошибка чтения тела ответа")?;
        if cancel.load(Ordering::Relaxed) {
            return finalize_response(content, reasoning, sources, note, true);
        }
        let trimmed = body.trim();
        if trimmed.starts_with("data:") {
            for line in trimmed.lines() {
                if cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let Some(data) = line.trim_end_matches('\r').strip_prefix("data:") else {
                    continue;
                };
                let payload = data.trim();
                if payload.is_empty() {
                    continue;
                }
                if payload == "[DONE]" {
                    break;
                }
                if let Ok(value) = serde_json::from_str::<Value>(payload) {
                    apply_chunk(parse_value(&value));
                }
            }
        } else {
            let value: Value = serde_json::from_str(trimmed).context("Некорректный JSON в ответе")?;
            apply_chunk(parse_value(&value));
        }
    }

    finalize_response(content, reasoning, sources, note, cancelled)
}

fn post_openai_with_retry(
    agent: &ureq::Agent,
    url: &str,
    api_key: &str,
    req: &ChatRequest,
) -> anyhow::Result<(ureq::Response, Option<String>)> {
    let mut include_reasoning = matches!(
        req.profile.reasoning_effort,
        ReasoningEffort::Low | ReasoningEffort::Medium | ReasoningEffort::High
    );
    let mut include_web_search = req.profile.web_search_enabled;
    let mut skipped: Vec<&'static str> = Vec::new();

    loop {
        if req.cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Запрос отменён"));
        }

        let payload = build_openai_payload(req, include_reasoning, include_web_search);
        let mut request = agent.post(url).set("Content-Type", "application/json");
        if !api_key.is_empty() {
            request = request.set("Authorization", &format!("Bearer {api_key}"));
        }

        match request.send_json(payload) {
            Ok(resp) => {
                let note = (!skipped.is_empty())
                    .then(|| format!("Пропущены неподдерживаемые параметры: {}", skipped.join(", ")));
                return Ok((resp, note));
            }
            Err(ureq::Error::Status(400, resp)) if include_reasoning || include_web_search => {
                let body = resp.into_string().unwrap_or_default();
                let lower = body.to_ascii_lowercase();
                let mentions_search = lower.contains("web_search");
                let mentions_reasoning = lower.contains("reasoning");

                if include_web_search && mentions_search {
                    include_web_search = false;
                    skipped.push("веб-поиск");
                    continue;
                }
                if include_reasoning && mentions_reasoning {
                    include_reasoning = false;
                    skipped.push("рассуждения");
                    continue;
                }
                if include_web_search {
                    include_web_search = false;
                    skipped.push("веб-поиск");
                }
                if include_reasoning {
                    include_reasoning = false;
                    skipped.push("рассуждения");
                }
            }
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                return Err(anyhow!(
                    "Ошибка провайдера: {}",
                    format_http_error(status, &body)
                ));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(anyhow!("Ошибка сети при отправке запроса: {err}"));
            }
        }
    }
}

fn post_gemini_with_retry(
    agent: &ureq::Agent,
    url: &str,
    api_key: &str,
    req: &ChatRequest,
) -> anyhow::Result<(ureq::Response, Option<String>)> {
    let mut include_thinking = matches!(
        req.profile.reasoning_effort,
        ReasoningEffort::Off
            | ReasoningEffort::Low
            | ReasoningEffort::Medium
            | ReasoningEffort::High
    );
    let mut include_web_search = req.profile.web_search_enabled;
    let mut skipped: Vec<&'static str> = Vec::new();

    loop {
        if req.cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Запрос отменён"));
        }

        let payload = build_gemini_payload(req, include_thinking, include_web_search);
        let mut request = agent.post(url).set("Content-Type", "application/json");
        if !api_key.is_empty() {
            request = request.set("x-goog-api-key", api_key);
        }

        match request.send_json(payload) {
            Ok(resp) => {
                let note = (!skipped.is_empty())
                    .then(|| format!("Пропущены неподдерживаемые параметры: {}", skipped.join(", ")));
                return Ok((resp, note));
            }
            Err(ureq::Error::Status(400, resp)) if include_thinking || include_web_search => {
                let body = resp.into_string().unwrap_or_default();
                let lower = body.to_ascii_lowercase();
                let mentions_search = lower.contains("google_search") || lower.contains("tools");
                let mentions_thinking =
                    lower.contains("thinking") || lower.contains("generationconfig");

                if include_web_search && mentions_search {
                    include_web_search = false;
                    skipped.push("веб-поиск");
                    continue;
                }
                if include_thinking && mentions_thinking {
                    include_thinking = false;
                    skipped.push("рассуждения");
                    continue;
                }
                if include_web_search {
                    include_web_search = false;
                    skipped.push("веб-поиск");
                }
                if include_thinking {
                    include_thinking = false;
                    skipped.push("рассуждения");
                }
            }
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                return Err(anyhow!(
                    "Ошибка Gemini: {}",
                    format_http_error(status, &body)
                ));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(anyhow!("Ошибка сети при отправке запроса Gemini: {err}"));
            }
        }
    }
}

pub(crate) fn send_chat_streaming(
    mut req: ChatRequest,
    on_chunk: impl FnMut(StreamChunk),
) -> anyhow::Result<ChatResponse> {
    let model = req.profile.selected_model.trim();
    if model.is_empty() {
        return Err(anyhow!("Модель не выбрана"));
    }

    if req.profile.system_prompt.trim().is_empty() {
        req.profile.system_prompt = DEFAULT_SYSTEM_PROMPT.to_owned();
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(CHAT_CONNECT_TIMEOUT_SECS))
        .timeout_read(Duration::from_secs(CHAT_READ_TIMEOUT_SECS))
        .build();
    let api_key = req.profile.api_key.trim();

    match req.profile.kind {
        AiProviderKind::OpenAiCompatible => {
            let url = format!(
                "{}/chat/completions",
                normalize_openai_base_url(&req.profile.base_url)
            );
            let (response, note) = post_openai_with_retry(&agent, &url, api_key, &req)?;
            read_streaming_response(
                response,
                &req.cancel,
                parse_openai_json_chunk,
                on_chunk,
                note,
            )
        }
        AiProviderKind::Gemini => {
            let clean_model = model.strip_prefix("models/").unwrap_or(model);
            let url = format!(
                "{}/models/{clean_model}:streamGenerateContent?alt=sse",
                normalize_gemini_base_url(&req.profile.base_url)
            );
            let (response, note) = post_gemini_with_retry(&agent, &url, api_key, &req)?;
            read_streaming_response(
                response,
                &req.cancel,
                parse_gemini_json_chunk,
                on_chunk,
                note,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request(kind: AiProviderKind) -> ChatRequest {
        let mut profile = match kind {
            AiProviderKind::OpenAiCompatible => AiProviderProfile::default(),
            AiProviderKind::Gemini => AiProviderProfile::default_gemini(),
        };
        profile.selected_model = "test-model".to_owned();
        profile.system_prompt = "Отвечай кратко".to_owned();
        profile.reasoning_effort = ReasoningEffort::High;
        profile.web_search_enabled = true;

        ChatRequest {
            profile,
            messages: vec![
                ProviderMessage {
                    role: "user".to_owned(),
                    content: "Привет".to_owned(),
                },
                ProviderMessage {
                    role: "assistant".to_owned(),
                    content: "Здравствуйте".to_owned(),
                },
                ProviderMessage {
                    role: "user".to_owned(),
                    content: "Что на рисунке?".to_owned(),
                },
            ],
            image_pngs: vec![vec![137, 80, 78, 71]],
            extracted_text: Some("E = mc^2".to_owned()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn normalizes_openai_urls() {
        assert_eq!(normalize_openai_base_url(""), "https://api.openai.com/v1");
        assert_eq!(
            normalize_openai_base_url("  https://api.openai.com/  "),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_openai_base_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_openai_base_url("https://open.bigmodel.cn/api/paas/v4/"),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            normalize_openai_base_url("http://localhost:11434"),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            normalize_openai_base_url("example.com/openai"),
            "https://example.com/openai/v1"
        );
    }

    #[test]
    fn normalizes_gemini_urls() {
        assert_eq!(
            normalize_gemini_base_url(""),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            normalize_gemini_base_url("https://generativelanguage.googleapis.com/"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            normalize_gemini_base_url("https://generativelanguage.googleapis.com/v1/"),
            "https://generativelanguage.googleapis.com/v1"
        );
        assert_eq!(
            normalize_gemini_base_url("proxy.example.com/gemini"),
            "https://proxy.example.com/gemini/v1beta"
        );
    }

    #[test]
    fn builds_openai_payload_with_reasoning_search_and_images() {
        let req = sample_request(AiProviderKind::OpenAiCompatible);
        let payload = build_openai_payload(&req, true, true);
        assert_eq!(payload["model"], "test-model");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["reasoning_effort"], "high");
        assert_eq!(
            payload["web_search_options"]["search_context_size"],
            "medium"
        );
        let msgs = payload["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["content"], "Привет");
        let last_parts = msgs[3]["content"].as_array().unwrap();
        assert_eq!(last_parts.len(), 2);
        assert!(last_parts[0]["text"].as_str().unwrap().contains("E = mc^2"));
        assert!(
            last_parts[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );

        let fallback = build_openai_payload(&req, false, false);
        assert!(fallback.get("reasoning_effort").is_none());
        assert!(fallback.get("web_search_options").is_none());
    }

    #[test]
    fn builds_gemini_payload_with_thinking_search_and_images() {
        let req = sample_request(AiProviderKind::Gemini);
        let payload = build_gemini_payload(&req, true, true);
        assert_eq!(
            payload["systemInstruction"]["parts"][0]["text"],
            "Отвечай кратко"
        );
        assert_eq!(
            payload["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            24576
        );
        assert_eq!(payload["tools"][0], json!({ "google_search": {} }));
        let contents = payload["contents"].as_array().unwrap();
        assert_eq!(contents[1]["role"], "model");
        let last_parts = contents[2]["parts"].as_array().unwrap();
        assert!(last_parts[0]["text"].as_str().unwrap().contains("E = mc^2"));
        assert_eq!(last_parts[1]["inline_data"]["mime_type"], "image/png");

        let fallback = build_gemini_payload(&req, false, false);
        assert!(fallback.get("generationConfig").is_none());
        assert!(fallback.get("tools").is_none());
    }

    #[test]
    fn parses_openai_stream_chunk_text_reasoning_and_citations() {
        let value = json!({
            "choices": [{
                "delta": {
                    "content": "Ответ",
                    "reasoning_content": "Думаю...",
                    "annotations": [{
                        "type": "url_citation",
                        "url_citation": {
                            "title": "Example",
                            "url": "https://example.com"
                        }
                    }]
                }
            }]
        });
        let chunk = parse_openai_json_chunk(&value);
        assert_eq!(chunk.text_delta, "Ответ");
        assert_eq!(chunk.reasoning_delta, "Думаю...");
        assert_eq!(
            chunk.sources,
            vec![ChatSource {
                title: "Example".to_owned(),
                url: "https://example.com".to_owned(),
            }]
        );

        let fallback_reasoning = json!({
            "choices": [{
                "delta": {
                    "reasoning": "Шаг 1"
                }
            }]
        });
        assert_eq!(
            parse_openai_json_chunk(&fallback_reasoning).reasoning_delta,
            "Шаг 1"
        );
    }

    #[test]
    fn parses_gemini_stream_chunk_text_thought_and_grounding() {
        let value = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "text": "Размышляю", "thought": true },
                        { "text": "Итоговый ответ" }
                    ]
                },
                "groundingMetadata": {
                    "groundingChunks": [{
                        "web": {
                            "title": "Docs",
                            "uri": "https://docs.example.com"
                        }
                    }]
                }
            }]
        });
        let chunk = parse_gemini_json_chunk(&value);
        assert_eq!(chunk.reasoning_delta, "Размышляю");
        assert_eq!(chunk.text_delta, "Итоговый ответ");
        assert_eq!(
            chunk.sources,
            vec![ChatSource {
                title: "Docs".to_owned(),
                url: "https://docs.example.com".to_owned(),
            }]
        );
    }

    #[test]
    fn filters_gemini_models_by_generate_content() {
        let body = json!({
            "models": [
                {
                    "name": "models/gemini-2.5-pro",
                    "supportedGenerationMethods": ["generateContent", "countTokens"]
                },
                {
                    "name": "models/text-embedding-004",
                    "supportedGenerationMethods": ["embedContent"]
                }
            ]
        });
        assert_eq!(parse_gemini_models(&body), vec!["gemini-2.5-pro"]);
    }

    #[test]
    fn default_profiles_use_latex_system_prompt() {
        assert_eq!(AiProviderProfile::default().system_prompt, DEFAULT_SYSTEM_PROMPT);
        assert_eq!(
            AiProviderProfile::default_gemini().system_prompt,
            DEFAULT_SYSTEM_PROMPT
        );
        assert!(DEFAULT_SYSTEM_PROMPT.contains("LaTeX"));
    }
}
