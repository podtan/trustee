//! Trustee API — REST + WebSocket server for the Trustee agent.
//!
//! Wraps a [`trustee_core::session::Session`] and exposes it over HTTP.
//! Static frontend files are served from [`trustee_web`].
//!
//! Authentication is optional. When `[oidc]` or `[dev]` sections are present
//! in the config TOML, all `/api/v1/*` endpoints require a valid JWT or dev
//! token. Otherwise, all endpoints are open.

pub mod auth;
pub mod identity;
mod materialize;
mod routes;
mod state;
mod thq_dispatch;
mod thq_register;
pub mod tls;
pub mod xagent;

/// The BIN's version, injected by the `trustee` binary at startup
/// ([`set_bin_version`]) — the web UI's burger-menu footer displays it.
/// Falls back to this crate's version when unset (trustee-api embedded
/// elsewhere without a bin).
static BIN_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Called by the `trustee` binary so the web UI can show the real product
/// version (the binary's — what `trustee --version` prints), not
/// trustee-api's crate version. First call wins; a restart is a new process.
pub fn set_bin_version(v: &str) {
    let _ = BIN_VERSION.set(v.to_string());
}

/// The version label for the web UI: the bin's version if injected, else
/// this crate's.
pub fn bin_version() -> &'static str {
    BIN_VERSION
        .get()
        .map(|s| s.as_str())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

