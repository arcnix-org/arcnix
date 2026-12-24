//! AI providers for the assistant: presets, settings and one HTTP client
//! for the Anthropic Messages, OpenAI Chat Completions and Gemini APIs.
//!
//! Requests go straight from this computer to the chosen provider. API keys
//! are passed in by the caller (the app keeps them in the system keychain) and
//! never stored here.
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The Messages API version Arcnix is written against.
const ANTHROPIC_VERSION: &str = "2026-10-21";
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const MODEL_LIMIT: usize = 128;
const ENDPOINT_LIMIT: usize = 512;
/// The default settings page name. The Copilot panel uses its own page name.
pub const MISSING_MODEL: &str = "Enter a model in Settings → AI assistant";
pub const MISSING_KEY: &str = "Enter an API key in Settings → AI assistant";
/// Selected text sent to Explain at most.
pub const EXPLAIN_LIMIT: usize = 16 * 1024;
/// A request typed for command generation at most.
pub const REQUEST_LIMIT: usize = 2048;
/// Output tokens allowed for a reply. Models that think spend part of this
/// before they answer (some always think), so it is far above the answer's
/// own length; only the tokens used are billed.
pub const REPLY_TOKENS: u32 = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Anthropic,
    OpenAi,
    Gemini,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auth {
    /// Anthropic's `x-api-key`.
    AnthropicKey,
    /// `Authorization: Bearer`, omitted without a key (local servers).
    Bearer,
    /// Azure OpenAI's `api-key`.
    AzureKey,
    /// Gemini's `x-goog-api-key`.
    GoogleKey,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub protocol: Protocol,
    pub auth: Auth,
    pub endpoint: &'static str,
    /// A suggested model; the user can pick another one.
    pub model: &'static str,
    /// The endpoint must be entered (custom, Azure) or may be changed (local).
    pub endpoint_editable: bool,
    /// Works without an API key (a local server).
    pub key_optional: bool,
    /// OpenAI's own API takes `max_completion_tokens`; compatible services
    /// take `max_tokens`.
    pub completion_tokens: bool,
}

const fn preset(
    id: &'static str,
    label: &'static str,
    protocol: Protocol,
    auth: Auth,
    endpoint: &'static str,
    model: &'static str,
) -> Preset {
    Preset {
        id,
        label,
        protocol,
        auth,
        endpoint,
        model,
        endpoint_editable: false,
        key_optional: false,
        completion_tokens: false,
    }
}

pub const PRESETS: &[Preset] = &[
    preset(
        "anthropic",
        "Anthropic (Claude)",
        Protocol::Anthropic,
        Auth::AnthropicKey,
        "https://api.anthropic.com",
        "claude-opus-5-5",
    ),
    Preset {
        completion_tokens: true,
        ..preset(
            "openai",
            "OpenAI",
            Protocol::OpenAi,
            Auth::Bearer,
            "https://api.openai.com/v1",
            "gpt-4.1-mini",
        )
    },
    preset(
        "gemini",
        "Google Gemini",
        Protocol::Gemini,
        Auth::GoogleKey,
        "https://generativelanguage.googleapis.com",
        "gemini-2.5-flash",
    ),
    preset(
        "deepseek",
        "DeepSeek",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://api.deepseek.com",
        "deepseek-chat",
    ),
    preset(
        "qwen",
        "Qwen (DashScope)",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen-plus",
    ),
    preset(
        "moonshot",
        "Moonshot (Kimi)",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://api.moonshot.cn/v1",
        "moonshot-v1-32k",
    ),
    preset(
        "zhipu",
        "Zhipu GLM",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://open.bigmodel.cn/api/paas/v4",
        "glm-4-flash",
    ),
    preset(
        "mistral",
        "Mistral",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://api.mistral.ai/v1",
        "mistral-large-latest",
    ),
    preset(
        "xai",
        "xAI (Grok)",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://api.x.ai/v1",
        "grok-3-mini",
    ),
    preset(
        "groq",
        "Groq",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://api.groq.com/openai/v1",
        "llama-3.3-70b-versatile",
    ),
    preset(
        "openrouter",
        "OpenRouter",
        Protocol::OpenAi,
        Auth::Bearer,
        "https://openrouter.ai/api/v1",
        "openrouter/auto",
    ),
    Preset {
        endpoint_editable: true,
        completion_tokens: true,
        ..preset(
            "azure",
            "Azure OpenAI",
            Protocol::OpenAi,
            Auth::AzureKey,
            "https://YOUR-RESOURCE.openai.azure.com/openai/v1",
            "",
        )
    },
    Preset {
        endpoint_editable: true,
        key_optional: true,
        ..preset(
            "ollama",
            "Ollama (local)",
            Protocol::OpenAi,
            Auth::Bearer,
            "http://localhost:11434/v1",
            "llama3.2",
        )
    },
    Preset {
        endpoint_editable: true,
        key_optional: true,
        ..preset(
            "custom",
            "Custom (OpenAI-compatible)",
            Protocol::OpenAi,
            Auth::Bearer,
            "",
            "",
        )
    },
];

