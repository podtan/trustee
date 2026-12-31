//! Axum route handlers for the Trustee API.

use std::sync::Arc;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, StatusCode},
    response::{IntoResponse, Json, Response},
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::state::SessionError;
use crate::ServerState;

/// Attach a `Set-Cookie` header to a response if the cookie value is present.
fn with_rolling_cookie(mut response: Response, cookie: Option<String>) -> Response {
    if let Some(cookie_str) = cookie {
        if let Ok(value) = cookie_str.parse() {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
    }
    response
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SessionResponse {
    pub workflow_state: String,
    pub output_lines: Vec<String>,
    pub todo_lines: Vec<String>,
    pub mcp_servers: Vec<McpServerJson>,
    pub context_tokens: usize,
    pub input: String,
    pub resume_info_present: bool,
    pub session_name: Option<String>,
    pub project_name: Option<String>,
    pub session_id: Option<String>,
    /// abk 0.21.4: live compaction status — `in_progress` while a
    /// summarization run is in flight (the /compact command never enters the
    /// transcript — it is intercepted before becoming a task message), plus
    /// the durable `last` trace. Additive field: old consoles ignore it;
    /// new consoles render a "compacting…" banner that survives a refresh
    /// (the tombstone-disclosure pattern, pairing-safe both directions).
    pub compaction: abk::resume::CompactionStatus,
    /// RULING K / ADD569-570 (the async arm contract §2): the first turn's
    /// engine-set state on the snapshot (same wire as the live listing);
    /// absent when no async arm ever recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_turn_reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct McpServerJson {
    pub name: String,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommandRequest {
    pub command: String,
    pub session_id: Option<String>,
    /// Optional agent identity content. If provided and the session has no
    /// identity yet, it is set before executing the command.
    #[serde(default)]
    pub identity: Option<String>,
    /// Optional model override — any resolvable catalog string (fffe9141
    /// F1): a `[llm.providers.*]` KEY, a named-provider `model`/`models`
    /// value, or the active provider's model/models list. Validated at the
    /// HTTP boundary (unknown → 422 with the valid options); empty/omitted
    /// → the config default. Source values from `GET /api/v1/models`.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional multimodal attachments for this command (base64, in
    /// memory — the client encodes; the server never touches the filesystem
    /// for these). Images render as image parts; text/markdown files are
    /// inlined as fenced synthetic text. Validated by
    /// [`validate_attachments`] before execution.
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
    /// RULING K / ADD569-570 (the async arm contract §1): `"async"` opts the
    /// request into the 202 path — ACCEPTED after the cheap validations,
    /// BEFORE the prep (mint / semaphore / loader / spawn), with the first
    /// turn's fate published as `first_turn` on the listing. Any other value
    /// or absent = the sync default (byte-unchanged; an engine without the
    /// contract ignores the field and answers 200 — the compat fallback).
    #[serde(default)]
    pub mode: Option<String>,
}

/// One attachment on a [`CommandRequest`] (multimodal input).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AttachmentInput {
    /// MIME type. Accepted: image/jpeg, image/png, image/gif, image/webp
    /// (rendered as image parts) and text/plain, text/markdown,
    /// text/x-markdown (inlined as fenced synthetic text).
    pub mime: String,
    /// Base64-encoded file bytes. A `data:{mime};base64,` prefix is
    /// tolerated and stripped.
    pub data: String,
    /// Original file name, when the client knows it (display + fence info).
    #[serde(default)]
    pub filename: Option<String>,
}

/// Attachment limits (v1): bounded so a single request cannot balloon.
pub const MAX_ATTACHMENTS: usize = 4;
/// Maximum decoded size per image.
pub const MAX_IMAGE_BYTES: usize = 6 * 1024 * 1024; // 6 MiB
/// Maximum decoded size per text/markdown file. Text rides the prompt
/// itself, so it is bounded far tighter than images (token cost).
pub const MAX_TEXT_BYTES: usize = 256 * 1024; // 256 KiB
/// Body-limit applied to the command routes (base64 inflates by 4/3).
pub const ATTACH_BODY_LIMIT: usize = 40 * 1024 * 1024; // 40 MiB

/// Accepted image MIME types (mirrors abk's file-extension whitelist).
pub const ALLOWED_IMAGE_MIMES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Accepted text MIME types. `text/x-markdown` is accepted and normalized
/// to `text/markdown`.
pub const ALLOWED_TEXT_MIMES: [&str; 3] = ["text/plain", "text/markdown", "text/x-markdown"];

/// Validated attachment set: image sidecars (umf wire form) plus decoded
/// text files (inlined into the task text by the session layer).
#[derive(Debug, Default)]
pub struct ValidatedAttachments {
    pub images: Vec<umf::chatml::ImageAttachment>,
    pub text_files: Vec<trustee_core::session::TextFileAttachment>,
}

/// Decode and clean the base64 payload of one attachment.
///
/// Tolerates a data-URL prefix and whitespace the client may have inserted
/// when chunking long base64 strings.
fn decode_attachment_base64(
    idx: usize,
    name: &str,
    input: &AttachmentInput,
) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let raw = input
        .data
        .trim()
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .map(|(_, b64)| b64)
        .unwrap_or_else(|| input.data.trim());
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|e| format!("Attachment {} ({}): invalid base64: {}", idx + 1, name, e))
}

/// Validate request attachments and split them into image sidecars and
/// decoded text files.
///
/// Fails closed with a descriptive message on: too many attachments
/// (across BOTH families), unsupported MIME, undecodable base64, an image
/// over [`MAX_IMAGE_BYTES`], a text file over [`MAX_TEXT_BYTES`], or text
/// that is not valid UTF-8.
pub fn validate_attachments(inputs: &[AttachmentInput]) -> Result<ValidatedAttachments, String> {
    if inputs.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "Too many attachments: {} (max {})",
            inputs.len(),
            MAX_ATTACHMENTS
        ));
    }

    let mut out = ValidatedAttachments::default();
    for (idx, input) in inputs.iter().enumerate() {
        let name = input.filename.as_deref().unwrap_or("unnamed");
        let mime = input.mime.trim().to_ascii_lowercase();
        let decoded = decode_attachment_base64(idx, name, input)?;

        if ALLOWED_IMAGE_MIMES.contains(&mime.as_str()) {
            if decoded.len() > MAX_IMAGE_BYTES {
                return Err(format!(
                    "Attachment {} ({}): {} MiB decoded exceeds the {} MiB limit",
                    idx + 1,
                    name,
                    decoded.len() / (1024 * 1024),
                    MAX_IMAGE_BYTES / (1024 * 1024)
                ));
            }
            use base64::Engine as _;
            let cleaned_b64 = base64::engine::general_purpose::STANDARD.encode(&decoded);
            let display_name = if name.is_empty() {
                format!(
                    "attachment-{}.{}",
                    idx + 1,
                    mime.trim_start_matches("image/")
                )
            } else {
                name.to_string()
            };
            out.images.push(
                umf::chatml::ImageAttachment::new(mime.clone(), cleaned_b64)
                    .with_filename(display_name),
            );
        } else if ALLOWED_TEXT_MIMES.contains(&mime.as_str()) {
            // text/x-markdown is an alias — normalize for the wire/header.
            let mime = if mime == "text/x-markdown" {
                "text/markdown".to_string()
            } else {
                mime
            };
            if decoded.len() > MAX_TEXT_BYTES {
                return Err(format!(
                    "Attachment {} ({}): {} KiB of text exceeds the {} KiB limit",
                    idx + 1,
                    name,
                    decoded.len() / 1024,
                    MAX_TEXT_BYTES / 1024
                ));
            }
            let content = String::from_utf8(decoded).map_err(|_| {
                format!(
                    "Attachment {} ({}): not valid UTF-8 — text attachments must decode to UTF-8 (is this a binary file?)",
                    idx + 1,
                    name
                )
            })?;
            let filename = if name.is_empty() {
                format!(
                    "attachment-{}.{}",
                    idx + 1,
                    if mime == "text/markdown" { "md" } else { "txt" }
                )
            } else {
                name.to_string()
            };
            out.text_files
                .push(trustee_core::session::TextFileAttachment {
                    mime,
                    filename,
                    content,
                });
        } else {
            return Err(format!(
                "Attachment {} ({}): unsupported type '{}' — expected one of {} (images) or {} (text/markdown files)",
                idx + 1,
                name,
                input.mime,
                ALLOWED_IMAGE_MIMES.join(", "),
                ["text/plain", "text/markdown"].join(", ")
            ));
        }
    }
    Ok(out)
}

#[derive(Debug, Default, Serialize)]
pub struct CommandResponse {
    pub accepted: bool,
    /// The async arm contract (RULING K §1): on the 202 path the accepted
    /// session's live registry key — the client's handle for the R4 read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The async arm contract (RULING K §1): the accepted first turn's state
    /// at ack time — always `"pending"` (the ack is NEVER the signal; the
    /// listing carries the engine-set state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_turn: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

// ---------------------------------------------------------------------------
// Session discovery DTOs (checkpoint-based, legacy)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SessionListResponse {
    pub sessions: Vec<trustee_core::sessions::SessionSummary>,
}

#[derive(Debug, Serialize)]
pub struct SessionDetailResponse {
    pub session: trustee_core::sessions::SessionSummary,
    pub checkpoints: Vec<trustee_core::sessions::CheckpointSummary>,
}

