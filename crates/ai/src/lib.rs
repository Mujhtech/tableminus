//! The assistant's AI providers: a chat whose reply streams in, and the
//! models a provider offers. Three wire formats cover every provider:
//! Anthropic's Messages API; OpenAI's chat completions, which OpenRouter,
//! Ollama, LM Studio and other servers speak too; and Google's Gemini API.
//! What the model is told is in [`prompt`].

pub mod prompt;

use std::{collections::BTreeMap, time::Duration};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tm_http::{Http, Response};

/// Who answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Provider {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "openrouter")]
    OpenRouter,
    #[serde(rename = "ollama")]
    Ollama,
    #[serde(rename = "lm-studio")]
    LmStudio,
    /// Any server that speaks OpenAI's chat completions.
    #[serde(rename = "compatible")]
    Compatible,
}

/// How a provider is spoken to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    Anthropic,
    OpenAi,
    Gemini,
}

/// The Messages API version this client is written against.
const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Room for a long answer; replies stream, so a large cap costs nothing.
const ANTHROPIC_MAX_TOKENS: u32 = 64_000;

impl Provider {
    pub const ALL: [Provider; 7] = [
        Provider::Anthropic,
        Provider::OpenAi,
        Provider::Gemini,
        Provider::OpenRouter,
        Provider::Ollama,
        Provider::LmStudio,
        Provider::Compatible,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Provider::Anthropic => "Anthropic",
            Provider::OpenAi => "OpenAI",
            Provider::Gemini => "Google Gemini",
            Provider::OpenRouter => "OpenRouter",
            Provider::Ollama => "Ollama",
            Provider::LmStudio => "LM Studio",
            Provider::Compatible => "OpenAI-compatible",
        }
    }

    /// A stable name, for the settings file and the keychain.
    pub fn id(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::OpenAi => "openai",
            Provider::Gemini => "gemini",
            Provider::OpenRouter => "openrouter",
            Provider::Ollama => "ollama",
            Provider::LmStudio => "lm-studio",
            Provider::Compatible => "compatible",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Provider::Anthropic => "https://api.anthropic.com",
            Provider::OpenAi => "https://api.openai.com/v1",
            Provider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Provider::OpenRouter => "https://openrouter.ai/api/v1",
            Provider::Ollama => "http://localhost:11434/v1",
            Provider::LmStudio => "http://localhost:1234/v1",
            Provider::Compatible => "",
        }
    }

    /// The model used until another is picked. Other providers' model
    /// names come from their lists (Preferences → AI → Check).
    pub fn default_model(self) -> &'static str {
        match self {
            Provider::Anthropic => "claude-opus-5-5",
            _ => "",
        }
    }

    /// It runs on this machine and needs no key.
    pub fn is_local(self) -> bool {
        matches!(self, Provider::Ollama | Provider::LmStudio)
    }

    /// It can't be used without a key. A compatible server may take one.
    pub fn needs_key(self) -> bool {
        self.takes_key() && self != Provider::Compatible
    }

    pub fn takes_key(self) -> bool {
        !self.is_local()
    }

    /// Its address can be changed; the cloud APIs keep theirs.
    pub fn takes_base_url(self) -> bool {
        matches!(self, Provider::Ollama | Provider::LmStudio | Provider::Compatible)
    }

    /// The keychain account its key is kept under.
    pub fn key_account(self) -> String {
        format!("ai-{}", self.id())
    }

    fn wire(self) -> Wire {
        match self {
            Provider::Anthropic => Wire::Anthropic,
            Provider::Gemini => Wire::Gemini,
            _ => Wire::OpenAi,
        }
    }
}

/// Preferences → AI. Keys are kept in the system keychain, not here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    /// `None`: the assistant is off.
    pub provider: Option<Provider>,
    /// The model picked for each provider, by [`Provider::id`], so
    /// switching back and forth keeps them.
    pub models: BTreeMap<String, String>,
    /// The address of each provider that takes one, where changed.
    pub base_urls: BTreeMap<String, String>,
}