// ── Test-process HOME isolation (the 456-folder leak) ────────────────────
//
// OWNER REPORT 2026-11-22: ~/.trustee/users held 456 folders on an
// 18-profile runtime. Root cause: the test fixtures (TempUser & friends,
// keyed by `std::process::id()`) resolved `dirs::home_dir()` — every
// `cargo test` run minted a fresh set of ghost `users/{hash}` folders in
// the REAL home (456 folders ≈ every gate run since the users/ namespace
// shipped; the mtime histogram matches ship days exactly, and a disk
// tombstone carried a test fixture's literal chain id).
//
// FIX: a ctor runs before main → before any test thread spawns → the
// set_var below is race-free (single-threaded at that point). The whole
// test binary then resolves HOME to a fresh per-run scratch dir; the
// pid-keyed fixtures keep their cross-run isolation semantics, just under
// /tmp instead of the real home. Zero prod impact: cfg(test) + dev-dep.
// The `trustee-test-home-*` scratch class is swept like every other
// per-pid test-residue class.
#[cfg(test)]
mod test_home_isolation {
    #[ctor::ctor]
    fn isolate_test_home() {
        let scratch = std::env::temp_dir()
            .join(format!("trustee-test-home-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&scratch);
        std::env::set_var("HOME", &scratch);
    }
}

// Embedded Cedar policy defaults (compiled into binary)
const EMBEDDED_CEDAR_POLICY: &str = include_str!("../policies/trustee_default.cedar");
const EMBEDDED_CEDAR_SCHEMA: &str = include_str!("../policies/trustee_schema.cedarschema");

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use axum::routing::{get, post};
use tower_http::cors::CorsLayer;

pub use auth::{AuthConfig, AuthState};
pub use state::ServerState;

/// Run the API server.
///
/// Creates a `Session` with the given config, starts a background task to
/// drain workflow messages and broadcast them to WebSocket clients, then
/// serves the REST + WebSocket + static files on `addr`.
///
/// If `[oidc]` or `[dev]` sections are found in the config TOML, auth is
/// enabled — all `/api/v1/*` endpoints (except health) require a valid token.
///
/// By default serves over HTTPS using a self-signed certificate from
/// `~/.trustee/certs/`. If `use_tls` is false, serves plain HTTP.
pub async fn run(
    config_toml: String,
    secrets: std::collections::HashMap<String, String>,
    build_info: trustee_core::types::BuildInfo,
    addr: SocketAddr,
    use_tls: bool,
) -> Result<()> {
    // Parse auth config from TOML (returns None if no [oidc] or [dev] sections)
    let auth_state = if let Some(cfg) = AuthConfig::from_toml(&config_toml) {
        let is_dev = cfg.dev_config.local_dev_mode;
        tracing::info!(
            "Auth enabled: {} mode, issuer={}",
            if is_dev { "development" } else { "production" },
            cfg.issuer_url
        );

        // Parse Cedar authorization config (P2: fail-closed on init failure)
        let cedar_boot = parse_cedar_config(&config_toml)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        cedar_boot_decision(
            true,
            cedar_boot.authorizer.is_some(),
            cedar_boot.allow_disabled,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        // 16F: teach auth about the service-account issuer candidates so
        // agent tokens (minted on service vhosts) validate in check_auth.
        let mut issuer_fallbacks = crate::state::service_issuers_from_config(&config_toml);
        for si in crate::thq_dispatch::discover_service_issuers() {
            if !issuer_fallbacks.contains(&si) {
                issuer_fallbacks.push(si);
            }
        }
        issuer_fallbacks.retain(|si| *si != cfg.issuer_url);
        if !issuer_fallbacks.is_empty() {
            tracing::info!("Auth issuer fallbacks armed: {:?}", issuer_fallbacks);
        }
        Some(Arc::new(
            AuthState::with_cedar(cfg, cedar_boot.authorizer)
                .with_issuer_fallbacks(issuer_fallbacks),
        ))
    } else {
        // Open mode — loud, by design (local/dev posture preserved).
        tracing::warn!("AUTH NOT CONFIGURED: trustee-web is running WITHOUT authentication or Cedar authorization (no [oidc]/[dev] section). Never expose this to a network.");
        None
    };

    // THQ enrollment (v0.3 runtime lane): parse before config_toml is
    // moved into the session. No [thq] = lane off; malformed = LOUD +
    // lane off (never a silent skip; no compat translation of old keys).
    let thq_enrollment = match thq_register::ThqConfig::from_toml(&config_toml) {
        Ok(None) => None,
        Err(e) => {
            tracing::error!("THQ enrollment DISABLED — [thq] is malformed: {e}");
            None
        }
        Ok(Some(cfg)) => Some(thq_register::Enrollment::new(cfg)),
    };

    // Build the session — keep copies of secrets/build_info for per-user sessions
    let config_toml_for_state = config_toml.clone();
    let secrets_for_state = secrets.clone();
    let build_info_for_state = build_info.clone();
    let (mut session, workflow_rx) = trustee_core::session::Session::new();
    session.config_toml = Some(config_toml);
    session.secrets = Some(secrets);
    session.build_info = Some(build_info);
    session.parse_auto_handoff_config();

    // Extract agent name from config TOML for stateless operation
    if let Some(ref config_toml_str) = session.config_toml {
        if let Ok(table) = config_toml_str.parse::<toml::Value>() {
            if let Some(name) = table
                .get("agent")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
            {
                session.agent_name = name.to_string();
            }
        }
    }

    // Create the broadcast channel for WebSocket fan-out
    let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(256);

    // Wrap session in shared state (with shared config/secrets/build_info for per-user sessions)
    // Parse knobs: [web].max_sessions_per_user, [users].allow_llm_overlay,
    // [web].prep_timeout_secs (ADD570 — the async arm's engine-owned prep
    // deadline; data, default 900 s, floored at the ADD523 arm budget).
    let (max_sessions, allow_llm_overlay, prep_timeout_secs) = {
        let config_str: &str = &config_toml_for_state;
        match toml::from_str::<toml::Value>(config_str) {
            Ok(v) => {
                let max_sessions = v
                    .get("web")
                    .and_then(|w| w.as_table())
                    .and_then(|w| w.get("max_sessions_per_user").and_then(|v| v.as_integer()))
                    .map(|v| v as usize)
                    .unwrap_or(4);
                let prep_timeout_secs = v
                    .get("web")
                    .and_then(|w| w.as_table())
                    .and_then(|w| w.get("prep_timeout_secs").and_then(|v| v.as_integer()))
                    .map(|v| v as u64)
                    .unwrap_or(state::PREP_TIMEOUT_DEFAULT_SECS);
                let allow_llm_overlay = v
                    .get("users")
                    .and_then(|u| u.as_table())
                    .and_then(|u| u.get("allow_llm_overlay").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                (max_sessions, allow_llm_overlay, prep_timeout_secs)
            }
            Err(_) => (4, false, state::PREP_TIMEOUT_DEFAULT_SECS),
        }
    };

    let state = ServerState::new(session, ws_tx, auth_state)
        .with_config_toml(config_toml_for_state)
        .with_secrets(secrets_for_state)
        .with_build_info(build_info_for_state)
        .with_max_sessions_per_user(max_sessions)
        .with_allow_llm_overlay(allow_llm_overlay)
        .with_prep_timeout_secs(prep_timeout_secs);

    // Start background message drain task (owns workflow_rx directly — no deadlock)
    state.clone().spawn_drain_task(workflow_rx);

    // 16F: per-agent dispatch table from per-user [thq] overlays — the
    // dispatch lane is UNCHANGED by the 0.15.0 enrollment rewrite
    // (different concept: agents-as-users vs the runtime-the-process).
    thq_dispatch::populate(state.clone());

    // Build router
    //
    // Auth middleware approach: since axum 0.8's from_fn_with_state has
    // trait bound issues with nested routers, we apply auth checking at
    // the handler level via a helper. Each protected route's handler
    // calls auth::check_auth() first. This is simpler and avoids type
    // complexity.
    let app = axum::Router::new()
        // Public routes
        .route("/api/v1/health", get(routes::health))
        .nest("/auth", auth::auth_routes())
        // Protected API routes
        .route("/api/v1/models", get(routes::list_models))
        // LEGACY ACTIVE-SESSION ROUTES RETIRED (2026-10-27, owner order):
        // /api/v1/session, /session/command, /session/cancel, /session/handoff,
        // /session/stream, /session/name, /session/new, /project/name — the
        // mutable active-pointer surface. Every consumer is session-scoped
        // (THQ console, trustee-web, Android app post-4801f26); the pointer
        // machinery (ensure_active_session / active_session_id) is removed
        // with them — it was the root of the resumed-session bug class
        // (22f8745e).
        // Session discovery & resume
        // Session discovery & resume (checkpoint-based, existing)
        .route(
            "/api/v1/sessions",
            get(routes::list_sessions).post(routes::create_session),
        )
        .route("/api/v1/sessions/live", get(routes::list_live_sessions))
        .route(
            "/api/v1/sessions/{id}",
            get(routes::get_session_detail).delete(routes::destroy_session),
        )
        .route("/api/v1/sessions/{id}/live", get(routes::get_live_session))
        .route("/api/v1/sessions/{id}/resume", post(routes::resume_session))
        .route("/api/v1/sessions/{id}/fork", post(routes::fork_session))
        .route(
            "/api/v1/sessions/{id}/history",
            get(routes::get_session_history),
        )
        // MSU: session-scoped live routes
        .route(
            "/api/v1/sessions/{id}/command",
            post(routes::post_command_session).layer(axum::extract::DefaultBodyLimit::max(
                routes::ATTACH_BODY_LIMIT,
            )),
        )
        .route(
            "/api/v1/sessions/{id}/cancel",
            post(routes::post_cancel_session),
        )
        .route(
            "/api/v1/sessions/{id}/handoff",
            post(routes::post_handoff_session),
        )
        .route(
            "/api/v1/sessions/{id}/name",
            post(routes::set_session_name_session),
        )
        .route(
            "/api/v1/sessions/{id}/stream",
            get(routes::ws_session_handler),
        )
        // Static files from trustee-web
        .route("/", get(routes::serve_index))
        .route("/{file}", get(routes::serve_static))
        // 16F: per-agent THQ dispatch surface (impersonation by Bearer swap)
        .merge(crate::xagent::router());
    // THQ v0.3 enrollment callback lane: THQ POSTs the runtime secret
    // here (register → /thq/enroll → pull/state loop). No [thq] config
    // → no route (404 for would-be enroll callers).
    let app = match &thq_enrollment {
        Some(enr) => app.merge(thq_register::enroll_route(enr.clone())),
        None => app,
    };
    // state clone for the enrollment loop (with_state below consumes it)
    let enrollment_state = state.clone();
    let app = app
        .layer(CorsLayer::permissive())
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .with_state(state);

    // Bind BEFORE starting the enrollment loop: register's callback must
    // land on a live /thq/enroll route (otherwise the first register
    // wastes its callback and the loop self-heals a cycle later).
    let listener = tokio::net::TcpListener::bind(addr).await?;
    if let Some(enr) = thq_enrollment {
        enr.spawn(enrollment_state);
    }

    if use_tls {
        // Install ring as the process-level crypto provider (required when
        // rustls is built with default-features=false to avoid ambiguity
        // with aws-lc-rs pulled in transitively by other crates).
        let _ = rustls::crypto::ring::default_provider().install_default();

        // Ensure self-signed certs exist
        let cert_dir = tls::default_cert_dir();
        let (cert_path, key_path) = tls::ensure_certs(&cert_dir)?;

        // Load TLS config
        let tls_config = tls::load_tls_config(&cert_path, &key_path)?;
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls_config));

        tracing::info!("Trustee API listening on https://{}", addr);

        // Manual accept loop — spawn hyper-util auto connection per TLS stream
        loop {
            let (tcp_stream, peer_addr) = match listener.accept().await {
                Ok(stream) => stream,
                Err(e) => {
                    tracing::warn!("TCP accept failed: {}", e);
                    continue;
                }
            };

            let acceptor = acceptor.clone();
            let app = app.clone();

            tokio::spawn(async move {
                let tls_stream = match acceptor.accept(tcp_stream).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::debug!("TLS accept failed from {}: {}", peer_addr, e);
                        return;
                    }
                };

                // Use hyper-util auto builder with the tower service from axum.
                // serve_connection_with_upgrades is required for WebSocket support.
                let io = hyper_util::rt::TokioIo::new(tls_stream);
                let svc = hyper_util::service::TowerToHyperService::new(app);

                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection_with_upgrades(io, svc)
                .await;
            });
        }
    } else {
        tracing::info!("Trustee API listening on http://{}", addr);
        axum::serve(listener, app).await?;
    }