pub fn preset_by_id(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

/// The assistant's provider choice. Off while `provider` is empty.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AiSettings {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Empty for the preset's suggestion.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Empty for the preset's endpoint.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    /// The copilot's settings revision: incremented by every change to provider, model, endpoint
    /// or key, from any window (design: Configuration freshness).
    #[serde(skip_serializing_if = "is_zero")]
    pub revision: u64,
    /// Incremented by every key write.
    #[serde(skip_serializing_if = "is_zero")]
    pub key_generation: u64,
    /// Set while a key is being written. Left set, a key update did not finish, and the key must
    /// be entered again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub key_update_pending: bool,
    /// Incremented when a new key belongs to another account, which makes a new recipient.
    #[serde(skip_serializing_if = "is_zero")]
    pub account: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl AiSettings {
    pub fn is_off(&self) -> bool {
        self.provider.is_empty()
    }

    /// Nothing to save: off, and no copilot counters. Turning the assistant off keeps the
    /// counters, so a later choice never starts them from zero again.
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub fn preset(&self) -> Option<&'static Preset> {
        preset_by_id(&self.provider)
    }

    pub fn model(&self) -> &str {
        if self.model.is_empty() {
            self.preset().map_or("", |preset| preset.model)
        } else {
            &self.model
        }
    }

    /// Whether the endpoint is on this computer.
    pub fn local(&self) -> bool {
        Url::parse(self.endpoint())
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| {
                let host = host.trim_start_matches('[').trim_end_matches(']');
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
    }

    pub fn endpoint(&self) -> &str {
        match self.preset() {
            Some(preset) if !preset.endpoint_editable || self.endpoint.is_empty() => {
                preset.endpoint
            }
            _ => &self.endpoint,
        }
    }

    /// Whether the stored values can be saved (an unfinished choice can).
    pub fn validate(&self) -> Result<()> {
        if self.is_off() {
            return Ok(());
        }
        // An unknown provider, from a newer version, leaves the assistant
        // unusable until another is chosen, not the whole configuration.
        ensure!(
            self.provider.len() <= 64 && !self.provider.chars().any(char::is_control),
            "Unknown AI provider"
        );
        ensure!(
            self.model.len() <= MODEL_LIMIT && !self.model.chars().any(char::is_control),
            "Enter a model name of up to 128 characters"
        );
        ensure!(
            self.endpoint.len() <= ENDPOINT_LIMIT && !self.endpoint.chars().any(char::is_control),
            "Enter an endpoint of up to 512 characters"
        );
        Ok(())
    }

    /// A complete connection, or why the assistant can't be used yet.
    pub fn connection<'a>(&'a self, key: &'a str) -> Result<Connection<'a>> {
        let connection = self.model_list_connection(key)?;
        ensure!(!connection.model.is_empty(), MISSING_MODEL);
        check_model(connection.preset.protocol, connection.model)?;
        Ok(connection)
    }

    /// Discover models before one has been chosen. Authentication and endpoint
    /// checks still apply; only completion requests need a model name.
    pub fn model_list_connection<'a>(&'a self, key: &'a str) -> Result<Connection<'a>> {
        let preset = self.preset().context("Choose an AI provider in Settings")?;
        let endpoint = self.endpoint();
        check_endpoint(endpoint, !key.is_empty())?;
        ensure!(preset.key_optional || !key.is_empty(), MISSING_KEY);
        Ok(Connection {
            preset,
            endpoint,
            model: self.model(),
            key,
        })
    }
}

fn check_model(protocol: Protocol, model: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-._:@/".contains(c);
    ensure!(
        model.len() <= MODEL_LIMIT && model.chars().all(allowed),
        "The model name may contain letters, digits and - . _ : @ /"
    );
    // Gemini puts the model in the URL path.
    ensure!(
        protocol != Protocol::Gemini || !model.trim_start_matches("models/").contains('/'),
        "Enter a Gemini model name such as gemini-2.5-flash"
    );
    Ok(())
}

/// HTTPS, except a local server, so a key is never sent in plain text.
fn check_endpoint(endpoint: &str, with_key: bool) -> Result<Url> {
    let url = Url::parse(endpoint)
        .map_err(|_| anyhow::anyhow!("Enter the provider's endpoint URL in Settings"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "The endpoint can't contain a user name, password, query or fragment"
    );
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let local = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if local || !with_key => {}
        "http" => bail!("Use an HTTPS endpoint, so the API key isn't sent in plain text"),
        _ => bail!("Enter an HTTP or HTTPS endpoint"),
    }
    ensure!(
        !endpoint.contains("YOUR-RESOURCE"),
        "Enter your Azure OpenAI endpoint in Settings"
    );
    Ok(url)
}

impl Connection<'_> {
    /// The most output tokens this model is asked for. Small-context models
    /// and services that cap the parameter reject larger values.
    pub fn reply_tokens(&self) -> u32 {
        let small = self
            .model
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part.eq_ignore_ascii_case("8k"));
        if small {
            2048
        } else if self.preset.id == "zhipu"
            && (self.model == "glm-4"
                || self.model.starts_with("glm-4-")
                || self.model.starts_with("glm-4v")
                || self.model.starts_with("glm-3"))
        {
            4095
        } else {
            REPLY_TOKENS
        }
    }
}

/// Everything needed to send a request.
#[derive(Clone, Copy, Debug)]
pub struct Connection<'a> {
    pub preset: &'static Preset,
    pub endpoint: &'a str,
    pub model: &'a str,
    pub key: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
        Self {
            role: Role::User,
            text: text.into(),
        }
    }
}

/// An HTTP request, built without sending it so it can be tested.
#[derive(Debug)]
struct Prepared {
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Value,
}

fn join(endpoint: &str, path: &str) -> String {
    format!("{}/{}", endpoint.trim_end_matches('/'), path)
}

fn auth_headers(connection: &Connection) -> Vec<(&'static str, String)> {
    let key = connection.key.to_owned();
    match connection.preset.auth {
        Auth::AnthropicKey => vec![
            ("x-api-key", key),
            ("anthropic-version", ANTHROPIC_VERSION.into()),
        ],
        Auth::Bearer if key.is_empty() => vec![],
        Auth::Bearer => vec![("authorization", format!("Bearer {key}"))],
        Auth::AzureKey => vec![("api-key", key)],
        Auth::GoogleKey => vec![("x-goog-api-key", key)],
    }
}

