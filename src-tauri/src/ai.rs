//! AI features through the Claude Messages API (raw HTTP, API key auth),
//! DeepSeek, the local Claude Code CLI, or a local model through Ollama.

use crate::settings::tr;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use tokio::sync::Notify;

const API_URL: &str = "https://api.anthropic.com/v1/messages";
const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// Largest diff sent to the model; above this the diff is cut and the user is
/// told so in the result.
pub const MAX_DIFF_CHARS: usize = 600_000;

const DEEPSEEK_URL: &str = "https://api.deepseek.com/chat/completions";

/// Smaller diff limit for DeepSeek (smaller context window than Claude).
pub const DEEPSEEK_MAX_DIFF_CHARS: usize = 300_000;

pub struct AiRequest<'a> {
    /// "anthropic" | "deepseek" | "claude-cli" | "ollama"
    pub provider: &'a str,
    /// API key; for "claude-cli" the CLI path from Settings (empty = find it)
    pub api_key: &'a str,
    pub model: &'a str,
    pub system: String,
    pub user: String,
    pub effort: &'a str,
    pub max_tokens: u32,
}

/// Models that accept the `output_config.effort` parameter.
fn supports_effort(model: &str) -> bool {
    !(model.starts_with("claude-haiku-4") || model.contains("sonnet-4-5") || model.contains("3-"))
}

/// Models that accept server-side `fallbacks: "default"`.
fn supports_fallback(model: &str) -> bool {
    matches!(model, "claude-opus-5-5" | "claude-opus-5" | "claude-fable-5-1" | "claude-sonnet-5-5")
}

/// Raised by `cancel`: every request started before it gives up.
static CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
static CANCEL: LazyLock<Notify> = LazyLock::new(Notify::new);

/// The current cancel generation; a request that started under an older one was stopped.
pub fn cancel_gen() -> u64 {
    CANCEL_GEN.load(Ordering::SeqCst)
}

/// Stops the running AI requests (the Stop button): the HTTP request is
/// dropped (Ollama then stops generating), the Claude CLI process is killed.
pub fn cancel() {
    CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
    CANCEL.notify_waiters();
}

pub fn cancelled_msg() -> String {
    tr("Leállítva.", "Stopped.")
}

/// Runs `f` until it ends or `cancel` is called; `gen` is `cancel_gen()` taken before `f` was made.
async fn cancellable<T>(gen: u64, f: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    let stopped = CANCEL.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();
    if cancel_gen() != gen {
        return Err(cancelled_msg());
    }
    tokio::select! {
        r = f => r,
        _ = stopped => Err(cancelled_msg()),
    }
}

/// One AI request; `cancel` stops it.
pub async fn complete(req: AiRequest<'_>) -> Result<String, String> {
    let gen = cancel_gen();
    cancellable(gen, complete_inner(req, gen)).await
}

async fn complete_inner(req: AiRequest<'_>, gen: u64) -> Result<String, String> {
    if req.provider == "ollama" {
        // api_key carries the server address (Settings::ai_key)
        return crate::ollama::complete(req.api_key, req.model, &req.system, &req.user).await;
    }
    if req.provider == "deepseek" {
        return complete_deepseek(req).await;
    }
    if req.provider == "claude-cli" {
        let (path, model, system, user) = (req.api_key.to_string(), req.model.to_string(), req.system, req.user);
        let effort = supports_effort(&model).then(|| req.effort.to_string());
        return tauri::async_runtime::spawn_blocking(move || crate::claude_cli::complete(&path, &model, effort.as_deref(), &system, &user, gen))
            .await
            .map_err(|e| e.to_string())?;
    }
    if req.api_key.trim().is_empty() {
        return Err(tr("Nincs megadva Anthropic API kulcs (Beállítások → AI).", "No Anthropic API key is set (Settings → AI)."));
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "system": req.system,
        "messages": [{ "role": "user", "content": req.user }],
    });
    if supports_effort(req.model) {
        body["output_config"] = json!({ "effort": req.effort });
    }
    let fallback = supports_fallback(req.model);
    if fallback {
        body["fallbacks"] = json!("default");
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let mut http = client
        .post(API_URL)
        .header("x-api-key", req.api_key.trim())
        .header("anthropic-version", API_VERSION)
        .header("content-type", "application/json");
    if fallback {
        http = http.header("anthropic-beta", FALLBACK_BETA);
    }
    let resp = http.json(&body).send().await.map_err(|e| format!("{}: {e}", tr("Hálózati hiba", "Network error")))?;
    let status = resp.status();
    let v: Value = resp.json().await.map_err(|e| format!("{}: {e}", tr("Hibás válasz", "Invalid response")))?;
    if !status.is_success() {
        let unknown = tr("ismeretlen hiba", "unknown error");
        let msg = v["error"]["message"].as_str().unwrap_or(&unknown);
        let kind = v["error"]["type"].as_str().unwrap_or("");
        return Err(match status.as_u16() {
            401 => format!("{} ({msg})", tr("Érvénytelen API kulcs", "Invalid API key")),
            429 => format!("{} ({msg})", tr("Túl sok kérés / kvóta elfogyott, próbáld később", "Too many requests / quota exceeded, try again later")),
            529 => format!("{} ({msg})", tr("Az API túlterhelt, próbáld később", "The API is overloaded, try again later")),
            c => format!("{} {c} {kind}: {msg}", tr("API hiba", "API error")),
        });
    }
    crate::usage::record_anthropic(req.model, &v);
    if v["stop_reason"].as_str() == Some("refusal") {
        let expl = v["stop_details"]["explanation"].as_str().unwrap_or("");
        return Err(format!("{} {expl}", tr("A modell elutasította a kérést.", "The model declined the request.")));
    }
    let text: String = v["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Err(tr("Üres válasz érkezett a modelltől.", "The model returned an empty response."));
    }
    let mut text = text.trim().to_string();
    if v["stop_reason"].as_str() == Some("max_tokens") {
        text.push_str(&tr("\n\n_(A válasz a maximális hossznál megszakadt.)_", "\n\n_(The answer was cut at the maximum length.)_"));
    }
    Ok(text)
}

