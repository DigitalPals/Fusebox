//! Provider-neutral request / response model.
//!
//! Every client format parses into [`Request`] and every provider stream is
//! decoded into [`Event`]s, so N formats need 2N translators instead of N².

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// OpenAI /v1/chat/completions
    Chat,
    /// OpenAI /v1/responses (Codex)
    Responses,
    /// Anthropic /v1/messages
    Claude,
    /// Google generateContent
    Gemini,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Chat => "openai",
            Format::Responses => "responses",
            Format::Claude => "claude",
            Format::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub system: Vec<String>,
    /// Original OpenAI instruction roles, keyed by their system-prompt index.
    pub system_roles: std::collections::BTreeMap<usize, Role>,
    /// Original text-block boundaries for OpenAI system messages with cache markers.
    pub system_cache_blocks: std::collections::BTreeMap<usize, Vec<CacheTextBlock>>,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    pub reasoning: Option<Reasoning>,
    pub response_format: Option<ResponseFormat>,
    pub parallel_tool_calls: Option<bool>,
    pub verbosity: Option<String>,
    /// OpenAI processing tier; never mapped to Anthropic tier semantics.
    pub service_tier: Option<String>,
    /// Chat clients that asked for usage in the final stream chunk.
    pub include_usage: bool,
    /// Responses API freeform tools (their single argument is `input`).
    pub custom_tools: Vec<String>,
    /// Flattened Responses API namespace tools: flattened name -> (namespace, original_name).
    pub tool_namespaces: std::collections::HashMap<String, (String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Sig {
    Claude(String),
    /// Codex reasoning item id + encrypted_content.
    Codex {
        id: Option<String>,
        encrypted: String,
    },
    Gemini(String),
    /// Devin thinking signature as `type:signature` (anthropic, openai, gemini, sealed).
    Devin(String),
}

#[derive(Debug, Clone)]
pub enum Part {
    Text(String),
    /// Codex assistant progress message (`phase: "commentary"`).
    Commentary(String),
    Image(Image),
    Audio(Audio),
    Document(Document),
    /// OpenAI explicit cache boundary immediately after the preceding content part.
    /// Keep its complete metadata, including per-boundary lifetime overrides.
    CacheBreakpoint(Value),
    Reasoning {
        text: String,
        sig: Option<Sig>,
    },
    RedactedReasoning(String),
    ToolCall {
        id: String,
        name: String,
        args: String,
        sig: Option<Sig>,
    },
    ToolResult {
        id: String,
        name: Option<String>,
        content: Vec<Part>,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CacheTextBlock {
    pub text: String,
    pub breakpoint: Option<Value>,
}

#[derive(Debug, Clone)]
pub enum Image {
    Base64 { mime: String, data: String },
    Url(String),
}

impl Image {
    pub fn from_url(url: &str) -> Image {
        if let Some(rest) = url.strip_prefix("data:")
            && let Some((meta, data)) = rest.split_once(',')
        {
            let mime = meta.trim_end_matches(";base64").to_string();
            return Image::Base64 { mime, data: data.to_string() };
        }
        Image::Url(url.to_string())
    }

    pub fn to_url(&self) -> String {
        match self {
            Image::Base64 { mime, data } => format!("data:{mime};base64,{data}"),
            Image::Url(u) => u.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Audio {
    Base64 { format: String, data: String },
    Url(String),
}

pub(crate) fn has_data_url_prefix(s: &str) -> bool {
    s.as_bytes().get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"data:"))
}

impl Audio {
    /// Normalize an audio format token or MIME type to a MIME type string.
    pub fn mime_for_format(format: &str) -> String {
        let normalized = format.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if normalized.contains('/') {
            return normalized;
        }
        match normalized.as_str() {
            "" | "wav" => "audio/wav".into(),
            "mp3" | "mpeg" => "audio/mpeg".into(),
            "ogg" => "audio/ogg".into(),
            "flac" => "audio/flac".into(),
            "aac" => "audio/aac".into(),
            "webm" => "audio/webm".into(),
            "m4a" | "mp4" => "audio/mp4".into(),
            "pcm16" | "pcm" => "audio/pcm".into(),
            "g711_ulaw" | "g711_alaw" => "audio/basic".into(),
            other => format!("audio/{other}"),
        }
    }

    /// Normalize a MIME type or format string to an OpenAI `input_audio.format` token.
    pub fn format_for_mime(mime: &str) -> String {
        let normalized = mime.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" | "audio/wav" | "audio/x-wav" | "audio/wave" => "wav".into(),
            "audio/mpeg" | "audio/mp3" => "mp3".into(),
            "audio/ogg" => "ogg".into(),
            "audio/flac" | "audio/x-flac" => "flac".into(),
            "audio/aac" => "aac".into(),
            "audio/webm" => "webm".into(),
            "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a".into(),
            "audio/pcm" => "pcm16".into(),
            other => other.strip_prefix("audio/").unwrap_or(other).to_string(),
        }
    }

    /// Parse an inline `data:` URL or external URL into an [`Audio`] value.
    /// Rejects malformed or empty `data:` URLs (must carry `;base64,` and non-empty data).
    pub fn from_url(url: &str) -> Option<Self> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        if has_data_url_prefix(trimmed) {
            let (meta, data) = trimmed[5..].split_once(',')?;
            let data = data.trim();
            if data.is_empty() {
                return None;
            }
            let is_base64 = meta.split(';').skip(1).any(|p| p.trim().eq_ignore_ascii_case("base64"));
            if !is_base64 {
                return None;
            }
            let mime = meta.split(';').next().map(str::trim).unwrap_or_default();
            return Some(Self::Base64 { format: Self::format_for_mime(mime), data: data.to_string() });
        }
        Some(Self::Url(trimmed.to_string()))
    }

    /// Parse an OpenAI Chat or Responses `input_audio` part object.
    pub fn from_openai_part(part: &Value) -> Option<Self> {
        if let Some(url) = part["audio_url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Self::from_url(url);
        }
        let nested = &part["input_audio"];
        let data =
            nested["data"].as_str().or_else(|| part["data"].as_str()).map(str::trim).filter(|s| !s.is_empty())?;
        if has_data_url_prefix(data) {
            return Self::from_url(data);
        }
        let raw_format = [
            nested["format"].as_str(),
            nested["mime_type"].as_str(),
            part["format"].as_str(),
            part["mime_type"].as_str(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("wav");
        Some(Self::Base64 { format: Self::format_for_mime(raw_format), data: data.to_string() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Document {
    Base64 { mime: String, data: String, filename: Option<String>, title: Option<String>, context: Option<String> },
    Url { url: String, mime: Option<String>, title: Option<String>, context: Option<String> },
}

impl Document {
    pub fn from_file_data(file_data: &str, filename: Option<String>) -> Option<Self> {
        let trimmed = file_data.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let (meta, data) = rest.split_once(',')?;
            let data = data.trim();
            if data.is_empty() {
                return None;
            }
            let is_base64 = meta.split(';').skip(1).any(|p| p.trim().eq_ignore_ascii_case("base64"));
            if !is_base64 {
                return None;
            }
            let mime = meta.split(';').next().map(str::trim).filter(|m| !m.is_empty()).unwrap_or_else(|| {
                let is_pdf = filename.as_deref().is_some_and(|n| n.to_ascii_lowercase().ends_with(".pdf"))
                    || data.starts_with("JVBERi0");
                if is_pdf { "application/pdf" } else { "application/octet-stream" }
            });
            return Some(Document::Base64 {
                mime: mime.to_string(),
                data: data.to_string(),
                filename,
                title: None,
                context: None,
            });
        }
        // Raw base64 payload: infer application/pdf from filename or `%PDF-` magic prefix (`JVBERi0`).
        let is_pdf = filename.as_deref().is_some_and(|n| n.to_ascii_lowercase().ends_with(".pdf"))
            || trimmed.starts_with("JVBERi0");
        let mime = if is_pdf { "application/pdf" } else { "application/octet-stream" };
        Some(Document::Base64 { mime: mime.into(), data: trimmed.to_string(), filename, title: None, context: None })
    }

    pub fn data_url(&self) -> Option<String> {
        match self {
            Document::Base64 { mime, data, .. } => Some(format!("data:{mime};base64,{data}")),
            Document::Url { .. } => None,
        }
    }

    pub fn default_filename(&self) -> &str {
        match self {
            Document::Base64 { filename: Some(name), .. } if !name.is_empty() => name.as_str(),
            Document::Base64 { title: Some(title), .. } if !title.is_empty() => title.as_str(),
            Document::Base64 { mime, .. } if mime.eq_ignore_ascii_case("application/pdf") => "document.pdf",
            Document::Base64 { mime, .. } if mime.eq_ignore_ascii_case("text/plain") => "document.txt",
            _ => "document",
        }
    }

    /// Safe human-readable label for text placeholders. Strips URL userinfo, query
    /// parameters, and fragments (including when supplied in `title` or `filename`)
    /// so signed URL credentials are never echoed to a model.
    pub fn safe_label(&self) -> String {
        fn redact_if_url(s: &str) -> String {
            let trimmed = s.trim();
            if let Ok(mut parsed) = url::Url::parse(trimmed)
                && parsed.has_authority()
            {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                parsed.set_query(None);
                parsed.set_fragment(None);
                return parsed.to_string();
            }
            trimmed.split(['?', '#']).next().unwrap_or("document").to_string()
        }
        match self {
            Document::Base64 { filename, title, mime, .. } => {
                let raw =
                    filename.as_deref().or(title.as_deref()).filter(|s| !s.trim().is_empty()).unwrap_or(mime.as_str());
                redact_if_url(raw)
            }
            Document::Url { url, title, .. } => {
                if let Some(t) = title.as_deref().filter(|s| !s.trim().is_empty()) {
                    return redact_if_url(t);
                }
                if let Ok(mut parsed) = url::Url::parse(url) {
                    let _ = parsed.set_username("");
                    let _ = parsed.set_password(None);
                    parsed.set_query(None);
                    parsed.set_fragment(None);
                    return parsed.to_string();
                }
                "document".into()
            }
        }
    }

    /// Decodes a `text/plain` base64 document to UTF-8 if valid.
    pub fn decode_plain_text(&self) -> Option<String> {
        let Document::Base64 { mime, data, .. } = self else { return None };
        if !mime.eq_ignore_ascii_case("text/plain") {
            return None;
        }
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
        String::from_utf8(bytes).ok()
    }
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Tool(String),
    /// Restrict callable tools to the named subset (`allowed_tools` / `allowedFunctionNames`).
    Allowed {
        required: bool,
        tools: Vec<String>,
    },
}

impl Request {
    /// Tools permitted by `tool_choice`. Returns empty for `ToolChoice::None`, and
    /// filters to the explicit allowlist (in O(n) via `HashSet`) for `ToolChoice::Allowed`.
    pub fn permitted_tools(&self) -> Vec<&Tool> {
        match &self.tool_choice {
            ToolChoice::None => Vec::new(),
            ToolChoice::Allowed { tools, .. } => {
                let allowed: std::collections::HashSet<&str> = tools.iter().map(String::as_str).collect();
                self.tools.iter().filter(|t| allowed.contains(t.name.as_str())).collect()
            }
            _ => self.tools.iter().collect(),
        }
    }

    /// Tools permitted when the target has no native `tool_choice` field (Devin).
    /// Returns empty for `ToolChoice::None`, and filters to the named or allowed subset
    /// for `ToolChoice::Tool` and `ToolChoice::Allowed`.
    pub fn restricted_tools(&self) -> Vec<&Tool> {
        match &self.tool_choice {
            ToolChoice::None => Vec::new(),
            ToolChoice::Tool(name) => self.tools.iter().filter(|t| t.name == *name).collect(),
            ToolChoice::Allowed { tools, .. } => {
                let allowed: std::collections::HashSet<&str> = tools.iter().map(String::as_str).collect();
                self.tools.iter().filter(|t| allowed.contains(t.name.as_str())).collect()
            }
            _ => self.tools.iter().collect(),
        }
    }

    /// True when any message or tool result carries an audio attachment.
    pub fn has_audio(&self) -> bool {
        fn parts_have_audio(parts: &[Part]) -> bool {
            parts.iter().any(|p| match p {
                Part::Audio(_) => true,
                Part::ToolResult { content, .. } => parts_have_audio(content),
                _ => false,
            })
        }
        self.messages.iter().any(|m| parts_have_audio(&m.parts))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Reasoning {
    /// minimal | low | medium | high | xhigh | max
    pub effort: Option<String>,
    pub budget: Option<u64>,
    /// Explicitly disabled by the client.
    pub disabled: bool,
}

impl Reasoning {
    pub fn budget_tokens(&self) -> Option<u64> {
        if self.disabled {
            return None;
        }
        self.budget.or_else(|| {
            Some(match self.effort.as_deref()? {
                "none" => return None,
                "minimal" => 1024,
                "low" => 4096,
                "medium" => 10_000,
                "high" => 24_000,
                _ => 32_000,
            })
        })
    }

    pub fn effort_level(&self) -> Option<String> {
        if self.disabled {
            return Some("none".into());
        }
        if let Some(e) = &self.effort {
            return Some(e.clone());
        }
        let b = self.budget?;
        Some(
            match b {
                0 => "none",
                1..=2048 => "low",
                2049..=12_000 => "medium",
                _ => "high",
            }
            .into(),
        )
    }
}

#[derive(Debug, Clone)]
pub enum ResponseFormat {
    JsonObject,
    JsonSchema { name: String, schema: Value, strict: bool },
}

// ---------------------------------------------------------------- stream events

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Finish {
    #[default]
    Stop,
    Length,
    ToolCalls,
    Filter,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// OpenAI cache writes by lifetime. Missing counts remain unknown, not zero.
    pub write_30m: Option<u64>,
    pub write_12h: Option<u64>,
    pub reasoning: u64,
}

impl Usage {
    pub fn merge(&mut self, o: &Usage) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.cache_read = self.cache_read.max(o.cache_read);
        if o.cache_write > self.cache_write
            || (o.cache_write == self.cache_write && (o.write_30m.is_some() || o.write_12h.is_some()))
        {
            // Lifetime counts describe one cumulative snapshot. Replace them
            // together: mixing snapshots can make their sum exceed the total.
            // An increased total also invalidates an omitted older breakdown.
            self.write_30m = o.write_30m;
            self.write_12h = o.write_12h;
        }
        self.cache_write = self.cache_write.max(o.cache_write);
        self.reasoning = self.reasoning.max(o.reasoning);
    }
    /// Prompt tokens including cached ones (OpenAI semantics).
    pub fn prompt_total(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Start {
        id: Option<String>,
        model: Option<String>,
    },
    Text(String),
    /// Codex assistant progress message (`phase: "commentary"`).
    Commentary(String),
    /// Boundary between two distinct message items in one assistant turn.
    MessageBreak,
    Reasoning(String),
    /// The model began reasoning, whose text may stay hidden (a Responses reasoning
    /// item, a Claude thinking block). It carries nothing to render; it marks when
    /// generation started, for output speed.
    ReasoningStart,
    ReasoningSig(Sig),
    RedactedReasoning(String),
    ToolStart {
        key: usize,
        id: String,
        name: String,
    },
    ToolArgs {
        key: usize,
        delta: String,
    },
    ToolSig {
        key: usize,
        sig: Sig,
    },
    /// A generated image (Gemini image models).
    Image {
        mime: String,
        data: String,
    },
    Usage(Usage),
    Finish(Finish),
    Error {
        status: u16,
        message: String,
    },
}

/// Collects a stream of events into a complete assistant turn.
#[derive(Debug, Default, Clone)]
pub struct Aggregate {
    pub id: Option<String>,
    pub model: Option<String>,
    pub parts: Vec<Part>,
    pub usage: Usage,
    pub finish: Option<Finish>,
    pub error: Option<(u16, String)>,
    tool_index: Vec<(usize, usize)>,
    message_break: bool,
    message_breaks: std::collections::HashSet<usize>,
}

impl Aggregate {
    pub fn push(&mut self, ev: &Event) {
        match ev {
            Event::Start { id, model } => {
                if self.id.is_none() {
                    self.id = id.clone();
                }
                if self.model.is_none() {
                    self.model = model.clone();
                }
            }
            Event::Text(t) => {
                let broke = std::mem::take(&mut self.message_break);
                match self.parts.last_mut() {
                    Some(Part::Text(s)) if !broke => s.push_str(t),
                    _ => {
                        if broke {
                            self.message_breaks.insert(self.parts.len());
                        }
                        self.parts.push(Part::Text(t.clone()));
                    }
                }
            }
            Event::Commentary(t) => {
                let broke = std::mem::take(&mut self.message_break);
                match self.parts.last_mut() {
                    Some(Part::Commentary(s)) if !broke => s.push_str(t),
                    _ => {
                        if broke {
                            self.message_breaks.insert(self.parts.len());
                        }
                        self.parts.push(Part::Commentary(t.clone()));
                    }
                }
            }
            Event::MessageBreak => {
                self.message_break = true;
            }
            Event::Reasoning(t) => {
                self.message_break = false;
                match self.parts.last_mut() {
                    Some(Part::Reasoning { text, sig: None }) => text.push_str(t),
                    _ => self.parts.push(Part::Reasoning { text: t.clone(), sig: None }),
                }
            }
            Event::ReasoningSig(s) => {
                self.message_break = false;
                match self.parts.last_mut() {
                    Some(Part::Reasoning { sig, .. }) if sig.is_none() => *sig = Some(s.clone()),
                    _ => self.parts.push(Part::Reasoning { text: String::new(), sig: Some(s.clone()) }),
                }
            }
            Event::RedactedReasoning(d) => {
                self.message_break = false;
                self.parts.push(Part::RedactedReasoning(d.clone()));
            }
            Event::ToolStart { key, id, name } => {
                self.message_break = false;
                self.tool_index.push((*key, self.parts.len()));
                self.parts.push(Part::ToolCall { id: id.clone(), name: name.clone(), args: String::new(), sig: None });
            }
            Event::ToolArgs { key, delta } => {
                if let Some(Part::ToolCall { args, .. }) = self.tool_part(*key) {
                    args.push_str(delta);
                }
            }
            Event::ToolSig { key, sig: s } => {
                if let Some(Part::ToolCall { sig, .. }) = self.tool_part(*key) {
                    *sig = Some(s.clone());
                }
            }
            Event::Image { mime, data } => {
                self.message_break = false;
                self.parts.push(Part::Image(Image::Base64 { mime: mime.clone(), data: data.clone() }))
            }
            Event::Usage(u) => self.usage.merge(u),
            Event::Finish(f) => self.finish = Some(*f),
            Event::Error { status, message } => self.error = Some((*status, message.clone())),
            Event::ReasoningStart => {}
        }
    }

    fn tool_part(&mut self, key: usize) -> Option<&mut Part> {
        let idx = self.tool_index.iter().rev().find(|(k, _)| *k == key).map(|(_, i)| *i)?;
        self.parts.get_mut(idx)
    }

    pub fn finish_reason(&self) -> Finish {
        match self.finish {
            Some(Finish::Stop) | None if self.has_tool_calls() => Finish::ToolCalls,
            Some(f) => f,
            None => Finish::Stop,
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::ToolCall { .. }))
    }

    pub fn has_message_break(&self, part_index: usize) -> bool {
        self.message_breaks.contains(&part_index)
    }

    pub fn mark_message_break(&mut self, part_index: usize) {
        self.message_breaks.insert(part_index);
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.as_str()) } else { None }).collect()
    }

    #[cfg(test)]
    pub fn reasoning_text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| if let Part::Reasoning { text, .. } = p { Some(text.as_str()) } else { None })
            .collect()
    }
}

// ---------------------------------------------------------------- helpers

pub fn new_id(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}{}", &id[..24])
}

pub fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Parses tool arguments, falling back to an empty object for invalid JSON.
pub fn parse_args(args: &str) -> Value {
    if args.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(args).unwrap_or_else(|_| serde_json::json!({ "_raw": args }))
}

/// Flattens the text parts of tool result content.
pub fn parts_text(parts: &[Part]) -> String {
    let mut out = String::new();
    for p in parts {
        if let Part::Text(t) = p {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(t);
        }
    }
    out
}

/// Merges adjacent messages with the same role (required by Claude and Gemini).
pub fn merge_adjacent(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for m in messages {
        if m.parts.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.role == m.role => last.parts.extend(m.parts),
            _ => out.push(m),
        }
    }
    out
}

/// Strip a trailing `(effort)` / `(budget)` suffix: `gpt-6-astra(high)` or `claude-opus-5-5(16000)`.
pub fn split_model_suffix(model: &str) -> (String, Option<Reasoning>) {
    let m = model.trim();
    if let Some(open) = m.rfind('(')
        && m.ends_with(')')
        && open > 0
    {
        let inner = &m[open + 1..m.len() - 1];
        let base = m[..open].to_string();
        let r = if let Ok(n) = inner.parse::<u64>() {
            Reasoning { budget: Some(n), disabled: n == 0, ..Default::default() }
        } else {
            let e = inner.to_ascii_lowercase();
            Reasoning { disabled: e == "none", effort: Some(e), ..Default::default() }
        };
        return (base, Some(r));
    }
    (m.to_string(), None)
}