fn gemini_model(model: &str) -> &str {
    model.trim_start_matches("models/")
}

fn prepare(
    connection: &Connection,
    system: &str,
    messages: &[Message],
    max_tokens: u32,
) -> Prepared {
    let headers = auth_headers(connection);
    let model = connection.model;
    match connection.preset.protocol {
        Protocol::Anthropic => Prepared {
            url: join(connection.endpoint, "v1/messages"),
            headers,
            body: json!({
                "model": model,
                "max_tokens": max_tokens,
                "system": system,
                "messages": messages.iter().map(|message| json!({
                    "role": match message.role { Role::User => "user", Role::Assistant => "assistant" },
                    "content": message.text,
                })).collect::<Vec<_>>(),
            }),
        },
        Protocol::OpenAi => {
            let mut chat = vec![json!({"role": "system", "content": system})];
            chat.extend(messages.iter().map(|message| {
                json!({
                    "role": match message.role { Role::User => "user", Role::Assistant => "assistant" },
                    "content": message.text,
                })
            }));
            let mut body = json!({"model": model, "messages": chat});
            let field = if connection.preset.completion_tokens {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[field] = json!(max_tokens);
            Prepared {
                url: join(connection.endpoint, "chat/completions"),
                headers,
                body,
            }
        }
        Protocol::Gemini => Prepared {
            url: join(
                connection.endpoint,
                &format!("v1beta/models/{}:generateContent", gemini_model(model)),
            ),
            headers,
            body: json!({
                "systemInstruction": {"parts": [{"text": system}]},
                "contents": messages.iter().map(|message| json!({
                    "role": match message.role { Role::User => "user", Role::Assistant => "model" },
                    "parts": [{"text": message.text}],
                })).collect::<Vec<_>>(),
                "generationConfig": {"maxOutputTokens": max_tokens},
            }),
        },
    }
}

/// The text of a reply.
fn reply_text(protocol: Protocol, reply: &Value) -> Result<String> {
    let texts: Vec<&str> = match protocol {
        Protocol::Anthropic => reply["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect(),
        Protocol::OpenAi => reply["choices"][0]["message"]["content"]
            .as_str()
            .into_iter()
            .collect(),
        Protocol::Gemini => reply["candidates"][0]["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["thought"] != true)
            .filter_map(|part| part["text"].as_str())
            .collect(),
    };
    let text = visible(&texts.concat()).to_owned();
    if text.trim().is_empty() {
        let reason = match protocol {
            Protocol::Anthropic => reply["stop_reason"].as_str(),
            Protocol::OpenAi => reply["choices"][0]["finish_reason"].as_str(),
            Protocol::Gemini => reply["candidates"][0]["finishReason"]
                .as_str()
                .or(reply["promptFeedback"]["blockReason"].as_str()),
        };
        return Err(NoText(reason.map(str::to_owned)).into());
    }
    Ok(text)
}

/// The reply had no text, for example because thinking used the whole
/// token budget.
#[derive(Debug)]
pub struct NoText(pub Option<String>);

impl std::fmt::Display for NoText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(reason) => write!(f, "The provider returned no text ({reason})"),
            None => f.write_str("The provider returned no text"),
        }
    }
}

impl std::error::Error for NoText {}

impl NoText {
    /// Whether the reply stopped at the token limit, as when a model spends
    /// a small budget thinking.
    pub fn at_token_limit(&self) -> bool {
        matches!(
            self.0.as_deref(),
            Some("length" | "max_tokens" | "MAX_TOKENS")
        )
    }
}

/// A reply without the thinking some models put in `<think>` tags.
fn visible(text: &str) -> &str {
    let Some(thinking) = text.trim_start().strip_prefix("<think>") else {
        return text;
    };
    // Thinking that never ended has no answer after it.
    thinking
        .split_once("</think>")
        .map_or("", |(_, answer)| answer)
}

/// An error reply from the provider.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    summary: &'static str,
    pub reason: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reason.is_empty() {
            write!(f, "{} (HTTP {})", self.summary, self.status)
        } else {
            write!(
                f,
                "{} (HTTP {}): {}",
                self.summary, self.status, self.reason
            )
        }
    }
}

impl std::error::Error for Refused {}

impl Refused {
    /// The output tokens to ask for after this refusal. A rate limit that
    /// counts input and output ("Limit 6000, Requested 8300") is met by
    /// asking for that much less; otherwise older models' cap.
    fn fewer_tokens(&self, asked: u32) -> u32 {
        let reason = self.reason.to_ascii_lowercase();
        let number = |word: &str| -> Option<u32> {
            let rest = &reason[reason.find(word)? + word.len()..];
            let digits: String = rest
                .trim_start_matches([' ', ':'])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        };
        if let (Some(limit), Some(requested)) = (number("limit"), number("requested"))
            && requested > limit
        {
            return asked
                .saturating_sub(requested - limit + 256)
                .clamp(256, RETRY_TOKENS);
        }
        // OpenRouter: "You requested up to 8192 tokens, but can only afford 1500."
        if let Some(afford) = number("can only afford") {
            return afford.clamp(256, RETRY_TOKENS);
        }
        RETRY_TOKENS
    }