#[derive(Debug, Serialize)]
pub struct ResumeResponse {
    pub accepted: bool,
    pub session_id: String,
    pub checkpoint_id: String,
    pub iteration: u32,
    /// 7df3cae2: present when the resumed chain carries a destroy tombstone —
    /// the explicit resume is honored, but the destruction is DISCLOSED
    /// (tombstoned-but-non-empty loudly), never swallowed.
    pub tombstoned_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResumeRequestBody {
    pub checkpoint_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SessionHistoryResponse {
    pub session_id: String,
    pub checkpoint_id: String,
    pub task_description: String,
    pub iteration: u32,
    pub total_messages: usize,
    pub messages: Vec<trustee_core::sessions::HistoryMessage>,
    /// 7df3cae2: destroy-tombstone stamp when the chain was explicitly
    /// destroyed while its transcript stays preserved on disk — the console
    /// renders the disclosure instead of a silent, unexplained legacy view.
    pub tombstoned_at: Option<String>,
}

// ---------------------------------------------------------------------------
// MSU new-session DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub resume_from: Option<String>,
    /// Optional agent identity content prepended to the system prompt.
    #[serde(default)]
    pub identity: Option<String>,
    /// Optional model override — name of a provider from `[llm.providers.{name}]`.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    pub accepted: bool,
}

// ---------------------------------------------------------------------------
// Naming DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SetNameRequest {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct NewSessionRequest {
    pub session_name: Option<String>,
    /// Optional agent identity content prepended to the system prompt.
    #[serde(default)]
    pub identity: Option<String>,
    /// Optional model override — name of a provider from `[llm.providers.{name}]`.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SetNameResponse {
    pub accepted: bool,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct NewSessionResponse {
    pub accepted: bool,
}

// ---------------------------------------------------------------------------
// Models DTOs
// ---------------------------------------------------------------------------

/// One selectable model entry.
#[derive(Debug, Serialize)]
pub struct ModelInfo {
    /// The literal model string sent to the LLM API (e.g. "GLM-5.2").
    /// This is what the client sends back in the `model` field.
    pub model: String,
}

/// One provider (endpoint) with its selectable models.
#[derive(Debug, Serialize)]
pub struct ProviderInfo {
    /// Display label (e.g. "glm-zai").
    pub name: Option<String>,
    /// Base URL (not a secret). Useful for UI tooltips.
    pub base_url: Option<String>,
    /// Default model for this endpoint.
    pub default_model: Option<String>,
    /// All selectable models (single-element if `models` was absent).
    pub models: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ModelsResponse {
    /// The active provider (from `[llm.provider]`). Always present.
    pub provider: ProviderInfo,
    /// Alternative providers (from `[llm.providers.*]`).
    pub providers: Vec<ProviderInfo>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Model-override validation (fffe9141 F1/F3)
// ---------------------------------------------------------------------------

/// The resolvable model catalog for a user — the strings a request `model`
/// override may carry (fffe9141 F1). Built from the RESOLVED per-user config
/// (shared + overlay — the same resolution `GET /api/v1/models` uses), so
/// materialized overlays are honored. Contents: `[llm.providers.*]` KEYS
/// (inject_model Case 1) + every `model`/`models` value across
/// `[llm.provider]` AND `[llm.providers.*]` (Case 2) — a value only in the
/// active provider's `models` list resolves via Case 3 and stays valid.
///
/// The materialized selector string (`[llm] model = "model@provider"`) is
/// deliberately EXCLUDED: the bare key is inert (abk's `LlmConfig` has no
/// model field and no deny_unknown_fields — the key is silently ignored), so
/// a verbatim Case-3 stamp would 1211 at the provider. Rejecting it here
/// with the valid options is the honest boundary.
fn model_catalog(resolved_config_toml: &str) -> Vec<String> {
    fn push(catalog: &mut Vec<String>, m: Option<String>) {
        if let Some(m) = m {
            let m = m.trim().to_string();
            if !m.is_empty() && !catalog.contains(&m) {
                catalog.push(m);
            }
        }
    }
    fn push_models(catalog: &mut Vec<String>, v: &toml::Value) {
        if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
            for m in arr {
                push(catalog, m.as_str().map(|s| s.to_string()));
            }
        }
    }

    let mut catalog: Vec<String> = Vec::new();
    let Ok(v) = resolved_config_toml.parse::<toml::Value>() else {
        return catalog;
    };
    let Some(llm) = v.get("llm").and_then(|l| l.as_table()) else {
        return catalog;
    };
    // [llm.provider] — the active provider: its model + models list.
    if let Some(p) = llm.get("provider") {
        push(
            &mut catalog,
            p.get("model").and_then(|m| m.as_str()).map(|s| s.to_string()),
        );
        push_models(&mut catalog, p);
    }
    // [llm.providers.*] — keys (Case 1) + model/models values (Case 2).
    if let Some(ps) = llm.get("providers").and_then(|p| p.as_table()) {
        for (key, pv) in ps {
            push(&mut catalog, Some(key.clone()));
            push(
                &mut catalog,
                pv.get("model").and_then(|m| m.as_str()).map(|s| s.to_string()),
            );
            push_models(&mut catalog, pv);
        }
    }
    catalog
}

/// fffe9141 F1: validate a request `model` override at the HTTP boundary —
/// before it reaches `Session.model`. Unknown → `Err(catalog)` → 422 with
/// the valid options. Empty/whitespace → `Ok("")` (explicitly filtered
/// downstream — the config default applies). No resolvable config or empty
/// catalog → `Ok(trimmed)` (nothing to validate against; `inject_model`
/// semantics unchanged for local/CLI trusted paths — only the HTTP boundary
/// enforces). The returned string is the TRIMMED model (fffe9141 F4).
fn validate_model_override(resolved: Option<&str>, model: &str) -> Result<String, Vec<String>> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let Some(config) = resolved else {
        return Ok(trimmed.to_string());
    };
    let catalog = model_catalog(config);
    if catalog.is_empty() {
        return Ok(trimmed.to_string());
    }
    if catalog.iter().any(|m| m == trimmed) {
        return Ok(trimmed.to_string());
    }
    Err(catalog)
}

/// fffe9141 F3: the model the first command WOULD use — request override →
/// resolved `[llm.provider].model` → `OPENAI_DEFAULT_MODEL` env. `None` =
/// nothing configured → the command fails early with the honest message
/// (never a provider round-trip; abk 0.22.8's F5 wire error names the same
/// keys).
fn resolved_command_model(resolved: Option<&str>, request_model: Option<&str>) -> Option<String> {
    if let Some(m) = request_model.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m.to_string());
    }
    if let Some(config) = resolved {
        if let Ok(v) = config.parse::<toml::Value>() {
            if let Some(m) = v
                .get("llm")
                .and_then(|l| l.get("provider"))
                .and_then(|p| p.get("model"))
                .and_then(|m| m.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_string());
            }
        }
    }
    std::env::var("OPENAI_DEFAULT_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Build a SessionResponse from a locked session.
/// 7df3cae2 (tombstone-shadow class): a destroy-tombstoned chain must answer
/// LOUDLY and specifically — never the generic lying "Session not found".
/// The chain EXISTS (destroyed by explicit user terminate) while its
/// checkpoints sit intact on disk; the auto-restore refusal is by design,
/// but the refusal must name itself. Falls back to the generic 404 only when
/// no tombstone exists (genuinely unknown id).
fn loud_tombstoned_chain_error(
    state: &ServerState,
    user_key: &str,
    session_id: &str,
    status: StatusCode,
    verb: &str,
) -> (StatusCode, String) {
    match state.chain_tombstone_stamp(user_key, session_id) {
        Some(stamp) => (
            status,
            format!(
                "chain {session_id} was DESTROYED {stamp} — {verb} refused (destroyed chains never auto-resurrect); transcript preserved on disk: GET /sessions/{session_id}/history reads it, POST /sessions/{session_id}/resume restores it explicitly"
            ),
        ),
        None => (StatusCode::NOT_FOUND, "Session not found".to_string()),
    }
}

fn session_to_response(session: &trustee_core::session::Session) -> SessionResponse {
    let workflow_state = match session.workflow_state {
        trustee_core::types::WorkflowState::Idle => "Idle",
        trustee_core::types::WorkflowState::Running => "Running",
        trustee_core::types::WorkflowState::Cancelling => "Cancelling",
    };

    let mcp_servers = session
        .mcp_servers
        .iter()
        .map(|s| McpServerJson {
            name: s.name.clone(),
            connected: s.status == trustee_core::types::McpServerStatus::Connected,
            tool_count: s.tool_count,
            error: s.error.clone(),
        })
        .collect();

    SessionResponse {
        workflow_state: workflow_state.to_string(),
        output_lines: session.output_lines.clone(),
        todo_lines: session.todo_lines.clone(),
        mcp_servers,
        context_tokens: session.current_context_tokens,
        input: session.input.clone(),
        resume_info_present: session.resume_info.is_some(),
        session_name: session.session_name.clone(),
        project_name: session.project_name.clone(),
        session_id: session.session_id.clone(),
        // std Mutex, never held across an await — the session lock is already
        // held by the caller, so this is a short nested critical section.
        compaction: session
            .compaction_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default(),
        first_turn: session.first_turn.as_ref().map(|ft| ft.as_str().to_string()),
        first_turn_reason: session
            .first_turn
            .as_ref()
            .and_then(|ft| ft.reason().map(str::to_string)),
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET /api/v1/health
pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        // The BIN's version when the bin injected it (set_bin_version) —
        // what `trustee --version` prints. Consumers (torpi THQ registry,
        // agent console menu) display this as THE trustee version.
        version: crate::bin_version().to_string(),
    })
}

/// GET /api/v1/models — list available LLM providers and their models.
///
/// Resolves the per-user config (shared + overlay + ${VAR} substitution),
/// then extracts `[llm.provider]` (active) and `[llm.providers.*]`
/// (alternatives). For each provider, returns its display name, base_url
/// (not a secret), and full `models` list. API keys are NEVER returned.
pub async fn list_models(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::LIST_MODELS)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let empty = || ModelsResponse {
        provider: ProviderInfo {
            name: None,
            base_url: None,
            default_model: None,
            models: vec![],
        },
        providers: vec![],
    };

    let Some(config_toml) = state.resolve_user_config(&user_key) else {
        return Ok(with_rolling_cookie(Json(empty()).into_response(), cookie));
    };

    let Ok(table) = config_toml.parse::<toml::Value>() else {
        return Ok(with_rolling_cookie(Json(empty()).into_response(), cookie));
    };

    let get_str = |v: &toml::Value, k: &str| -> Option<String> {
        v.get(k).and_then(|m| m.as_str()).map(|s| s.to_string())
    };
    let get_models = |v: &toml::Value| -> Vec<String> {
        v.get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let to_info = |v: &toml::Value| -> ProviderInfo {
        let default_model = get_str(v, "model");
        let mut models = get_models(v);
        // Fallback: single-element list from `model` when `models` absent.
        if models.is_empty() {
            if let Some(ref m) = default_model {
                models = vec![m.clone()];
            }
        }
        ProviderInfo {
            name: get_str(v, "name"),
            base_url: get_str(v, "base_url"),
            default_model,
            models,
        }
    };

    let provider = table
        .get("llm")
        .and_then(|l| l.get("provider"))
        .map(|p| to_info(p))
        .unwrap_or(ProviderInfo {
            name: None,
            base_url: None,
            default_model: None,
            models: vec![],
        });

    let providers = table
        .get("llm")
        .and_then(|l| l.get("providers"))
        .and_then(|p| p.as_table())
        .map(|ps| ps.iter().map(|(_, v)| to_info(v)).collect::<Vec<_>>())
        .unwrap_or_default();

    let resp = Json(ModelsResponse {
        provider,
        providers,
    });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

async fn handle_ws(
    socket: WebSocket,
    session_arc: std::sync::Arc<tokio::sync::Mutex<trustee_core::session::Session>>,
    ws_tx: broadcast::Sender<String>,
    route_session_id: String,
) {
    use futures::{SinkExt, StreamExt};
    let (mut sender, mut receiver) = socket.split();
    let mut ws_rx = ws_tx.subscribe();

    // Send current session state as the first message
    {
        let session = session_arc.lock().await;
        let mut snapshot = session_to_response(&session);
        // The snapshot's session_id = the HANDLE the client connected to (the
        // route's {id}) — NOT the session's internal chain-identity field.
        // For a resumed session that field holds the SOURCE chain id (the
        // continue-the-source semantics); the web frontend's snapshot
        // adoption would otherwise flip its command target from the handle
        // back to the source — the next command then runs on the source and
        // its events broadcast on the source's WS while the client listens on
        // the handle's: the first interaction after a resume renders nothing
        // until a manual refresh. The client attached to {id}; the snapshot
        // echoes {id}.
        snapshot.session_id = Some(route_session_id);
        if let Ok(json) = serde_json::to_string(&snapshot) {
            let _ = sender.send(Message::Text(json.into())).await;
        }
    }

    loop {
        tokio::select! {
            msg = ws_rx.recv() => {
                match msg {
                    Ok(text) => {
                        if sender.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        let warn = serde_json::json!({"type":"Warning","message":format!("Lagged {} messages", n)});
                        let _ = sender.send(Message::Text(warn.to_string().into())).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Session discovery handlers (checkpoint-based — existing, migrated)
// ---------------------------------------------------------------------------

/// GET /api/v1/sessions — list all checkpoint sessions available for resume.
pub async fn list_sessions(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::LIST_SESSIONS)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (config_toml, home_dir) = {
        let (config, home) = state.get_user_config_and_home(&user_key);
        match config {
            Some(c) => (c, home),
            None => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Configuration not loaded".to_string(),
                ))
            }
        }
    };

    let sessions = trustee_core::sessions::list_all_sessions(&config_toml, home_dir.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let resp = Json(SessionListResponse { sessions });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// GET /api/v1/sessions/live — list only in-memory (active) MSU sessions.
pub async fn list_live_sessions(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::LIST_SESSIONS)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let items = state.list_sessions(&user_key).await;

    // CPO RULING ADD619 (2) — THE WIRE LEG (nghr 175bbe1d): the workflow
    // semaphore's capacity beside its free count, on the ONE surface the
    // reconciler already reads every cycle (the health JSON stays
    // `{status, version}`). A reader that finds no field paces NOTHING.
    let resp = Json(serde_json::json!({
        "sessions": items,
        "permits_max": state.workflow_permits_max,
        "permits_free": state.workflow_semaphore.available_permits(),
    }));
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// GET /api/v1/sessions/{id} — get checkpoint session detail.
pub async fn get_session_detail(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::VIEW_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (config_toml, home_dir) = {
        let (config, home) = state.get_user_config_and_home(&user_key);
        match config {
            Some(c) => (c, home),
            None => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Configuration not loaded".to_string(),
                ))
            }
        }
    };

    let detail =
        trustee_core::sessions::get_session_detail(&config_toml, &session_id, home_dir.as_deref())
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match detail {
        Some((session, checkpoints)) => {
            let resp = Json(SessionDetailResponse {
                session,
                checkpoints,
            });
            Ok(with_rolling_cookie(resp.into_response(), cookie))
        }
        None => Err((StatusCode::NOT_FOUND, "Session not found".to_string())),
    }
}

/// POST /api/v1/sessions/{id}/resume — resume from checkpoint.
///
/// Creates a NEW in-memory MSU session and loads the checkpoint data
/// from disk into it. Returns the NEW session ID (not the checkpoint
/// session ID) so the frontend can connect WS to the right session.
///
/// The resumed session CONTINUES the source chain (resume = view/continue
/// onto one logical conversation — NOT a fork; forking is the explicit
/// POST /api/v1/sessions/{id}/fork feature). The live-id → chain-id
/// mapping is recorded ON DISK (write_resume_pointer — the session
/// constants' `resumed_from`) so restore-by-held-id works after an engine
/// restart (Ravand 2026-10-27, owner feedback: fork-on-resume REVERTED).
pub async fn resume_session(
    State(state): State<ServerState>,
    Path(checkpoint_session_id): Path<String>,
    headers: axum::http::HeaderMap,
    _body: Option<Json<ResumeRequestBody>>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::RESUME_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    // 1. Get config + home_dir without creating a session (read-only)
    let (config_toml, home_dir) = {
        let (config, home) = state.get_user_config_and_home(&user_key);
        match config {
            Some(c) => (c, home),
            None => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Configuration not loaded".to_string(),
                ))
            }
        }
    };

    // 2. Load checkpoint data from disk
    let resume_info = trustee_core::sessions::create_resume_info(
        &config_toml,
        &checkpoint_session_id,
        home_dir.as_deref(),
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let resume_info = match resume_info {
        Some(info) => info,
        None => {
            return Err((
                StatusCode::NOT_FOUND,
                "Session or checkpoint not found".to_string(),
            ))
        }
    };

    let checkpoint_id = resume_info.checkpoint_id.clone();
    let iteration = resume_info.iteration;

    // 3. Create a NEW MSU session for this resume.
    // Name it from the checkpoint session's stored description (the LLM-generated
    // friendly title) so resumed sessions are recognizable in live-session lists.
    // Fall back to "Resumed: {sid}" when no description was ever persisted.
    let session_name = match trustee_core::sessions::get_session_detail(
        &config_toml,
        &checkpoint_session_id,
        home_dir.as_deref(),
    )
    .await
    {
        Ok(Some((summary, _))) => summary.description.filter(|d| !d.trim().is_empty()),
        _ => None,
    }
    .map(|d| format!("Resumed: {}", d))
    .unwrap_or_else(|| format!("Resumed: {}", checkpoint_session_id));

    // activate=false → REMOVED with the pointer (2026-10-27): resuming a
    // checkpoint never hijacks anything — there is no active-session pointer
    // anymore. Both consumers are session-scoped and re-point themselves from
    // this response's session_id (the THQ console and the Android app
    // post-4801f26).
    let new_sid = state
        .create_session(&user_key, Some(session_name), None)
        .await
        .map_err(|e| match e {
            crate::state::SessionError::MaxSessionsReached(n) => (
                StatusCode::TOO_MANY_REQUESTS,
                format!("Max {} sessions reached", n),
            ),
            crate::state::SessionError::NotFound(_) => {
                (StatusCode::NOT_FOUND, "Session not found".to_string())
            }
            crate::state::SessionError::NotIdle(_) => {
                (StatusCode::CONFLICT, "Session is busy".to_string())
            }
        })?;

    // 4. Record the resume handle's disk mapping (Ravand 2026-10-27, owner
    // feedback): the resumed session CONTINUES the source chain — its
    // checkpoints land under the SOURCE chain dir while its live id is a
    // fresh key. The mapping lives ON DISK (the session constants'
    // `resumed_from`) so restore-by-held-id works after an engine restart.
    // Fork-on-resume was REVERTED (resume = view/continue; fork = the
    // explicit /fork feature). Fail loud: without the pointer the resumed
    // session is un-restorable after a restart — the exact gap this closes.
    trustee_core::sessions::write_resume_pointer(
        &config_toml,
        &checkpoint_session_id,
        &new_sid,
        home_dir.as_deref(),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to record resume handle: {}", e),
        )
    })?;

    // 5. Load checkpoint data into the new session
    {
        let (session_arc, _ws_tx) = state.get_session(&user_key, &new_sid).await.ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to get new session".to_string(),
        ))?;

        let mut session = session_arc.lock().await;
        // resume_info points at the SOURCE chain — the workflow continues
        // the source conversation; the checkpoints accumulate under the
        // source chain dir (one logical conversation = one chain dir).
        session.resume_info = Some(resume_info);
        // session.session_id = the SOURCE chain id (the continue-the-source
        // semantics): the chain identity is the source's; the live registry
        // key (new_sid) is the handle, mapped on disk via the resume pointer.
        session.session_id = Some(checkpoint_session_id.clone());

        // Load conversation history into output_lines so the WS snapshot
        // includes them. Without this, the resumed session shows blank
        // until the user sends a new command.
        // nghr b29371e2 (display-layer consistency): assistant reasoning is
        // rendered with the \x01 marker so the web/console UIs classify it as
        // a collapsible reasoning section — the same rendering the LIVE path
        // produces (ReasoningDelta → \x01-prefixed line). The old load path
        // dropped reasoning entirely (and rendered any reasoning-derived
        // content as plain agent text) — the msg[156] leak class.
        if let Some(history) = trustee_core::sessions::load_session_history(
            &checkpoint_session_id,
            home_dir.as_deref(),
        )
        .await
        .ok()
        .flatten()
        {
            session.output_lines.clear();
            for msg in &history.messages {
                if msg.role == "user" {
                    session.output_lines.push(format!("> {}", msg.content));
                } else {
                    if let Some(ref reasoning) = msg.reasoning {
                        if !reasoning.trim().is_empty() {
                            session.output_lines.push(format!("\x01{}", reasoning));
                        }
                    }
                    if !msg.content.is_empty() {
                        session.output_lines.push(msg.content.clone());
                    }
                }
            }
        }
    }

    // 6. Broadcast resume event on the new session's WS
    let (_, ws_tx) = state.get_session(&user_key, &new_sid).await.ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to get session WS".to_string(),
    ))?;
    let msg = serde_json::json!({
        "type": "SessionResumed",
        "session_id": checkpoint_session_id,
        "checkpoint_id": checkpoint_id,
    });
    let _ = ws_tx.send(msg.to_string());

    let resp = Json(ResumeResponse {
        accepted: true,
        session_id: new_sid.clone(),
        checkpoint_id,
        iteration,
        // 7df3cae2: explicit resume of a destroyed chain is honored — the
        // user asked — but the destruction is disclosed on the wire.
        tombstoned_at: state.chain_tombstone_stamp(&user_key, &checkpoint_session_id),
    });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// POST /api/v1/sessions/{id}/fork — FORK a session chain (explicit feature,