impl AiSettings {
    pub fn model(&self, provider: Provider) -> String {
        self.models
            .get(provider.id())
            .filter(|m| !m.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| provider.default_model().to_string())
    }

    pub fn set_model(&mut self, provider: Provider, model: &str) {
        set_or_clear(&mut self.models, provider, model);
    }

    pub fn base_url(&self, provider: Provider) -> String {
        self.base_urls
            .get(provider.id())
            .filter(|u| provider.takes_base_url() && !u.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| provider.default_base_url().to_string())
    }

    pub fn set_base_url(&mut self, provider: Provider, url: &str) {
        set_or_clear(&mut self.base_urls, provider, url);
    }
}

fn set_or_clear(map: &mut BTreeMap<String, String>, provider: Provider, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        map.remove(provider.id());
    } else {
        map.insert(provider.id().to_string(), value.to_string());
    }
}

/// Whether `url` points at this machine, so nothing sent to it leaves it.
pub fn is_local_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => authority.split(':').next().unwrap_or(authority),
    };
    matches!(host.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, text: text.into() }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, text: text.into() }
    }
}

/// How a reply ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    Done,
    /// It reached the length limit and stops mid-answer.
    Truncated,
    /// The model, or the provider's safety checks, declined to answer.
    Refused,
    /// The caller asked it to stop.
    Stopped,
}

/// One provider, model and key.
pub struct Client {
    provider: Provider,
    base_url: String,
    key: String,
    model: String,
    http: Http,
}

impl Client {
    pub fn new(provider: Provider, base_url: &str, key: Option<String>, model: &str) -> Self {
        Self {
            provider,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            key: key.unwrap_or_default().trim().to_string(),
            model: model.trim().to_string(),
            http: Http::new(),
        }
    }

