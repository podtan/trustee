//! Session state — core agent session without any UI concerns.
//!
//! This struct holds all the state shared between frontends (TUI, API, Web):
//! output lines, input, workflow state, config, resume info, MCP servers, etc.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use abk::cli::ResumeInfo;
use abk::context::RunContext;

use std::sync::atomic::{AtomicU8, Ordering};

use crate::types::{
    AutoHandoffConfig, BuildInfo, FirstTurn, McpServerInfo, McpServerStatus, TuiMessage,
    WorkflowState,
};

/// Truncate a first-command string into a display session name.
///
/// Never slices by raw byte index: non-ASCII scripts (Persian, Arabic, CJK,
/// emoji, …) are multi-byte in UTF-8 and a fixed byte cut can land mid-
/// character, which PANICS ("byte index is not a char boundary") inside the
/// tokio worker and poisons the session mutex (nghr 811ed903).
///
/// Semantics: ≤ 80 CHARS → returned unchanged (pure-ASCII behavior is
/// byte-for-byte identical to the original implementation); > 80 chars →
/// truncated at the last char boundary at or before byte 77, plus "...".
pub fn truncate_session_name(command: &str) -> String {
    if command.chars().count() <= 80 {
        command.to_string()
    } else {
        let end = command
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i <= 77)
            .last()
            .unwrap_or(0);
        format!("{}...", &command[..end])
    }
}

/// Core session state for the Trustee agent.
///
/// One text/markdown file attachment on a user command.
///
/// The content is already decoded UTF-8 (the API layer validates before the
/// session ever sees it). Rendered into the LLM turn as opencode-style
/// synthetic text: a header line + a fenced block, so text files ride the
/// same wire form as the user's own words — no provider-side file protocol
/// needed.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TextFileAttachment {
    /// Declared MIME type ("text/plain" or "text/markdown").
    pub mime: String,
    /// Original file name (display + fence info string).
    pub filename: String,
    /// Decoded UTF-8 file content.
    pub content: String,
}

/// Longest run of backticks in `content` — used to pick a closing fence
/// longer than anything the file itself contains, so fenced content can
/// never escape its own block.
fn longest_backtick_run(content: &str) -> usize {
    let mut max = 0;
    let mut run = 0;
    for c in content.chars() {
        if c == '`' {
            run += 1;
            max = max.max(run);
        } else {
            run = 0;
        }
    }
    max
}

/// Fence string for a fenced block wrapping `content`: at least three
/// backticks, longer when the content itself contains fences.
fn fence_for(content: &str) -> String {
    "`".repeat(3.max(longest_backtick_run(content) + 1))
}

/// Compose the LLM-visible task text: the user's command plus each text
/// file as an opencode-style synthetic block — header line (name, mime,
/// size) + fenced content. The visible transcript keeps echoing the RAW
/// command; only the model sees the composed form.
pub fn compose_task_with_text_files(command: &str, files: &[TextFileAttachment]) -> String {
    if files.is_empty() {
        return command.to_string();
    }
    let mut composed = String::with_capacity(command.len() + 64);
    composed.push_str(command);
    for f in files {
        let fence = fence_for(&f.content);
        let info = match f.filename.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => ext,
            _ => "text",
        };
        composed.push_str(&format!(
            "\n\n[Attached file: {} ({}, {} bytes)]\n{}{}\n{}\n{}",
            f.filename,
            f.mime,
            f.content.len(),
            fence,
            info,
            f.content,
            fence,
        ));
    }
    composed
}

/// Holds all state that is independent of the presentation layer (TUI, API, Web).
/// Frontend crates compose this struct and add their own UI-specific fields.
pub struct Session {
    /// Input buffer for user commands
    pub input: String,
    /// Pre-loaded image attachments (multimodal) for the next command.
    /// Consumed by `execute_command` and attached to the initial user turn;
    /// callers (API/web) fill this before invoking `execute_command`.
    pub input_images: Vec<umf::chatml::ImageAttachment>,
    /// Pre-loaded text/markdown file attachments for the next command.
    /// Same lifecycle as `input_images`: callers fill before
    /// `execute_command`; consumed exactly once. Composed into the task
    /// text as fenced synthetic blocks.
    pub input_text_files: Vec<TextFileAttachment>,
    /// Output log lines
    pub output_lines: Vec<String>,
    /// Sender for messages from async workflows (clone and pass to workflow runners)
    pub workflow_tx: mpsc::UnboundedSender<TuiMessage>,
    /// Current workflow lifecycle state
    pub workflow_state: WorkflowState,
    /// Configuration TOML for ABK workflows
    pub config_toml: Option<String>,
    /// Secrets for ABK workflows
    pub secrets: Option<HashMap<String, String>>,
    /// Build info for ABK workflows
    pub build_info: Option<BuildInfo>,
    /// Resume info from the last completed task for session continuity
    pub resume_info: Option<ResumeInfo>,
    /// Saved resume_info before execute_command consumes it; restored if task
    /// is cancelled before producing a real checkpoint (mistake-ENTER recovery).
    pub backup_resume_info: Option<ResumeInfo>,
    /// Latest todo list from LLM todowrite tool
    pub todo_lines: Vec<String>,
    /// Cancellation token for aborting the current workflow
    pub cancel_token: CancellationToken,
    /// Command buffered by user during cancellation wind-down.
    pub pending_command: Option<String>,
    /// Whether a session handoff (Ctrl+H) should fire once the current workflow cancels.
    pub handoff_pending: bool,
    /// In-flight spinner entries: (tool_name, output_lines_index, hint).
    pub pending_tool_lines: Vec<(String, usize, Option<String>)>,
    /// Current context token count (updated from ApiCallStarted events).
    pub current_context_tokens: usize,
    /// Auto-handoff configuration parsed from [tui.auto_handoff].
    pub auto_handoff: AutoHandoffConfig,
    /// MCP server statuses received from agent init
    pub mcp_servers: Vec<McpServerInfo>,
    /// Whether the session should quit
    pub should_quit: bool,
    /// Whether auto-scroll is enabled (follows new output)
    pub auto_scroll: bool,

    // --- TMU Phase 1: Stateless Core ---
    /// Agent name for checkpoint/token paths (replaces ABK_AGENT_NAME env var).
    /// Defaults to "trustee". Set from config at startup.
    pub agent_name: String,
    /// Per-session token store (None = FileTokenStore fallback).
    /// When set, MCP credential flows use this instead of file-based storage.
    pub token_store: Option<Arc<dyn pep::token_store::TokenStore>>,

    /// Per-user MCP loader (16C), resolved lazily by trustee-api at dispatch
    /// time and injected into the workflow's RunContext so abk constructs the
    /// Agent with `McpSource::Prebuilt` — zero per-task MCP reconnects.
    /// `None` = not resolved (legacy per-task construction) or MCP disabled.
    #[cfg(feature = "registry-mcp-token")]
    pub mcp_loader: Option<std::sync::Arc<abk::agent::McpToolLoader>>,
    #[cfg(not(feature = "registry-mcp-token"))]
    pub mcp_loader: Option<()>,

    // --- Project/Session Identity (backward compatible, all None = old behavior) ---
    /// Storage partition key (replaces path hash). None = hash(working_dir)
    pub project_id: Option<String>,
    /// Human-readable project name. None = directory name
    pub project_name: Option<String>,
    /// Storage directory name (replaces timestamp slug). None = auto-generate
    pub session_id: Option<String>,
    /// Human-readable session name. None = no description
    pub session_name: Option<String>,
    /// Per-user home directory for checkpoint storage. None = default ~/.{agent_name}/
    /// Set to ~/.trustee/users/{user_hash}/ for per-user isolation in web mode.
    pub home_dir: Option<std::path::PathBuf>,

    /// Concurrency permit — held while a workflow is running.
    /// When the workflow completes (state → Idle), this is dropped,
    /// releasing the permit back to the global semaphore.
    /// None when no workflow is running or when concurrency limiting is disabled.
    pub workflow_permit: Option<tokio::sync::OwnedSemaphorePermit>,

    /// Optional agent identity content (e.g. fetched from Fame).
    /// When set, prepended to `lifecycle.system_template` in the config
    /// clone inside `execute_command()` and `trigger_handoff()`.
    /// None = use the config's default system template.
    pub identity: Option<String>,

    /// THE LOADER-DOWN NOTICE (Rahnama ruling b08be309, CPO Ruling V
    /// corroboration 352aaefb, 2026-12-24): set by the engine at the spawn
    /// whenever the MCP loader bound with `(DOWN)` servers — a session is
    /// born with a REDUCED tool surface and, before this field, was told
    /// nothing (the fail-silent class; rahnama's s270 specimen). A STANDING
    /// condition, not an event: the engine sets it on every command whose
    /// loader has DOWN servers and clears it when none do; `execute_command`
    /// prepends it to the system template beside the identity on every run
    /// it is set, so the agent knows its own surface at birth and for as
    /// long as the reduction persists. Engine-owned — never client-set.
    pub surface_notice: Option<String>,

    /// Optional model override for the next command.
    /// When set, `[llm.providers.{model}]` from the config TOML is injected
    /// into `[llm.provider]` before creating the agent, switching the LLM
    /// for that command. Consumed per-command (cleared after injection).
    /// None = use the default `[llm.provider]`.
    pub model: Option<String>,