/// owner order 2026-10-27: forking is a first-class action with its own
/// endpoint + UI icon — NEVER a side effect of resume).
///
/// Copies the source chain's checkpoints into a NEW chain dir under the new
/// session id (fork_session_chain) and creates a NEW live session continuing
/// from the fork's latest checkpoint. The fork is INDEPENDENT of the source:
/// its checkpoints accumulate under its own chain dir; the source stays
/// intact at its pre-fork state. Returns the NEW session ID (the handle —
/// which is also the fork's chain id, so restore-by-held-id works after an
/// engine restart with no pointer machinery).
pub async fn fork_session(
    State(state): State<ServerState>,
    Path(source_session_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::CREATE_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    // 1. Config + home without creating a session (read-only)
    let (config_toml, home_dir) = {
        let (config, home) = state.get_user_config_and_home(&user_key);
        match config {
            Some(c) => (c, home),
            None => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Configuration not loaded".to_string(),
                ))
            }
        }
    };

    // 2. The source must exist with checkpoints (the fork copies them).
    let source_info = trustee_core::sessions::create_resume_info(
        &config_toml,
        &source_session_id,
        home_dir.as_deref(),
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let source_info = source_info.ok_or((
        StatusCode::NOT_FOUND,
        "Session or checkpoint not found".to_string(),
    ))?;
    let checkpoint_id = source_info.checkpoint_id.clone();
    let iteration = source_info.iteration;

    // 3. Name the fork from the source's stored description.
    let session_name = match trustee_core::sessions::get_session_detail(
        &config_toml,
        &source_session_id,
        home_dir.as_deref(),
    )
    .await
    {
        Ok(Some((summary, _))) => summary.description.filter(|d| !d.trim().is_empty()),
        _ => None,
    }
    .map(|d| format!("Forked: {}", d))
    .unwrap_or_else(|| format!("Forked: {}", source_session_id));

    // 4. Create the NEW live session (the pin sets session.session_id = the
    // registry key — which becomes the fork's chain id).
    let new_sid = state
        .create_session(&user_key, Some(session_name), None)
        .await
        .map_err(|e| match e {
            crate::state::SessionError::MaxSessionsReached(n) => (
                StatusCode::TOO_MANY_REQUESTS,
                format!("Max {} sessions reached", n),
            ),
            crate::state::SessionError::NotFound(_) => {
                (StatusCode::NOT_FOUND, "Session not found".to_string())
            }
            crate::state::SessionError::NotIdle(_) => {
                (StatusCode::CONFLICT, "Session is busy".to_string())
            }
        })?;

    // 5. Fork the chain on disk: the source's checkpoints copied under the
    // new chain id (metadata.session_id rewritten). Fail loud — a fork
    // without its chain dir would be un-restorable after a restart.
    let fork_info = trustee_core::sessions::fork_session_chain(
        &config_toml,
        &source_session_id,
        &new_sid,
        home_dir.as_deref(),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to fork session chain: {}", e),
        )
    })?
    .ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to fork session chain: source checkpoints vanished".to_string(),
    ))?;

    // 6. The fork continues from ITS OWN chain's latest checkpoint.
    {
        let (session_arc, _ws_tx) = state.get_session(&user_key, &new_sid).await.ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to get new session".to_string(),
        ))?;
        let mut session = session_arc.lock().await;
        session.resume_info = Some(fork_info);
    }

    // 7. Broadcast the fork event on the new session's WS.
    let (_, ws_tx) = state.get_session(&user_key, &new_sid).await.ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to get session WS".to_string(),
    ))?;
    let msg = serde_json::json!({
        "type": "SessionForked",
        "session_id": new_sid,
        "forked_from": source_session_id,
        "checkpoint_id": checkpoint_id,
    });
    let _ = ws_tx.send(msg.to_string());

    let resp = Json(ResumeResponse {
        accepted: true,
        session_id: new_sid,
        checkpoint_id,
        iteration,
        tombstoned_at: None,
    });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// GET /api/v1/sessions/{id}/history — load conversation history from checkpoint.
pub async fn get_session_history(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::VIEW_HISTORY)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let home_dir = state.get_user_home_dir(&user_key);

    let history = trustee_core::sessions::load_session_history(&session_id, home_dir.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // 7df3cae2: a served transcript for a destroyed chain rides WITH the
    // destruction stamp — tombstoned-but-non-empty must be loud, and the
    // pre-0.9.5 Amad-nox corpus is exactly this shape.
    let tombstoned_at = state.chain_tombstone_stamp(&user_key, &session_id);

    match history {
        Some(h) => {
            let resp = Json(SessionHistoryResponse {
                session_id: h.session_id,
                checkpoint_id: h.checkpoint_id,
                task_description: h.task_description,
                iteration: h.iteration,
                total_messages: h.total_messages,
                messages: h.messages,
                tombstoned_at,
            });
            Ok(with_rolling_cookie(resp.into_response(), cookie))
        }
        None => Err((StatusCode::NOT_FOUND, "Session not found".to_string())),
    }
}

// ---------------------------------------------------------------------------
// MSU: New session-scoped route handlers (/api/v1/sessions/*)
// ---------------------------------------------------------------------------

/// POST /api/v1/sessions — create a new live session.
pub async fn create_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::CREATE_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let session_id = state
        .create_session(&user_key, req.session_name.clone(), req.identity.clone())
        .await
        .map_err(|e| match e {
            SessionError::MaxSessionsReached(n) => (
                StatusCode::TOO_MANY_REQUESTS,
                format!("Max {} sessions per user", n),
            ),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        })?;

    // Set model override on the new session if provided — validated at the
    // boundary first (fffe9141 F1): unknown → 422 with the valid options.
    // The catalog comes from the session's OWN merged config (shared +
    // overlay — what inject_model will operate on; zero extra I/O).
    if let Some(ref model) = req.model {
        let session_config = match state.get_session(&user_key, &session_id).await {
            Some((session_arc, _)) => {
                let session = session_arc.lock().await;
                session.config_toml.clone()
            }
            None => None,
        };
        let validated = validate_model_override(session_config.as_deref(), model).map_err(|catalog| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "Unknown model '{}'. Valid models: {}. Source values from GET /api/v1/models or omit the field.",
                    model,
                    catalog.join(", ")
                ),
            )
        })?;
        if !validated.is_empty() {
            if let Some((session_arc, _)) = state.get_session(&user_key, &session_id).await {
                let mut session = session_arc.lock().await;
                session.model = Some(validated);
            }
        }
    }

    // If resume_from is provided, set resume_info on the new session
    if let Some(resume_from) = req.resume_from {
        if let Some((session_arc, _)) = state.get_session(&user_key, &session_id).await {
            let mut session = session_arc.lock().await;
            if let Some(ref config_toml) = session.config_toml.clone() {
                let home_dir = session.home_dir.as_deref();
                if let Ok(Some(info)) =
                    trustee_core::sessions::create_resume_info(config_toml, &resume_from, home_dir)
                        .await
                {
                    session.resume_info = Some(info);
                }
            }
        }
    }

    let resp = Json(CreateSessionResponse {
        session_id,
        accepted: true,
    });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// GET /api/v1/sessions/{id}/live — get live session state by ID.