    /// The client for `settings`' provider, with `key` from the keychain;
    /// `None` when the assistant is off.
    pub fn from_settings(settings: &AiSettings, key: Option<String>) -> Option<Self> {
        let provider = settings.provider?;
        Some(Self::new(provider, &settings.base_url(provider), key, &settings.model(provider)))
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// What it sends leaves this machine.
    pub fn is_remote(&self) -> bool {
        !is_local_url(&self.base_url)
    }

    /// What is missing before it can be used, as a sentence.
    pub fn problem(&self) -> Option<String> {
        let name = self.provider.label();
        if self.base_url.is_empty() {
            return Some(format!("Set the {name} server's address in Preferences → AI."));
        }
        if self.provider.needs_key() && self.key.is_empty() {
            return Some(format!("Add your {name} API key in Preferences → AI."));
        }
        if self.model.is_empty() {
            return Some(format!("Pick a model for {name} in Preferences → AI."));
        }
        None
    }

    /// Send the conversation and pass the reply to `on_text` as it
    /// arrives; `on_text` returns false to stop it. Busy servers are
    /// tried again before anything has come back.
    pub fn chat(&self, system: &str, messages: &[Message], on_text: &mut dyn FnMut(&str) -> bool) -> Result<Finish> {
        if let Some(problem) = self.problem() {
            bail!(problem);
        }
        let messages = alternating(messages);
        if messages.is_empty() {
            bail!("nothing to send");
        }
        let (url, headers, body) = self.request(system, &messages);
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let mut attempt = 0;
        loop {
            let mut reply = Reply::new(self.provider.wire(), &mut *on_text);
            let response = self
                .http
                .post_json_lines(&url, &headers, &body, &mut |line| reply.line(line))
                .map_err(|err| self.unreachable(err))?;
            if response.ok() {
                return match reply.error {
                    Some(error) => bail!("{}: {error}", self.provider.label()),
                    None => Ok(reply.finish),
                };
            }
            if attempt < 2 && is_busy(response.status) {
                attempt += 1;
                std::thread::sleep(retry_delay(&response, attempt));
                continue;
            }
            bail!(self.error_text(&response));
        }
    }

    /// The models the provider offers, for a picker.
    pub fn models(&self) -> Result<Vec<String>> {
        if self.base_url.is_empty() {
            bail!("Set the server's address first.");
        }
        let (url, headers) = match self.provider.wire() {
            Wire::Anthropic => (
                format!("{}/v1/models?limit=1000", self.base_url),
                vec![("x-api-key", self.key.clone()), ("anthropic-version", ANTHROPIC_VERSION.to_string())],
            ),
            Wire::OpenAi => (format!("{}/models", self.base_url), self.bearer()),
            Wire::Gemini => (
                format!("{}/models?pageSize=1000", self.base_url),
                vec![("x-goog-api-key", self.key.clone())],
            ),
        };
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let response = self.http.get(&url, &headers).map_err(|err| self.unreachable(err))?;
        if !response.ok() {
            bail!(self.error_text(&response));
        }
        let body = response.json()?;
        let ids = |list: &Value| -> Vec<String> {
            list.as_array()
                .map(|items| items.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect())
                .unwrap_or_default()
        };
        Ok(match self.provider.wire() {
            // Newest first, as the API lists them.
            Wire::Anthropic => ids(&body["data"]),
            Wire::OpenAi => {
                let mut models = ids(&body["data"]);
                models.sort();
                models
            }
            Wire::Gemini => body["models"]
                .as_array()
                .map(|models| {
                    models
                        .iter()
                        .filter(|m| {
                            m["supportedGenerationMethods"]
                                .as_array()
                                .is_some_and(|ways| ways.iter().any(|w| w == "generateContent"))
                        })
                        .filter_map(|m| m["name"].as_str())
                        .map(|name| name.trim_start_matches("models/").to_string())
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// A request that got no answer, as a sentence.
    fn unreachable(&self, err: anyhow::Error) -> anyhow::Error {
        let name = self.provider.label();
        let cause = err.root_cause().to_string();
        let cause = cause.trim_start_matches("io: ");
        if self.is_remote() {
            anyhow!("Could not reach {name}: {cause}.")
        } else {
            anyhow!("Could not reach {name} at {}. Is it running? ({cause})", self.base_url)
        }
    }

    fn bearer(&self) -> Vec<(&'static str, String)> {
        if self.key.is_empty() {
            vec![]
        } else {
            vec![("Authorization", format!("Bearer {}", self.key))]
        }
    }

    fn request(&self, system: &str, messages: &[Message]) -> (String, Vec<(&'static str, String)>, Value) {
        match self.provider.wire() {
            Wire::Anthropic => {
                let mut headers = vec![
                    ("x-api-key", self.key.clone()),
                    ("anthropic-version", ANTHROPIC_VERSION.to_string()),
                ];
                let mut body = json!({
                    "model": self.model,
                    "max_tokens": ANTHROPIC_MAX_TOKENS,
                    "stream": true,
                    "system": system,
                    "messages": messages.iter().map(|m| json!({
                        "role": if m.role == Role::User { "user" } else { "assistant" },
                        "content": m.text,
                    })).collect::<Vec<_>>(),
                    // The schema and the conversation so far are the same
                    // on every turn: cache them.
                    "cache_control": {"type": "ephemeral"},
                });
                if takes_effort(&self.model) {
                    // Answers about a schema or one query need no more;
                    // stated, as the default differs between models.
                    body["output_config"] = json!({"effort": "medium"});
                }
                if takes_fallbacks(&self.model) {
                    // A request the model's safety checks decline is
                    // answered by the model the API picks for it.
                    headers.push(("anthropic-beta", "server-side-fallback-2026-07-01".to_string()));
                    body["fallbacks"] = json!("default");
                }
                (format!("{}/v1/messages", self.base_url), headers, body)
            }
            Wire::OpenAi => {
                let mut all = vec![json!({"role": "system", "content": system})];
                all.extend(messages.iter().map(|m| {
                    json!({
                        "role": if m.role == Role::User { "user" } else { "assistant" },
                        "content": m.text,
                    })
                }));
                let body = json!({"model": self.model, "stream": true, "messages": all});
                (format!("{}/chat/completions", self.base_url), self.bearer(), body)
            }
            Wire::Gemini => {
                let body = json!({
                    "systemInstruction": {"parts": [{"text": system}]},
                    "contents": messages.iter().map(|m| json!({
                        "role": if m.role == Role::User { "user" } else { "model" },
                        "parts": [{"text": m.text}],
                    })).collect::<Vec<_>>(),
                });
                let url = format!("{}/models/{}:streamGenerateContent?alt=sse", self.base_url, self.model);
                (url, vec![("x-goog-api-key", self.key.clone())], body)
            }
        }
    }

    /// A failed response, as a sentence for the panel.
    fn error_text(&self, response: &Response) -> String {
        let name = self.provider.label();
        let detail = response
            .json()
            .ok()
            .and_then(|body| error_message(&body))
            .unwrap_or_else(|| tm_http::truncate(response.text.trim(), 300).to_string());
        let hint = match response.status {
            401 | 403 => " Check the API key in Preferences → AI.",
            404 => " Check the model and address in Preferences → AI.",
            _ => "",
        };
        if detail.is_empty() {
            format!("{name} answered HTTP {}.{hint}", response.status)
        } else {
            format!("{name}: {detail} (HTTP {}).{hint}", response.status)
        }
    }
}

/// Claude models that take `output_config.effort`.
fn takes_effort(model: &str) -> bool {
    [
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
    ]
    .iter()
    .any(|prefix| model.starts_with(prefix))
}

/// Claude models that take the server-side `fallbacks` parameter.
fn takes_fallbacks(model: &str) -> bool {
    matches!(
        model,
        "claude-fable-5-2" | "claude-fable-5-1" | "claude-opus-5-5" | "claude-opus-5" | "claude-sonnet-5-5"
    )
}

/// The conversation as every API takes it: no empty turns, the roles
/// alternating, starting with the user.
fn alternating(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    for message in messages.iter().filter(|m| !m.text.trim().is_empty()) {
        match out.last_mut() {
            Some(last) if last.role == message.role => {
                last.text.push_str("\n\n");
                last.text.push_str(&message.text);
            }
            None if message.role == Role::Assistant => {}
            _ => out.push(message.clone()),
        }
    }
    out
}

/// Statuses that mean "busy, try again".
fn is_busy(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

fn retry_delay(response: &Response, attempt: u32) -> Duration {
    let asked = response
        .header("retry-after")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s <= 10);
    Duration::from_secs(asked.unwrap_or(if attempt == 1 { 1 } else { 3 }))
}

/// `{"error": {"message": …}}`, which all three APIs use, or a plain
/// `{"error": "…"}` as Ollama sends.
fn error_message(body: &Value) -> Option<String> {
    match &body["error"] {
        Value::String(message) => Some(message.clone()),
        error => error["message"].as_str().map(String::from),
    }
}

/// A reply as its events arrive.
struct Reply<'a> {
    wire: Wire,
    on_text: &'a mut dyn FnMut(&str) -> bool,
    finish: Finish,
    error: Option<String>,
}

impl<'a> Reply<'a> {
    fn new(wire: Wire, on_text: &'a mut dyn FnMut(&str) -> bool) -> Self {
        Self { wire, on_text, finish: Finish::Done, error: None }
    }

    /// One line of the event stream; false to stop reading.
    fn line(&mut self, line: &str) -> bool {
        let Some(data) = line.strip_prefix("data:") else {
            return true;
        };
        let data = data.trim();
        if data == "[DONE]" {
            return false;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return true;
        };
        if let Some(message) = error_message(&event) {
            self.error = Some(message);
            return false;
        }
        let mut text = String::new();
        match self.wire {
            Wire::Anthropic => match event["type"].as_str() {
                Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                    text.push_str(event["delta"]["text"].as_str().unwrap_or_default());
                }
                Some("message_delta") => match event["delta"]["stop_reason"].as_str() {
                    Some("max_tokens") => self.finish = Finish::Truncated,
                    Some("refusal") => self.finish = Finish::Refused,
                    _ => {}
                },
                _ => {}
            },
            Wire::OpenAi => {
                let choice = &event["choices"][0];
                text.push_str(choice["delta"]["content"].as_str().unwrap_or_default());
                match choice["finish_reason"].as_str() {
                    Some("length") => self.finish = Finish::Truncated,
                    Some("content_filter") => self.finish = Finish::Refused,
                    _ => {}
                }
            }
            Wire::Gemini => {
                if event["promptFeedback"]["blockReason"].is_string() {
                    self.finish = Finish::Refused;
                }
                let candidate = &event["candidates"][0];
                if let Some(parts) = candidate["content"]["parts"].as_array() {
                    for part in parts.iter().filter(|p| p["thought"] != true) {
                        text.push_str(part["text"].as_str().unwrap_or_default());
                    }
                }
                match candidate["finishReason"].as_str() {
                    Some("MAX_TOKENS") => self.finish = Finish::Truncated,
                    Some("SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" | "RECITATION") => {
                        self.finish = Finish::Refused
                    }
                    _ => {}
                }
            }
        }
        if !text.is_empty() && !(self.on_text)(&text) {
            self.finish = Finish::Stopped;
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tm_http::mock::Server;

    use super::*;

    fn collect(client: &Client, messages: &[Message]) -> (Result<Finish>, String) {
        let mut text = String::new();
        let finish = client.chat("SYSTEM", messages, &mut |chunk| {
            text.push_str(chunk);
            true
        });
        (finish, text)
    }

    fn sse(events: &[&str]) -> String {
        events.iter().map(|e| format!("data: {e}\n\n")).collect()
    }

    #[test]
    fn providers_keep_their_names() {
        for provider in Provider::ALL {
            let json = serde_json::to_string(&provider).unwrap();
            assert_eq!(json, format!("\"{}\"", provider.id()));
            assert_eq!(serde_json::from_str::<Provider>(&json).unwrap(), provider);
        }
        let mut settings = AiSettings { provider: Some(Provider::Ollama), ..Default::default() };
        assert_eq!(settings.model(Provider::Anthropic), "claude-opus-5-5");
        assert_eq!(settings.base_url(Provider::Ollama), "http://localhost:11434/v1");
        settings.set_base_url(Provider::Ollama, " http://box:11434/v1 ");
        settings.set_model(Provider::Ollama, "llama4");
        settings.set_base_url(Provider::Anthropic, "http://elsewhere");
        assert_eq!(settings.base_url(Provider::Ollama), "http://box:11434/v1");
        assert_eq!(settings.model(Provider::Ollama), "llama4");
        // The cloud APIs keep their address.
        assert_eq!(settings.base_url(Provider::Anthropic), "https://api.anthropic.com");
        settings.set_model(Provider::Ollama, "");
        assert_eq!(settings.model(Provider::Ollama), "");
    }

    #[test]
    fn local_addresses() {
        assert!(is_local_url("http://localhost:11434/v1"));
        assert!(is_local_url("http://127.0.0.1:1234/v1"));
        assert!(is_local_url("http://[::1]:8080"));
        assert!(!is_local_url("https://api.openai.com/v1"));
        assert!(!is_local_url("https://localhost.example.com"));
    }

    #[test]
    fn anthropic_streams_text_and_sends_the_conversation() {
        let server = Server::start(|_| {
            let body = [
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"SELECT \"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"1;\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ];
            (200, body.concat())
        });
        let client = Client::new(Provider::Anthropic, server.url(), Some("sk-test".into()), "claude-opus-5-5");
        let history = [
            Message::assistant("ignored: the API starts with the user"),
            Message::user("count rows"),
            Message::assistant(""),
            Message::user("in orders"),
        ];
        let (finish, text) = collect(&client, &history);
        assert_eq!((finish.unwrap(), text.as_str()), (Finish::Done, "SELECT 1;"));
        let request = &server.requests()[0];
        assert_eq!(request.url, "/v1/messages");
        assert_eq!(request.header("x-api-key"), Some("sk-test"));
        assert_eq!(request.header("anthropic-version"), Some(ANTHROPIC_VERSION));
        assert_eq!(request.header("anthropic-beta"), Some("server-side-fallback-2026-07-01"));
        let body = request.json();
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "SYSTEM");
        assert_eq!(body["output_config"]["effort"], "medium");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["messages"], json!([{"role": "user", "content": "count rows\n\nin orders"}]));
    }

    #[test]
    fn older_claude_models_get_neither_effort_nor_fallbacks() {
        let server = Server::start(|_| (200, String::new()));
        let client = Client::new(Provider::Anthropic, server.url(), Some("k".into()), "claude-haiku-4-5");
        collect(&client, &[Message::user("hi")]).0.unwrap();
        let request = &server.requests()[0];
        assert_eq!(request.header("anthropic-beta"), None);
        assert!(request.json().get("output_config").is_none());
        assert!(request.json().get("fallbacks").is_none());
    }

    #[test]
    fn refusals_truncation_and_stops() {
        let server = Server::start(|request| match request.json()["messages"][0]["content"].as_str() {
            Some("refuse") => (200, sse(&[r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#])),
            Some("long") => (
                200,
                sse(&[
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"a"}}"#,
                    r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
                ]),
            ),
            _ => (
                200,
                sse(&[
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"one"}}"#,
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"two"}}"#,
                ]),
            ),
        });
        let client = Client::new(Provider::Anthropic, server.url(), Some("k".into()), "claude-opus-5-5");
        assert_eq!(collect(&client, &[Message::user("refuse")]).0.unwrap(), Finish::Refused);
        assert_eq!(collect(&client, &[Message::user("long")]).0.unwrap(), Finish::Truncated);
        let mut seen = Vec::new();
        let finish = client
            .chat("S", &[Message::user("stop")], &mut |chunk| {
                seen.push(chunk.to_string());
                false
            })
            .unwrap();
        assert_eq!((finish, seen), (Finish::Stopped, vec!["one".to_string()]));
    }

    #[test]
    fn errors_read_as_sentences_and_busy_servers_are_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = Server::start(move |request| {
            if request.header("x-api-key") == Some("bad") {
                return (401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#.into());
            }
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                return (529, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into());
            }
            (200, sse(&[r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}"#]))
        });
        let bad = Client::new(Provider::Anthropic, server.url(), Some("bad".into()), "claude-opus-5-5");
        let error = collect(&bad, &[Message::user("hi")]).0.unwrap_err().to_string();
        assert_eq!(error, "Anthropic: invalid x-api-key (HTTP 401). Check the API key in Preferences → AI.");

        let good = Client::new(Provider::Anthropic, server.url(), Some("good".into()), "claude-opus-5-5");
        let (finish, text) = collect(&good, &[Message::user("hi")]);
        assert_eq!((finish.unwrap(), text.as_str()), (Finish::Done, "ok"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let stream_error = Server::start(|_| (200, sse(&[r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#])));
        let client = Client::new(Provider::Anthropic, stream_error.url(), Some("k".into()), "claude-opus-5-5");
        assert_eq!(collect(&client, &[Message::user("hi")]).0.unwrap_err().to_string(), "Anthropic: Overloaded");
    }

    #[test]
    fn openai_compatible_servers() {
        let server = Server::start(|request| match request.url.as_str() {
            "/v1/models" => (200, r#"{"data":[{"id":"qwen3"},{"id":"llama4"}]}"#.into()),
            _ => (
                200,
                sse(&[
                    r#"{"choices":[{"delta":{"role":"assistant"}}]}"#,
                    r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
                    r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                    r#"{"choices":[{"delta":{"content":"after done"}}]}"#,
                ]),
            ),
        });
        let base = format!("{}/v1", server.url());
        let local = Client::new(Provider::Ollama, &base, None, "llama4");
        assert!(!local.is_remote());
        assert_eq!(local.problem(), None);
        let (finish, text) = collect(&local, &[Message::user("hi"), Message::assistant("yo"), Message::user("again")]);
        assert_eq!((finish.unwrap(), text.as_str()), (Finish::Done, "Hello"));
        let request = &server.requests()[0];
        assert_eq!(request.url, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), None);
        let body = request.json();
        assert_eq!(body["messages"][0], json!({"role": "system", "content": "SYSTEM"}));
        assert_eq!(body["messages"][2], json!({"role": "assistant", "content": "yo"}));
        assert_eq!(local.models().unwrap(), ["llama4", "qwen3"]);

        let openai = Client::new(Provider::OpenAi, &base, Some("sk-o".into()), "gpt-x");
        collect(&openai, &[Message::user("hi")]).0.unwrap();
        assert_eq!(server.requests().last().unwrap().header("authorization"), Some("Bearer sk-o"));
    }

    #[test]
    fn gemini() {
        let server = Server::start(|request| match request.url.as_str() {
            url if url.starts_with("/models?") => (
                200,
                r#"{"models":[
                    {"name":"models/gemini-flash-latest","supportedGenerationMethods":["generateContent","countTokens"]},
                    {"name":"models/text-embedding","supportedGenerationMethods":["embedContent"]}
                ]}"#
                .into(),
            ),
            _ => (
                200,
                sse(&[
                    r#"{"candidates":[{"content":{"parts":[{"text":"thinking…","thought":true},{"text":"An "}]}}]}"#,
                    r#"{"candidates":[{"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}]}"#,
                ]),
            ),
        });
        let client = Client::new(Provider::Gemini, server.url(), Some("g-key".into()), "gemini-flash-latest");
        let (finish, text) = collect(&client, &[Message::user("hi"), Message::assistant("a"), Message::user("b")]);
        assert_eq!((finish.unwrap(), text.as_str()), (Finish::Done, "An answer"));
        let request = &server.requests()[0];
        assert_eq!(request.url, "/models/gemini-flash-latest:streamGenerateContent?alt=sse");
        assert_eq!(request.header("x-goog-api-key"), Some("g-key"));
        let body = request.json();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "SYSTEM");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(client.models().unwrap(), ["gemini-flash-latest"]);
    }

    #[test]
    fn what_is_missing() {
        let no_key = Client::new(Provider::Anthropic, "https://api.anthropic.com", None, "claude-opus-5-5");
        assert_eq!(no_key.problem().unwrap(), "Add your Anthropic API key in Preferences → AI.");
        assert!(collect(&no_key, &[Message::user("hi")]).0.is_err());
        let no_model = Client::new(Provider::OpenAi, "https://api.openai.com/v1", Some("k".into()), "");
        assert_eq!(no_model.problem().unwrap(), "Pick a model for OpenAI in Preferences → AI.");
        let no_address = Client::new(Provider::Compatible, "", None, "m");
        assert!(no_address.problem().unwrap().starts_with("Set the OpenAI-compatible server's address"));
        // A compatible server may do without a key.
        assert_eq!(Client::new(Provider::Compatible, "http://h/v1", None, "m").problem(), None);
        // Nothing listens on port 9 of this machine.
        let down = Client::new(Provider::Ollama, "http://127.0.0.1:9/v1", None, "m");
        let error = collect(&down, &[Message::user("hi")]).0.unwrap_err().to_string();
        assert!(error.starts_with("Could not reach Ollama at http://127.0.0.1:9/v1. Is it running? ("), "{error}");
        assert!(down.models().unwrap_err().to_string().starts_with("Could not reach Ollama"));
    }
}