    /// RULING K / ADD569-570 (the async arm contract §2): the session's
    /// FIRST turn as an engine-set state — `None` until an async arm is
    /// accepted (202 → `Pending`), then moved only by the engine: the
    /// spawn (`Running`), the workflow end (`Complete` / `Failed`), the
    /// engine-owned prep deadline (`Failed { "prep timeout" }`), or the
    /// resume path after an engine restart (`Failed { "engine restart" }`).
    /// Read on the live listing + snapshot; never written from outside.
    pub first_turn: Option<FirstTurn>,

    // --- Handoff rotation (post 0.9.16 bugs) ---
    /// Set to true immediately before the post-handoff briefing execute, so
    /// `execute_command` treats that run as a rotation rather than a fresh
    /// session: it derives a new chain identity but does NOT clear the
    /// visible transcript (Bug 2). Cleared once the rotation is handled.
    pub rotating_from_handoff: bool,
    /// True while the current chain identity was born from a handoff briefing
    /// and no user command has run in it yet (Bug 4). While true, handoff is
    /// blocked entirely (manual + auto) to prevent briefing-of-briefing loops.
    /// Cleared on the first user-initiated command.
    pub briefing_born: bool,
    /// Monotonic count of handoff rotations this session has performed.
    /// Surfaced in live-session listings so the UI can show lineage
    /// (Bug 5: "name rotated silently" → "name · ↻2").
    pub handoff_count: u32,

    /// Shared compaction-status handle (abk 0.21.4).
    ///
    /// The session owns the handle and threads a clone through the run's
    /// `RunContext`; abk's compaction loop stamps `in_progress`/`started_at`
    /// while a summarization run is in flight and records the durable `last`
    /// trace on completion. trustee-api reads it in the live-session payload
    /// so consoles can show "compacting…" state that survives a refresh
    /// (the /compact command never enters the transcript — it is intercepted
    /// before becoming a task message).
    pub compaction_status: abk::resume::SharedCompactionStatus,
}

impl Session {
    /// Create a new Session with default state and a fresh message channel.
    ///
    /// Returns `(Session, Receiver)` so the caller can own the receiver
    /// without locking the session (prevents deadlock in async drain loops).
    pub fn new() -> (Self, mpsc::UnboundedReceiver<TuiMessage>) {
        let (workflow_tx, workflow_rx) = mpsc::unbounded_channel();
        let session = Self {
            input: String::new(),
            output_lines: Vec::new(),
            workflow_tx,
            workflow_state: WorkflowState::Idle,
            config_toml: None,
            secrets: None,
            build_info: None,
            resume_info: None,
            backup_resume_info: None,
            todo_lines: Vec::new(),
            cancel_token: CancellationToken::new(),
            input_images: Vec::new(),
            input_text_files: Vec::new(),
            pending_command: None,
            handoff_pending: false,
            pending_tool_lines: Vec::new(),
            current_context_tokens: 0,
            auto_handoff: AutoHandoffConfig::default(),
            mcp_servers: Vec::new(),
            should_quit: false,
            auto_scroll: true,
            agent_name: "trustee".to_string(),
            token_store: None,
            mcp_loader: None,
            project_id: None,
            project_name: None,
            session_id: None,
            session_name: None,
            home_dir: None,
            workflow_permit: None,
            identity: None,
            surface_notice: None,
            model: None,
            first_turn: None,
            rotating_from_handoff: false,
            briefing_born: false,
            handoff_count: 0,
            compaction_status: std::sync::Arc::new(std::sync::Mutex::new(
                abk::resume::CompactionStatus::default(),
            )),
        };
        (session, workflow_rx)
    }

    /// RULING K §2 — settle an in-flight first turn at the workflow end.
    /// `Running` is the only state this moves (a prep-deadline or restart
    /// `Failed` already written is never overwritten by a late end signal;
    /// `Complete` is written only here). Clears the in-flight marker.
    fn settle_first_turn<F: FnOnce(&str) -> FirstTurn>(&mut self, to: F, reason: &str) {
        if self.first_turn == Some(FirstTurn::Running) {
            self.first_turn = Some(to(reason));
            self.clear_first_turn_marker();
            // THE ANCHORED WARN (CPO RULING ADD605's legibility candidate —
            // thq 0.15.25's brief): a first turn that RAN and failed is
            // journal-LOUD at the engine. The W369 class — 17 of 19 natural
            // first turns dead on the provider's 429 — left NO engine line:
            // abk's three streaming retries sit below the INFO/WARN floor, and
            // thq's fate read ~18 min later was the only trace ("a computed
            // reason that is not logged is the silent class this stack has
            // paid for twice"). ONE WARN per failed first turn: the session ·
            // its name (the reconciler's trigger + profile) · the agent · the
            // reason verbatim (the provider's status rides it). The fate's
            // READING stays thq's (the ladder); this is the engine's own
            // record of what it wrote. The Complete settle stays silent.
            if matches!(self.first_turn, Some(FirstTurn::Failed { .. })) {
                tracing::warn!(
                    "first turn failed: session {} (agent {}, name {}) — the engine wrote first_turn=failed: {}",
                    self.session_id.as_deref().unwrap_or("<no id>"),
                    self.agent_name,
                    self.session_name.as_deref().unwrap_or("<unnamed>"),
                    reason
                );
            }
        }
    }

    /// RULING K §2 — the on-disk in-flight marker: `{home}/first-turn-running/
    /// {chain}` exists exactly while an async-armed first turn is Running.
    /// The process-local state dies with the engine; the marker lets the
    /// resume path name the kill ("engine restart") on the rebuilt session.
    /// `None` without a user home or a chain id (tests, legacy sessions).
    fn first_turn_marker_path(&self) -> Option<std::path::PathBuf> {
        let home = self.home_dir.as_deref()?;
        let chain = self.session_id.as_deref()?;
        Some(home.join("first-turn-running").join(chain))
    }