    /// Whether the provider refused the number of output tokens asked for:
    /// older models accept fewer, and some services refuse what the
    /// account's balance can't cover.
    fn about_tokens(&self) -> bool {
        let reason = self.reason.to_ascii_lowercase();
        matches!(self.status, 400 | 402 | 413 | 422)
            && [
                "max_tokens",
                "max_completion_tokens",
                "maxoutputtokens",
                "max_output_tokens",
                "output tokens",
                "context length",
                "maximum context",
                "in the completion",
                "reduce the length",
                "tokens per minute",
            ]
            .iter()
            .any(|word| reason.contains(word))
    }
}

/// A short reason from an error reply, for any of the three APIs.
fn error_message(body: &str) -> String {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            let error = &value["error"];
            error["message"]
                .as_str()
                .or(error.as_str())
                .or(value["message"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.trim().to_owned());
    let message: String = message.chars().filter(|c| !c.is_control()).collect();
    if message.chars().count() > 300 {
        message.chars().take(299).chain(['…']).collect()
    } else {
        message
    }
}

fn status_error(status: u16, body: &str) -> anyhow::Error {
    let reason = error_message(body);
    let summary = match status {
        401 | 403 => "The provider rejected the API key",
        404 => "The provider doesn't know this model or endpoint",
        408 | 504 => "The provider took too long to answer",
        413 => "The request is too large for this model",
        429 => "The provider is rate limiting requests, or the account is out of quota",
        500..=599 => "The provider is unavailable",
        _ => "The provider refused the request",
    };
    Refused {
        status,
        summary,
        reason,
    }
    .into()
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(concat!("Arcnix/", env!("CARGO_PKG_VERSION")))
        // A redirect would carry the key header to another address, maybe
        // over plain HTTP: reqwest only strips standard auth headers.
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn read_json(mut response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= RESPONSE_LIMIT - body.len(),
            "The provider's reply is too large"
        );
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&body);
    ensure!(
        !status.is_redirection(),
        "The endpoint redirects to another address (HTTP {}); enter the final address in Settings",
        status.as_u16()
    );
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &text));
    }
    serde_json::from_str(&text)
        .map_err(|_| anyhow::anyhow!("The provider's reply isn't valid JSON"))
}

async fn send(request: reqwest::RequestBuilder) -> Result<Value> {
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            anyhow::anyhow!("The provider took too long to answer")
        } else if error.is_connect() {
            anyhow::anyhow!("Can't reach the provider: {error}")
        } else {
            anyhow::anyhow!("The request to the provider failed: {error}")
        }
    })?;
    read_json(response).await
}

// Provider work runs on a background thread. Keep a single HTTP future alive
// across cancellation checks, including while waiting for headers or body data.
fn wait_for_provider<T>(
    request: impl Future<Output = Result<T>>,
    check: &impl Fn() -> Result<()>,
) -> Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let mut request = std::pin::pin!(request);
        loop {
            check()?;
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(100), request.as_mut()).await
            {
                check()?;
                return result;
            }
        }
    });
    // A blocking OS resolver may outlive the HTTP future.
    runtime.shutdown_background();
    result
}

/// Send `messages` and return the reply text.
pub fn complete(
    connection: &Connection,
    system: &str,
    messages: &[Message],
    max_tokens: u32,
) -> Result<String> {
    complete_checked(connection, system, messages, max_tokens, &|| Ok(()))
}

pub(super) fn complete_checked(
    connection: &Connection,
    system: &str,
    messages: &[Message],
    max_tokens: u32,
    check: &impl Fn() -> Result<()>,
) -> Result<String> {
    let max_tokens = max_tokens.min(connection.reply_tokens());
    let attempt =
        |tokens| wait_for_provider(send_prepared(connection, system, messages, tokens), check);
    match attempt(max_tokens) {
        Err(error) => match error.downcast_ref::<Refused>() {
            Some(refused) if refused.about_tokens() => {
                let fewer = refused.fewer_tokens(max_tokens);
                if fewer < max_tokens {
                    attempt(fewer)
                } else {
                    Err(error)
                }
            }
            _ => Err(error),
        },
        result => result,
    }
}

/// Output tokens asked for again when a provider refuses more: within the
/// 4095 or 4096 that older models accept.
const RETRY_TOKENS: u32 = 4095;

async fn send_prepared(
    connection: &Connection<'_>,
    system: &str,
    messages: &[Message],
    max_tokens: u32,
) -> Result<String> {
    let prepared = prepare(connection, system, messages, max_tokens);
    let mut request = client(Duration::from_secs(120))?.post(&prepared.url);
    for (name, value) in &prepared.headers {
        request = request.header(*name, value);
    }
    let reply = send(
        request
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&prepared.body)?),
    )
    .await?;
    reply_text(connection.preset.protocol, &reply)
}

/// The models the provider offers, sorted.
pub fn list_models(connection: &Connection) -> Result<Vec<String>> {
    wait_for_provider(fetch_models(connection), &|| Ok(()))
}

async fn fetch_models(connection: &Connection<'_>) -> Result<Vec<String>> {
    let url = match connection.preset.protocol {
        Protocol::Anthropic => join(connection.endpoint, "v1/models?limit=1000"),
        Protocol::OpenAi => join(connection.endpoint, "models"),
        Protocol::Gemini => join(connection.endpoint, "v1beta/models?pageSize=1000"),
    };
    let mut request = client(Duration::from_secs(30))?.get(url);
    for (name, value) in auth_headers(connection) {
        request = request.header(name, value);
    }
    Ok(model_ids(connection.preset.protocol, &send(request).await?))
}

