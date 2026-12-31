//! Type definitions shared across trustee frontends (TUI, API, Web).
//!
//! All enums, structs, and type aliases used by trustee-core.

use abk::cli::ResumeInfo;

/// Auto-handoff configuration parsed from `[tui.auto_handoff]` in trustee.toml.
///
/// When enabled, the TUI monitors context token counts reported by ABK and
/// automatically triggers a session handoff once the threshold is exceeded.
#[derive(Debug, Clone)]
pub struct AutoHandoffConfig {
    /// Whether automatic handoff is enabled.
    pub enabled: bool,
    /// Context token count threshold that triggers auto-handoff.
    pub context_threshold: usize,
}

impl Default for AutoHandoffConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            context_threshold: 170_000,
        }
    }
}

/// Status of an MCP server connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerStatus {
    /// Server connected and tools loaded successfully
    Connected,
    /// Server failed to connect (timeout, DNS error, auth failure, etc.)
    Failed,
}

/// Which panel currently has keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPanel {
    Output,
    Todo,
    Mcp,
    Input,
}

/// Workflow lifecycle state machine.
///
/// | State      | Input Title                          | Typing | Enter |
/// |------------|--------------------------------------|--------|-------|
/// | `Idle`     | "Input (Ready)"                     | ✅     | ✅    |
/// | `Running`  | "Input (Running... Esc to cancel)"  | ✅     | ❌    |
/// | `Cancelling`| "Input (Cancelling...)"            | ❌     | ❌    |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowState {
    /// No workflow is active — input accepts commands.
    Idle,
    /// A workflow is running — input is read-only, ESC will cancel.
    Running,
    /// ESC was pressed, cancel token fired, waiting for old task to finish.
    Cancelling,
}

/// RULING K / ADD569-570 (the async arm contract §2): the FIRST turn of a
/// session as a first-class ENGINE-SET state.
///
/// `None` on a session = no async arm ever recorded it (the sync path and
/// every pre-contract session stay byte-unchanged). Once an async arm has
/// been accepted (202), the engine — and only the engine — moves the state:
///
/// - [`FirstTurn::Pending`]   — accepted, the prep (mint → semaphore →
///   loader → spawn) has not reached the spawn yet;
/// - [`FirstTurn::Running`]   — `execute_command` spawned the workflow;
/// - [`FirstTurn::Complete`]  — written ONLY by the engine's own workflow
///   end (`WorkflowCompleted`): a zombie (turn dead, state complete) is
///   impossible by construction;
/// - [`FirstTurn::Failed`]    — the engine's own workflow end (error /
///   cancel), the engine-owned prep deadline (ADD570: "prep timeout"), or
///   the resume path finding an in-flight marker after an engine restart
///   ("engine restart").
///
/// Consumers read the state on the live listing (`SessionListItem`) and the
/// snapshot; nothing outside the engine writes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstTurn {
    Pending,
    Running,
    Complete,
    Failed { reason: String },
}

impl FirstTurn {
    /// The wire form (`first_turn` on the listing / snapshot).
    pub fn as_str(&self) -> &'static str {
        match self {
            FirstTurn::Pending => "pending",
            FirstTurn::Running => "running",
            FirstTurn::Complete => "complete",
            FirstTurn::Failed { .. } => "failed",
        }
    }

    /// The failure reason, when the state is `Failed`.
    pub fn reason(&self) -> Option<&str> {
        match self {
            FirstTurn::Failed { reason } => Some(reason.as_str()),
            _ => None,
        }
    }

    /// The ack-is-never-the-signal class: a turn that has NEITHER completed
    /// NOR failed — the reconciler waits and never re-arms (the session is
    /// live, so "0 live sessions" is false).
    pub fn in_flight(&self) -> bool {
        matches!(self, FirstTurn::Pending | FirstTurn::Running)
    }
}