    fn write_first_turn_marker(&self) {
        if let Some(p) = self.first_turn_marker_path() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&p, b"running\n") {
                tracing::debug!("first-turn marker not written ({}): {}", p.display(), e);
            }
        }
    }

    fn clear_first_turn_marker(&self) {
        if let Some(p) = self.first_turn_marker_path() {
            let _ = std::fs::remove_file(&p);
        }
    }

    /// RULING K §2 — the RESUME path's leg: called on a session rebuilt from
    /// a checkpoint chain. A surviving in-flight marker means the engine
    /// process died with the first turn Running — the rebuilt session
    /// carries `Failed { "engine restart" }` (never a silent reset to
    /// nothing). Returns true when the marker was found.
    pub fn mark_first_turn_killed_by_restart(&mut self) -> bool {
        let Some(p) = self.first_turn_marker_path() else {
            return false;
        };
        if !p.exists() {
            return false;
        }
        let _ = std::fs::remove_file(&p);
        self.first_turn = Some(FirstTurn::Failed {
            reason: "engine restart".to_string(),
        });
        true
    }

    /// Parse auto-handoff configuration from the stored config TOML.
    pub fn parse_auto_handoff_config(&mut self) {
        if let Some(ref config_toml) = self.config_toml {
            self.auto_handoff = crate::config::parse_auto_handoff_config(config_toml);
        }
    }

    /// Handle messages from async workflows.
    ///
    /// This processes all workflow lifecycle events, output updates, and state transitions.
    /// Returns `true` if the caller should check for pending commands/handoffs after.
    pub fn handle_workflow_message(&mut self, msg: TuiMessage) {
        match msg {
            TuiMessage::WorkflowCancelled => {
                self.output_lines.push("⏹ Workflow cancelled".to_string());
                self.output_lines.push("".to_string());
                self.workflow_state = WorkflowState::Cancelling;
                // RULING K §2: a cancelled first turn never produced the
                // standing start's answer — the engine records the failure.
                self.settle_first_turn(|r| FirstTurn::Failed { reason: r.to_string() }, "cancelled");
            }
            TuiMessage::OutputLine(line) => {
                self.output_lines.push(line);
            }
            TuiMessage::StreamDelta(delta) => {
                if let Some(last) = self.output_lines.last_mut() {
                    last.push_str(&delta);
                } else {
                    self.output_lines.push(delta);
                }
            }
            TuiMessage::ReasoningDelta(delta) => {
                if let Some(last) = self.output_lines.last_mut() {
                    if !last.starts_with('\x01') {
                        last.insert(0, '\x01');
                    }
                    last.push_str(&delta);
                } else {
                    self.output_lines.push(format!("\x01{}", delta));
                }
            }
            TuiMessage::WorkflowCompleted => {
                self.output_lines.push("✓ Workflow completed".to_string());
                self.output_lines.push("".to_string());
                if self.workflow_state == WorkflowState::Running {
                    self.workflow_state = WorkflowState::Cancelling;
                }
                // abk 0.21.4 defensive clear: the compaction loop clears its
                // own in_progress stamp, but a cancel-mid-compaction aborts
                // the run task before that clear runs — the workflow-end
                // boundary is the session-owned backstop (last is kept).
                if let Ok(mut s) = self.compaction_status.lock() {
                    s.in_progress = false;
                    s.started_at = None;
                    s.reason = None;
                }
                // RULING K §2: the ONLY `Complete` writer — the engine's own
                // workflow end. A zombie (turn dead, state complete) is
                // impossible by construction.
                self.settle_first_turn(|_| FirstTurn::Complete, "complete");
            }
            TuiMessage::WorkflowError(err) => {
                // RULING K §2: settle BEFORE the reason moves into the line.
                self.settle_first_turn(
                    |r| FirstTurn::Failed { reason: r.to_string() },
                    &err,
                );
                self.output_lines.push(format!("✗ Error: {}", err));
                self.output_lines.push("".to_string());
                if self.workflow_state == WorkflowState::Running {
                    self.workflow_state = WorkflowState::Cancelling;
                }
                // Same defensive clear as WorkflowCompleted (cancel/abort backstop).
                if let Ok(mut s) = self.compaction_status.lock() {
                    s.in_progress = false;
                    s.started_at = None;
                    s.reason = None;
                }
            }
            TuiMessage::TodoUpdate(content) => {
                self.todo_lines = content.lines().map(|l| l.to_string()).collect();
            }
            TuiMessage::ToolPending { tool_name, hint } => {
                let label = match &hint {
                    Some(h) => format!("⠋ {} {}", tool_name, h),
                    None => format!("⠋ {}", tool_name),
                };
                let idx = self.output_lines.len();
                self.output_lines.push(label);
                self.pending_tool_lines.push((tool_name, idx, hint));
            }
            TuiMessage::ToolDone {
                tool_name,
                success,
                hint,
            } => {
                let status = if success { "✓" } else { "✗" };
                if let Some(pos) = self
                    .pending_tool_lines
                    .iter()
                    .position(|(n, _, _)| *n == tool_name)
                {
                    let (_, idx, pending_hint) = self.pending_tool_lines.remove(pos);
                    let h = hint.or(pending_hint);
                    let label = match &h {
                        Some(h) => format!("{} {} {}", status, tool_name, h),
                        None => format!("{} {}", status, tool_name),
                    };
                    if idx < self.output_lines.len() {
                        self.output_lines[idx] = label;
                        return;
                    }
                    self.output_lines.push(label);
                } else {
                    let label = match &hint {
                        Some(h) => format!("{} {} {}", status, tool_name, h),
                        None => format!("{} {}", status, tool_name),
                    };
                    self.output_lines.push(label);
                }
            }
            TuiMessage::ResumeInfo(info) => {
                if self.workflow_state == WorkflowState::Cancelling && info.is_none() {
                    self.resume_info = self.backup_resume_info.take();
                } else if info.is_some() {
                    // Only overwrite with a valid resume_info.
                    // Don't let ResumeInfo(None) clobber a valid Some that was
                    // set by an earlier incremental checkpoint message — this
                    // happens when the error/cancel path fails to create a
                    // final checkpoint but earlier checkpoints exist.
                    self.resume_info = info;
                    self.backup_resume_info = None;
                }
                // If info is None and we're not cancelling, keep existing resume_info.

                // Capture session_id from resume_info so it persists for the
                // lifetime of this conversation. This is immutable — once ABK
                // assigns it, we never change it.
                if let Some(ref ri) = self.resume_info {
                    if self.session_id.is_none() {
                        self.session_id = Some(ri.session_id.clone());
                    }
                }

                if self.workflow_state == WorkflowState::Cancelling {
                    self.workflow_state = WorkflowState::Idle;
                    // Release the concurrency permit when the workflow finishes.
                    self.workflow_permit = None;
                }
                if self.resume_info.is_some() {
                    if std::env::var("RUST_LOG")
                        .map(|v| v.to_lowercase().contains("debug"))
                        .unwrap_or(false)
                    {
                        self.output_lines.push(
                            "🔄 Session preserved — next command will continue this session"
                                .to_string(),
                        );
                    }
                }
                if self.workflow_state == WorkflowState::Idle && self.handoff_pending {
                    self.handoff_pending = false;
                    self.trigger_handoff(String::new());
                } else if let Some(cmd) = self.pending_command.take() {
                    self.input = cmd;
                    self.execute_command();
                }
            }
            TuiMessage::ContextTokensUpdated(count) => {
                self.current_context_tokens = count;
                if self.auto_handoff.enabled
                    && count >= self.auto_handoff.context_threshold
                    && self.workflow_state == WorkflowState::Running
                    && !self.handoff_pending
                    && self.resume_info.is_some()
                    // Bug 4: never auto-handoff a briefing-born chain — a large
                    // briefing inflating the context would chain handoffs into a
                    // briefing-of-briefing loop. Auto-handoff only re-arms after
                    // a real user command has run in this chain.
                    && !self.briefing_born
                {
                    self.handoff_pending = true;
                    self.cancel_token.cancel();
                    self.workflow_state = WorkflowState::Cancelling;
                    self.output_lines.push(format!(
                        "🔄 Auto-handoff: cancelling workflow, context tokens ({}) ≥ threshold ({})",
                        count, self.auto_handoff.context_threshold
                    ));
                }
            }
            TuiMessage::McpServerStatus {
                name,
                connected,
                tool_count,
                error,
            } => {
                let status = if connected {
                    McpServerStatus::Connected
                } else {
                    McpServerStatus::Failed
                };
                if let Some(existing) = self.mcp_servers.iter_mut().find(|s| s.name == name) {
                    existing.status = status;
                    existing.tool_count = tool_count;
                    existing.error = error;
                } else {
                    self.mcp_servers.push(McpServerInfo {
                        name,
                        status,
                        tool_count,
                        error,
                    });
                }
            }
            TuiMessage::HandoffReady(briefing) => {
                self.workflow_state = WorkflowState::Idle;
                self.resume_info = None;
                // Capture the pre-rotation chain id so the rotation event can
                // tell clients exactly which chain was replaced (Bug 1).
                let old_session_id = self.session_id.clone();
                // Clear session identity so execute_command generates fresh
                // session_id/session_name for the new post-handoff session.
                self.session_id = None;
                self.session_name = None;
                // Rotation markers (Bugs 2/4): preserve the transcript across
                // the identity switch, and mark the new chain as briefing-born
                // so it can't immediately hand off again (briefing-of-briefing
                // loop) until a real user command runs in it.
                self.rotating_from_handoff = true;
                self.briefing_born = true;
                self.handoff_count += 1;
                self.input = briefing;
                self.execute_command();
                // execute_command derives the new chain id synchronously —
                // broadcast the explicit rotation event so clients adopt the
                // new identity without inferring it from ResumeInfo (Bug 1).
                let _ = self.workflow_tx.send(TuiMessage::SessionRotated {
                    old: old_session_id,
                    new: self.session_id.clone(),
                });
            }
            TuiMessage::SessionRotated { .. } => {
                // Identity rotation already applied in-place by the
                // HandoffReady handler. This event is for external clients
                // (web/torpi consoles) — nothing to do in session state.
            }
            TuiMessage::HandoffFailed => {
                // Briefing unavailable — session continuity was already restored
                // by the ResumeInfo(Some) that precedes this message. Return to
                // Idle so the user can retry or continue manually (Bug 5/8).
                self.workflow_state = WorkflowState::Idle;
                self.output_lines.push(
                    "✗ Handoff briefing unavailable — session preserved, try again.".to_string(),
                );
                self.output_lines.push("".to_string());
            }
            TuiMessage::SessionTitleUpdated(title) => {
                // LLM-generated title has arrived — update the session name.
                self.session_name = Some(title);
            }
        }
        if self.auto_scroll {
            // Signal to frontend that it should scroll to bottom.
            // Frontend reads auto_scroll flag directly.
        }
    }

    /// Execute the current command in the input buffer.
    ///
    /// Spawns an async ABK workflow task, clears the input buffer, and sets
    /// workflow_state to Running.
    pub fn execute_command(&mut self) {
        let command = self.input.trim().to_string();

        if self.workflow_state != WorkflowState::Idle {
            self.pending_command = Some(command);
            self.output_lines
                .push("⏳ Previous workflow finishing — command queued".to_string());
            self.input.clear();
            return;
        }

        let is_continuation = self.resume_info.is_some();

        // Rotation gate (Bug 2): the post-handoff briefing execute is a
        // "fresh chain" run (resume_info == None) but NOT a fresh session —
        // the user's visible transcript must survive the identity switch.
        // Take the flag so it applies exactly once, to this run.
        let rotating_from_handoff = self.rotating_from_handoff;
        self.rotating_from_handoff = false;

        // Bug 4: the first command that is NOT the briefing run itself is a
        // real user command — the briefing-born lock lifts and handoff
        // (manual and auto) re-arms for this chain.
        if !rotating_from_handoff {
            self.briefing_born = false;
        }

        // Transcript gate (Bug 2): never wipe the visible transcript for a
        // session that has rotated its chain identity. This covers the
        // briefing run itself (rotating_from_handoff) AND any later command
        // that lands on the non-continuation path (e.g. after a failed
        // checkpoint) — a rotated session is one logical conversation, not a
        // fresh one.
        if !is_continuation && !rotating_from_handoff && self.handoff_count == 0 {
            self.output_lines.clear();
        }
        // Identity derivation: applies to EVERY non-continuation run (fresh
        // session OR handoff rotation) — a rotated session must get its new
        // chain id immediately so the SessionRotated event can carry it.
        if !is_continuation {
            // Auto-derive session_id and session_name from the first command
            // if not explicitly set. The session_id uses timestamp + UUID suffix
            // (session_YYYY_MM_DD_HH_MM_{uuid8}) for uniqueness across all
            // interfaces. The session_name is a human-readable display name
            // (truncated command text).
            if self.session_id.is_none() {
                let timestamp = chrono::Utc::now().format("%Y_%m_%d_%H_%M");
                let uuid_suffix = uuid::Uuid::new_v4().simple().to_string();
                let uuid8 = &uuid_suffix[..8];
                self.session_id = Some(format!("session_{}_{}", timestamp, uuid8));
            }
            if self.session_name.is_none() {
                self.session_name = Some(truncate_session_name(&command));
            }
        }

        self.output_lines.push(format!("> {}", command));

        // Multimodal: take (not clone) pending image attachments — they apply
        // to THIS command only, like the command text itself.
        let input_images = std::mem::take(&mut self.input_images);
        if !input_images.is_empty() {
            self.output_lines
                .push(format!("📎 {} image attachment(s)", input_images.len()));
        }

        // Text/markdown file attachments: same one-command lifecycle.
        // The transcript echoes the RAW command; the composed text (with
        // fenced file blocks) is what the model receives.
        let input_text_files = std::mem::take(&mut self.input_text_files);
        if !input_text_files.is_empty() {
            self.output_lines
                .push(format!("📎 {} file attachment(s)", input_text_files.len()));
        }
        let task_text = compose_task_with_text_files(&command, &input_text_files);

        let config_toml = match &self.config_toml {
            Some(c) => c.clone(),
            None => {
                self.output_lines
                    .push("✗ Error: Configuration not loaded".to_string());
                self.output_lines.push("".to_string());
                return;
            }
        };

        // Inject identity into the config clone if present.
        let config_toml = inject_identity(config_toml, &self.identity);
        // Inject the loader-DOWN surface notice (a standing condition while
        // the session's loader carries DOWN servers — see `surface_notice`).
        let config_toml = inject_surface_notice(config_toml, &self.surface_notice);

        // Inject model override (select from [llm.providers.{model}]) if present.
        let model_override = self.model.take();
        let config_toml = inject_model(config_toml, model_override);

        let secrets = self.secrets.clone().unwrap_or_default();
        // Clone secrets for post-completion title generation (secrets are moved into run_task below)
        let title_secrets = secrets.clone();
        let build_info = self.build_info.clone();
        let tx = self.workflow_tx.clone();

        let agent_name = self.agent_name.clone();
        let token_store = self.token_store.clone();
        let project_id = self.project_id.clone();
        let project_name = self.project_name.clone();
        let session_id = self.session_id.clone();
        let session_name = self.session_name.clone();
        let home_dir = self.home_dir.clone();
        let mcp_loader = self.mcp_loader.clone();
        let compaction_status = self.compaction_status.clone();

        self.backup_resume_info = self.resume_info.clone();
        let resume_info = self.resume_info.take();

        self.workflow_state = WorkflowState::Running;
        self.auto_scroll = true;

        // RULING K §2: an async-armed first turn crosses Pending → Running
        // HERE — the spawn is the engine's own act, and the chain id is
        // derived by now (the marker names it). The in-flight marker lets
        // the resume path name the restart kill after the process dies.
        if self.first_turn == Some(FirstTurn::Pending) {
            self.first_turn = Some(FirstTurn::Running);
            self.write_first_turn_marker();
        }

        self.cancel_token = CancellationToken::new();
        let child_token = self.cancel_token.clone();

        let (resume_tx, mut resume_rx) = mpsc::unbounded_channel();

        let resume_forward_tx = tx.clone();
        tokio::spawn(async move {
            while let Some(info) = resume_rx.recv().await {
                resume_forward_tx.send(TuiMessage::ResumeInfo(info)).ok();
            }
        });

        tokio::spawn(async move {
            let tui_sink: abk::orchestration::output::SharedSink =
                Arc::new(crate::session::TuiForwardSink::new(tx.clone()));

            // Build RunContext from session fields for stateless operation
            let mut run_ctx = RunContext::new().with_agent_name(agent_name.clone());

            // Set home_dir for per-user isolation if provided
            if let Some(ref dir) = home_dir {
                run_ctx = run_ctx.with_home_dir(dir.clone());
            }

            // Set project identity if any field is provided
            if project_id.is_some() || project_name.is_some() {
                run_ctx = run_ctx.with_project(abk::context::ProjectIdentity {
                    id: project_id.unwrap_or_else(|| "default".to_string()),
                    name: project_name,
                });
            }

            // Set session identity if any field is provided
            if session_id.is_some() || session_name.is_some() {
                run_ctx = run_ctx.with_session(abk::context::SessionIdentity {
                    id: session_id.unwrap_or_else(|| "default".to_string()),
                    name: session_name,
                });
            }

            #[cfg(feature = "registry-mcp-token")]
            {
                if let Some(ref ts) = token_store {
                    run_ctx = run_ctx.with_token_store(ts.clone());
                }
            }

            // 16C: inject the shared per-user MCP loader so Agent
            // construction performs ZERO MCP network I/O (abk 0.16 McpSource::Prebuilt).
            #[cfg(feature = "registry-mcp-token")]
            if let Some(loader) = &mcp_loader {
                run_ctx = run_ctx.with_mcp_loader(loader.clone());
            }

            // abk 0.21.4: thread the shared compaction-status handle through
            // the run context — abk's compaction loop stamps in_progress/
            // started_at while a summarization run is in flight and records
            // the durable last trace on completion; trustee-api reads the
            // same handle in the live payload (console "compacting…" banner).
            run_ctx = run_ctx.with_compaction_status(compaction_status);

            // Run the entire workflow inside a TUI-mode scope and a
            // per-task logger scope. This replaces the old process-global
            // set_tui_mode()/init_global_logger() mutations with task-local
            // scopes, enabling safe concurrent multi-user operation.
            let scope_logger = {
                abk::observability::Logger::with_agent_name(
                    None::<&std::path::Path>,
                    Some("INFO"),
                    Some(&agent_name),
                )
                .unwrap_or_else(|_| abk::observability::Logger::new(None, Some("INFO")).unwrap())
            };

            let result = abk::observability::with_logger(scope_logger, async {
                abk::observability::with_tui_mode(true, async {
                    abk::cli::run_task_from_raw_config(
                        &config_toml,
                        secrets,
                        build_info,
                        &task_text,
                        // Multimodal: web/API callers pass pre-loaded sidecar
                        // entries here; THQ-dispatched text-only commands
                        // arrive with an empty vec.
                        Vec::new(),
                        input_images,
                        Some(tui_sink),
                        resume_info,
                        Some(resume_tx),
                        Some(child_token),
                        Some(&run_ctx),
                    )
                    .await
                })
                .await
            })
            .await;

            let task_result = result.unwrap_or_else(|e| abk::cli::TaskResult {
                success: false,
                error: Some(e.to_string()),
                // resume_info will be None here, but the on_checkpoint channel
                // may have already delivered a valid ResumeInfo via TuiMessage.
                // The ResumeInfo handler now ignores None when a valid Some exists,
                // so this None won't clobber the earlier incremental checkpoint.
                resume_info: None,
            });

            let msg = if task_result.success {
                TuiMessage::WorkflowCompleted
            } else {
                TuiMessage::WorkflowError(task_result.error.unwrap_or_default())
            };

            // Capture session_id from resume_info before it's moved into the channel
            let title_session_id = task_result
                .resume_info
                .as_ref()
                .map(|ri| ri.session_id.clone());

            tx.send(msg).ok();
            tx.send(TuiMessage::ResumeInfo(task_result.resume_info))
                .ok();

            // Solution B: After successful completion, spawn a lightweight LLM call
            // to generate a descriptive session title. The title is:
            // 1. Persisted to session_metadata.json on disk via persist_session_title
            // 2. Sent via SessionTitleUpdated message (updates in-memory session_name)
            // Only fires if the title hasn't been LLM-set yet.
            // Fire-and-forget — errors don't affect the session.
            if task_result.success {
                let title_tx = tx.clone();
                let title_config = config_toml.clone();
                let title_command = command.clone();
                let title_ctx = run_ctx.clone();

                tokio::spawn(async move {
                    // Only generate titles for truly fresh sessions.
                    // Check the disk: if session already has checkpoints from prior
                    // runs, or description is already set, skip.
                    if let Some(ref sid) = title_session_id {
                        if !abk::cli::should_generate_title(&title_ctx, sid, &title_command).await {
                            return;
                        }
                    } else {
                        return; // No session ID — can't safely persist
                    }

                    // Small delay to ensure checkpoint metadata writes complete first
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                    // Re-check after delay (checkpoint may have written metadata)
                    if let Some(ref sid) = title_session_id {
                        if !abk::cli::should_generate_title(&title_ctx, sid, &title_command).await {
                            return;
                        }
                    }

                    match abk::cli::generate_session_title(
                        &title_config,
                        title_secrets,
                        &title_command,
                    )
                    .await
                    {
                        Ok(Some(title)) => {
                            // Persist to disk + remote
                            if let Some(ref sid) = title_session_id {
                                if let Err(e) = abk::cli::persist_session_title(
                                    &title_ctx,
                                    &title_config,
                                    sid,
                                    &title,
                                )
                                .await
                                {
                                    let _ = e; // non-fatal
                                }
                            }
                            // Update in-memory session name for live WS clients
                            title_tx.send(TuiMessage::SessionTitleUpdated(title)).ok();
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = e;
                        }
                    }
                });
            }
        });

        self.input.clear();
    }

    /// Request a session handoff through the safe state-machine entry point.
    ///
    /// Mirrors the TUI Ctrl+H behavior:
    /// - Idle → trigger the handoff immediately
    /// - Running → cancel the workflow, fire handoff once it stops
    /// - Cancelling → queue handoff for when it stops
    ///
    /// This prevents any caller (web button, API, future MCP tool) from
    /// spawning a briefing task concurrently with a running workflow
    /// (Bugs 1/2/5).
    pub fn request_handoff(&mut self, hint: String) {
        // Bug 4: a session born from a handoff briefing cannot hand off again
        // before a user command has run in it. Manual double-triggers during
        // handoff investigation spawned two extra chains in 3 minutes; the
        // second briefing was literally about the first briefing. Explicit
        // user action may re-arm it only after real work has happened.
        if self.briefing_born {
            self.workflow_tx
                .send(TuiMessage::OutputLine(
                    "ℹ Handoff unavailable — this session started from a handoff briefing. Run a command first.".to_string(),
                ))
                .ok();
            return;
        }
        match self.workflow_state {
            WorkflowState::Idle => self.trigger_handoff(hint),
            WorkflowState::Running => {
                self.cancel_token.cancel();
                self.workflow_state = WorkflowState::Cancelling;
                self.handoff_pending = true;
                // Broadcast via the message channel so live UI (web/TUI) sees
                // the status immediately. A direct output_lines.push() would
                // only appear after a page refresh (output_lines is served via
                // the /api/v1/session poll, not pushed over WebSocket).
                self.workflow_tx
                    .send(TuiMessage::OutputLine(
                        "⏹ Cancelling before handoff...".to_string(),
                    ))
                    .ok();
            }
            WorkflowState::Cancelling => {
                self.handoff_pending = true;
            }
        }
    }

    /// Trigger a session handoff.
    ///
    /// Runs a single LLM call using the current session's resume_info to generate
    /// a briefing. On completion, sends `TuiMessage::HandoffReady(briefing)`.
    ///
    /// This is the internal Idle-only entry point. Callers that may be invoked
    /// while a workflow is running should use [`Session::request_handoff`].
    pub fn trigger_handoff(&mut self, hint: String) {
        // Belt-and-braces guard: never run a briefing concurrently with a
        // workflow (Bug 1). request_handoff handles the Running/Cancelling
        // states; direct callers must be Idle.
        if self.workflow_state != WorkflowState::Idle {
            self.output_lines
                .push("⏳ Workflow still running — handoff will fire after it stops".to_string());
            return;
        }
        // Bug 4 (defense in depth): request_handoff already rejects this, but
        // trigger_handoff is also reachable from the handoff_pending path —
        // never hand off a chain that hasn't seen a user command yet.
        if self.briefing_born {
            self.output_lines
                .push("ℹ Handoff unavailable — this session started from a handoff briefing. Run a command first.".to_string());
            return;
        }
        if self.resume_info.is_none() {
            self.output_lines
                .push("ℹ Nothing to hand off — run a task first".to_string());
            return;
        }

        let config_toml = match &self.config_toml {
            Some(c) => c.clone(),
            None => {
                self.output_lines
                    .push("✗ Error: Configuration not loaded".to_string());
                return;
            }
        };

        // Inject identity into the config clone if present.
        let config_toml = inject_identity(config_toml, &self.identity);
        // The loader-DOWN surface notice rides the briefing run too (the
        // handoff's run uses the session's loader — a reduced surface is a
        // stated condition for the successor identity as well).
        let config_toml = inject_surface_notice(config_toml, &self.surface_notice);

        // Inject model override for handoff briefing (use same model as the session).
        let model_override = self.model.clone();
        let config_toml = inject_model(config_toml, model_override);

        let tx = self.workflow_tx.clone();
        let agent_name = self.agent_name.clone();
        let project_id = self.project_id.clone();
        let project_name = self.project_name.clone();
        let session_id = self.session_id.clone();
        let session_name = self.session_name.clone();
        let home_dir = self.home_dir.clone();

        // Preserve resume_info so a failed briefing can restore the session
        // instead of losing all continuity (Bug 4/8).
        let backup_resume_info = self.resume_info.clone();
        let resume_info = match self.resume_info.take() {
            Some(ri) => ri,
            None => {
                // Already checked is_none() above — defensive only.
                self.output_lines
                    .push("ℹ Nothing to hand off — run a task first".to_string());
                return;
            }
        };

        self.workflow_state = WorkflowState::Running;
        self.auto_scroll = true;
        self.cancel_token = CancellationToken::new();

        // Broadcast via the message channel so live UI (web/TUI) sees the
        // status line immediately. A direct output_lines.push() would only
        // appear after a page refresh (output_lines is served via the
        // /api/v1/session poll, not pushed over WebSocket). The drain task
        // pushes this line to output_lines (via handle_workflow_message) AND
        // broadcasts StateChanged(Running) + OutputLine to WS clients.
        self.workflow_tx
            .send(TuiMessage::OutputLine(
                "🔀 Generating session handoff briefing...".to_string(),
            ))
            .ok();

        tokio::spawn(async move {
            let base = "Output a session handoff briefing in at most 300 lines. \
                 Do NOT use any tools. The FIRST line must be exactly: \
                 \"Session Title: <a concise descriptive title of this work, maximum 50 characters>\" \
                 — nothing else on that line. The rest of the briefing must include: \
                 the FULL ABSOLUTE PATH of every \
                 project/repository being worked on (e.g. /Projects/Foo/bar — never \
                 omit the leading path), all project/task/workstream UUIDs referenced, \
                 every file created or modified with its full absolute path, all \
                 commands run and their outcomes, the current state of the work, any \
                 blockers, and the exact next action to take. \
                 Output ONLY the briefing text — the title line first, then the body, \
                 with no other headers, preamble, or closing remarks.";
            let prompt = if hint.is_empty() {
                base.to_string()
            } else {
                format!("{base}\n\nIn the briefing also consider: {hint}")
            };

            // Build RunContext for stateless operation — same fields as execute_command
            let mut run_ctx = RunContext::new().with_agent_name(agent_name.clone());

            // Set home_dir for per-user isolation
            if let Some(ref dir) = home_dir {
                run_ctx = run_ctx.with_home_dir(dir.clone());
            }

            // Set project identity if any field is provided
            if project_id.is_some() || project_name.is_some() {
                run_ctx = run_ctx.with_project(abk::context::ProjectIdentity {
                    id: project_id.unwrap_or_else(|| "default".to_string()),
                    name: project_name,
                });
            }

            // Set session identity if any field is provided
            if session_id.is_some() || session_name.is_some() {
                run_ctx = run_ctx.with_session(abk::context::SessionIdentity {
                    id: session_id.unwrap_or_else(|| "default".to_string()),
                    name: session_name,
                });
            }

            // Run inside per-task logger + TUI-mode scope (task-local, not process-global)
            let scope_logger =
                abk::observability::Logger::with_agent_name(None, Some("INFO"), Some(&agent_name))
                    .unwrap_or_else(|_| {
                        abk::observability::Logger::new(None, Some("INFO")).unwrap()
                    });

            // Single direct LLM call — no agentic workflow loop. This is the fix
            // for the session-bricking bug: the full workflow ran tools, looped
            // on the large history, and never completed.
            let result = abk::observability::with_logger(scope_logger, async {
                abk::observability::with_tui_mode(true, async {
                    abk::cli::generate_handoff_briefing(
                        &config_toml,
                        &run_ctx,
                        &resume_info,
                        &prompt,
                    )
                    .await
                })
                .await
            })
            .await;

            match result {
                Ok(briefing) if !briefing.trim().is_empty() => {
                    tx.send(TuiMessage::HandoffReady(briefing)).ok();
                }
                _ => {
                    // Briefing unavailable (LLM failure, truncation, cancel).
                    // Restore session continuity and surface the failure —
                    // NEVER auto-execute a garbage fallback string (Bug 8).
                    tx.send(TuiMessage::ResumeInfo(backup_resume_info)).ok();
                    tx.send(TuiMessage::HandoffFailed).ok();
                }
            }
        });
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new().0
    }
}