///
/// NOTE: This uses /live suffix to avoid conflict with the existing
/// GET /api/v1/sessions/{id} checkpoint detail route.
pub async fn get_live_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::VIEW_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (_live_key, session_arc, _ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or_else(|| {
            // 7df3cae2: absence must say WHICH absence. A destroy-tombstoned
            // chain is not "not found" — it exists, destroyed, transcript
            // preserved. (Status stays 404: there is no live session.)
            loud_tombstoned_chain_error(
                &state,
                &user_key,
                &session_id,
                StatusCode::NOT_FOUND,
                "no live session",
            )
        })?;

    let session = session_arc.lock().await;
    let resp = Json(session_to_response(&session));
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// POST /api/v1/sessions/{id}/command — submit command to a specific session.
pub async fn post_command_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
    Json(req): Json<CommandRequest>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::COMMAND_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (live_key, session_arc, ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or_else(|| {
            // 7df3cae2: commanding a destroyed chain is a CONFLICT (the chain
            // exists, destroyed), never a lying "not found".
            loud_tombstoned_chain_error(
                &state,
                &user_key,
                &session_id,
                StatusCode::CONFLICT,
                "command",
            )
        })?;

    // Get token_store from user's session collection
    let token_store = {
        let user_sessions = state.sessions.get(&user_key).unwrap();
        user_sessions.token_store.clone()
    };

    let outcome = execute_command_inner(
        &state,
        &headers,
        &session_arc,
        &ws_tx,
        &token_store,
        &user_key,
        live_key.clone(),
        req,
    )
    .await?;

    // RULING K / ADD569-570 §1: the async arm answers 202 ACCEPTED — the
    // session id is the handle, `first_turn: pending` the honest state; the
    // ack is NEVER the signal (the engine writes the turn's fate on the
    // listing). The sync default answers 200 exactly as before.
    let resp = match outcome {
        CommandOutcome::Accepted => Json(CommandResponse { accepted: true, ..Default::default() }),
        CommandOutcome::AcceptedAsync => Json(CommandResponse {
            accepted: true,
            session_id: Some(live_key),
            first_turn: Some(trustee_core::types::FirstTurn::Pending.as_str().to_string()),
        }),
    };
    let status = match resp.0.first_turn.as_deref() {
        Some(_) => StatusCode::ACCEPTED,
        None => StatusCode::OK,
    };
    Ok(with_rolling_cookie((status, resp).into_response(), cookie))
}

/// POST /api/v1/sessions/{id}/cancel — cancel workflow on a specific session.
pub async fn post_cancel_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::CANCEL_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (_live_key, session_arc, ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or_else(|| {
            // 7df3cae2: cancelling a destroyed chain is a CONFLICT, never a
            // lying "not found".
            loud_tombstoned_chain_error(
                &state,
                &user_key,
                &session_id,
                StatusCode::CONFLICT,
                "cancel",
            )
        })?;

    let cancelled = {
        let session = session_arc.lock().await;
        let c = session.workflow_state == trustee_core::types::WorkflowState::Running;
        if c {
            session.cancel_token.cancel();
        }
        c
    };

    if cancelled {
        let state_msg = serde_json::json!({"type": "StateChanged", "state": "Cancelling"});
        let _ = ws_tx.send(state_msg.to_string());
    }

    let resp = Json(CommandResponse { accepted: true, ..Default::default() });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// POST /api/v1/sessions/{id}/handoff — trigger handoff on a specific session.
pub async fn post_handoff_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::HANDOFF_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    // Resolve by live MSU registry key OR checkpoint/session identity
    // (session.session_id). The web frontend holds the checkpoint id from
    // ResumeInfo; Torpi/THQ holds the live key. Both must work.
    let (_live_key, session_arc, _ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or_else(|| {
            // 7df3cae2: handing off from a destroyed chain is a CONFLICT,
            // never a lying "not found".
            loud_tombstoned_chain_error(
                &state,
                &user_key,
                &session_id,
                StatusCode::CONFLICT,
                "handoff",
            )
        })?;

    let mut session = session_arc.lock().await;
    session.request_handoff(String::new());

    let resp = Json(CommandResponse { accepted: true, ..Default::default() });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// POST /api/v1/sessions/{id}/name — set name on a specific session.
pub async fn set_session_name_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
    Json(req): Json<SetNameRequest>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::UPDATE_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    let (_live_key, session_arc, _ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Session not found".to_string()))?;

    {
        let mut session = session_arc.lock().await;
        session.session_name = Some(req.name.clone());
    }

    let resp = Json(SetNameResponse {
        accepted: true,
        name: req.name,
    });
    Ok(with_rolling_cookie(resp.into_response(), cookie))
}

/// DELETE /api/v1/sessions/{id} — destroy a live session.
pub async fn destroy_session(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let (cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::DELETE_SESSION)
            .await
            .map_err(|s| (s, "Unauthorized".to_string()))?;

    // Resolve to the live registry key first (accepts checkpoint/session id too)
    let (live_key, _session_arc, _ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Session not found".to_string()))?;

    state
        .destroy_session(&user_key, &live_key)
        .await
        .map_err(|e| match e {
            SessionError::NotFound(_) => (StatusCode::NOT_FOUND, e.to_string()),
            SessionError::NotIdle(_) => (StatusCode::CONFLICT, e.to_string()),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        })?;

    Ok(with_rolling_cookie(
        StatusCode::NO_CONTENT.into_response(),
        cookie,
    ))
}

/// GET /api/v1/sessions/{id}/stream — WebSocket for a specific session.
pub async fn ws_session_handler(
    ws: WebSocketUpgrade,
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Response, StatusCode> {
    let (_cookie, user_key) =
        crate::auth::check_auth(&state.auth, &headers, crate::auth::actions::VIEW_SESSION).await?;
    let (session_arc, ws_tx) = state
        .get_or_restore_session_by_any_id(&user_key, &session_id)
        .await
        .map(|(_, s, ws)| (s, ws))
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(ws.on_upgrade(move |socket| handle_ws(socket, session_arc, ws_tx, session_id)))
}

// ---------------------------------------------------------------------------
// Static file serving
// ---------------------------------------------------------------------------

/// GET / — serve index.html
///
/// The `__TRUSTEE_VERSION__` placeholder in the burger-menu footer is
/// replaced at serve time with the bin's version (see [`crate::bin_version`]).
pub async fn serve_index() -> Response {
    match trustee_web::Asset::get("index.html") {
        Some(content) => {
            let html = String::from_utf8_lossy(&content.data)
                .replace("__TRUSTEE_VERSION__", crate::bin_version());
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                html.into_bytes(),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain")],
            "Not found".to_string().into_bytes(),
        )
            .into_response(),
    }
}

/// GET /{file} — serve static files from trustee-web
pub async fn serve_static(Path(file): Path<String>) -> Response {
    match trustee_web::Asset::get(&file) {
        Some(content) => {
            let mime = mime_guess::from_path(&file).first_or_octet_stream();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, mime.as_ref())],
                content.data.to_vec(),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain")],
            "Not found".to_string().into_bytes(),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Command execution helper (shared between legacy and session-scoped routes)
// ---------------------------------------------------------------------------

/// RULING K / ADD569-570 (the async arm contract): how a command was taken.
#[derive(Debug, PartialEq, Eq)]
enum CommandOutcome {
    /// The sync default — the handler awaited the prep AND the spawn, 200.
    Accepted,
    /// The opt-in async arm — 202 after the cheap validations; the prep runs
    /// off the request path and the first turn's fate is read on the listing.
    AcceptedAsync,
}

/// The `mode` value that opts a command into the 202 path (§1).
const ASYNC_MODE: &str = "async";

/// Execute a command on a session. Shared between `post_command` (legacy)
/// and `post_command_session` (session-scoped).
///
/// Handles token injection, workflow state check, session_id/resume_info
/// setup, concurrency permit, and execution trigger.
///
/// RULING K / ADD569-570 (the async arm contract, ratified 2026-12-23):
/// `mode: "async"` opts the request into the 202 path. The cheap
/// validations (attachments, Idle, the pending-turn double-start guard,
/// resume_info, model) run exactly as on the sync path — then the session
/// is stamped `first_turn = Pending` with its inputs, the lock is RELEASED,
/// and the prep (mint → semaphore → loader → spawn) runs off the request
/// path under the engine-owned deadline (ADD570, [`spawn_async_prep`]).
/// §4d: on this path the session lock is never held across the permit
/// wait. The sync default below is byte-unchanged (the lock stays held
/// through the spawn, as it always was).
#[allow(clippy::too_many_arguments)]
async fn execute_command_inner(
    state: &ServerState,
    headers: &axum::http::HeaderMap,
    session_arc: &std::sync::Arc<tokio::sync::Mutex<trustee_core::session::Session>>,
    ws_tx: &broadcast::Sender<String>,
    token_store: &Arc<pep::MemoryTokenStore>,
    user_key: &str,
    live_key: String,
    req: CommandRequest,
) -> Result<CommandOutcome, (StatusCode, String)> {
    // Multimodal: validate attachments FIRST — a malformed or oversized
    // payload must fail with 400 before any session state is touched.
    let attachments =
        validate_attachments(&req.attachments).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // §1: the mode is OPT-IN per request; anything else is the sync default.
    let async_mode = req.mode.as_deref() == Some(ASYNC_MODE);

    let agent_name = {
        let session = session_arc.lock().await;
        session.agent_name.clone()
    };
    // The pep mint is PREP (the W321 180 s lived here, before the spawn):
    // on the async path it moves behind the 202 (spawned); the sync path
    // keeps it exactly where it was.
    if !async_mode {
        inject_session_token(&state.auth, headers, &agent_name, token_store).await;
    }

    let mut session = session_arc.lock().await;

    if session.workflow_state != trustee_core::types::WorkflowState::Idle {
        return Err((
            StatusCode::CONFLICT,
            "Workflow is running or cancelling".to_string(),
        ));
    }
    // §3/§4: a PENDING first turn is BUSY — the double-start guard is
    // structural on the engine too: a second command inside the prep window
    // is a CONFLICT, never a second spawn into the same session.
    if session.first_turn == Some(trustee_core::types::FirstTurn::Pending) {
        return Err((
            StatusCode::CONFLICT,
            "First turn pending (async arm in prep) — one turn at a time".to_string(),
        ));
    }

        // Handle session_id / resume_info (same as original post_command)
        if let Some(ref client_session_id) = req.session_id {
            // NOTE: session.session_id is PINNED at creation (c2f9508 — the
            // registry key) or set to the resumed chain id (resume_session) —
            // it is never overwritten by a client id (pre-0.9.17 semantics
            // preserved: clobbering the chain id with a client id would
            // corrupt checkpoint routing). Torpi/THQ consoles send the live
            // registry key here; trustee-web sends the checkpoint-chain id
            // from ResumeInfo — both already match what the session holds.
            if session.session_id.is_none() {
                session.session_id = Some(client_session_id.clone());
            }

            // Bug 3: after a handoff rotation the session has rotated its
            // chain identity but not yet produced its first checkpoint —
            // resume_info is None and session.session_id already holds the
            // NEW chain id. A queued or fast-follow command still carrying
            // the OLD chain id (the client's last ResumeInfo) must NOT
            // resurrect the old disk chain: that would orphan the briefing
            // run and split the context. During that window, only a client id
            // matching the CURRENT chain may build resume_info; anything else
            // runs fresh under the current chain.
            let id_matches_current_chain = session
                .session_id
                .as_deref()
                .is_some_and(|sid| sid == client_session_id.as_str());
            let rotation_pending_first_checkpoint =
                session.handoff_count > 0 && session.resume_info.is_none();
            let stale_during_rotation_window =
                rotation_pending_first_checkpoint && !id_matches_current_chain;

            if session.resume_info.is_none() && !stale_during_rotation_window {
                if let Some(ref config_toml) = session.config_toml.clone() {
                    let home_dir = session.home_dir.as_deref();
                    if let Ok(Some(info)) = trustee_core::sessions::create_resume_info(
                        config_toml,
                        client_session_id,
                        home_dir,
                    )
                    .await
                    {
                        session.resume_info = Some(info);
                    }
                }
            }
        }

        // Set identity from request if session doesn't have one yet.
        // Allows identity to be passed on the first command of a legacy session.
        if session.identity.is_none() {
            session.identity = req.identity;
        }

        // fffe9141 F1: validate the request model override at the boundary
        // BEFORE it reaches Session.model — unknown → 422 with the options.
        // The catalog comes from the session's OWN merged config (what
        // inject_model will operate on — zero extra I/O).
        let validated = match req.model.as_deref() {
            Some(m) => Some(
                validate_model_override(session.config_toml.as_deref(), m).map_err(|catalog| {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "Unknown model '{}'. Valid models: {}. Source values from GET /api/v1/models or omit the field.",
                            m,
                            catalog.join(", ")
                        ),
                    )
                })?,
            ),
            None => None,
        };
        // fffe9141 F3: no request override + nothing configured → the first
        // command fails early with the honest message (never a provider
        // round-trip; abk 0.22.8's F5 wire error names the same keys).
        if resolved_command_model(session.config_toml.as_deref(), req.model.as_deref()).is_none() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "no model configured: set [llm.provider].model or OPENAI_DEFAULT_MODEL (or send a valid `model` override)".to_string(),
            ));
        }

        // Set model override for this command (consumed by execute_command).
        session.model = validated.filter(|s| !s.is_empty());

        // ---- RULING K §1: the async arm — 202 BEFORE the prep ------------
        // Stamp the accepted turn (Pending + its inputs), RELEASE the lock
        // (§4d), and hand the prep to the engine's own task. Nothing below
        // the 202 is on the request path any more.
        if async_mode {
            session.input = req.command.clone();
            session.input_images = attachments.images;
            session.input_text_files = attachments.text_files;
            session.first_turn = Some(trustee_core::types::FirstTurn::Pending);
            drop(session);
            spawn_async_prep(
                state.clone(),
                headers.clone(),
                session_arc.clone(),
                ws_tx.clone(),
                token_store.clone(),
                user_key.to_string(),
                live_key.clone(),
                agent_name,
                req.command,
                state.prep_timeout,
            );
            return Ok(CommandOutcome::AcceptedAsync);
        }

        // ---- the sync default (byte-unchanged): the lock stays held -------
        let permit = state
            .workflow_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Server overloaded".to_string(),
                )
            })?;

        // 16C: resolve the per-user MCP loader lazily at dispatch start so
        // overlay edits apply without session recreation; the fingerprint
        // check rebuilds on change and swaps the session's Arc.
        let mcp_loader = state
            .get_or_build_mcp_loader(user_key, token_store)
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    format!("MCP loader unavailable: {}", e),
                )
            })?;
        // 0.23.27 THE LOADER-DOWN NOTICE (Rahnama b08be309): the session is
        // told its own surface — a STANDING condition while the attached
        // loader carries DOWN servers; cleared (None) when all bound.
        session.surface_notice = crate::state::surface_notice_for(&mcp_loader);
        session.mcp_loader = mcp_loader;

        session.token_store = Some(token_store.clone());
        session.workflow_permit = Some(permit);
        let command = req.command.clone();
        session.input = req.command;
        session.input_images = attachments.images;
        session.input_text_files = attachments.text_files;
        session.execute_command();

        // Broadcast the user's command echo to live WS clients (Hamrah
        // 2026-10-27 finding): execute_command pushes '> {command}' DIRECTLY
        // into output_lines (trustee-core session.rs) — a direct mutation,
        // not a TuiMessage — so the drain never carries it and connected WS
        // clients never receive the user's own bubble while the WS is live
        // (the poll is suppressed; the echo only arrives via the snapshot or
        // the poll). RAW ws_tx.send, NOT a TuiMessage through the drain:
        // handle_workflow_message would push it into output_lines AGAIN (the
        // line doubled). Sent while the session lock is still held so the
        // echo lands on the WS BEFORE the drain's StateChanged/workflow
        // events — the bubble arrives first, matching the transcript order.
        let echo = serde_json::json!({
            "type": "OutputLine",
            "line": format!("> {}", command),
        });
        let _ = ws_tx.send(echo.to_string());
        drop(session);

    let state_msg = serde_json::json!({"type": "StateChanged", "state": "Running"});
    let _ = ws_tx.send(state_msg.to_string());

    Ok(CommandOutcome::Accepted)
}