/// CPO RULING ADD619 (2) — A CAPACITY WAIT IS NOT A START FAILURE (nghr
/// 175bbe1d): when the prep deadline fires while the prep is STILL WAITING
/// on the workflow permit, the engine knows WHERE it waited and says so —
/// the `FirstTurn::Failed` reason becomes `prep timeout` + this suffix. The
/// reconciler reads the suffix as the QUEUED class (re-arm at the next
/// lattice seat, no hold, no G1); the plain `prep timeout` stays the HUNG
/// prep (start-failed + G1). The contract lives beside the state it
/// qualifies (trustee 0.23.35: moved from the api crate — one vocabulary).
pub const PREP_TIMEOUT_QUEUED_SUFFIX: &str = " — queued for a permit";
/// The prep-timeout reason, verbatim, split on WHERE the prep waited when the
/// deadline fired: past the permit (acquired) → the plain ADD570 form; still
/// on it → the queued form.
pub fn prep_timeout_reason(permit_acquired: bool) -> String {
    if permit_acquired {
        "prep timeout".to_string()
    } else {
        format!("prep timeout{PREP_TIMEOUT_QUEUED_SUFFIX}")
    }
}
/// Does a `FirstTurn::Failed` reason name the QUEUED prep-timeout class?
pub fn is_prep_timeout_queued(reason: &str) -> bool {
    reason.ends_with(PREP_TIMEOUT_QUEUED_SUFFIX)
}

#[cfg(test)]
mod add619_prep_reason_tests {
    use super::*;

    /// CPO RULING ADD619 (2) — the prep-timeout reason contract, BOTH ways:
    /// the deadline still waiting on the permit → the QUEUED form (the
    /// reconciler's capacity WAIT: re-arm, no hold, no G1); the permit
    /// acquired → the plain HUNG form (start-failed + G1, the control).
    #[test]
    fn ruling_add619_the_prep_timeout_reason_splits_on_the_permit_and_the_reader_sees_it() {
        let queued = prep_timeout_reason(false);
        assert_eq!(queued, "prep timeout — queued for a permit");
        assert!(
            is_prep_timeout_queued(&queued),
            "the queued form reads as queued"
        );
        let hung = prep_timeout_reason(true);
        assert_eq!(
            hung, "prep timeout",
            "the hung prep keeps the verbatim ADD570 reason"
        );
        assert!(
            !is_prep_timeout_queued(&hung),
            "the control NEVER reads as queued"
        );
        // A session id can carry the words by accident; only the SUFFIX at the end is the class.
        assert!(
            !is_prep_timeout_queued("prep timeout — queued for a permit later still"),
            "the suffix must end the reason"
        );
        assert!(!is_prep_timeout_queued("Cancelled by user"));
    }
}

/// Information about a single MCP server.
#[derive(Debug, Clone)]
pub struct McpServerInfo {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_count: usize,
    pub error: Option<String>,
}

/// Build information for ABK.
pub type BuildInfo = abk::cli::BuildInfo;

/// Messages exchanged between async workflows and frontends (TUI, API, Web).
///
/// These are the events that flow through the message channel from ABK
/// workflow execution to the presentation layer.
#[derive(Debug, Clone)]
pub enum TuiMessage {
    /// A line of output to display
    OutputLine(String),
    /// A streaming delta to append to the last line (print-style, not println)
    StreamDelta(String),
    /// A reasoning delta to append to the last line (displayed differently)
    ReasoningDelta(String),
    /// Workflow completed
    WorkflowCompleted,
    /// Workflow error
    WorkflowError(String),
    /// Resume info from the completed workflow for session continuity
    ResumeInfo(Option<ResumeInfo>),
    /// Todo list update from LLM todowrite tool
    TodoUpdate(String),
    /// Workflow was cancelled by user (ESC pressed during execution)
    WorkflowCancelled,
    /// LLM-generated handoff briefing ready — start a fresh session with it
    HandoffReady(String),
    /// Session chain identity rotated (post-handoff). Carries the old and the
    /// new checkpoint-chain session ids so clients can adopt the new identity
    /// (tab title, history-load target) without inferring it from ResumeInfo.
    /// The live/in-memory registry key does NOT change — only the chain id.
    SessionRotated {
        old: Option<String>,
        new: Option<String>,
    },
    /// Handoff briefing failed/unavailable — session preserved, NO auto-execute.
    HandoffFailed,
    /// A native tool call has started (shows spinner)
    ToolPending {
        tool_name: String,
        hint: Option<String>,
    },
    /// A native tool call has finished (replaces spinner with ✓/✗)
    ToolDone {
        tool_name: String,
        success: bool,
        hint: Option<String>,
    },
    /// Context token count updated (for auto-handoff threshold checking)
    ContextTokensUpdated(usize),
    /// MCP server status update from agent initialization
    McpServerStatus {
        name: String,
        connected: bool,
        tool_count: usize,
        error: Option<String>,
    },
    /// LLM-generated session title ready to replace the truncated command title
    SessionTitleUpdated(String),
}