/// Prepend agent identity to `lifecycle.system_template` in the config TOML.
///
/// If `identity` is `None` or empty, returns the config unchanged.
/// On parse/serialize failure, returns the config unchanged (best-effort).
fn inject_identity(config_toml: String, identity: &Option<String>) -> String {
    match identity.as_ref().filter(|s| !s.is_empty()) {
        Some(identity) => prepend_to_system_template(config_toml, identity),
        None => config_toml,
    }
}

/// THE LOADER-DOWN NOTICE (Rahnama ruling b08be309): the engine's plain-words
/// notice naming the MCP servers that failed to bind, prepended to the system
/// template beside the identity for every run it is set — the agent is told
/// its own reduced surface instead of discovering it as missing verbs.
fn inject_surface_notice(config_toml: String, notice: &Option<String>) -> String {
    match notice.as_ref().filter(|s| !s.is_empty()) {
        Some(notice) => prepend_to_system_template(config_toml, notice),
        None => config_toml,
    }
}

/// Prepend `text` to `[lifecycle].system_template` in the config clone
/// (creating the section when absent) — the single home of the system-prefix
/// mechanism shared by the identity and the surface notice.
fn prepend_to_system_template(config_toml: String, text: &str) -> String {
    let Ok(mut table) = config_toml.parse::<toml::Value>() else {
        return config_toml;
    };

    let lifecycle = table.get_mut("lifecycle").and_then(|v| v.as_table_mut());

    if let Some(lifecycle) = lifecycle {
        let existing = lifecycle
            .get("system_template")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let combined = format!("{}\n\n{}", text, existing);
        lifecycle.insert("system_template".to_string(), toml::Value::String(combined));
    } else {
        // No [lifecycle] section — create one with just the text as template.
        let mut ltable = toml::value::Table::new();
        ltable.insert(
            "system_template".to_string(),
            toml::Value::String(text.to_string()),
        );
        if let Some(table) = table.as_table_mut() {
            table.insert("lifecycle".to_string(), toml::Value::Table(ltable));
        }
    }

    toml::to_string(&table).unwrap_or(config_toml)
}