    Ok(())
}

/// Parse [cedar] section from config TOML and create a CedarAuthorizer if enabled.
///
/// Configuration:
/// - `[cedar] enabled = true/false` (default: false)
/// - `[cedar] policy_path = "/path/to/policies.cedar"` (filesystem override)
/// - `[cedar] schema_path = "/path/to/schema.cedarschema"` (filesystem override)
/// - `[cedar] policy_store_url = "https://..."` (remote policy store)
///
/// When enabled without filesystem paths, uses embedded defaults.
/// P2 boot result for Cedar (nghr 645809c3).
struct CedarBoot {
    authorizer: Option<Arc<pep::cedar::CedarAuthorizer>>,
    /// Explicit per-environment escape hatch: `[cedar] allow_disabled = true`
    /// opts THIS deployment into identity-only mode (Cedar absent). The
    /// DEFAULT is fail-closed: web mode with auth configured refuses to
    /// boot without a working Cedar authorizer.
    allow_disabled: bool,
}

/// Pure decision for the P2 fail-closed posture — unit-tested.
pub(crate) fn cedar_boot_decision(
    auth_configured: bool,
    cedar_present: bool,
    allow_disabled: bool,
) -> Result<(), String> {
    if !auth_configured {
        // Open mode (no [oidc]/[dev]) — preserved for local/dev usage; the
        // absence of auth is logged loudly at boot.
        return Ok(());
    }
    if cedar_present || allow_disabled {
        Ok(())
    } else {
        Err(
            "Cedar authorization is REQUIRED in web mode (fail-closed, nghr 645809c3). \
             Either configure it: [cedar] enabled = true (policies ship embedded), \
             or explicitly opt out per environment: [cedar] allow_disabled = true."
                .to_string(),
        )
    }
}