/// RULING K §1/§4d + ADD570 — the async arm's PREP, off the request path.
///
/// Two engine tasks, one state, arbitrated by the session lock:
///
/// - THE PREP: mint → semaphore permit → MCP loader → (lock) → spawn. The
///   lock is taken ONLY after every await (§4d: never across the permit
///   wait — a saturated semaphore must not block the session's DELETE or
///   any other request). Before spawning it re-checks `first_turn ==
///   Pending`; anything else means the deadline fired (or the turn already
///   settled) while it waited — it stands down, the permit drops, nothing
///   spawns. `execute_command` moves Pending → Running (trustee-core).
/// - THE DEADLINE (ADD570): if the prep has not reached `Running` within
///   `prep_timeout`, the engine writes `first_turn = Failed { "prep
///   timeout" }`, clears the pending inputs and abandons the prep — "slow"
///   is bounded, "forever" is a failure by any reading. The shell is left
///   Idle for the reconciler's §3 FAILED leg (the single destroyer — the
///   same owner as the sync path's best-effort void cleanup); the zombie
///   property holds (Failed/Complete are written only by the engine).
///
/// The prep timing lines are the ones the W324 grounds found missing: the
/// engine log was request-silent for /command, so a 180 s arm left no
/// per-request trace of WHERE the time went.
#[allow(clippy::too_many_arguments)]
fn spawn_async_prep(
    state: ServerState,
    headers: axum::http::HeaderMap,
    session_arc: std::sync::Arc<tokio::sync::Mutex<trustee_core::session::Session>>,
    ws_tx: broadcast::Sender<String>,
    token_store: Arc<pep::MemoryTokenStore>,
    user_key: String,
    live_key: String,
    agent_name: String,
    command: String,
    prep_timeout: std::time::Duration,
) {
    use trustee_core::types::FirstTurn;

    // 0.23.28 THE ASYNC-ARM KEY PIN (nghr 0f3b29ca, Blocker): tokio task-locals
    // do NOT cross `tokio::spawn`. The xagent dispatch pins the binding's key in
    // USER_KEY_OVERRIDE around the REQUEST path only (xagent.rs
    // in_dispatch_scope_tracked) — the prep task below is spawned from inside
    // that scope but runs OUTSIDE it, so `get_or_build_mcp_loader`'s
    // `effective_user_key` fell back to the RAW caller key (the token's SPN): a
    // key with no materialized config → the GLOBAL default loader
    // (browsermcp-only in the field, every async-arm session's first turn).
    // Capture-before-spawn: resolve the effective key HERE, where the
    // task-local lives, and move the RESOLVED key into the task.
    let user_key = crate::state::effective_user_key(&user_key);

    // CPO RULING ADD619 (2): the deadline must know WHERE the prep waited when
    // it fires — on the workflow permit (a CAPACITY WAIT, ruled not a start
    // failure) or past it (a hung loader/spawn). The prep sets this the
    // instant the permit is acquired; the deadline reads it at the deadline.
    let permit_acquired = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // THE ENGINE-OWNED PREP DEADLINE (ADD570).
    {
        let session_arc = session_arc.clone();
        let ws_tx = ws_tx.clone();
        let live_key = live_key.clone();
        let agent_name = agent_name.clone();
        let permit_acquired = permit_acquired.clone();
        tokio::spawn(async move {
            tokio::time::sleep(prep_timeout).await;
            let mut s = session_arc.lock().await;
            if s.first_turn != Some(FirstTurn::Pending) {
                // The prep won (Running) or the turn already settled —
                // the deadline has nothing to say.
                return;
            }
            let acquired = permit_acquired.load(std::sync::atomic::Ordering::SeqCst);
            let reason = trustee_core::types::prep_timeout_reason(acquired);
            s.first_turn = Some(FirstTurn::Failed {
                reason: reason.clone(),
            });
            s.input.clear();
            s.input_images.clear();
            s.input_text_files.clear();
            drop(s);
            tracing::warn!(
                "async arm: session {live_key} (agent {agent_name}) — PREP TIMEOUT after {}s: the prep (mint → semaphore → loader → spawn) never reached running — first_turn=failed, reason \"{reason}\" ({}); prep abandoned, the Idle shell is left for the reconciler's §3 FAILED leg (ADD570; ADD619 (2): a capacity wait is not a start failure)",
                prep_timeout.as_secs(),
                if acquired { "the permit WAS acquired — a hung loader/spawn" } else { "STILL WAITING on the workflow permit — a capacity wait" }
            );
            let _ = ws_tx.send(
                serde_json::json!({
                    "type": "FirstTurn",
                    "state": "failed",
                    "reason": reason,
                })
                .to_string(),
            );
        });
    }

    // THE PREP.
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let el = |t: std::time::Instant| t.elapsed().as_millis();
        let fail = |reason: String| {
            let session_arc = session_arc.clone();
            let ws_tx = ws_tx.clone();
            let live_key = live_key.clone();
            let agent_name = agent_name.clone();
            async move {
                let mut s = session_arc.lock().await;
                if s.first_turn != Some(FirstTurn::Pending) {
                    return;
                }
                s.first_turn = Some(FirstTurn::Failed { reason: reason.clone() });
                s.input.clear();
                s.input_images.clear();
                s.input_text_files.clear();
                drop(s);
                tracing::warn!(
                    "async arm: session {live_key} (agent {agent_name}) — prep FAILED — first_turn=failed, reason \"{reason}\"; the Idle shell is left for the reconciler's §3 FAILED leg"
                );
                let _ = ws_tx.send(
                    serde_json::json!({ "type": "FirstTurn", "state": "failed", "reason": reason })
                        .to_string(),
                );
            }
        };

        inject_session_token(&state.auth, &headers, &agent_name, &token_store).await;
        let t_mint = std::time::Instant::now();
        tracing::info!(
            "async arm prep: session {live_key} (agent {agent_name}) — mint done {}ms",
            el(t_mint)
        );

        let permit = match state.workflow_semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                fail("semaphore closed".to_string()).await;
                return;
            }
        };
        let t_permit = std::time::Instant::now();
        permit_acquired.store(true, std::sync::atomic::Ordering::SeqCst);
        tracing::info!(
            "async arm prep: session {live_key} — permit acquired +{}ms (queue {})",
            t_permit.duration_since(t_mint).as_millis(),
            state.workflow_semaphore.available_permits()
        );

        let mcp_loader = match state.get_or_build_mcp_loader(&user_key, &token_store).await {
            Ok(l) => l,
            Err(e) => {
                drop(permit);
                fail(format!("mcp loader unavailable: {e}")).await;
                return;
            }
        };
        tracing::info!(
            "async arm prep: session {live_key} — loader ready +{}ms",
            std::time::Instant::now().duration_since(t_permit).as_millis()
        );

        // §4d: the lock is taken HERE, after every await.
        let mut session = session_arc.lock().await;
        if session.first_turn != Some(FirstTurn::Pending) {
            // The deadline fired while the prep waited: stand down — the
            // permit drops here, nothing spawns, no zombie.
            tracing::info!(
                "async arm prep: session {live_key} — STOOD DOWN (first_turn no longer pending while the prep waited); nothing spawned"
            );
            return;
        }
        session.mcp_loader = mcp_loader;
        // 0.23.27 THE LOADER-DOWN NOTICE — the async arm's birth carries the
        // same standing condition (the loader is resolved HERE, after the
        // permit; the notice rides the session into execute_command).
        session.surface_notice = crate::state::surface_notice_for(&session.mcp_loader);
        session.token_store = Some(token_store);
        session.workflow_permit = Some(permit);
        // Pending → Running happens INSIDE execute_command (trustee-core,
        // with the in-flight marker).
        session.execute_command();
        let echo = serde_json::json!({
            "type": "OutputLine",
            "line": format!("> {}", command),
        });
        let _ = ws_tx.send(echo.to_string());
        drop(session);
        let _ = ws_tx.send(
            serde_json::json!({"type": "StateChanged", "state": "Running"}).to_string(),
        );
        tracing::info!(
            "async arm prep: session {live_key} (agent {agent_name}) — SPAWNED, first_turn=running, prep total {}ms",
            started.elapsed().as_millis()
        );
    });
}

// ---------------------------------------------------------------------------
// MCP session token injection (C1 — web-session credentials)
// ---------------------------------------------------------------------------

const WEB_SESSION_CRED_NAME: &str = "__web_session";

async fn inject_session_token(
    auth: &Option<Arc<crate::auth::AuthState>>,
    headers: &axum::http::HeaderMap,
    _agent_name: &str,
    token_store: &pep::MemoryTokenStore,
) {
    use pep::{StoredToken, TokenStore};

    let Some(auth_state) = auth.as_ref() else {
        return;
    };

    let access_token = match resolve_access_token_for_mcp(auth_state, headers).await {
        Ok(token) => token,
        Err(e) => {
            tracing::debug!("Skipping MCP session token injection: {}", e);
            return;
        }
    };

    let expires_at = jwt_expiry(&access_token).unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        compute_rfc3339(now + 900)
    });

    let stored = StoredToken::new(&access_token, None, "Bearer", &expires_at, None);

    if let Err(e) = token_store.save(WEB_SESSION_CRED_NAME, &stored) {
        tracing::warn!("Failed to write session token to MemoryTokenStore: {}", e);
    } else {
        tracing::debug!(
            "Injected session token for web-session MCP credentials (expires {})",
            expires_at
        );
    }
}