/// Override the model for the next command.
///
/// `model` is a LITERAL model string (e.g. "GLM-4.7-Flash", "gpt-4o"),
/// not necessarily a provider key. Resolution order:
///
/// 1. If it matches a KEY in `[llm.providers.*]` → swap to that provider,
///    use its default model.
/// 2. Else if it appears in some named provider's `models` list (or equals
///    its `model`) → swap to that provider AND set that model on it.
/// 3. Else — set it as the `model` on the current provider. This lets users
///    pass any model name their endpoint accepts even if unlisted.
///
/// If `model` is `None`, the config is returned unchanged.
fn inject_model(config_toml: String, model: Option<String>) -> String {
    let Some(model_name) = model.as_ref().filter(|s| !s.is_empty()) else {
        return config_toml;
    };

    let Ok(mut table) = config_toml.parse::<toml::Value>() else {
        return config_toml;
    };

    let llm = match table.get_mut("llm").and_then(|v| v.as_table_mut()) {
        Some(l) => l,
        None => return config_toml,
    };

    // Helper: is this named-provider entry a real provider (vs ambiguous)?
    let looks_like_provider = |v: &toml::Value| -> bool {
        v.as_table()
            .map(|t| {
                t.contains_key("base_url") || t.contains_key("api_key") || t.contains_key("models")
            })
            .unwrap_or(false)
    };
    // Helper: does this entry offer this model?
    let offers_model = |v: &toml::Value| -> bool {
        v.get("models")
            .and_then(|m| m.as_array())
            .map(|arr| arr.iter().any(|m| m.as_str() == Some(model_name)))
            .unwrap_or(false)
            || v.get("model").and_then(|m| m.as_str()) == Some(model_name.as_str())
    };

    let providers = llm.get("providers").cloned();

    // Case 1: model_name is a provider KEY → swap, keep provider's default model.
    if let Some(ref ps) = providers {
        if let Some(selected) = ps.get(model_name.as_str()) {
            if looks_like_provider(selected) {
                let mut selected = selected.clone();
                if let Some(st) = selected.as_table_mut() {
                    st.entry("provider_type".to_string())
                        .or_insert_with(|| toml::Value::String("openai".to_string()));
                }
                llm.insert("provider".to_string(), selected);
                return toml::to_string(&table).unwrap_or(config_toml);
            }
        }
    }

    // Case 2: model_name is OFFERED by some named provider → swap + set model.
    if let Some(ref ps) = providers {
        if let Some(ptable) = ps.as_table() {
            for (_key, entry) in ptable {
                if looks_like_provider(entry) && offers_model(entry) {
                    let mut selected = entry.clone();
                    if let Some(st) = selected.as_table_mut() {
                        st.insert("model".to_string(), toml::Value::String(model_name.clone()));
                        st.entry("provider_type".to_string())
                            .or_insert_with(|| toml::Value::String("openai".to_string()));
                    }
                    llm.insert("provider".to_string(), selected);
                    return toml::to_string(&table).unwrap_or(config_toml);
                }
            }
        }
    }

    // Case 3: literal model string — set it on the current provider.
    if let Some(provider) = llm.get_mut("provider").and_then(|p| p.as_table_mut()) {
        provider.insert("model".to_string(), toml::Value::String(model_name.clone()));
    }

    toml::to_string(&table).unwrap_or(config_toml)
}
///
/// Includes a 3-state atomic state machine (IDLE/REASONING/CONTENT) that
/// inserts blank separator lines when transitioning between reasoning and
/// content streams, so the frontend can distinguish them visually.
pub struct TuiForwardSink {
    tx: mpsc::UnboundedSender<TuiMessage>,
    stream_state: AtomicU8,
}