fn model_ids(protocol: Protocol, reply: &Value) -> Vec<String> {
    let mut ids: Vec<String> = match protocol {
        Protocol::Anthropic | Protocol::OpenAi => reply["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| model["id"].as_str())
            .map(str::to_owned)
            .collect(),
        Protocol::Gemini => reply["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| {
                model["supportedGenerationMethods"]
                    .as_array()
                    .is_some_and(|methods| methods.iter().any(|m| m == "generateContent"))
            })
            .filter_map(|model| model["name"].as_str())
            .map(|name| gemini_model(name).to_owned())
            .collect(),
    };
    ids.retain(|id| id.len() <= MODEL_LIMIT && !id.chars().any(char::is_control));
    ids.sort();
    ids.dedup();
    ids
}

/// What the command is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRequest {
    /// What the user typed.
    pub request: String,
    /// The operating system the command runs on, such as "Linux (Ubuntu 24.04)".
    pub system: String,
    /// The shell, such as "bash".
    pub shell: String,
    /// The language for the explanation, such as "English".
    pub language: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedCommand {
    pub command: String,
    pub explanation: String,
}

fn command_prompt(request: &CommandRequest) -> String {
    format!(
        "You write one shell command for a person working in a terminal.\n\
         The command runs on {system} in {shell}.\n\
         Reply with only a JSON object and nothing else: \
         {{\"command\": \"<the command>\", \"explanation\": \"<one or two sentences>\"}}.\n\
         - The command must do what was asked and nothing more. Prefer a single line; \
         chain steps with && when needed.\n\
         - Prefer commands that only read or show information when the request allows it.\n\
         - Use sudo only when the task needs administrator rights.\n\
         - Don't invent file names, hosts or values the person didn't give; use a clear \
         placeholder such as <file> instead.\n\
         - If the request can't be done safely with one command, set \"command\" to \"\" \
         and say why in the explanation.\n\
         - Write the explanation in {language}.",
        system = request.system,
        shell = request.shell,
        language = request.language,
    )
}

/// Generate a command for `request`. The request text is all that is sent,
/// with the system and shell names.
pub fn generate_command(
    connection: &Connection,
    request: &CommandRequest,
) -> Result<GeneratedCommand> {
    let text = request.request.trim();
    ensure!(!text.is_empty(), "Describe what you want to do");
    ensure!(
        text.len() <= REQUEST_LIMIT,
        "Describe the task in up to 2048 characters"
    );
    let reply = complete(
        connection,
        &command_prompt(request),
        &[Message::user(text)],
        REPLY_TOKENS,
    )?;
    parse_command(&reply)
}

fn parse_command(reply: &str) -> Result<GeneratedCommand> {
    let value = first_object(reply, &["command"])?
        .context("The assistant's reply wasn't in the expected format; try again")?;
    let command = value["command"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let explanation = value["explanation"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(2000)
        .collect::<String>();
    if command.is_empty() {
        if explanation.is_empty() {
            bail!("The assistant didn't suggest a command; try describing the task differently");
        }
        bail!("{explanation}");
    }
    let command = command.replace("\r\n", "\n");
    crate::automation::operations::validate_command(&command)?;
    Ok(GeneratedCommand {
        command,
        explanation,
    })
}

/// An answer found in a JSON value.
enum Found<'a> {
    One(&'a Value),
    /// More than one answer, as in a list of steps.
    Several,
}

/// The object with one of `keys` in `value`: the value itself, or one
/// nested in a wrapper such as `{"response": {...}}` or `[{...}]`. In an
/// object, a wrapped answer comes before lists such as alternatives. Two
/// answers side by side, as in a list of steps, are several answers, not
/// the first of them (an object's keys have no reliable order).
fn find_answer<'a>(value: &'a Value, keys: &[&str]) -> Option<Found<'a>> {
    fn one<'a>(mut found: impl Iterator<Item = Found<'a>>) -> Option<Found<'a>> {
        match (found.next(), found.next()) {
            (Some(_), Some(_)) | (Some(Found::Several), None) => Some(Found::Several),
            (single, _) => single,
        }
    }
    match value {
        Value::Object(_) if keys.iter().any(|key| value[*key].is_string()) => {
            Some(Found::One(value))
        }
        Value::Object(map) => {
            let within = |arrays: bool| {
                one(map
                    .values()
                    .filter(move |child| child.is_array() == arrays)
                    .filter_map(|child| find_answer(child, keys)))
            };
            within(false).or_else(|| within(true))
        }
        Value::Array(items) => one(items.iter().filter_map(|item| find_answer(item, keys))),
        _ => None,
    }
}

/// The answer object in a model's reply, ignoring text around it: the
/// first top-level JSON value holding an object with one of `keys`, so
/// `{}` in reasoning before it doesn't count and an alternative after it
/// doesn't replace it; else the first object, for the caller to report.
/// A reply with several answers, such as a list of steps, is refused.
pub fn first_object(reply: &str, keys: &[&str]) -> Result<Option<Value>> {
    let mut values = Vec::new();
    let mut from = 0;
    while let Some(offset) = reply[from..].find(['{', '[']) {
        let start = from + offset;
        let mut stream = serde_json::Deserializer::from_str(&reply[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) if value.is_object() || value.is_array() => {
                values.push(value);
                // Skip the value: what it holds isn't top-level.
                from = start + stream.byte_offset();
            }
            _ => from = start + 1,
        }
    }
    // A single answer anywhere wins over a list of options before it.
    let mut several = false;
    for value in &values {
        match find_answer(value, keys) {
            Some(Found::One(answer)) => return Ok(Some(answer.clone())),
            Some(Found::Several) => several = true,
            None => {}
        }
    }
    ensure!(
        !several,
        "The reply holds several answers; ask for one step at a time"
    );
    Ok(values.into_iter().find(Value::is_object))
}