async fn resolve_access_token_for_mcp(
    auth: &crate::auth::AuthState,
    headers: &axum::http::HeaderMap,
) -> Result<String, String> {
    if let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
    {
        if token.starts_with("dev:") {
            return Err("dev tokens not supported for MCP".to_string());
        }
        return Ok(token);
    }

    let session_id = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').map(|c| c.trim()).find_map(|c| {
                c.strip_prefix(&format!("{}=", auth.config.cookie_name))
                    .map(|s| s.to_string())
            })
        })
        .ok_or("no session cookie")?;

    if session_id.starts_with("dev:") {
        return Err("dev tokens not supported for MCP".to_string());
    }

    auth.session_manager
        .get_token(&session_id)
        .await
        .map_err(|e| format!("session lookup: {e}"))
}

fn jwt_expiry(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }

    use base64::Engine;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(parts[1]))
        .ok()?;

    let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    let exp = json.get("exp")?.as_u64()?;

    Some(compute_rfc3339(exp))
}

fn compute_rfc3339(epoch_secs: u64) -> String {
    let days = epoch_secs / 86400;
    let rem = epoch_secs % 86400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mon <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", yr, mon, d, h, m, s)
}

#[cfg(test)]
mod serve_index_tests {
    use super::*;

    /// The burger-menu footer must carry the real version, never the
    /// placeholder (a literal "v__TRUSTEE_VERSION__" in the UI = bug).
    #[tokio::test]
    async fn index_serves_real_version_no_placeholder() {
        let resp = serve_index().await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let html = String::from_utf8(bytes.to_vec()).expect("utf8");
        assert!(
            !html.contains("__TRUSTEE_VERSION__"),
            "placeholder must be replaced at serve time"
        );
        assert!(
            html.contains(&format!("trustee v{}", crate::bin_version())),
            "burger-menu footer must show the version label"
        );
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn input(mime: &str, data: &str) -> AttachmentInput {
        AttachmentInput {
            mime: mime.to_string(),
            data: data.to_string(),
            filename: Some("test.img".to_string()),
        }
    }

    #[test]
    fn test_validate_attachments_happy_path() {
        let out = validate_attachments(&[input("image/png", TINY_PNG_B64)]).unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].mime, "image/png");
        assert_eq!(out.images[0].data, TINY_PNG_B64);
        assert_eq!(out.images[0].filename.as_deref(), Some("test.img"));
    }

    #[test]
    fn test_validate_attachments_mime_normalized_and_whitelisted() {
        // Uppercase MIME normalizes; all four whitelisted types pass.
        assert!(validate_attachments(&[input("IMAGE/JPEG", TINY_PNG_B64)]).is_ok());
        assert!(validate_attachments(&[input("image/gif", TINY_PNG_B64)]).is_ok());
        assert!(validate_attachments(&[input("image/webp", TINY_PNG_B64)]).is_ok());
        assert!(validate_attachments(&[input("application/pdf", TINY_PNG_B64)]).is_err());
        assert!(validate_attachments(&[input("image/svg+xml", TINY_PNG_B64)]).is_err());
    }

    #[test]
    fn test_validate_attachments_data_url_prefix_stripped() {
        let data_url = format!("data:image/png;base64,{}", TINY_PNG_B64);
        let out = validate_attachments(&[input("image/png", &data_url)]).unwrap();
        assert_eq!(out.images[0].data, TINY_PNG_B64);
    }

    #[test]
    fn test_validate_attachments_invalid_base64_rejected() {
        let err = validate_attachments(&[input("image/png", "not@@base64!!!")]).unwrap_err();
        assert!(err.contains("invalid base64"), "got: {}", err);
    }

    #[test]
    fn test_validate_attachments_too_many_rejected() {
        let inputs: Vec<_> = (0..=MAX_ATTACHMENTS)
            .map(|_| input("image/png", TINY_PNG_B64))
            .collect();
        let err = validate_attachments(&inputs).unwrap_err();
        assert!(err.contains("Too many attachments"), "got: {}", err);
    }

    #[test]
    fn test_validate_attachments_oversize_rejected() {
        // >6 MiB decoded: ~8 MiB + 16 chars of valid base64 ('A' padding
        // decodes fine) lands just over the MAX_IMAGE_BYTES boundary.
        let big = "QUJD".repeat(2 * 1024 * 1024 + 4); // ~6.0000xx MiB decoded
        let err = validate_attachments(&[input("image/png", &big)]).unwrap_err();
        assert!(err.contains("exceeds"), "got: {}", err);
    }

    fn text_input(mime: &str, content: &str) -> AttachmentInput {
        use base64::Engine as _;
        AttachmentInput {
            mime: mime.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(content.as_bytes()),
            filename: Some("notes.md".to_string()),
        }
    }

    #[test]
    fn test_validate_attachments_text_happy_path() {
        let out = validate_attachments(&[
            text_input("text/plain", "hello world"),
            text_input("text/markdown", "# Title\n\nbody"),
        ])
        .unwrap();
        assert!(out.images.is_empty());
        assert_eq!(out.text_files.len(), 2);
        assert_eq!(out.text_files[0].mime, "text/plain");
        assert_eq!(out.text_files[0].content, "hello world");
        assert_eq!(out.text_files[0].filename, "notes.md");
        assert_eq!(out.text_files[1].mime, "text/markdown");
        assert_eq!(out.text_files[1].content, "# Title\n\nbody");
    }

    #[test]
    fn test_validate_attachments_x_markdown_normalized() {
        let out = validate_attachments(&[text_input("text/x-markdown", "# x")]).unwrap();
        assert_eq!(out.text_files[0].mime, "text/markdown");
    }

    #[test]
    fn test_validate_attachments_text_data_url_prefix_stripped() {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"readme body");
        let data_url = format!("data:text/plain;base64,{}", b64);
        let out = validate_attachments(&[input("text/plain", &data_url)]).unwrap();
        assert_eq!(out.text_files[0].content, "readme body");
    }

    #[test]
    fn test_validate_attachments_text_invalid_utf8_rejected() {
        let err = validate_attachments(&[input("text/plain", "/v8A")]).unwrap_err(); // 0xFF 0xDF 0x00
        assert!(err.contains("UTF-8"), "got: {}", err);
    }

    #[test]
    fn test_validate_attachments_text_oversize_rejected() {
        let big = "x".repeat(MAX_TEXT_BYTES + 1024);
        let err = validate_attachments(&[text_input("text/plain", &big)]).unwrap_err();
        assert!(err.contains("exceeds"), "got: {}", err);
        // Exactly at the cap passes.
        let at_cap = "x".repeat(MAX_TEXT_BYTES);
        assert!(validate_attachments(&[text_input("text/plain", &at_cap)]).is_ok());
    }

    #[test]
    fn test_validate_attachments_mixed_families_preserved() {
        let out = validate_attachments(&[
            input("image/png", TINY_PNG_B64),
            text_input("text/markdown", "# plan"),
        ])
        .unwrap();
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.text_files.len(), 1);
        assert_eq!(out.text_files[0].content, "# plan");
    }

    #[test]
    fn test_validate_attachments_too_many_across_families() {
        let mut inputs = vec![
            input("image/png", TINY_PNG_B64),
            input("image/png", TINY_PNG_B64),
            input("image/png", TINY_PNG_B64),
            text_input("text/plain", "one"),
        ];
        assert!(validate_attachments(&inputs).is_ok()); // exactly 4 = cap
        inputs.push(text_input("text/markdown", "two")); // 5 > cap
        let err = validate_attachments(&inputs).unwrap_err();
        assert!(err.contains("Too many attachments"), "got: {}", err);
    }

    #[test]
    fn test_validate_attachments_unsupported_names_both_families() {
        let err = validate_attachments(&[input("application/pdf", TINY_PNG_B64)]).unwrap_err();
        assert!(err.contains("text/plain"), "got: {}", err);
        assert!(err.contains("image/jpeg"), "got: {}", err);
    }

    #[test]
    fn test_command_request_attachments_default_empty() {
        // Old clients (no attachments field) must keep deserializing.
        let req: CommandRequest = serde_json::from_str(r#"{"command": "hello"}"#).unwrap();
        assert!(req.attachments.is_empty());
        let req: CommandRequest = serde_json::from_str(
            r#"{"command": "hi", "attachments": [{"mime": "image/png", "data": "AAAA"}]}"#,
        )
        .unwrap();
        assert_eq!(req.attachments.len(), 1);
        assert!(req.attachments[0].filename.is_none());
    }
}

#[cfg(test)]
mod tombstone_disclosure_tests {
    use super::*;
    use crate::state::ServerState;
    use trustee_core::session::Session;

    /// Deterministic throwaway user (restore_tests pattern, state.rs).
    struct TempUser {
        key: String,
    }

    impl TempUser {
        fn new(tag: &str) -> Self {
            let key = format!("tomb-disclose-{tag}-{}@test.invalid", std::process::id());
            let home = dirs::home_dir()
                .expect("HOME available in test env")
                .join(".trustee")
                .join("users")
                .join(trustee_core::user_hash(&key));
            std::fs::create_dir_all(home).expect("create user home");
            Self { key }
        }
    }

    fn fresh_state() -> ServerState {
        let (session, _rx) = Session::new();
        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut state = ServerState::new(session, ws_tx, None);
        state.config_toml = Some("[agent]\nname = \"trustee\"\n".to_string());
        state
    }

    /// Destroy a session attached to a fixed chain id → the marker exists.
    async fn destroyed_chain(state: &ServerState, user: &TempUser, chain: &str) {
        let sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");
        let (session, _ws) = state.get_session(&user.key, &sid).await.unwrap();
        {
            let mut s = session.lock().await;
            s.session_id = Some(chain.to_string());
        }
        state
            .destroy_session(&user.key, &sid)
            .await
            .expect("destroy");
    }

    /// 7df3cae2: a destroy-tombstoned chain must answer LOUDLY and
    /// specifically — status the caller asked for, body naming the
    /// destruction, the preserved transcript, and both recovery lanes.
    /// Never the generic lying "Session not found".
    #[tokio::test]
    async fn tombstoned_chain_error_names_the_destruction() {
        let state = fresh_state();
        let user = TempUser::new("loud");
        let chain = "session_2026_10_04_07_24_feedface";
        destroyed_chain(&state, &user, chain).await;

        let (status, body) =
            loud_tombstoned_chain_error(&state, &user.key, chain, StatusCode::CONFLICT, "command");
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body.contains("DESTROYED"),
            "body must name the destruction: {body}"
        );
        assert!(body.contains(chain), "body must name the chain: {body}");
        assert!(
            body.contains("/history"),
            "body must point at the preserved transcript: {body}"
        );
        assert!(
            body.contains("/resume"),
            "body must point at the explicit restore lane: {body}"
        );

        // No tombstone → genuinely unknown id → the generic honest 404.
        let (status2, body2) = loud_tombstoned_chain_error(
            &state,
            &user.key,
            "session_2099_01_01_00_00_unknown0",
            StatusCode::CONFLICT,
            "command",
        );
        assert_eq!(status2, StatusCode::NOT_FOUND);
        assert_eq!(body2, "Session not found");
    }

    /// 7df3cae2: the tombstone stamp reader — Some(stamp) for a destroyed
    /// chain, None for anything else; the stamp is the marker's timestamp.
    #[tokio::test]
    async fn chain_tombstone_stamp_roundtrips() {
        let state = fresh_state();
        let user = TempUser::new("stamp");
        let chain = "session_2026_10_04_07_24_c0ffee00";
        destroyed_chain(&state, &user, chain).await;

        let stamp = state
            .chain_tombstone_stamp(&user.key, chain)
            .expect("destroyed chain must carry a stamp");
        assert!(
            stamp.starts_with("20"),
            "stamp must be a timestamp, got: {stamp}"
        );
        assert!(
            state
                .chain_tombstone_stamp(&user.key, "session_2099_01_01_00_00_nomarker")
                .is_none(),
            "unknown chain must carry no stamp"
        );
    }
}

#[cfg(test)]
mod model_override_tests {
    use super::*;
    use crate::state::ServerState;
    use trustee_core::session::Session;

    const CONFIG_TOML: &str = "\
[agent]\nname = \"trustee\"\n\n[llm.provider]\nname = \"glm-zai\"\nprovider_type = \"openai\"\nbase_url = \"https://api.z.ai/api/coding/paas/v4\"\napi_key = \"test-key\"\nmodel = \"GLM-5.3-Flash\"\nmodels = [\"GLM-5.3\", \"GLM-5.2\", \"GLM-5-Turbo\", \"GLM-4.7-Flash\", \"GLM-5.3-Flash\"]\n\n[llm.providers.ninfer]\nmodel = \"qwen3.8-27b\"\nbase_url = \"https://10.253.1.9/v1\"\napi_key = \"test-key\"\n";