/// Stream state machine constants.
const STREAM_IDLE: u8 = 0;
const STREAM_REASONING: u8 = 1;
const STREAM_CONTENT: u8 = 2;

impl TuiForwardSink {
    pub fn new(tx: mpsc::UnboundedSender<TuiMessage>) -> Self {
        Self {
            tx,
            stream_state: AtomicU8::new(STREAM_IDLE),
        }
    }
}

impl abk::orchestration::output::OutputSink for TuiForwardSink {
    fn emit(&self, event: abk::orchestration::output::OutputEvent) {
        use abk::orchestration::output::OutputEvent;

        let msg = match event {
            OutputEvent::StreamingChunk { delta } => {
                if delta.is_empty() {
                    return;
                }
                let prev = self.stream_state.swap(STREAM_CONTENT, Ordering::Relaxed);
                if prev != STREAM_CONTENT {
                    let _ = self.tx.send(TuiMessage::OutputLine(String::new()));
                }
                let _ = self.tx.send(TuiMessage::StreamDelta(delta));
                return;
            }

            OutputEvent::LlmResponse { text, model } => {
                TuiMessage::OutputLine(format!("[{}] {}", model, text))
            }

            OutputEvent::Info { message } => {
                // Suppress noisy/no-value messages from ABK
                if message.contains("API call completed successfully") {
                    return;
                }
                TuiMessage::OutputLine(message)
            }

            OutputEvent::WorkflowStarted { task_description } => {
                TuiMessage::OutputLine(format!("🚀 Workflow started: {}", task_description))
            }

            OutputEvent::WorkflowCompleted { reason, iterations } => {
                TuiMessage::OutputLine(format!(
                    "✅ Workflow completed after {} iterations: {}",
                    iterations, reason
                ))
            }

            OutputEvent::IterationStarted {
                iteration,
                context_tokens,
            } => {
                let _ = self
                    .tx
                    .send(TuiMessage::ContextTokensUpdated(context_tokens));
                TuiMessage::OutputLine(format!(
                    "📡 Iteration {} | Context = {} tokens",
                    iteration, context_tokens
                ))
            }

            OutputEvent::ApiCallStarted {
                call_number,
                model,
                tool_count,
                streaming,
                context_tokens,
                tool_tokens,
            } => {
                let mode = if streaming {
                    "Streaming"
                } else {
                    "Non-streaming"
                };
                let total = context_tokens + tool_tokens;
                let _ = self.tx.send(TuiMessage::ContextTokensUpdated(total));
                // Blank line separator before each API call for readability
                let _ = self.tx.send(TuiMessage::OutputLine(String::new()));
                TuiMessage::OutputLine(format!(
                    "🔥 API Call {} | Ctx={}({}+{}) | {} | Model: {} | Tools: {}",
                    call_number, total, context_tokens, tool_tokens, mode, model, tool_count
                ))
            }

            OutputEvent::ToolsExecuting { tool_names, hints } => {
                for (name, hint) in tool_names.into_iter().zip(hints.into_iter()) {
                    let _ = self.tx.send(TuiMessage::ToolPending {
                        tool_name: name,
                        hint,
                    });
                }
                self.stream_state.store(STREAM_IDLE, Ordering::Relaxed);
                return;
            }

            OutputEvent::ToolCompleted {
                tool_name,
                success,
                content,
                description,
            } => {
                if tool_name == "todowrite" && success {
                    let _ = self.tx.send(TuiMessage::TodoUpdate(content.clone()));
                }
                let hint = description;
                let _ = self.tx.send(TuiMessage::ToolDone {
                    tool_name,
                    success,
                    hint,
                });
                self.stream_state.store(STREAM_IDLE, Ordering::Relaxed);
                return;
            }

            OutputEvent::Error { message, context } => {
                if let Some(ctx) = context {
                    TuiMessage::OutputLine(format!("❌ Error: {} — {}", message, ctx))
                } else {
                    TuiMessage::OutputLine(format!("❌ Error: {}", message))
                }
            }

            OutputEvent::ReasoningChunk { delta } => {
                if delta.is_empty() {
                    return;
                }
                let prev = self.stream_state.swap(STREAM_REASONING, Ordering::Relaxed);
                if prev != STREAM_REASONING {
                    let _ = self.tx.send(TuiMessage::OutputLine(String::new()));
                }
                let _ = self.tx.send(TuiMessage::ReasoningDelta(delta));
                return;
            }

            OutputEvent::McpServerStatus {
                name,
                connected,
                tool_count,
                error,
            } => {
                let _ = self.tx.send(TuiMessage::McpServerStatus {
                    name,
                    connected,
                    tool_count,
                    error,
                });
                return;
            }
        };

        self.stream_state.store(STREAM_IDLE, Ordering::Relaxed);
        let _ = self.tx.send(msg);
    }
}