/// THE POLICY/BINARY SKEW GUARD (the eynak boot-1 refusal class, 2026-10-31):
/// a deployed filesystem policy override can reference actions the binary's
/// schema doesn't declare — the binary updated its action set, the deployed
/// policy files didn't, and Cedar's validate_on_load refused the boot
/// fail-closed with a validation error that names the FAILURE, not the SKEW
/// (the operator's fix was 26s of manual archaeology; the next binary bump
/// would re-trigger it). This audit names the skew BEFORE the boot dies:
/// every `Action::"X"` referenced by the policy but not declared by the
/// schema — loud, one line each, at boot.
pub(crate) fn audit_policy_action_skew(policy_text: &str, schema_text: &str) -> Vec<String> {
    let referenced = policy_action_refs(policy_text);
    let declared = schema_action_decls(schema_text);
    referenced.difference(&declared).cloned().collect()
}

/// Every `Action::"Name"` referenced anywhere in a Cedar policy text
/// (permit/forbid action clauses and condition clauses alike). `//` comments
/// are stripped first — a comment may NAME a removed action (the shipped
/// policy's migration note does) and that is not a reference.
fn policy_action_refs(policy_text: &str) -> std::collections::BTreeSet<String> {
    let code: String = policy_text
        .lines()
        .map(|l| match l.find("//") {
            Some(pos) => &l[..pos],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = std::collections::BTreeSet::new();
    let mut rest = code.as_str();
    while let Some(pos) = rest.find("Action::\"") {
        rest = &rest[pos + "Action::\"".len()..];
        match rest.find('"') {
            Some(end) => {
                out.insert(rest[..end].to_string());
                rest = &rest[end..];
            }
            None => break,
        }
    }
    out
}

/// Every action DECLARED by a Cedar schema text (`action Name appliesTo …;`
/// / `action Name;` — the empty-namespace form this repo ships).
fn schema_action_decls(schema_text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for line in schema_text.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("action ") {
            let name: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ';')
                .collect();
            if !name.is_empty() {
                out.insert(name);
            }
        }
    }
    out
}