    fn fresh_state_with_config() -> ServerState {
        let (session, _rx) = Session::new();
        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut state = ServerState::new(session, ws_tx, None);
        state.config_toml = Some(CONFIG_TOML.to_string());
        state
    }

    /// Deterministic throwaway user (tombstone_disclosure_tests pattern).
    struct TempUser {
        key: String,
    }

    impl TempUser {
        fn new(tag: &str) -> Self {
            let key = format!("model-ovr-{tag}-{}@test.invalid", std::process::id());
            let home = dirs::home_dir()
                .expect("HOME available in test env")
                .join(".trustee")
                .join("users")
                .join(trustee_core::user_hash(&key));
            std::fs::create_dir_all(home).expect("create user home");
            Self { key }
        }
    }

    /// fffe9141 pin (b): the catalog carries every resolvable string —
    /// [llm.providers.*] KEYS (Case 1), named-provider model/models values
    /// (Case 2), and the ACTIVE provider's model + models list (Case 3).
    #[test]
    fn catalog_carries_every_resolvable_string() {
        let catalog = model_catalog(CONFIG_TOML);
        for m in [
            "GLM-5.3-Flash", // active provider model (Case 3 verbatim)
            "GLM-5.3",       // active provider models list (Case 3)
            "GLM-5.2",
            "GLM-5-Turbo",
            "GLM-4.7-Flash",
            "ninfer",        // providers KEY (Case 1)
            "qwen3.8-27b",   // named-provider model (Case 2)
        ] {
            assert!(
                catalog.iter().any(|c| c == m),
                "{m} must be in the catalog: {catalog:?}"
            );
        }
        assert!(
            !catalog.iter().any(|c| c.contains('@')),
            "the inert materialized selector form must NOT be in the catalog: {catalog:?}"
        );
    }

    /// fffe9141 pin (a): an unknown request model → Err with the full
    /// catalog — the fictional gpt-4o-mini fallback is rejected.
    #[test]
    fn unknown_model_rejected_with_options() {
        let err = validate_model_override(Some(CONFIG_TOML), "gpt-4o-mini")
            .expect_err("the fictional fallback must be rejected");
        assert!(
            err.contains(&"GLM-5.3-Flash".to_string()),
            "options carry the catalog: {err:?}"
        );
    }

    /// fffe9141 pin (b): each catalog member accepted.
    #[test]
    fn catalog_members_accepted() {
        for m in ["GLM-5.3-Flash", "GLM-5.2", "ninfer", "qwen3.8-27b"] {
            assert_eq!(
                validate_model_override(Some(CONFIG_TOML), m).expect("catalog member"),
                m
            );
        }
    }

    /// fffe9141 pin (c): empty string + whitespace → Ok("") (config default
    /// applies downstream); the accepted model is TRIMMED (F4).
    #[test]
    fn empty_and_whitespace_handled() {
        assert_eq!(validate_model_override(Some(CONFIG_TOML), "").expect("empty"), "");
        assert_eq!(validate_model_override(Some(CONFIG_TOML), "  ").expect("ws"), "");
        assert_eq!(
            validate_model_override(Some(CONFIG_TOML), "  GLM-5.2  ").expect("trim"),
            "GLM-5.2"
        );
    }

    /// fffe9141 pin: no resolvable config → Ok (nothing to validate against;
    /// inject_model semantics unchanged for local trusted paths).
    #[test]
    fn no_config_is_not_a_rejection() {
        assert_eq!(
            validate_model_override(None, "anything").expect("no config"),
            "anything"
        );
    }

    /// fffe9141 pin (e): resolved_command_model — request override wins,
    /// config model next, nothing → None (the F3 early-failure condition).
    #[test]
    fn resolved_command_model_chain() {
        std::env::remove_var("OPENAI_DEFAULT_MODEL");
        assert_eq!(
            resolved_command_model(Some(CONFIG_TOML), Some("GLM-5.2")).as_deref(),
            Some("GLM-5.2")
        );
        assert_eq!(
            resolved_command_model(Some(CONFIG_TOML), None).as_deref(),
            Some("GLM-5.3-Flash")
        );
        let no_llm = "[agent]\nname = \"trustee\"\n";
        assert_eq!(resolved_command_model(Some(no_llm), None), None);
    }