#[cfg(test)]
mod inject_model_tests {
    use super::*;

    /// The abk 0.19 `danger_accept_invalid_certs` field must SURVIVE the
    /// model-override provider swap — inject_model clones raw toml tables,
    /// so any new provider field rides through untouched. This gate pins
    /// the pass-through contract: if a future refactor switches to typed
    /// struct rebuilds and drops unknown fields, this fails loudly.
    #[test]
    fn provider_swap_preserves_danger_accept_invalid_certs() {
        let config_toml = r#"
[llm.provider]
name = "cloud"
base_url = "https://api.openai.com/v1"
api_key = "${OPENAI_API_KEY}"
model = "gpt-4o"

[llm.providers.ninfer]
name = "ninfer"
provider_type = "openai"
base_url = "https://10.253.1.9/v1"
api_key = "${NINFER_API_KEY}"
model = "qwen3.8-27b"
models = ["qwen3.8-27b"]
danger_accept_invalid_certs = true
"#;

        // Case 1: model override = provider KEY → whole ninfer entry is
        // swapped into llm.provider — the TLS flag must ride along.
        let swapped = inject_model(config_toml.to_string(), Some("ninfer".to_string()));
        let table = swapped
            .parse::<toml::Value>()
            .expect("swapped config parses");
        let provider = table
            .get("llm")
            .and_then(|l| l.get("provider"))
            .and_then(|p| p.as_table())
            .expect("llm.provider present after key swap");
        assert_eq!(
            provider.get("base_url").and_then(|v| v.as_str()),
            Some("https://10.253.1.9/v1"),
            "swap selected the ninfer provider"
        );
        assert_eq!(
            provider
                .get("danger_accept_invalid_certs")
                .and_then(|v| v.as_bool()),
            Some(true),
            "TLS flag survives the provider swap"
        );

        // Case 3: literal model string → current provider is edited in
        // place; the flag (and everything else) must stay untouched.
        let literal = inject_model(config_toml.to_string(), Some("qwen3.8-27b".to_string()));
        let table = literal
            .parse::<toml::Value>()
            .expect("literal config parses");
        let providers = table
            .get("llm")
            .and_then(|l| l.get("providers"))
            .and_then(|p| p.get("ninfer"))
            .and_then(|p| p.as_table())
            .expect("providers table untouched by literal override");
        assert_eq!(
            providers
                .get("danger_accept_invalid_certs")
                .and_then(|v| v.as_bool()),
            Some(true),
            "TLS flag untouched in the providers table on literal override"
        );
    }
}

/// THE LOADER-DOWN NOTICE (Rahnama ruling b08be309): the notice must reach
/// the system template on every run it is set — beside the identity, ahead
/// of the configured template — and must be a no-op when absent or empty.
#[cfg(test)]
mod surface_notice_tests {
    use super::*;

    const NOTICE: &str = "⚠ MCP surface reduced: fame failed to bind (DOWN).";

    #[test]
    fn notice_is_prepended_ahead_of_the_configured_template() {
        let out = inject_surface_notice(
            "[lifecycle]\nsystem_template = \"You are an operator.\"\n".to_string(),
            &Some(NOTICE.to_string()),
        );
        let v = out.parse::<toml::Value>().unwrap();
        let template = v["lifecycle"]["system_template"].as_str().unwrap();
        assert!(template.starts_with(NOTICE), "notice leads: {template}");
        assert!(template.contains("You are an operator."), "template kept");
    }

    #[test]
    fn notice_and_identity_compose_notice_first_then_identity() {
        // The execute_command order: identity injected, then the notice —
        // so the notice (the newest, most urgent statement) LEADS the
        // template, the identity follows, the configured base comes last.
        let cfg = "[lifecycle]\nsystem_template = \"base\"\n".to_string();
        let out = inject_identity(cfg, &Some("IDENTITY".to_string()));
        let out = inject_surface_notice(out, &Some(NOTICE.to_string()));
        let v = out.parse::<toml::Value>().unwrap();
        let template = v["lifecycle"]["system_template"].as_str().unwrap();
        let (i, n, b) = (
            template.find("IDENTITY").unwrap(),
            template.find(NOTICE).unwrap(),
            template.find("base").unwrap(),
        );
        assert!(n < i && i < b, "notice → identity → base: {template}");
    }

    #[test]
    fn notice_absent_or_empty_is_a_no_op() {
        let cfg = "[lifecycle]\nsystem_template = \"base\"\n".to_string();
        assert_eq!(inject_surface_notice(cfg.clone(), &None), cfg);
        assert_eq!(
            inject_surface_notice(cfg.clone(), &Some("".to_string())),
            cfg
        );
    }

    #[test]
    fn notice_without_a_lifecycle_section_creates_it() {
        let out = inject_surface_notice("[agent]\nname = \"x\"\n".to_string(), &Some(NOTICE.to_string()));
        let v = out.parse::<toml::Value>().unwrap();
        assert_eq!(
            v["lifecycle"]["system_template"].as_str(),
            Some(NOTICE)
        );
        assert_eq!(v["agent"]["name"].as_str(), Some("x"), "rest intact");
    }

    #[test]
    fn a_new_session_carries_no_notice() {
        let (s, _rx) = Session::new();
        assert!(s.surface_notice.is_none(), "engine-owned, unset at birth");
    }
}

#[cfg(test)]
mod compose_task_tests {
    use super::*;