/// DeepSeek: OpenAI-compatible chat completions API, Bearer key.
async fn complete_deepseek(req: AiRequest<'_>) -> Result<String, String> {
    if req.api_key.trim().is_empty() {
        return Err(tr("Nincs megadva DeepSeek API kulcs (Beállítások → AI).", "No DeepSeek API key is set (Settings → AI)."));
    }
    // max_tokens is left to the server default: the per-model limits are not published.
    let body = json!({
        "model": req.model,
        "messages": [
            { "role": "system", "content": req.system },
            { "role": "user", "content": req.user },
        ],
        "stream": false,
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(DEEPSEEK_URL)
        .bearer_auth(req.api_key.trim())
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("{}: {e}", tr("Hálózati hiba", "Network error")))?;
    let status = resp.status();
    let raw = resp.text().await.map_err(|e| format!("{}: {e}", tr("Hibás válasz", "Invalid response")))?;
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = v["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| raw.chars().take(300).collect());
        return Err(match status.as_u16() {
            401 => format!("{} ({msg})", tr("Érvénytelen DeepSeek API kulcs", "Invalid DeepSeek API key")),
            402 => format!("{} ({msg})", tr("Elfogyott a DeepSeek egyenleg", "DeepSeek balance is insufficient")),
            429 => format!("{} ({msg})", tr("Túl sok kérés, próbáld később", "Too many requests, try again later")),
            500 | 503 => format!("{} ({msg})", tr("A DeepSeek szerver túlterhelt vagy hibás, próbáld később", "The DeepSeek server is busy or failing, try again later")),
            c => format!("DeepSeek {} {c}: {msg}", tr("hiba", "error")),
        });
    }
    crate::usage::record_deepseek(req.model, &v);
    let choice = &v["choices"][0];
    let text = choice["message"]["content"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err(tr("Üres válasz érkezett a modelltől.", "The model returned an empty response."));
    }
    let mut text = text;
    if choice["finish_reason"].as_str() == Some("length") {
        text.push_str(&tr("\n\n_(A válasz a maximális hossznál megszakadt.)_", "\n\n_(The answer was cut at the maximum length.)_"));
    }
    Ok(text)
}

pub fn cut_diff(diff: &str, provider: &str) -> (String, bool) {
    let max = match provider {
        "deepseek" => DEEPSEEK_MAX_DIFF_CHARS,
        "ollama" => crate::ollama::max_input_chars(),
        _ => MAX_DIFF_CHARS,
    };
    if diff.len() <= max {
        return (diff.to_string(), false);
    }
    let mut end = max;
    while !diff.is_char_boundary(end) {
        end -= 1;
    }
    (diff[..end].to_string(), true)
}

fn lang_name(lang: &str) -> &'static str {
    if lang == "en" { "English" } else { "Hungarian" }
}

pub fn explain_system(lang: &str) -> String {
    format!(
        "You are a senior engineer inside DiffStar, a file comparison tool. The user compares two versions of a file \
         (LEFT = the `---` side, RIGHT = the `+++` side) and gives you their unified diff.\n\
         Answer in {lang}, formatted as Markdown (headings, bullet lists, `code`).\n\
         Default structure when no specific question is asked:\n\
         ## Összefoglaló / Summary — in a few sentences, how the right side differs from the left.\n\
         ## Eltérések / Differences — grouped by meaning (not line by line), with line references where useful.\n\
         ## Figyelmet érdemel / Worth a look — behaviour changes, possible bugs, risky or suspicious edits; say clearly if you found none.\n\
         ## Tanács / Advice — which side (or which parts of each side) to keep and how to merge them, as concrete steps \
         (for example: copy the block at left line 42 to the right); if one side is clearly better, say so and why.\n\
         Use the heading language that matches {lang}. If the file is not code (config, data, prose), adapt the analysis to its kind. \
         Be specific and concise; do not repeat the diff back. When the user asks a follow-up question, answer that question directly.",
        lang = lang_name(lang)
    )
}

pub fn folder_system(lang: &str) -> String {
    format!(
        "You are a senior engineer inside DiffStar, a folder comparison tool. The user gives you the result of comparing two folders \
         (LEFT and RIGHT): files only on one side and files that differ, with sizes and modification times, and diffs of some changed text files.\n\
         Answer in {lang}, formatted as Markdown.\n\
         Default structure: ## Összefoglaló / Summary (what kind of difference this is: newer version, partial copy, diverged edits…); \
         ## Fontos eltérések / Important differences (grouped by meaning); \
         ## Tanács / Advice — which direction to synchronise (left→right, right→left, or file by file), which files need a careful \
         manual merge, and what to check before overwriting.\n\
         Use the heading language that matches {lang}. Be concrete and concise. When the user asks a follow-up question, answer it directly.",
        lang = lang_name(lang)
    )
}