    /// fffe9141 pin (a) at the WIRE: an unknown request model on the command
    /// endpoint → 422 naming the valid options.
    #[tokio::test]
    async fn command_unknown_model_422_with_options() {
        let state = fresh_state_with_config();
        let user = TempUser::new("model422");
        let sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");
        let (session_arc, _ws) = state.get_session(&user.key, &sid).await.unwrap();
        let (ws_tx, _rx) = tokio::sync::broadcast::channel::<String>(16);
        let token_store = Arc::new(pep::MemoryTokenStore::new());
        let req = CommandRequest {
            command: "hello".to_string(),
            session_id: Some(sid.clone()),
            identity: None,
            model: Some("gpt-4o-mini".to_string()),
            attachments: vec![],
            mode: None,
        };
        let result = execute_command_inner(
            &state,
            &axum::http::HeaderMap::new(),
            &session_arc,
            &ws_tx,
            &token_store,
            &user.key,
            sid.clone(),
            req,
        )
        .await;
        let (status, body) = result.expect_err("unknown model must 422");
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("Valid models"), "options in the body: {body}");
        assert!(body.contains("GLM-5.3-Flash"), "catalog in the body: {body}");
    }

    /// fffe9141 pin (e) at the WIRE: a command on a config with no model →
    /// 422 with the honest message (never a provider round-trip).
    #[tokio::test]
    async fn command_no_model_configured_422_honest() {
        std::env::remove_var("OPENAI_DEFAULT_MODEL");
        let (session, _rx) = Session::new();
        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut state = ServerState::new(session, ws_tx, None);
        state.config_toml = Some("[agent]\nname = \"trustee\"\n".to_string());
        let user = TempUser::new("nomodel");
        let sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");
        let (session_arc, _ws) = state.get_session(&user.key, &sid).await.unwrap();
        let (ws_tx, _rx) = tokio::sync::broadcast::channel::<String>(16);
        let token_store = Arc::new(pep::MemoryTokenStore::new());
        let req = CommandRequest {
            command: "hello".to_string(),
            session_id: Some(sid.clone()),
            identity: None,
            model: None,
            attachments: vec![],
            mode: None,
        };
        let result = execute_command_inner(
            &state,
            &axum::http::HeaderMap::new(),
            &session_arc,
            &ws_tx,
            &token_store,
            &user.key,
            sid.clone(),
            req,
        )
        .await;
        let (status, body) = result.expect_err("no model must 422");
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body.contains("no model configured"),
            "honest message: {body}"
        );
        assert!(body.contains("[llm.provider].model"), "names the key: {body}");
    }

    // -----------------------------------------------------------------------
    // RULING K / ADD569-570 — the async arm contract at the engine
    // -----------------------------------------------------------------------

    use trustee_core::types::FirstTurn;

    fn rk_req(sid: &str, mode: Option<&str>) -> CommandRequest {
        CommandRequest {
            command: "standing start ritual".to_string(),
            session_id: Some(sid.to_string()),
            identity: None,
            model: None,
            attachments: vec![],
            mode: mode.map(str::to_string),
        }
    }

    async fn rk_command(
        state: &ServerState,
        user: &TempUser,
        sid: &str,
        mode: Option<&str>,
    ) -> Result<CommandOutcome, (StatusCode, String)> {
        let (session_arc, _ws) = state.get_session(&user.key, sid).await.unwrap();
        let (ws_tx, _rx) = tokio::sync::broadcast::channel::<String>(64);
        let token_store = Arc::new(pep::MemoryTokenStore::new());
        execute_command_inner(
            state,
            &axum::http::HeaderMap::new(),
            &session_arc,
            &ws_tx,
            &token_store,
            &user.key,
            sid.to_string(),
            rk_req(sid, mode),
        )
        .await
    }

    async fn rk_state(state: &ServerState, user: &TempUser, sid: &str) -> (Option<FirstTurn>, trustee_core::types::WorkflowState, String) {
        let (session_arc, _) = state.get_session(&user.key, sid).await.unwrap();
        let s = session_arc.lock().await;
        (s.first_turn.clone(), s.workflow_state, s.input.clone())
    }

    async fn rk_item(state: &ServerState, user: &TempUser, sid: &str) -> crate::state::SessionListItem {
        state
            .list_sessions(&user.key)
            .await
            .into_iter()
            .find(|i| i.session_id == sid)
            .expect("the session is on the live listing")
    }

    /// §1 (fixture a, compressed): `mode: "async"` answers AcceptedAsync with
    /// the turn PENDING — the 202 precedes the prep — and the ENGINE then
    /// moves it (Running at the spawn; the end settles it). The ack is never
    /// the signal: the listing carries the engine-set state.
    #[tokio::test]
    async fn ruling_k_async_arm_is_accepted_before_the_prep_and_the_engine_runs_the_turn() {
        let state = fresh_state_with_config();
        let user = TempUser::new("rk-202");
        let sid = state.create_session(&user.key, None, None).await.expect("create session");

        let out = rk_command(&state, &user, &sid, Some("async")).await.expect("accepted");
        assert_eq!(out, CommandOutcome::AcceptedAsync);

        let (ft, ws, input) = rk_state(&state, &user, &sid).await;
        if ft == Some(FirstTurn::Pending) {
            // The ack-time state: pending, Idle (nothing spawned yet), inputs stamped.
            assert_eq!(ws, trustee_core::types::WorkflowState::Idle);
            assert!(input.contains("standing start"), "the inputs ride the session: {input:?}");
        }

        // The prep (mint → permit → loader) is fast here; the spawn moves Pending → Running.
        let mut ft = ft;
        for _ in 0..200 {
            ft = rk_state(&state, &user, &sid).await.0;
            if !matches!(ft, Some(FirstTurn::Pending) | None) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            matches!(ft, Some(FirstTurn::Running) | Some(FirstTurn::Failed { .. })),
            "the engine spawned the turn (or its own end settled it): {ft:?}"
        );
        let item = rk_item(&state, &user, &sid).await;
        assert_eq!(item.first_turn.as_deref(), ft.as_ref().map(|f| f.as_str()), "the listing is the signal");
        assert_eq!(item.first_turn_reason.as_deref(), ft.as_ref().and_then(|f| f.reason()));
    }

    /// 0.23.28 THE ASYNC-ARM KEY PIN (nghr 0f3b29ca, Blocker — owner-found):
    /// the class, not the instance. The dispatch pins the binding's key in the
    /// USER_KEY_OVERRIDE task-local around the REQUEST path; `tokio::spawn`
    /// starts its task with an EMPTY task-local scope, so a prep that resolved
    /// the key INSIDE the task built the loader for the RAW caller key (the
    /// token's SPN) — a key with no materialized config → the GLOBAL default
    /// (browsermcp-only, 9 tools: every async-arm session's first turn in the
    /// field). The fix resolves the effective key BEFORE the spawn
    /// (capture-before-spawn, [`spawn_async_prep`]). Here the session belongs
    /// to the PINNED key, the command arrives under the RAW key inside the
    /// dispatch scope, and the GLOBAL default and the pinned overlay name
    /// DIFFERENT servers: the prep must build for the PINNED key with the
    /// USER's toolset, and the RAW key must never own an entry.
    #[tokio::test]
    async fn ruling_k_async_prep_builds_the_loader_for_the_dispatch_pinned_key() {
        // The GLOBAL default names one server; the pinned overlay names another.
        let mut state = fresh_state_with_config();
        state.config_toml = Some(format!(
            "{CONFIG_TOML}\n[mcp]\nenabled = true\n\n[[mcp.servers]]\nname = \"browsermcp\"\nurl = \"http://127.0.0.1:9/sse\"\n"
        ));
        let pinned = TempUser::new("rk-pinned");
        let pinned_home = dirs::home_dir()
            .expect("HOME available in test env")
            .join(".trustee")
            .join("users")
            .join(trustee_core::user_hash(&pinned.key));
        std::fs::create_dir_all(pinned_home.join("config")).expect("create the pinned config dir");
        std::fs::write(
            pinned_home.join("config").join("trustee.toml"),
            "[mcp]\nenabled = true\n\n[[mcp.servers]]\nname = \"fleet\"\nurl = \"http://127.0.0.1:9/other\"\n",
        )
        .expect("write the pinned overlay");
        let raw = TempUser::new("rk-raw");
        let sid = state
            .create_session(&pinned.key, None, None)
            .await
            .expect("create session");
        let (session_arc, _ws) = state.get_session(&pinned.key, &sid).await.unwrap();
        let (ws_tx, _rx) = tokio::sync::broadcast::channel::<String>(64);
        let token_store = Arc::new(pep::MemoryTokenStore::new());

        // THE MECHANISM, pinned (why this is not a tautology): the override is
        // live on the request path and GONE inside a bare tokio::spawn.
        let raw_key = raw.key.clone();
        let pinned_key = pinned.key.clone();
        let (on_path, in_spawn) = crate::state::in_dispatch_scope(&pinned_key, async {
            let on_path = crate::state::effective_user_key(&raw_key);
            let in_spawn = tokio::spawn(async move { crate::state::effective_user_key(&raw_key) })
                .await
                .expect("join");
            (on_path, in_spawn)
        })
        .await;
        assert_eq!(on_path, pinned_key, "the request path resolves to the binding's key");
        assert_eq!(in_spawn, raw.key, "a bare spawn sees NO override — the defect's mechanism");

        // The dispatch exactly as xagent.rs runs it: the scope pins the binding's
        // key, the handler receives the RAW caller key, the session is the
        // pinned key's. The async arm answers 202 and preps off the request path.
        let out = crate::state::in_dispatch_scope(&pinned_key, async {
            execute_command_inner(
                &state,
                &axum::http::HeaderMap::new(),
                &session_arc,
                &ws_tx,
                &token_store,
                &raw.key,
                sid.clone(),
                rk_req(&sid, Some("async")),
            )
            .await
        })
        .await
        .expect("accepted");
        assert_eq!(out, CommandOutcome::AcceptedAsync);

        // The prep sets the loader BEFORE it spawns the turn (Pending → Running).
        let mut ft = rk_state(&state, &pinned, &sid).await.0;
        for _ in 0..200 {
            if !matches!(ft, Some(FirstTurn::Pending) | None) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            ft = rk_state(&state, &pinned, &sid).await.0;
        }
        assert!(
            matches!(ft, Some(FirstTurn::Running) | Some(FirstTurn::Failed { .. })),
            "the prep completed and the engine spawned the turn: {ft:?}"
        );

        // THE CLASS ASSERTIONS: the PINNED key owns the loader, with the USER's
        // toolset; the RAW caller key owns nothing.
        let entry = state
            .mcp_loaders
            .get(&trustee_core::user_hash(&pinned.key))
            .expect("the prep built the loader for the PINNED (binding) key, not the raw caller key");
        let names: Vec<String> = entry
            .loader
            .as_ref()
            .expect("a real loader (DOWN servers still build)")
            .server_statuses
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(
            names,
            vec!["fleet".to_string()],
            "the USER's toolset (the pinned overlay), never the global default's"
        );
        assert!(
            state.mcp_loaders.get(&trustee_core::user_hash(&raw.key)).is_none(),
            "the RAW caller key (no materialized config) must never own a loader entry"
        );
    }

    /// CPO RULING ADD619 (2) — THE WIRE LEG (nghr 175bbe1d): the live listing's
    /// envelope carries the workflow semaphore's capacity beside its free
    /// count — `{permits_max, permits_free}` on the ONE surface thq reads
    /// (the health JSON stays `{status, version}`). RED on the tree without
    /// the cure: the envelope carries the two keys nowhere.
    #[tokio::test]
    async fn ruling_add619_the_live_listing_publishes_permits_max_and_free_on_its_envelope() {
        let state = fresh_state_with_config().with_max_concurrent_workflows(8);
        let user = TempUser::new("add619-listing");
        let _sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");
        let resp = list_live_sessions(
            axum::extract::State(state.clone()),
            axum::http::HeaderMap::new(),
        )
        .await
        .expect("the live listing answers");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            v["permits_max"], 8,
            "the envelope names the semaphore's capacity: {v}"
        );
        assert_eq!(
            v["permits_free"], 8,
            "a fresh state holds every permit free: {v}"
        );
        assert!(
            v["sessions"].is_array(),
            "the listing itself is unchanged: {v}"
        );

        // A permit taken is a permit not free — the number is the semaphore's own.
        let _permit = state
            .workflow_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("acquire");
        let resp = list_live_sessions(
            axum::extract::State(state.clone()),
            axum::http::HeaderMap::new(),
        )
        .await
        .expect("the live listing answers");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["permits_free"], 7, "one permit held → 7 free: {v}");
        assert_eq!(
            v["permits_max"], 8,
            "the capacity does not move with use: {v}"
        );
    }

    /// ADD570 (fixture b′, the engine leg): a prep that never reaches `running`
    /// inside the deadline is a FAILURE by the engine's own hand —
    /// `first_turn = failed "prep timeout"`, inputs cleared, the Idle shell
    /// left for the reconciler's §3 leg; the late prep STANDS DOWN and
    /// releases its permit (no zombie, no second spawn).
    /// CPO RULING ADD619 (2): this saturated fixture IS the queued class — the
    /// deadline fires while the prep still waits on the permit, so the reason
    /// carries the queued suffix (`prep timeout — queued for a permit`); the
    /// reconciler reads it as a capacity WAIT, never a start failure. RED on
    /// the tree without the split: the plain `prep timeout` (the pin's form
    /// moved with the cure; the control is the reason contract's own pin).
    #[tokio::test]
    async fn ruling_k_prep_deadline_writes_failed_and_the_late_prep_stands_down() {
        let state = fresh_state_with_config()
            .with_max_concurrent_workflows(0) // the saturated 8-permit class: the prep waits forever
            .with_prep_timeout_for_test(std::time::Duration::from_millis(80));
        let user = TempUser::new("rk-bprime");
        let sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");

        let out = rk_command(&state, &user, &sid, Some("async"))
            .await
            .expect("accepted");
        assert_eq!(out, CommandOutcome::AcceptedAsync);
        let (ft, ws, input) = rk_state(&state, &user, &sid).await;
        assert_eq!(
            ft,
            Some(FirstTurn::Pending),
            "blocked on the permit → pending"
        );
        assert_eq!(ws, trustee_core::types::WorkflowState::Idle);
        assert!(!input.is_empty());

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (ft, ws, input) = rk_state(&state, &user, &sid).await;
        assert_eq!(
            ft,
            Some(FirstTurn::Failed {
                reason: "prep timeout — queued for a permit".into()
            }),
            "ADD619 (2): the deadline fired while queued on the permit — the reason names the WAIT"
        );
        assert_eq!(ws, trustee_core::types::WorkflowState::Idle);
        assert!(
            input.is_empty(),
            "the pending inputs are cleared with the prep"
        );

        let item = rk_item(&state, &user, &sid).await;
        assert_eq!(item.first_turn.as_deref(), Some("failed"));
        assert_eq!(
            item.first_turn_reason.as_deref(),
            Some("prep timeout — queued for a permit"),
            "the live listing carries the split verbatim — the reconciler reads THIS"
        );
        assert_eq!(item.workflow_state, "Idle");

        // The permit frees LATER: the waiting prep must not spawn into the settled session.
        state.workflow_semaphore.add_permits(1);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let (ft, ws, _) = rk_state(&state, &user, &sid).await;
        assert_eq!(
            ws,
            trustee_core::types::WorkflowState::Idle,
            "nothing spawned"
        );
        assert_eq!(
            ft,
            Some(FirstTurn::Failed {
                reason: "prep timeout — queued for a permit".into()
            }),
            "the verdict stands"
        );
        assert_eq!(
            state.workflow_semaphore.available_permits(),
            1,
            "the stood-down prep released its permit"
        );
        assert_eq!(
            state.list_sessions(&user.key).await.len(),
            1,
            "the shell stays for the §3 leg — the engine never destroys it"
        );
    }

    /// CPO RULING ADD619 (2) / ADD621 M3 — THE HUNG PATH ON THE WIRE (the
    /// CONTROL of the queued class, driven to the listing; the CPO's gate
    /// found the hung branch had no wire pin): the permit IS acquired and the
    /// loader never completes inside the deadline → the deadline fires with
    /// the flag SET → the plain ADD570 reason `prep timeout` (NO suffix) on the
    /// session AND on the live listing — the reconciler's start-failed + G1
    /// class; the hung prep HOLDS its permit while it hangs and the late
    /// loader STANDS DOWN, releasing it, nothing spawned. The lever: the
    /// user's loader single-flight lock, pre-held by the test — the prep
    /// acquires the free permit, then blocks at the loader build.
    /// RED by plant when the deadline reads the flag wrong (`acquired = false`
    /// → the queued suffix on a hung prep → the pin reads it; the saturated
    /// fixture above reads the opposite plant).
    #[tokio::test]
    async fn ruling_add619_m3_the_hung_prep_keeps_the_plain_reason_on_the_wire() {
        let state = fresh_state_with_config()
            .with_prep_timeout_for_test(std::time::Duration::from_millis(80));
        let user = TempUser::new("m3-hung");
        let sid = state
            .create_session(&user.key, None, None)
            .await
            .expect("create session");
        let effective = crate::state::effective_user_key(&user.key);
        let user_hash = trustee_core::user_hash(&effective);
        let lock = state
            .mcp_build_locks
            .entry(user_hash)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let guard = lock.lock().await; // the loader build blocks HERE, past the permit

        let out = rk_command(&state, &user, &sid, Some("async"))
            .await
            .expect("accepted");
        assert_eq!(out, CommandOutcome::AcceptedAsync);
        let (ft, _, _) = rk_state(&state, &user, &sid).await;
        assert_eq!(ft, Some(FirstTurn::Pending), "pending until the deadline");

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (ft, ws, input) = rk_state(&state, &user, &sid).await;
        assert_eq!(
            ft,
            Some(FirstTurn::Failed {
                reason: "prep timeout".into()
            }),
            "M3: the deadline fired AFTER the permit was acquired — the plain reason, NO suffix"
        );
        assert_eq!(ws, trustee_core::types::WorkflowState::Idle);
        assert!(input.is_empty(), "the pending inputs are cleared with the prep");
        let item = rk_item(&state, &user, &sid).await;
        assert_eq!(item.first_turn.as_deref(), Some("failed"));
        assert_eq!(
            item.first_turn_reason.as_deref(),
            Some("prep timeout"),
            "the live listing carries the HUNG class verbatim — the reconciler's control reads THIS"
        );
        assert!(
            !trustee_core::types::is_prep_timeout_queued(
                item.first_turn_reason.as_deref().unwrap_or_default()
            ),
            "the reader never reads the hung form as the capacity WAIT"
        );
        assert_eq!(
            state.workflow_semaphore.available_permits(),
            crate::state::DEFAULT_WORKFLOW_PERMITS - 1,
            "the hung prep HOLDS its permit while the loader hangs"
        );

        // The loader frees LATER: the stood-down prep releases its permit; nothing spawns.
        drop(guard);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (ft, ws, _) = rk_state(&state, &user, &sid).await;
        assert_eq!(ws, trustee_core::types::WorkflowState::Idle, "nothing spawned");
        assert_eq!(
            ft,
            Some(FirstTurn::Failed {
                reason: "prep timeout".into()
            }),
            "the verdict stands"
        );
        assert_eq!(
            state.workflow_semaphore.available_permits(),
            crate::state::DEFAULT_WORKFLOW_PERMITS,
            "the stood-down prep released its permit"
        );
    }

    /// §3/§4 (fixture b, the engine leg): inside the prep window the session
    /// is BUSY — a second async command AND a sync command are both 409; one
    /// turn at a time is structural, never a second spawn.
    #[tokio::test]
    async fn ruling_k_double_start_is_a_structural_409_inside_the_prep_window() {
        let state = fresh_state_with_config().with_max_concurrent_workflows(0);
        let user = TempUser::new("rk-dbl");
        let sid = state.create_session(&user.key, None, None).await.expect("create session");
        assert_eq!(rk_command(&state, &user, &sid, Some("async")).await.unwrap(), CommandOutcome::AcceptedAsync);
        assert_eq!(rk_state(&state, &user, &sid).await.0, Some(FirstTurn::Pending));

        let (status, body) = rk_command(&state, &user, &sid, Some("async")).await.expect_err("second async");
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("First turn pending"), "{body}");
        let (status, _) = rk_command(&state, &user, &sid, None).await.expect_err("sync into a pending turn");
        assert_eq!(status, StatusCode::CONFLICT);
    }

    /// §5 (compat): the sync default is byte-unchanged — Accepted, the spawn
    /// under the lock as before, and NO first_turn state recorded.
    #[tokio::test]
    async fn ruling_k_sync_default_records_no_first_turn_state() {
        let state = fresh_state_with_config();
        let user = TempUser::new("rk-sync");
        let sid = state.create_session(&user.key, None, None).await.expect("create session");
        let out = rk_command(&state, &user, &sid, None).await.expect("sync accepted");
        assert_eq!(out, CommandOutcome::Accepted);
        let (ft, ws, _) = rk_state(&state, &user, &sid).await;
        assert_eq!(ft, None, "the sync path never stamps first_turn");
        assert_eq!(ws, trustee_core::types::WorkflowState::Running, "spawned synchronously, as before");
        let item = rk_item(&state, &user, &sid).await;
        assert_eq!(item.first_turn, None);
        assert_eq!(item.first_turn_reason, None);
    }
}