    fn file(mime: &str, filename: &str, content: &str) -> TextFileAttachment {
        TextFileAttachment {
            mime: mime.to_string(),
            filename: filename.to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn no_files_returns_command_unchanged() {
        assert_eq!(
            compose_task_with_text_files("do the thing", &[]),
            "do the thing"
        );
    }

    #[test]
    fn single_file_uses_standard_fence() {
        let out = compose_task_with_text_files(
            "summarize this",
            &[file("text/markdown", "notes.md", "# Hello\n\nworld")],
        );
        assert!(out.starts_with("summarize this"), "got: {}", out);
        assert!(
            out.contains("[Attached file: notes.md (text/markdown, 14 bytes)]"),
            "got: {}",
            out
        );
        assert!(out.contains("```md\n# Hello\n\nworld\n```"), "got: {}", out);
    }

    #[test]
    fn content_with_fences_grows_the_fence() {
        let content = "```rust\nfn main() {}\n```\ndone";
        let out = compose_task_with_text_files("check", &[file("text/plain", "code.txt", content)]);
        // Content contains 3-backtick runs → fence must be 4 backticks so
        // the file content cannot escape its own block.
        assert!(out.contains("````txt\n"), "got: {}", out);
        assert!(out.ends_with("\n````"), "got: {}", out);
    }

    #[test]
    fn extensionless_filename_falls_back_to_text_info_string() {
        let out = compose_task_with_text_files("read", &[file("text/plain", "Makefile", "all:")]);
        assert!(out.contains("```text\nall:\n```"), "got: {}", out);
    }

    #[test]
    fn multiple_files_preserve_order() {
        let out = compose_task_with_text_files(
            "compare",
            &[
                file("text/plain", "a.txt", "AAA"),
                file("text/markdown", "b.md", "BBB"),
            ],
        );
        let a = out.find("[Attached file: a.txt").expect("a header");
        let b = out.find("[Attached file: b.md").expect("b header");
        assert!(a < b, "files must appear in attachment order");
    }

    #[test]
    fn bytes_in_header_reflect_content_length() {
        let content = "héllo"; // 'é' is 2 bytes UTF-8 → 6 bytes total
        let out = compose_task_with_text_files("t", &[file("text/plain", "u.txt", content)]);
        assert!(out.contains("(text/plain, 6 bytes)"), "got: {}", out);
    }
}

#[cfg(test)]
mod compaction_status_tests {
    use super::*;

    /// abk 0.21.4: the session owns a shared compaction-status handle; the
    /// run's RunContext carries a CLONE of the same Arc (threaded in
    /// execute_command), so stamps made inside the run are visible to the
    /// session — and to trustee-api's live payload — without any polling.
    #[test]
    fn session_status_handle_is_shared_state() {
        let (mut session, _rx) = Session::new();
        assert!(!session.compaction_status.lock().unwrap().in_progress);

        // Simulate the run-side stamp (what abk's compaction loop does via
        // the RunContext handle clone).
        let run_side = session.compaction_status.clone();
        abk::agent::compaction::stamp_compaction_begin(Some(&run_side), "manual");
        assert!(session.compaction_status.lock().unwrap().in_progress);

        // The session-owned backstop on workflow end: in_progress clears,
        // the durable last trace survives.
        abk::agent::compaction::stamp_compaction_end(
            Some(&run_side),
            Some(&abk::agent::compaction::CompactionOutcome {
                tokens_before: 641_717,
                tokens_after: 169_970,
                summary_chars: 4_200,
                reason: "manual".to_string(),
            }),
        );
        {
            let s = session.compaction_status.lock().unwrap();
            assert!(!s.in_progress);
            let last = s.last.clone().expect("last trace recorded");
            assert_eq!(last.tokens_after, 169_970);
        }

        // The defensive clear on WorkflowCompleted/WorkflowError: in_progress
        // drops even when the run-side clear never ran (cancel-mid-compaction
        // aborts the task), and last is PRESERVED.
        abk::agent::compaction::stamp_compaction_begin(Some(&run_side), "auto");
        assert!(session.compaction_status.lock().unwrap().in_progress);
        session.handle_workflow_message(TuiMessage::WorkflowError("cancelled".to_string()));
        let s = session.compaction_status.lock().unwrap();
        assert!(
            !s.in_progress,
            "workflow-end backstop must clear in_progress"
        );
        assert!(s.last.is_some(), "backstop keeps the durable last trace");
    }
}

// ---------------------------------------------------------------------------
// RULING K / ADD569-570 — the async arm contract §2: first_turn is engine-set
// ---------------------------------------------------------------------------
#[cfg(test)]
mod ruling_k_first_turn_tests {
    use super::*;

    fn running() -> Session {
        let (mut s, _rx) = Session::new();
        s.first_turn = Some(FirstTurn::Running);
        s
    }

    /// §2: `complete` is written ONLY by the engine's own workflow end.
    #[test]
    fn complete_is_written_only_by_the_workflow_end() {
        let mut s = running();
        s.handle_workflow_message(TuiMessage::WorkflowCompleted);
        assert_eq!(s.first_turn, Some(FirstTurn::Complete));
    }

    /// §2: the engine's own error / cancel ends write `failed` with the reason.
    #[test]
    fn error_and_cancel_write_failed_with_their_reasons() {
        let mut s = running();
        s.handle_workflow_message(TuiMessage::WorkflowError("502 Bad Gateway".into()));
        assert_eq!(
            s.first_turn,
            Some(FirstTurn::Failed { reason: "502 Bad Gateway".into() })
        );
        let mut s = running();
        s.handle_workflow_message(TuiMessage::WorkflowCancelled);
        assert_eq!(
            s.first_turn,
            Some(FirstTurn::Failed { reason: "cancelled".into() })
        );
    }

    /// §2/ADD570: a turn already settled (the prep deadline's `failed`, or a
    /// sync session with no state) is never overwritten by a late end signal;
    /// `Pending` is the prep's, not the end's.
    #[test]
    fn a_settled_turn_is_never_overwritten_by_a_late_end() {
        let mut s = running();
        s.first_turn = Some(FirstTurn::Failed { reason: "prep timeout".into() });
        s.handle_workflow_message(TuiMessage::WorkflowCompleted);
        assert_eq!(
            s.first_turn,
            Some(FirstTurn::Failed { reason: "prep timeout".into() }),
            "the deadline's verdict stands"
        );

        let (mut s, _rx) = Session::new();
        s.handle_workflow_message(TuiMessage::WorkflowCompleted);
        assert_eq!(s.first_turn, None, "a sync session stays stateless");

        let (mut s, _rx) = Session::new();
        s.first_turn = Some(FirstTurn::Pending);
        s.handle_workflow_message(TuiMessage::WorkflowError("late".into()));
        assert_eq!(s.first_turn, Some(FirstTurn::Pending), "pending is the prep's to move");
    }

    /// §2: the in-flight marker names the restart kill on the resume path,
    /// is consumed once, and the engine's own end clears it.
    #[test]
    fn the_marker_names_the_restart_kill_and_the_end_clears_it() {
        let dir = std::env::temp_dir().join(format!(
            "rk-first-turn-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let marker_dir = dir.join("first-turn-running");
        std::fs::create_dir_all(&marker_dir).unwrap();
        let marker = marker_dir.join("chain-rk");

        let (mut s, _rx) = Session::new();
        s.home_dir = Some(dir.clone());
        s.session_id = Some("chain-rk".into());
        assert!(!s.mark_first_turn_killed_by_restart(), "no marker → nothing to name");
        assert_eq!(s.first_turn, None);

        // The engine died with the turn Running: the marker survived it.
        std::fs::write(&marker, b"running\n").unwrap();
        assert!(s.mark_first_turn_killed_by_restart());
        assert_eq!(
            s.first_turn,
            Some(FirstTurn::Failed { reason: "engine restart".into() })
        );
        assert!(!marker.exists(), "consumed on the restore");
        assert!(!s.mark_first_turn_killed_by_restart(), "named once, never twice");

        // The engine's own end clears the marker: no false restart kill later.
        let mut s = running();
        s.home_dir = Some(dir.clone());
        s.session_id = Some("chain-rk".into());
        std::fs::write(&marker, b"running\n").unwrap();
        s.handle_workflow_message(TuiMessage::WorkflowCompleted);
        assert!(!marker.exists(), "the end clears the in-flight marker");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod first_turn_warn_tests {
    use super::*;

    /// The capture (trustee-api's meter_tests pattern): a per-thread
    /// subscriber over a shared buffer.
    #[derive(Clone, Default)]
    struct BufCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    struct BufGuard(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufCapture {
        type Writer = BufGuard;
        fn make_writer(&'a self) -> Self::Writer {
            BufGuard(self.0.clone())
        }
    }

    impl std::io::Write for BufGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Run `run` under a per-thread INFO subscriber writing to a buffer;
    /// return the captured text.
    fn run_captured(run: impl FnOnce()) -> String {
        let buf = BufCapture::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::with_default(sub, || {
            // ORDER-DEPENDENCE, the complete mechanism (the CPO's ADD620/ADD621
            // findings: RED once in six, then once in three under load — the
            // capture EMPTY — while green in isolation; reproduced 1/500 at the
            // FIRST capture with sibling threads settling failed first turns):
            // a callsite's registration is a once-only race in tracing-core
            // 0.1.37 — `DefaultCallsite::register` takes the dispatcher list
            // as a snapshot, and a sibling's first hit under NO dispatcher
            // lands `Interest::never` AFTER this capture's last rebuild. The
            // rebuild below routes the capture's callsites under THIS default;
            // the WARM-UP the callers run first completes the registration
            // BEFORE the capture begins, so no first hit can overlap it
            // (0/3000 with the warm-up; the empty one is always the first).
            tracing_core::callsite::rebuild_interest_cache();
            run();
        });
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).expect("utf8")
    }

    /// THE ANCHORED WARN (CPO RULING ADD605's legibility candidate — rahnama's
    /// carried (1), thq 0.15.25's brief): a first turn that RAN and failed is
    /// journal-LOUD at the engine. The W369 class — 17 of 19 natural first turns
    /// dead on the provider's 429 — left NO engine line (abk's three streaming
    /// retries sit below the INFO/WARN floor); thq's fate read ~18 min later was
    /// the only trace ("a computed reason that is not logged is the silent
    /// class this stack has paid for twice"). ONE WARN per failed first turn:
    /// the session · its name (the reconciler's trigger + profile) · the agent
    /// · the reason verbatim (the provider's status rides it). The fate's
    /// READING stays thq's (the ladder); this is the engine's own record of
    /// what it wrote. The Complete settle stays silent. RED on the tree
    /// without the cure: the captured output carries no WARN.
    #[test]
    fn ruling_add605_a_failed_first_turn_settle_is_journal_loud_with_session_name_agent_and_reason()
    {
        let (mut s, _rx) = Session::new();
        s.session_id = Some("session_2026_12_30_10_47_02c44968".into());
        s.session_name = Some("reconciler — 78398674 — standing-start".into());
        s.agent_name = "Ravand".into();
        s.first_turn = Some(FirstTurn::Running);
        let reason = "Streaming workflow failed: Streaming failed after 3 retries: API error 429: Rate limited (429)";
        // THE WARM-UP (see `run_captured`): register the shared `first turn
        // failed` callsite under a live dispatcher BEFORE the capture — a
        // sibling test failing a first turn on another thread must never be
        // the first hit inside the capture's window.
        {
            let (mut warm, _wrx) = Session::new();
            warm.first_turn = Some(FirstTurn::Running);
            let _ = run_captured(|| {
                warm.handle_workflow_message(TuiMessage::WorkflowError("warm-up".into()));
            });
        }
        let out = run_captured(|| {
            s.handle_workflow_message(TuiMessage::WorkflowError(reason.to_string()));
        });
        assert_eq!(
            s.first_turn,
            Some(FirstTurn::Failed {
                reason: reason.to_string()
            }),
            "the settle itself is unchanged"
        );
        assert!(
            out.contains("WARN"),
            "no WARN line at the failed first turn — the W369 silent class (ADD605's legibility candidate): {out:?}"
        );
        for needle in [
            "session_2026_12_30_10_47_02c44968",
            "78398674",
            "Ravand",
            "API error 429: Rate limited (429)",
            "first_turn=failed",
        ] {
            assert!(
                out.contains(needle),
                "the WARN must name {needle:?}: {out:?}"
            );
        }

        // The Complete settle stays silent — a converged first turn is no event.
        let (mut s2, _rx2) = Session::new();
        s2.session_id = Some("session_ok".into());
        s2.first_turn = Some(FirstTurn::Running);
        let out2 = run_captured(|| {
            s2.handle_workflow_message(TuiMessage::WorkflowCompleted);
        });
        assert_eq!(s2.first_turn, Some(FirstTurn::Complete));
        assert!(
            !out2.contains("first turn failed"),
            "a COMPLETE first turn must not read as a failure: {out2:?}"
        );
    }
}