/// `text` cut to at most `limit` bytes on a character boundary.
pub fn clip(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Explain a command, an error or some output from a terminal.
pub fn explain(
    connection: &Connection,
    text: &str,
    system: &str,
    language: &str,
) -> Result<String> {
    let text = clip(text.trim(), EXPLAIN_LIMIT);
    ensure!(!text.is_empty(), "Select some text to explain");
    let prompt = format!(
        "You explain terminal content to a person managing a server running {system}.\n\
         The content may be a command, an error message or command output.\n\
         - For a command, say what it does, part by part, and point out anything risky.\n\
         - For an error, say what it most likely means and what to check next.\n\
         - For output, summarize what it shows and anything unusual.\n\
         Be concise: a few short paragraphs or a short list. Plain text, no Markdown headings.\n\
         Write in {language}."
    );
    let reply = complete(connection, &prompt, &[Message::user(text)], REPLY_TOKENS)?;
    Ok(reply.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(provider: &str) -> AiSettings {
        AiSettings {
            provider: provider.into(),
            ..Default::default()
        }
    }

    #[test]
    fn cancelled_provider_work_never_polls_the_request() {
        let request = async { panic!("a cancelled request reached the provider") };
        let error = wait_for_provider::<()>(request, &|| bail!("Stopped.")).unwrap_err();
        assert_eq!(error.to_string(), "Stopped.");
    }

    #[test]
    fn stop_interrupts_a_stalled_provider_body() -> Result<()> {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let settings = AiSettings {
            endpoint: format!("http://{}/v1", listener.local_addr()?),
            model: "fixture".into(),
            ..settings("custom")
        };
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(10)))?;
            let mut reader = BufReader::new(&socket);
            let mut length = None;
            for line in reader.by_ref().lines() {
                let line = line?;
                if line.is_empty() {
                    break;
                }
                if let Some(bytes) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(bytes.trim().parse::<usize>()?);
                }
            }
            reader.read_exact(&mut vec![0; length.context("missing content length")?])?;
            // The remaining bytes will never arrive. Stop must close the
            // connection without waiting for the provider's two-minute timeout.
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 256\r\n\r\n{")?;
            tx.send(())?;
            match socket.read(&mut [0]) {
                Ok(0) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => Ok(()),
                other => bail!("Expected the client to close the connection, got {other:?}"),
            }
        });
        let start = Instant::now();
        let error = complete_checked(
            &settings.connection("")?,
            "test",
            &[Message::user("test")],
            REPLY_TOKENS,
            &|| {
                ensure!(start.elapsed() < Duration::from_secs(10), "test timed out");
                ensure!(rx.try_recv().is_err(), "Stopped.");
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Stopped.");
        server.join().expect("provider fixture panicked")
    }

    #[test]
    fn presets_have_unique_ids_and_usable_endpoints() {
        let mut ids: Vec<_> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), PRESETS.len());
        for preset in PRESETS.iter().filter(|p| !p.endpoint_editable) {
            check_endpoint(preset.endpoint, true).unwrap_or_else(|e| panic!("{}: {e}", preset.id));
            assert!(!preset.model.is_empty(), "{}", preset.id);
        }
    }

    #[test]
    fn model_discovery_needs_no_model_but_checks_authentication_and_endpoint() {
        for provider in ["custom", "azure"] {
            let settings = AiSettings {
                endpoint: "https://llm.example/v1".into(),
                ..settings(provider)
            };
            assert!(settings.model().is_empty());
            assert!(settings.model_list_connection("key").is_ok());
            assert!(settings.connection("key").is_err());
            if provider == "azure" {
                assert!(settings.model_list_connection("").is_err());
            }
            let insecure = AiSettings {
                endpoint: "http://llm.example/v1".into(),
                ..settings
            };
            assert!(insecure.model_list_connection("key").is_err());
        }
    }

    #[test]
    fn custom_model_discovery_works_over_http_before_selecting_a_model() -> Result<()> {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let settings = AiSettings {
            endpoint: format!("http://{}/v1", listener.local_addr()?),
            ..settings("custom")
        };
        let server = std::thread::spawn(move || -> std::io::Result<String> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                stream.read_exact(&mut byte)?;
                request.push(byte[0]);
            }
            let body = r#"{"data":[{"id":"available-model"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            Ok(String::from_utf8_lossy(&request).into_owned())
        });
        let models = list_models(&settings.model_list_connection("test-key")?)?;
        assert_eq!(models, ["available-model"]);
        let request = server.join().expect("model list server panicked")?;
        assert!(request.starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-key\r\n")
        );
        Ok(())
    }

    #[test]
    fn connections_need_a_model_key_and_safe_endpoint() {
        let anthropic = settings("anthropic");
        let connection = anthropic.connection("sk").unwrap();
        assert_eq!(connection.model, "claude-opus-5-5");
        assert_eq!(connection.endpoint, "https://api.anthropic.com");
        assert!(anthropic.connection("").is_err());
        // Fixed endpoints ignore a stored endpoint.
        let pinned = AiSettings {
            endpoint: "http://evil.example".into(),
            ..settings("openai")
        };
        assert_eq!(
            pinned.connection("k").unwrap().endpoint,
            "https://api.openai.com/v1"
        );
        // Local servers may use HTTP without a key; remote ones need HTTPS for a key.
        assert!(settings("ollama").connection("").is_ok());
        let remote = AiSettings {
            endpoint: "http://llm.example/v1".into(),
            model: "m".into(),
            ..settings("custom")
        };
        assert!(remote.connection("").is_ok());
        assert!(remote.connection("key").is_err());
        assert!(settings("azure").connection("k").is_err());
        assert!(settings("custom").connection("").is_err());
        assert!(settings("nope").connection("k").is_err());
        let bad_model = AiSettings {
            model: "a b".into(),
            ..settings("openai")
        };
        assert!(bad_model.connection("k").is_err());
        assert!(AiSettings::default().validate().is_ok());
        // A provider from a newer version still loads; it just can't connect.
        assert!(settings("bedrock").validate().is_ok());
        assert!(
            serde_json::from_str::<AiSettings>(r#"{"provider":"x","future":1}"#)
                .unwrap()
                .connection("k")
                .is_err()
        );
        assert!(check_endpoint("https://llm.example/v1#prod", true).is_err());
        let tokens = |provider: &str, model: &str| {
            let settings = AiSettings {
                model: model.into(),
                ..settings(provider)
            };
            settings.connection("k").unwrap().reply_tokens()
        };
        assert_eq!(tokens("moonshot", "moonshot-v1-8k"), 2048);
        assert_eq!(tokens("moonshot", "moonshot-v1-128k"), REPLY_TOKENS);
        assert_eq!(tokens("zhipu", "glm-4-flash"), 4095);
        assert_eq!(tokens("zhipu", "glm-4.6"), REPLY_TOKENS);
        assert!(settings("ollama").local());
        assert!(!settings("openai").local());
        assert_eq!(
            visible("<think>{\"command\":\"x\"}</think>{\"command\":\"ls\"}"),
            "{\"command\":\"ls\"}"
        );
        assert_eq!(visible("<think>still thinking"), "");
        assert_eq!(visible("plain"), "plain");
        assert_eq!(
            visible("{\"command\":\"grep -r '</think>' logs\"}"),
            "{\"command\":\"grep -r '</think>' logs\"}"
        );
        assert_eq!(tokens("zhipu", "glm-4"), 4095);
        assert!(NoText(Some("length".into())).at_token_limit());
        assert!(!NoText(Some("content_filter".into())).at_token_limit());
        assert!(!NoText(None).at_token_limit());
        let refused = |status, reason: &str| Refused {
            status,
            summary: "x",
            reason: reason.into(),
        };
        assert!(refused(400, "max_tokens: 8192 > 4096, which is the maximum").about_tokens());
        assert!(refused(402, "requires more credits, or fewer max_tokens").about_tokens());
        assert!(!refused(401, "max_tokens").about_tokens());
        assert!(!refused(400, "invalid model").about_tokens());
        let tpm = refused(
            413,
            "Request too large on tokens per minute (TPM): Limit 6000, Requested 10700",
        );
        assert_eq!(tpm.fewer_tokens(8192), 8192 - 4700 - 256);
        assert_eq!(tpm.fewer_tokens(4000), 256);
        assert_eq!(
            refused(400, "max_tokens too large").fewer_tokens(8192),
            RETRY_TOKENS
        );
        assert_eq!(
            first_object(
                r#"{"command":"du -sh /var/log/*","explanation":"y"} To free space: {"command":"rm -rf /var/log/*"}"#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "du -sh /var/log/*"
        );
        let several = |reply: &str| first_object(reply, &["command"]).is_err();
        let command = |reply: &str| {
            first_object(reply, &["command"]).unwrap().unwrap()["command"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            command(
                r#"{"response":{"command":"df -h","explanation":"x"},"alternatives":[{"command":"du -sh /"},{"command":"ncdu"}]}"#
            ),
            "df -h"
        );
        assert_eq!(
            command(
                r#"Options: [{"command":"ss -tlnp"},{"command":"netstat -tlnp"}]
Answer: {"command":"ss -tlnp","explanation":"Lists listening ports"}"#
            ),
            "ss -tlnp"
        );
        assert!(several(
            r#"{"suggestion":{"command":"systemctl restart nginx"},"fallback":{"command":"reboot"}}"#
        ));
        assert!(several(
            r#"{"commands":[{"command":"apt install nginx"},{"command":"systemctl start nginx"}]}"#
        ));
        assert!(several(
            r#"```json
[{"command":"apt install nginx","explanation":"x"},{"command":"systemctl start nginx"}]
```"#
        ));
        assert_eq!(
            first_object(
                r#"{"result":[{"command":"df -h","explanation":"Shows disk usage"}]}"#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "df -h"
        );
        assert_eq!(
            first_object(
                r#"[ERROR] use {"command":"ls","explanation":"x"}"#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "ls"
        );
        assert_eq!(
            first_object(
                r#"{"response":{"command":"ls -la","explanation":"x"}}"#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "ls -la"
        );
        assert_eq!(
            refused(
                402,
                "This request requires more credits, or fewer max_tokens. You requested up to 8192 tokens, but can only afford 1500."
            )
            .fewer_tokens(8192),
            1500
        );
        assert_eq!(
            refused(413, "tokens per minute (TPM): Limit 12000, Requested 12400")
                .fewer_tokens(8192),
            RETRY_TOKENS
        );
        assert_eq!(
            first_object(r#"{"answer":"a","detail":{"answer":"inner"}}"#, &["answer"])
                .unwrap()
                .unwrap()["answer"],
            "a"
        );
        assert!(
            refused(
                413,
                "Request too large on tokens per minute (TPM): Limit 6000, Requested 8300"
            )
            .about_tokens()
        );
        assert_eq!(
            first_object(
                r#"Use find . -exec rm {} \; then {"command":"find /var -size +1G","explanation":"x"}"#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "find /var -size +1G"
        );
        assert!(
            refused(
                400,
                "This model's maximum context length is 8192 tokens. However, you requested 8250 tokens"
            )
            .about_tokens()
        );
        assert_eq!(
            first_object(
                r#"{"command":"ls","explanation":"x"} Replace {file} first."#,
                &["command"]
            )
            .unwrap()
            .unwrap()["command"],
            "ls"
        );
    }

    #[test]
    fn requests_follow_each_protocol() {
        let messages = [Message::user("hi")];
        let anthropic = settings("anthropic");
        let prepared = prepare(&anthropic.connection("sk").unwrap(), "sys", &messages, 100);
        assert_eq!(prepared.url, "https://api.anthropic.com/v1/messages");
        assert!(prepared.headers.contains(&("x-api-key", "sk".into())));
        assert!(
            prepared
                .headers
                .contains(&("anthropic-version", ANTHROPIC_VERSION.into()))
        );
        assert_eq!(prepared.body["system"], "sys");
        assert_eq!(prepared.body["messages"][0]["content"], "hi");
        assert_eq!(prepared.body["max_tokens"], 100);

        let openai = settings("openai");
        let prepared = prepare(&openai.connection("k").unwrap(), "sys", &messages, 100);
        assert_eq!(prepared.url, "https://api.openai.com/v1/chat/completions");
        assert_eq!(prepared.headers, [("authorization", "Bearer k".to_owned())]);
        assert_eq!(prepared.body["messages"][0]["role"], "system");
        assert_eq!(prepared.body["max_completion_tokens"], 100);
        let deepseek = settings("deepseek");
        let prepared = prepare(&deepseek.connection("k").unwrap(), "s", &messages, 7);
        assert_eq!(prepared.body["max_tokens"], 7);
        let ollama = settings("ollama");
        assert!(
            prepare(&ollama.connection("").unwrap(), "s", &messages, 7)
                .headers
                .is_empty()
        );
        let azure = AiSettings {
            endpoint: "https://r.openai.azure.com/openai/v1/".into(),
            model: "deploy".into(),
            ..settings("azure")
        };
        let prepared = prepare(&azure.connection("k").unwrap(), "s", &messages, 7);
        assert_eq!(
            prepared.url,
            "https://r.openai.azure.com/openai/v1/chat/completions"
        );
        assert_eq!(prepared.headers, [("api-key", "k".to_owned())]);

        let gemini = AiSettings {
            model: "models/gemini-x".into(),
            ..settings("gemini")
        };
        let prepared = prepare(&gemini.connection("g").unwrap(), "sys", &messages, 9);
        assert_eq!(
            prepared.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:generateContent"
        );
        assert_eq!(prepared.headers, [("x-goog-api-key", "g".to_owned())]);
        assert_eq!(
            prepared.body["systemInstruction"]["parts"][0]["text"],
            "sys"
        );
        assert_eq!(prepared.body["generationConfig"]["maxOutputTokens"], 9);
    }

    #[test]
    fn replies_are_read_from_each_protocol() {
        let anthropic = json!({"content": [{"type": "thinking", "thinking": "x"}, {"type": "text", "text": "a"}, {"type": "text", "text": "b"}]});
        assert_eq!(reply_text(Protocol::Anthropic, &anthropic).unwrap(), "ab");
        let openai = json!({"choices": [{"message": {"content": "ok"}}]});
        assert_eq!(reply_text(Protocol::OpenAi, &openai).unwrap(), "ok");
        let gemini = json!({"candidates": [{"content": {"parts": [{"text": "plan", "thought": true}, {"text": "yes"}]}}]});
        assert_eq!(reply_text(Protocol::Gemini, &gemini).unwrap(), "yes");
        let blocked = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        assert!(
            reply_text(Protocol::Gemini, &blocked)
                .unwrap_err()
                .to_string()
                .contains("SAFETY")
        );
    }

    #[test]
    fn errors_name_the_cause() {
        let error = status_error(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        );
        assert_eq!(
            error.to_string(),
            "The provider rejected the API key (HTTP 401): invalid x-api-key"
        );
        assert!(
            status_error(429, "")
                .to_string()
                .starts_with("The provider is rate limiting")
        );
        assert_eq!(error_message(r#"{"message":"bad"}"#), "bad");
        assert_eq!(error_message("plain\ntext"), "plaintext");
        assert!(error_message(&"x".repeat(500)).ends_with('…'));
    }

    #[test]
    fn generated_commands_are_parsed_and_checked() {
        let reply =
            "```json\n{\"command\": \"df -h /\", \"explanation\": \"Shows free space.\"}\n```";
        assert_eq!(
            parse_command(reply).unwrap(),
            GeneratedCommand {
                command: "df -h /".into(),
                explanation: "Shows free space.".into()
            }
        );
        let refused = r#"{"command": "", "explanation": "That would delete every file."}"#;
        assert_eq!(
            parse_command(refused).unwrap_err().to_string(),
            "That would delete every file."
        );
        assert!(parse_command("no json here").is_err());
        assert!(parse_command(r#"{"command": "a\u0000b"}"#).is_err());
        assert!(
            command_prompt(&CommandRequest {
                request: "x".into(),
                system: "Linux".into(),
                shell: "bash".into(),
                language: "English".into(),
            })
            .contains("runs on Linux in bash")
        );
    }

    #[test]
    fn model_lists_are_read_and_sorted() {
        let openai = json!({"data": [{"id": "b"}, {"id": "a"}, {"id": "a"}]});
        assert_eq!(model_ids(Protocol::OpenAi, &openai), ["a", "b"]);
        let gemini = json!({"models": [
            {"name": "models/gemini-x", "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/embed", "supportedGenerationMethods": ["embedContent"]}
        ]});
        assert_eq!(model_ids(Protocol::Gemini, &gemini), ["gemini-x"]);
    }

    #[test]
    fn clipping_keeps_whole_characters() {
        assert_eq!(clip("héllo", 2), "h");
        assert_eq!(clip("abc", 10), "abc");
    }
}