/// Run the skew audit on a policy/schema pair and log LOUD per unknown
/// action (the guard's disclosure — never silent). Returns the unknown list
/// for tests.
pub(crate) fn log_policy_action_skew(source: &str, policy_text: &str, schema_text: &str) -> Vec<String> {
    let unknown = audit_policy_action_skew(policy_text, schema_text);
    if !unknown.is_empty() {
        // One line per unknown action, naming the source — the operator sees
        // the skew in seconds, not archaeology. Fail-closed still applies
        // downstream (validate_on_load refuses the boot); this is the
        // disclosure that makes the refusal ACTIONABLE.
        for action in &unknown {
            tracing::error!(
                "Cedar POLICY/BINARY SKEW ({source}): policy references action Action::\"{action}\" which this binary's schema does NOT declare — the deployed policy files predate (or postdate) this binary's action set. Fix: align the policy files with the binary's schema (the embedded pair is authoritative), or update the binary."
            );
        }
        tracing::error!(
            "Cedar POLICY/BINARY SKEW ({source}): {} unknown action(s) total: {:?}",
            unknown.len(),
            unknown
        );
    }
    unknown
}

async fn parse_cedar_config(config_toml: &str) -> Result<CedarBoot, String> {
    let parsed: Option<toml::Table> = toml::from_str(config_toml).ok();
    let cedar_table = parsed.as_ref().and_then(|t| t.get("cedar"));
    let allow_disabled = cedar_table
        .and_then(|c| c.get("allow_disabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let Some(cedar_section) = cedar_table.and_then(|c| c.as_table().cloned()) else {
        return Ok(CedarBoot {
            authorizer: None,
            allow_disabled,
        });
    };
    let enabled = cedar_section
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if !enabled {
        tracing::debug!("Cedar authorization disabled (default)");
        return Ok(CedarBoot {
            authorizer: None,
            allow_disabled,
        });
    }

    tracing::info!("Cedar authorization enabled — initializing authorizer");

    // Default policy/schema paths point to ~/{agent_name}/policies/ (created by trustee init).
    // Agent name is read from [agent] name in config, defaulting to "trustee".
    let agent_name = parsed
        .as_ref()
        .and_then(|t| t.get("agent"))
        .and_then(|a| a.as_table())
        .and_then(|a| a.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("trustee");

    let home_policies_dir = dirs::home_dir()
        .map(|h| h.join(format!(".{}", agent_name)).join("policies"))
        .unwrap_or_else(|| std::path::PathBuf::from("/nonexistent"));

    let default_policy_path = home_policies_dir.join("trustee_default.cedar");
    let default_schema_path = home_policies_dir.join("trustee_schema.cedarschema");

    let policy_path = cedar_section
        .get("policy_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or(default_policy_path);

    let schema_path = cedar_section
        .get("schema_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(default_schema_path));

    let policy_store_url = cedar_section
        .get("policy_store_url")
        .and_then(|v| v.as_str())
        .map(String::from);

    let policy_store_token = cedar_section
        .get("policy_store_token")
        .and_then(|v| v.as_str())
        .map(String::from);

    // THE POLICY/BINARY SKEW GUARD (the eynak boot-1 refusal class): audit
    // BEFORE the authorizer constructs — the embedded pair always (atomic
    // ship drift), and the resolved filesystem pair when the files exist
    // (the deployed-override skew). validate_on_load still refuses the boot
    // fail-closed downstream; this names the skew so the refusal is
    // actionable in seconds.
    log_policy_action_skew("embedded", EMBEDDED_CEDAR_POLICY, EMBEDDED_CEDAR_SCHEMA);
    if policy_path.exists() && schema_path.as_ref().is_some_and(|p| p.exists()) {
        match (
            std::fs::read_to_string(&policy_path),
            schema_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()),
        ) {
            (Ok(policy_text), Some(schema_text)) => {
                log_policy_action_skew(
                    &format!("filesystem {}", policy_path.display()),
                    &policy_text,
                    &schema_text,
                );
            }
            _ => {
                tracing::warn!(
                    "Cedar skew guard: policy file {} exists but the schema file is unreadable — the audit ran on the embedded pair only",
                    policy_path.display()
                );
            }
        }
    }

    let cedar_config = pep::cedar::CedarConfig {
        policy_path,
        schema_path,
        entities_path: None,
        default_decision: pep::cedar::DefaultDecision::Deny,
        validate_on_load: true,
        policy_store_url,
        policy_store_token,
        embedded_policy: Some(EMBEDDED_CEDAR_POLICY),
        embedded_schema: Some(EMBEDDED_CEDAR_SCHEMA),
    };

    match pep::cedar::CedarAuthorizer::new_with_policy_store(cedar_config).await {
        Ok(auth) => {
            tracing::info!("Cedar authorizer initialized successfully");
            Ok(CedarBoot {
                authorizer: Some(Arc::new(auth)),
                allow_disabled,
            })
        }
        // FAIL-CLOSED (nghr 645809c3): the v0.1.0–0.1.1 fame bug class —
        // enabled-but-broken Cedar used to silently disable authorization.
        // Now the boot dies loudly instead.
        Err(e) => {
            let msg = format!(
                "Cedar authorization is enabled but FAILED to initialize: {e}. \
                 Refusing to boot (fail-closed). Fix the policy/schema configuration \
                 or explicitly set [cedar] allow_disabled = true to run identity-only."
            );
            tracing::error!("{msg}");
            Err(msg)
        }
    }
}
