//! 16F: per-agent dispatch surface — `/xagent/{name}/api/v1/...`
//!
//! Closes the THQ dispatch gap: torpi's proxy forwards
//! `/thq/api/agents/{id}/...` to `{endpoint}/api/v1/...` with the CALLER's
//! Bearer injected, so until now THQ-dispatched sessions ran under the
//! CALLER's identity (the owner), not the agent's. This module exposes the
//! same handler surface under a per-agent path prefix and re-keys every
//! request to the agent-user the THQ entry represents.
//!
//! Mechanism (impersonation by Bearer swap — zero handler duplication):
//! 1. `{name}` resolves through the boot-time dispatch table
//!    (`ServerState.thq_dispatch`, populated by 16E discovery) to the
//!    agent-user's stable key (= its Kanidm `sub`, per the 16E pin).
//! 2. The OUTER caller is gate-checked: human THQ roles (admin/user/
//!    developer — v0.23.10, issue eb385e4f; was human admin only)
//!    ([`crate::auth::check_dispatch_admin`]). Agents can never dispatch
//!    agents; open mode follows the same open posture as `check_auth`.
//! 3. The agent's service token (captured from its per-user `.env` at boot)
//!    is exchanged for a short-lived `role=agent` access token (RFC 8693,
//!    expiry-buffered cache). Open mode passes through unauthenticated,
//!    matching `check_auth`'s open posture.
//! 4. The inner request is rebuilt with `Authorization: Bearer <agent>` and
//!    the caller's cookie STRIPPED, then the STANDARD handler runs: `check_auth`
//!    authenticates the AGENT, Cedar applies the per-action agent matrix
//!    (working set minus DeleteSession), `user_key` resolves to the agent's
//!    sub, and session bucket / per-user home / MCP loader all resolve to the
//!    agent's own namespace — her own fame, never the caller's tools.
//!
//! THQ-side wiring: set each agent-user's `[thq].advertise_url` to
//! `https://<host>:<port>/xagent/<agent_name>` — torpi appends
//! `/api/v1/...` to the advertised origin, landing here.

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::sync::Arc;

use crate::routes;
use crate::state::{ServerState, ThqDispatchEntry};

/// Form C (CPO ruling 7cbbe19d/ADD447): the dispatch token lifecycle —
/// freshness horizon, real-`exp` parsing, per-process jitter, and the
/// `(token, Instant)` DashMap — is OWNED by the per-account
/// [`pep::AccountTokenProvider`] (real-JWT-`exp` serve floor that can never
/// present a dying Bearer, `refresh_token` renewals, single-flight mints).
/// The hand-rolled duplicates (`jwt_real_exp`, `refresh_jitter`,
/// `within_refresh_horizon`, `mint_dispatch_token`) are gone.

/// The dispatch audience: the exchange targets trustee's own client —
/// actor == audience == `config.client_id` (the verified RFC 8693 shape;
/// enrichment in `validate_token` resolves `role=agent`).
fn dispatch_audience(auth: &crate::auth::AuthState) -> String {
    auth.config.client_id.clone()
}

/// Get-or-create the agent-user's dispatch provider: ONE
/// [`pep::AccountTokenProvider`] per service ACCOUNT (the agent-user),
/// built on the shared auth [`pep::oidc_client::OidcClient`] — one
/// exchanger per process for the login+dispatch surface, one cache+renewal
/// state machine per account.
///
/// `entry.issuer_url` MUST be the agent's OWN overlay issuer: Kanidm binds
/// token exchange to the client origin — the `[oidc]` auth issuer host
/// serves logins but rejects exchange with `invalid_request`, while the
/// agent's own service issuer (see `ServerState::service_issuer`) accepts
/// it (verified live 2026-08-30: same token, 200 vs 400).
async fn dispatch_provider(
    state: &ServerState,
    auth: &crate::auth::AuthState,
    entry: &ThqDispatchEntry,
) -> Result<Arc<pep::AccountTokenProvider>, (StatusCode, String)> {
    let Some(ref service_token) = entry.service_token else {
        return Err((
            StatusCode::BAD_GATEWAY,
            "agent has no service token provisioned (per-user .env) — cannot impersonate"
                .to_string(),
        ));
    };
    let audience = dispatch_audience(auth);
    if let Some(p) = state.agent_dispatch_providers.get(&entry.user_key) {
        return Ok(p.clone());
    }
    let issuer = entry
        .issuer_url
        .clone()
        .unwrap_or_else(|| auth.config.issuer_url.clone());
    let provider = Arc::new(pep::AccountTokenProvider::with_client(
        auth.oidc_client.clone(),
        pep::AccountConfig {
            service_token: service_token.clone(),
            issuer_url: issuer,
            client_id: auth.config.client_id.clone(),
            client_secret: None, // public client — no secret (Kanidm rejects one)
            scope: Some("openid groups".to_string()),
        },
    ));
    // Win-or-keep: a racing creator's provider stands (one provider — one
    // cache, one refresher — per account, ever). The winner warms the
    // proactive refresher so a dispatch never waits on a cold exchange;
    // the handle-based 0.5.17 lifecycle keeps exactly one live task.
    match state
        .agent_dispatch_providers
        .entry(entry.user_key.clone())
    {
        dashmap::mapref::entry::Entry::Occupied(e) => Ok(e.get().clone()),
        dashmap::mapref::entry::Entry::Vacant(e) => {
            e.insert(provider.clone());
            provider.spawn_proactive_refresh(&audience);
            Ok(provider)
        }
    }
}

/// Resolve the dispatch target and rebuild the inner request headers with
/// the AGENT's Bearer (cookie stripped). Shared prelude of every wrapper.
async fn dispatch_context(
    state: &ServerState,
    agent: &str,
    headers: &HeaderMap,
) -> Result<(HeaderMap, ThqDispatchEntry), (StatusCode, String)> {
    dispatch_context_inner(state, agent, headers, false).await
}

async fn dispatch_context_inner(
    state: &ServerState,
    agent: &str,
    headers: &HeaderMap,
    force_refresh: bool,
) -> Result<(HeaderMap, ThqDispatchEntry), (StatusCode, String)> {
    let Some(entry) = state.thq_dispatch.get(agent).map(|e| e.clone()) else {
        return Err((StatusCode::NOT_FOUND, format!("unknown agent: {agent}")));
    };
    if entry.user_key.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("agent {agent} has no owner_id — not dispatchable"),
        ));
    }

    // Outer gate: human admin (open mode allowed, same posture as check_auth).
    crate::auth::check_dispatch_admin(&state.auth, headers)
        .await
        .map_err(|s| {
            (
                s,
                "xagent dispatch requires an admin Bearer token".to_string(),
            )
        })?;

    // Inner identity: the agent's own short-lived Bearer.
    let mut inner = headers.clone();

    let Some(auth) = state.auth.as_ref() else {
        // Open mode: no IdP to mint from — run the inner call unauthenticated,
        // which check_auth resolves as the open-mode "default" user.
        inner.remove(header::AUTHORIZATION);
        inner.remove(header::COOKIE);
        return Ok((inner, entry.clone()));
    };

    if entry.service_token.is_none() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!(
                "agent {agent} has no service token provisioned (per-user .env) — cannot impersonate"
            ),
        ));
    }

    let audience = dispatch_audience(auth);
    if force_refresh {
        // The 401 retry's fresh exchange must not race the stale entry:
        // invalidate ONLY this account's audience slot (form C — the
        // re-exchange is invalidate + get_token; sibling accounts and
        // audiences are untouched).
        if let Some(p) = state.agent_dispatch_providers.get(&entry.user_key) {
            p.invalidate(&audience).await;
        }
    }

    // The provider serves a cached Bearer while it outlives the serve
    // floor (real exp − buffer − proactive horizon ± jitter) and renews
    // via the refresh_token grant inside the floor — a dispatch never
    // presents a dying token and a renewal never churns a session.
    let provider = dispatch_provider(state, auth, &entry).await?;
    let token = provider.get_token(&audience).await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("agent token exchange failed: {e}"),
        )
    })?;
    inner.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "header build".to_string(),
            )
        })?,
    );
    inner.remove(header::COOKIE);
    Ok((inner, entry))
}

/// Run a dispatch wrapper with the budget-of-one 401 retry (elimination
/// spec fb82b866 response c35042bb leg L2; abk `send_with_retry`
/// semantics): a 401 on the inner call means the presented Bearer was
/// rejected mid-TTL (the kanidm orphan-sweep class) — invalidate the
/// cached dispatch token, re-exchange fresh, and re-run the handler
/// EXACTLY once. A persistent 401 surfaces as-is (no loop). Open mode
/// presents no credential and is single-shot; WS upgrades (the
/// [`WebSocketUpgrade`] extractor is not clonable) rely on the proactive
/// refresh plus the client's own reconnect.
///
/// RULING V (CPO 352aaefb, 2026-12-24 — the ADD496-bounded re-mint): the
/// FLAVOR-B leg. A 403 on the inner call WITH the dead-token signal (the
/// auth layer saw the IdP reject the inner Bearer — enrichment
/// `retryable: false`) is the SAME class the 401 retry exists for, seen
/// through the degraded-claims path: the token is dead, the principal is
/// role-less, Cedar denies, and the 401 retry never fires because the inner
/// call answered 403. Replace the Bearer ONCE (invalidate + re-exchange),
/// retry the inner call ONCE, then surface as-is. Five bounds, as ruled:
/// once · retryable:FALSE only (a retryable:true transport degradation
/// never records the signal) · LOUD (an anchored, countable line per
/// replacement, sub + stamp — the class stays measurable after it stops
/// reaching thq's R4 summary) · never closes the IdP question · a re-mint
/// that the IdP rejects on that arm REOPENS the contract (said loud). The
/// two retries never compose: each path returns.
async fn run_dispatch<F, Fut>(
    state: &ServerState,
    agent: &str,
    headers: &HeaderMap,
    run: F,
) -> Result<Response, (StatusCode, String)>
where
    F: Fn(HeaderMap) -> Fut,
    Fut: std::future::Future<Output = Result<Response, (StatusCode, String)>>,
{
    let (inner, entry) = dispatch_context(state, agent, headers).await?;
    run_dispatch_inner(state, agent, inner, entry, run, || {
        dispatch_context_inner(state, agent, headers, true)
    })
    .await
}

/// The retry orchestration of [`run_dispatch`], with the re-exchange
/// injected (`reexchange` = the force-refresh `dispatch_context_inner`) so
/// the composition is unit-testable without an IdP: the dead-token leg
/// first (RULING V — a 403 WITH the signal), then the 401 leg; each returns.
async fn run_dispatch_inner<F, Fut, R, RF>(
    state: &ServerState,
    agent: &str,
    inner: HeaderMap,
    entry: ThqDispatchEntry,
    run: F,
    reexchange: R,
) -> Result<Response, (StatusCode, String)>
where
    F: Fn(HeaderMap) -> Fut,
    Fut: std::future::Future<Output = Result<Response, (StatusCode, String)>>,
    R: Fn() -> RF,
    RF: std::future::Future<Output = Result<(HeaderMap, ThqDispatchEntry), (StatusCode, String)>>,
{
    let dead = std::sync::Arc::new(std::sync::Mutex::new(None));
    // 0.23.29 — THE STATUS IS READ FROM BOTH ARMS. Every handler signals an
    // auth failure as `Err((status, msg))` (the `?` on `check_auth`), never
    // as an Ok response carrying the status; a `?` here (0.23.27's shape)
    // short-circuited every Cedar denial PAST the RULING V leg and every
    // 401 past the 401 leg — the field's `re-mint = 0` on three specimens.
    let result =
        crate::state::in_dispatch_scope_tracked(&entry.user_key, dead.clone(), run(inner)).await;
    if state.auth.is_none() {
        return result;
    }
    let status = match &result {
        Ok(resp) => resp.status(),
        Err((status, _)) => *status,
    };
    // RULING V: the dead inner Bearer — replace once, retry once.
    if status == StatusCode::FORBIDDEN {
        let declared = dead.lock().expect("dead-dispatch-token cell poisoned").take();
        if let Some(sub) = declared {
            tracing::warn!(
                target: "thq",
                "xagent dispatch re-mint: agent={agent} sub={sub} at={} — the inner Bearer was declared dead by the IdP (retryable=false); replacing it once and retrying once (RULING V)",
                chrono::Utc::now().to_rfc3339()
            );
            let (inner2, entry2) = reexchange().await?;
            let dead2 = std::sync::Arc::new(std::sync::Mutex::new(None));
            let result2 = crate::state::in_dispatch_scope_tracked(
                &entry2.user_key,
                dead2.clone(),
                run(inner2),
            )
            .await;
            let status2 = match &result2 {
                Ok(resp) => resp.status(),
                Err((status, _)) => *status,
            };
            if status2 == StatusCode::FORBIDDEN {
                if let Some(sub2) = dead2.lock().expect("dead-dispatch-token cell poisoned").take() {
                    tracing::warn!(
                        target: "thq",
                        "xagent dispatch re-mint REJECTED: agent={agent} sub={sub2} at={} — the fresh Bearer was declared dead too; surfacing as-is (ADD496 flip condition: the re-mint itself failed on this arm — the contract reopens)",
                        chrono::Utc::now().to_rfc3339()
                    );
                }
            }
            return result2;
        }
    }
    if status != StatusCode::UNAUTHORIZED {
        return result;
    }
    tracing::warn!(
        "xagent dispatch: 401 on the inner call for agent '{agent}' — cached Bearer rejected mid-TTL; re-exchanging fresh and retrying once"
    );
    let (inner2, entry2) = reexchange().await?;
    crate::state::in_dispatch_scope(&entry2.user_key, run(inner2)).await
}

/// THQ polls `{advertise_url}/api/v1/health` for liveness — resolve the agent
/// (unknown → 404 → THQ marks it offline) then answer with the shared health.
pub async fn x_health(State(state): State<ServerState>, Path(agent): Path<String>) -> Response {
    if !state.thq_dispatch.contains_key(&agent) {
        return (StatusCode::NOT_FOUND, format!("unknown agent: {agent}")).into_response();
    }
    routes::health().await.into_response()
}

pub async fn x_list_sessions(
    State(state): State<ServerState>,
    Path(agent): Path<String>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        async move { routes::list_sessions(State(state), inner).await }
    })
    .await
}

pub async fn x_create_session(
    State(state): State<ServerState>,
    Path(agent): Path<String>,
    headers: HeaderMap,
    Json(req): Json<routes::CreateSessionRequest>,
) -> Result<Response, (StatusCode, String)> {
    // Identity is NOT injected here: an dispatched session's persona comes
    // from the agent's OWN overlay config ([lifecycle].system_template in
    // her ~/.trustee/users/<hash>/config/trustee.toml — allowlisted since
    // the xagent-persona change), falling back to the shared config default.
    // An explicit identity in the create body still wins (caller override).
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let req = req.clone();
        async move { routes::create_session(State(state), inner, Json(req)).await }
    })
    .await
}

pub async fn x_list_live_sessions(
    State(state): State<ServerState>,
    Path(agent): Path<String>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        async move { routes::list_live_sessions(State(state), inner).await }
    })
    .await
}

pub async fn x_get_session_detail(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::get_session_detail(State(state), Path(session_id), inner).await }
    })
    .await
}

pub async fn x_destroy_session(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::destroy_session(State(state), inner, Path(session_id)).await }
    })
    .await
}

pub async fn x_get_live_session(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::get_live_session(State(state), inner, Path(session_id)).await }
    })
    .await
}

pub async fn x_resume_session(
    State(state): State<ServerState>,
    Path((agent, checkpoint_session_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Option<Json<routes::ResumeRequestBody>>,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let checkpoint_session_id = checkpoint_session_id.clone();
        let body = body.clone();
        async move {
            routes::resume_session(State(state), Path(checkpoint_session_id), inner, body).await
        }
    })
    .await
}

/// POST /xagent/{agent}/api/v1/sessions/{id}/fork — explicit chain fork
/// (the owner's feature; NEVER a side effect of resume).
pub async fn x_fork_session(
    State(state): State<ServerState>,
    Path((agent, source_session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let source_session_id = source_session_id.clone();
        async move { routes::fork_session(State(state), Path(source_session_id), inner).await }
    })
    .await
}

pub async fn x_get_session_history(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::get_session_history(State(state), Path(session_id), inner).await }
    })
    .await
}

pub async fn x_post_command_session(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<routes::CommandRequest>,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        let req = req.clone();
        async move {
            routes::post_command_session(State(state), inner, Path(session_id), Json(req)).await
        }
    })
    .await
}

pub async fn x_post_cancel_session(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::post_cancel_session(State(state), inner, Path(session_id)).await }
    })
    .await
}

pub async fn x_post_handoff_session(
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        let session_id = session_id.clone();
        async move { routes::post_handoff_session(State(state), inner, Path(session_id)).await }
    })
    .await
}

pub async fn x_ws_session_handler(
    ws: WebSocketUpgrade,
    State(state): State<ServerState>,
    Path((agent, session_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    // Single-shot by nature: the WebSocketUpgrade extractor is not clonable,
    // so the budget-of-one 401 retry cannot re-run this wrapper — the
    // proactive refresh (T-120s ± jitter on the real exp) keeps the
    // presented Bearer away from the expiry edge, and the console client's
    // own reconnect covers a mid-TTL revocation.
    let (inner, entry) = dispatch_context(&state, &agent, &headers)
        .await
        .map_err(|(s, _)| s)?;
    crate::state::in_dispatch_scope(
        &entry.user_key,
        routes::ws_session_handler(ws, State(state), inner, Path(session_id)),
    )
    .await
}

pub async fn x_list_models(
    State(state): State<ServerState>,
    Path(agent): Path<String>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        async move { routes::list_models(State(state), inner).await }
    })
    .await
}

/// v0.19.8: impersonated MCP credential status — the same handler the
/// trustee web serves at /auth/mcp/status, resolved in the agent's dispatch
/// scope (per-credential connected/warn/fail dots for the thq console).
pub async fn x_mcp_status(
    State(state): State<ServerState>,
    Path(agent): Path<String>,
    headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, String)> {
    run_dispatch(&state, &agent, &headers, |inner| {
        let state = state.clone();
        async move { Ok(crate::auth::mcp_status_handler(State(state), inner).await) }
    })
    .await
}

/// The `/xagent/{agent}/api/v1` route tree — merged into the main router.
pub fn router() -> axum::Router<ServerState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/xagent/{agent}/api/v1/health", get(x_health))
        .route(
            "/xagent/{agent}/api/v1/sessions",
            get(x_list_sessions).post(x_create_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/live",
            get(x_list_live_sessions),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}",
            get(x_get_session_detail).delete(x_destroy_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/live",
            get(x_get_live_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/resume",
            post(x_resume_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/fork",
            post(x_fork_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/history",
            get(x_get_session_history),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/command",
            post(x_post_command_session).layer(axum::extract::DefaultBodyLimit::max(
                routes::ATTACH_BODY_LIMIT,
            )),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/cancel",
            post(x_post_cancel_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/handoff",
            post(x_post_handoff_session),
        )
        .route(
            "/xagent/{agent}/api/v1/sessions/{id}/stream",
            get(x_ws_session_handler),
        )
        .route("/xagent/{agent}/api/v1/models", get(x_list_models))
        // v0.19.8: the thq console's MCP Connections overlay relays
        // /api/v1/console/agents/{agent}/mcp/status → THIS route. Without it
        // the overlay 404s into a misleading "No MCP credentials" message.
        .route("/xagent/{agent}/api/v1/mcp/status", get(x_mcp_status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ThqDispatchEntry;
    use std::collections::HashMap;

    fn open_state() -> ServerState {
        let (session, _rx) = trustee_core::session::Session::new();
        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(16);
        ServerState::new(session, ws_tx, None)
    }

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                header::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn create_without_identity_stays_config_driven() {
        // Contract: the xagent create wrapper does NOT synthesize an
        // identity — the agent's own overlay [lifecycle].system_template
        // flows through the standard config path (verified in state.rs
        // lifecycle_overlay tests). This test only pins the request shape.
        let req: routes::CreateSessionRequest =
            serde_json::from_str(r#"{"session_name": "probe"}"#).unwrap();
        assert!(
            req.identity.is_none(),
            "wrapper must not invent identities — persona is config-owned"
        );
    }

    #[tokio::test]
    async fn dispatch_unknown_agent_is_404() {
        let state = open_state();
        let err = dispatch_context(&state, "nobody", &hdrs(&[]))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert!(err.1.contains("unknown agent"));
    }

    #[tokio::test]
    async fn dispatch_entry_without_owner_id_is_not_dispatchable() {
        let state = open_state();
        state.thq_dispatch.insert(
            "ghost".to_string(),
            ThqDispatchEntry {
                user_key: String::new(),
                service_token: None,
                issuer_url: None,
            },
        );
        let err = dispatch_context(&state, "ghost", &hdrs(&[]))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert!(err.1.contains("not dispatchable"));
    }

    #[tokio::test]
    async fn open_mode_dispatch_strips_auth_and_cookie() {
        // Open mode (auth=None): the inner request must carry NO caller
        // credentials — the inner check_auth resolves the open "default" user.
        let state = open_state();
        state.thq_dispatch.insert(
            "saman".to_string(),
            ThqDispatchEntry {
                user_key: "f27de518-a647-4ea2-85ec-8ecc4d61e658".to_string(),
                service_token: None,
                issuer_url: Some("https://idp.tanbal.ir/oauth2/openid/pdt-api".to_string()),
            },
        );
        let (inner, _entry) = dispatch_context(
            &state,
            "saman",
            &hdrs(&[
                ("Authorization", "Bearer caller-jwt"),
                ("Cookie", "trustee_token=owner-session"),
            ]),
        )
        .await
        .unwrap();
        assert!(
            inner.get(header::AUTHORIZATION).is_none(),
            "caller Bearer stripped"
        );
        assert!(
            inner.get(header::COOKIE).is_none(),
            "caller cookie stripped"
        );
    }

    #[tokio::test]
    async fn dispatch_table_missing_service_token_still_resolves_context_in_open_mode() {
        // Open mode never mints (no IdP) — a None service_token is fine there.
        let state = open_state();
        state.thq_dispatch.insert(
            "ravand".to_string(),
            ThqDispatchEntry {
                user_key: "1a71c077-b3b3-4581-b605-925c3f276f30".to_string(),
                service_token: None,
                issuer_url: None,
            },
        );
        let (inner, _entry) = dispatch_context(&state, "ravand", &hdrs(&[]))
            .await
            .unwrap();
        assert!(inner.get(header::AUTHORIZATION).is_none());
    }

    // ── admin decision core (no IdP needed) ─────────────────────────────

    #[test]
    fn dispatch_allowed_for_human_thq_roles() {
        use crate::auth::{dispatch_allowed, PrincipalKind};
        assert!(dispatch_allowed(PrincipalKind::Human, Some("admin")));
        // v0.23.10 (issue eb385e4f): user/developer humans dispatch — the
        // THQ console is the owner-scoped plane; the old human-admin-only
        // gate contradicted this repo's own Cedar ("user — full session
        // management").
        assert!(
            dispatch_allowed(PrincipalKind::Human, Some("user")),
            "user-role humans dispatch (the console's owner-scoped plane)"
        );
        assert!(dispatch_allowed(PrincipalKind::Human, Some("developer")));
        assert!(
            !dispatch_allowed(PrincipalKind::Agent, Some("admin")),
            "agents never dispatch agents"
        );
        assert!(
            !dispatch_allowed(PrincipalKind::Human, Some("service")),
            "service is read-only by design"
        );
        assert!(
            !dispatch_allowed(PrincipalKind::Human, None),
            "roleless principals are default-denied (torpi parity)"
        );
        assert!(
            !dispatch_allowed(PrincipalKind::Human, Some("Admin")),
            "case-sensitive"
        );
    }

    #[test]
    fn secrets_map_is_unused_but_type_stable() {
        // Guards the merge-secrets typing used by ServerState::with_secrets —
        // xagent must never need per-user secrets for impersonation (the
        // service token travels in the dispatch entry, not the secrets map).
        let _m: HashMap<String, String> = HashMap::new();
    }

    // ── credential-layer hardening (199c4801/9618b41c; spec c35042bb) ────
    // The jwt_real_exp / refresh_jitter / within_refresh_horizon unit pins
    // retired with the hand-rolled machinery they pinned (form C): that
    // lifecycle is OWNED by pep::AccountTokenProvider now and is pinned at
    // the wire in pep tests/multi_audience.rs + the form C pins below.

    #[tokio::test]
    async fn run_dispatch_open_mode_401_is_single_shot() {
        // Open mode presents no credential — a 401 from the inner handler is
        // never a token problem, so the budget-of-one retry must NOT fire.
        let state = open_state();
        state.thq_dispatch.insert(
            "saman".to_string(),
            ThqDispatchEntry {
                user_key: "f27de518-a647-4ea2-85ec-8ecc4d61e658".to_string(),
                service_token: None,
                issuer_url: None,
            },
        );
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let resp = run_dispatch(&state, "saman", &hdrs(&[]), move |inner| {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = inner;
                Ok::<_, (StatusCode, String)>((StatusCode::UNAUTHORIZED, "denied").into_response())
            }
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "open mode is single-shot — no credential, no retry"
        );
    }

    // -----------------------------------------------------------------------
    // Form C pins (CPO ruling 7cbbe19d/ADD447): the dispatch token path runs
    // on per-account pep::AccountTokenProviders. The observable is THE WIRE
    // — a real pep provider against a mock IdP whose exchange counter counts
    // NEW OAuth2 sessions (the churn the cure kills) — never a stub's
    // internal state.
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    fn b64(data: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
    }

    /// Unsigned JWT with `exp` = now + `lifetime_secs` (payload inspection
    /// only — the resource server never sees these tokens in this pin set).
    fn mint_jwt(lifetime_secs: u64, jti: usize) -> String {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + lifetime_secs;
        let header = b64(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = b64(format!(r#"{{"exp":{exp},"jti":{jti}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    struct MockIdp {
        issuer: String,
        exchanges: std::sync::Arc<AtomicUsize>,
    }

    impl MockIdp {
        /// Discovery + RFC 8693 token endpoint over a raw TcpListener (no
        /// new deps; the pep tests/multi_audience.rs pattern). Every exchange
        /// mints a distinct JWT and increments the session counter.
        async fn spawn() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let issuer = format!("http://{addr}");
            let exchanges = std::sync::Arc::new(AtomicUsize::new(0));
            let n = std::sync::Arc::new(AtomicUsize::new(0));
            let ex = exchanges.clone();
            let ctr = n.clone();
            tokio::spawn(async move {
                loop {
                    let (mut sock, _) = match listener.accept().await {
                        Ok(x) => x,
                        Err(_) => continue,
                    };
                    let ex = ex.clone();
                    let ctr = ctr.clone();
                    tokio::spawn(async move {
                        let mut data = Vec::new();
                        let mut body_needed = 0usize;
                        loop {
                            let mut chunk = [0u8; 4096];
                            match tokio::io::AsyncReadExt::read(&mut sock, &mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(k) => {
                                    data.extend_from_slice(&chunk[..k]);
                                    let head_end = data
                                        .windows(4)
                                        .position(|w| w == b"\r\n\r\n")
                                        .map(|p| p + 4);
                                    if let Some(head_end) = head_end {
                                        if body_needed == 0 {
                                            let head = String::from_utf8_lossy(&data[..head_end]);
                                            body_needed = head
                                                .lines()
                                                .find_map(|l| {
                                                    let (nm, v) = l.split_once(':')?;
                                                    nm.eq_ignore_ascii_case("content-length")
                                                        .then(|| v.trim().parse().ok())?
                                                })
                                                .unwrap_or(0);
                                        }
                                        if data.len() >= head_end + body_needed {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if data.is_empty() {
                            return;
                        }
                        let req = String::from_utf8_lossy(&data).to_string();
                        let first_line = req.lines().next().unwrap_or("").to_string();
                        let resp = if first_line.starts_with("POST /token") {
                            // RFC 8693 exchange — a NEW OAuth2 session.
                            ex.fetch_add(1, AtomicOrdering::SeqCst);
                            let jti = ctr.fetch_add(1, AtomicOrdering::SeqCst);
                            let jwt = mint_jwt(900, jti);
                            let body = format!(
                                r#"{{"access_token":"{jwt}","token_type":"Bearer","expires_in":900,"refresh_token":"rt-{jti}"}}"#
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            // Discovery document (jwks_uri REQUIRED).
                            let host = req
                                .lines()
                                .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                                .and_then(|l| l.split_once(':'))
                                .map(|(_, v)| v.trim().to_string())
                                .unwrap_or_default();
                            let issuer_path = format!("http://{host}");
                            let body = format!(
                                r#"{{"issuer":"{issuer_path}","jwks_uri":"{issuer_path}/jwks","token_endpoint":"{issuer_path}/token"}}"#
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        };
                        use tokio::io::AsyncWriteExt as _;
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    });
                }
            });
            Self { issuer, exchanges }
        }

        fn exchange_count(&self) -> usize {
            self.exchanges.load(AtomicOrdering::SeqCst)
        }
    }

    fn auth_state(issuer: &str) -> std::sync::Arc<crate::auth::AuthState> {
        let config_toml = format!(
            "[dev]\nlocal_dev_mode = true\n\n[oidc]\nissuer_url = \"{issuer}\"\nclient_id = \"trustee-api\"\n"
        );
        let config = crate::auth::AuthConfig::from_toml(&config_toml)
            .expect("dev+oidc TOML must parse");
        std::sync::Arc::new(crate::auth::AuthState::new(config))
    }

    fn dispatch_state(
        issuer: &str,
    ) -> (ServerState, std::sync::Arc<crate::auth::AuthState>) {
        let (session, _rx) = trustee_core::session::Session::new();
        let (ws_tx, _ws_rx) = tokio::sync::broadcast::channel::<String>(16);
        let auth = auth_state(issuer);
        let state = ServerState::new(session, ws_tx, Some(auth.clone()));
        (state, auth)
    }

    fn entry(user_key: &str, issuer: &str) -> ThqDispatchEntry {
        ThqDispatchEntry {
            user_key: user_key.to_string(),
            service_token: Some("agent-service-token".to_string()),
            issuer_url: Some(issuer.to_string()),
        }
    }

    #[tokio::test]
    async fn form_c_dispatch_mints_once_per_account_and_force_refresh_re_exchanges_once() {
        let idp = MockIdp::spawn().await;
        let (state, auth) = dispatch_state(&idp.issuer);
        let e = entry("agent-sub-a", &idp.issuer);
        state.thq_dispatch.insert("agent-a".to_string(), e.clone());
        let aud = dispatch_audience(&auth);

        // Dispatch #1: the provider is created, mints ONCE.
        let p1 = dispatch_provider(&state, &auth, &e).await.unwrap();
        let t1 = p1.get_token(&aud).await.unwrap();
        assert_eq!(idp.exchange_count(), 1, "first dispatch = one exchange");

        // Dispatch #2: SAME provider (one per account), SAME cached Bearer,
        // ZERO new sessions — the churn the cure kills.
        let p2 = dispatch_provider(&state, &auth, &e).await.unwrap();
        let t2 = p2.get_token(&aud).await.unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&p1, &p2),
            "ONE provider per agent account"
        );
        assert_eq!(t2, t1, "second dispatch serves the cached Bearer");
        assert_eq!(idp.exchange_count(), 1, "cache hit mints NO new session");

        // The 401 retry (force_refresh = invalidate + get_token): exactly
        // ONE new exchange, a DIFFERENT bearer on the wire.
        p1.invalidate(&aud).await;
        let t3 = p1.get_token(&aud).await.unwrap();
        assert_ne!(t3, t1, "the retry's bearer changed on the wire");
        assert_eq!(idp.exchange_count(), 2, "retry = exactly one re-exchange");

        // A sibling account on the SAME credential is a VIEW on the SAME
        // session slot (CPO RULING ADD597 — THE SESSION SLOT LAW, pep 0.5.32):
        // its own provider (one per account — the Arc differs), but NO
        // session of its own — ONE live OAuth2 session per (credential,
        // audience) per process. The old pin's "B mints its own session" was
        // the refresh-rotation race's own shape (two holders of one
        // credential's refresh token — the nox 1:1 rejection signature);
        // under the cure B is served the slot's current bearer and mints
        // NOTHING. Re-pinned, not loosened: every assertion here is stronger.
        let eb = entry("agent-sub-b", &idp.issuer);
        state.thq_dispatch.insert("agent-b".to_string(), eb.clone());
        let pb = dispatch_provider(&state, &auth, &eb).await.unwrap();
        assert!(
            !std::sync::Arc::ptr_eq(&p1, &pb),
            "different accounts get different providers (views on the slot)"
        );
        let tb = pb.get_token(&aud).await.unwrap();
        assert_eq!(
            idp.exchange_count(),
            2,
            "a same-credential sibling shares the slot's session — ZERO new exchanges (ADD597)"
        );
        assert_eq!(tb, t3, "B is served the slot's current bearer (the superset contract)");
        // invalidate() is the SLOT's cache drop: a 401 on the shared access
        // token is a 401 for every view — B's next read re-mints ONCE for
        // the whole credential, never once per view.
        p1.invalidate(&aud).await;
        let tb2 = pb.get_token(&aud).await.unwrap();
        assert_ne!(tb2, tb, "the shared slot's cache drop is slot-wide — B re-mints on its next read");
        assert_eq!(idp.exchange_count(), 3, "exactly ONE re-mint for the credential, never one per view");
        assert_eq!(p1.get_token(&aud).await.unwrap(), tb2, "every view of the slot sees the one re-minted bearer");
        assert_eq!(idp.exchange_count(), 3, "a view's read of a live slot mints nothing");

        // A DIFFERENT credential is a DIFFERENT slot: its own session, and
        // the first slot's invalidate never reaches it — the independence the
        // old pin meant, kept where it is TRUE (the field: every profile's
        // .env credential is distinct — 15/15 on nox).
        let mut ec = entry("agent-sub-c", &idp.issuer);
        ec.service_token = Some("another-agent-service-credential".to_string());
        state.thq_dispatch.insert("agent-c".to_string(), ec.clone());
        let pc = dispatch_provider(&state, &auth, &ec).await.unwrap();
        let tc = pc.get_token(&aud).await.unwrap();
        assert_eq!(idp.exchange_count(), 4, "a different credential mints its OWN slot's session");
        assert_ne!(tc, tb2, "different slots hold different sessions");
        p1.invalidate(&aud).await;
        let tc2 = pc.get_token(&aud).await.unwrap();
        assert_eq!(tc2, tc, "a sibling SLOT's cache survives the other slot's invalidate");
        assert_eq!(idp.exchange_count(), 4, "no cross-slot sweep, ever");
    }

    #[tokio::test]
    async fn form_c_dispatch_provider_carries_the_agent_issuer_vhost() {
        // The issuer-vhost law (verified live 2026-08-30): Kanidm binds token
        // exchange to the client origin — the provider's AccountConfig must
        // carry the AGENT'S OWN overlay issuer, never the auth issuer.
        let idp = MockIdp::spawn().await;
        let (state, auth) = dispatch_state("https://auth-issuer.example.com");
        let mut e = entry("agent-sub-vhost", &idp.issuer);
        e.issuer_url = Some("https://agent-vhost.example.com".to_string());
        let p = dispatch_provider(&state, &auth, &e).await.unwrap();
        let dbg = format!("{p:?}");
        assert!(
            dbg.contains("agent-vhost.example.com"),
            "provider issuer must be the agent's own vhost, got: {dbg}"
        );
        assert!(
            !dbg.contains("auth-issuer.example.com"),
            "the auth issuer must NOT leak into the dispatch provider"
        );
    }

    // ── RULING V (CPO 352aaefb, 2026-12-24): the dead-inner-Bearer leg ──

    type ScriptedFut = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Response, (StatusCode, String)>>
                + Send,
        >,
    >;

    /// A shared `run` whose script is driven by the caller: each call
    /// records the Bearer it was handed, optionally declares a dead token
    /// (the auth layer's act, simulated at the cell — INSIDE the poll, where
    /// the dispatch scope's task-local is live) and answers with the
    /// scripted status.
    fn scripted_run(
        script: Vec<(Option<&'static str>, StatusCode)>,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        impl Fn(HeaderMap) -> ScriptedFut,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let run = move |inner: HeaderMap| -> ScriptedFut {
            let bearer = inner
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let step = script.lock().unwrap().remove(0);
            let seen_in = seen_in.clone();
            Box::pin(async move {
                seen_in.lock().unwrap().push(bearer);
                if let Some(sub) = step.0 {
                    crate::state::record_dead_dispatch_token(sub);
                }
                Ok::<_, (StatusCode, String)>(
                    Response::builder()
                        .status(step.1)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
            })
        };
        (seen, run)
    }

    fn fresh_inner(bearer: &str, key: &str) -> (HeaderMap, ThqDispatchEntry) {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Bearer {bearer}").parse().unwrap());
        (h, entry(key, "https://agent-vhost.example.com"))
    }

    /// THE LEG: a 403 WITH the dead-token signal → the Bearer is replaced
    /// once (the injected re-exchange), the call retried once, the fresh
    /// answer returned — exactly two inner calls, the second on the FRESH
    /// Bearer. The re-mint is NOT a loop: a second dead answer surfaces.
    #[tokio::test]
    async fn ruling_v_dead_inner_bearer_is_replaced_once_and_retried_once() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run(vec![
            (Some("sub-dead-1"), StatusCode::FORBIDDEN),
            (None, StatusCode::OK),
        ]);
        let reexchanges = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let re_in = reexchanges.clone();
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-rv");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, move || {
            re_in.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-rv");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "the fresh call's answer is returned");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec!["Bearer stale-bearer", "Bearer fresh-bearer"],
            "exactly two inner calls, the second on the replaced Bearer"
        );
        assert_eq!(reexchanges.load(std::sync::atomic::Ordering::SeqCst), 1, "ONE re-mint");
    }

    /// Bound (i) ONCE: a re-mint the IdP rejects on that arm is NOT retried
    /// again — two inner calls total, the second 403 surfaces as-is (the
    /// contract reopens, said loud in the journal).
    #[tokio::test]
    async fn ruling_v_a_second_dead_answer_surfaces_as_is_never_a_loop() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run(vec![
            (Some("sub-dead-1"), StatusCode::FORBIDDEN),
            (Some("sub-dead-1"), StatusCode::FORBIDDEN),
        ]);
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-rv2");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-rv2");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "surfaces as-is");
        assert_eq!(seen.lock().unwrap().len(), 2, "no third call");
    }

    /// Bound (ii) retryable:FALSE only — the signal is what the auth layer
    /// withholds on a retryable:true degradation; a 403 WITHOUT a signal is
    /// an honest Cedar denial: one call, no re-mint.
    #[tokio::test]
    async fn ruling_v_a_403_without_the_signal_is_never_re_minted() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run(vec![(None, StatusCode::FORBIDDEN)]);
        let (inner, entry) = fresh_inner("fine-bearer", "agent-sub-rv3");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            panic!("a policy denial must never re-mint");
            #[allow(unreachable_code)]
            std::future::ready(Ok::<_, (StatusCode, String)>(fresh_inner("x", "y")))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(seen.lock().unwrap().len(), 1, "single-shot");
    }

    /// Open mode (no auth configured) stays single-shot on every status —
    /// the RULING V leg requires an IdP to have declared anything.
    #[tokio::test]
    async fn ruling_v_open_mode_remains_single_shot() {
        let state = open_state();
        let (seen, run) = scripted_run(vec![(Some("sub-dead"), StatusCode::FORBIDDEN)]);
        let (inner, entry) = fresh_inner("any", "agent-sub-rv4");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            panic!("open mode never re-mints");
            #[allow(unreachable_code)]
            std::future::ready(Ok::<_, (StatusCode, String)>(fresh_inner("x", "y")))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// The 401 leg is unchanged and does not compose with the RULING V leg:
    /// a 401 WITH a dead-token signal takes the 401 path alone (one
    /// re-exchange, one retry) — never two retries in one request.
    #[tokio::test]
    async fn the_401_leg_still_retries_once_and_never_composes() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run(vec![
            (Some("sub-dead"), StatusCode::UNAUTHORIZED),
            (None, StatusCode::OK),
        ]);
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-rv5");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-rv5");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 2, "401 path: exactly one retry");
    }

    // ── THE ERR-SHAPE PINS (trustee 0.23.29 — the field root of `re-mint = 0`) ──
    // Every real handler signals an auth failure as `Err((status, msg))` via
    // the `?` on `check_auth` (15 sites in routes.rs) — NEVER as an Ok
    // response carrying the status. 0.23.27's `run_dispatch_inner` read the
    // status off an Ok only, so the `?` on the inner call short-circuited
    // EVERY Cedar denial past the RULING V leg (and every 401 past the 401
    // leg): three field specimens with the compute at thq's own cadence
    // (f57645fa 16:25Z · 1a71c077 17:36Z · e65caaa1+9f2a3bed 20:26Z, Dec 24)
    // and `xagent dispatch re-mint` = 0; `401 on the inner call` = 0 across
    // six days. The scripted pins above deliver an Ok(status) the handlers
    // never produce — a pin of the orchestration, not of the path. These
    // deliver the denial the way the handlers deliver it.

    /// [`scripted_run`] with the handlers' REAL delivery: `Ok(status)` → an
    /// Ok response (the legacy shape, kept for the pins above); `Err(status)`
    /// → `Err((status, "Unauthorized"))` — the `check_auth(...)?` shape.
    fn scripted_run_delivered(
        script: Vec<(Option<&'static str>, Result<StatusCode, StatusCode>)>,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        impl Fn(HeaderMap) -> ScriptedFut,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_in = seen.clone();
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let run = move |inner: HeaderMap| -> ScriptedFut {
            let bearer = inner
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let step = script.lock().unwrap().remove(0);
            let seen_in = seen_in.clone();
            Box::pin(async move {
                seen_in.lock().unwrap().push(bearer);
                if let Some(sub) = step.0 {
                    crate::state::record_dead_dispatch_token(sub);
                }
                match step.1 {
                    Ok(status) => Ok::<_, (StatusCode, String)>(
                        Response::builder()
                            .status(status)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    ),
                    Err(status) => Err((status, "Unauthorized".to_string())),
                }
            })
        };
        (seen, run)
    }

    /// THE LEG, ON THE REAL SHAPE: a Cedar denial delivered as
    /// `Err((403, "Unauthorized"))` WITH the dead-token signal → the Bearer
    /// is replaced once, the call retried once, the retry's answer returned.
    #[tokio::test]
    async fn ruling_v_a_cedar_denial_delivered_as_err_re_mints_once_and_retries_once() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run_delivered(vec![
            (Some("sub-dead-err"), Err(StatusCode::FORBIDDEN)),
            (None, Ok(StatusCode::OK)),
        ]);
        let reexchanges = std::sync::atomic::AtomicUsize::new(0);
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-rv-err");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            reexchanges.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-rv-err");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await
        .expect("RULING V: a Cedar denial delivered as Err((403, ..)) WITH the signal must re-mint once and return the retry's answer — never surface the first denial");
        assert_eq!(resp.status(), StatusCode::OK, "the fresh call's answer is returned");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["Bearer stale-bearer", "Bearer fresh-bearer"],
            "exactly two inner calls, the second on the replaced Bearer"
        );
        assert_eq!(reexchanges.load(std::sync::atomic::Ordering::SeqCst), 1, "ONE re-mint");
    }

    /// Bound (i) ONCE, on the real shape: a second denial delivered as Err
    /// after the re-mint surfaces AS-IS — two inner calls, no loop.
    #[tokio::test]
    async fn ruling_v_a_second_err_denial_after_the_re_mint_surfaces_as_is_never_a_loop() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run_delivered(vec![
            (Some("sub-dead-err"), Err(StatusCode::FORBIDDEN)),
            (Some("sub-dead-err"), Err(StatusCode::FORBIDDEN)),
        ]);
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-rv-err2");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-rv-err2");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await;
        assert_eq!(
            resp.unwrap_err().0,
            StatusCode::FORBIDDEN,
            "the second denial surfaces as-is (the Err is preserved, not swallowed)"
        );
        assert_eq!(seen.lock().unwrap().len(), 2, "no third call");
    }

    /// Bound (ii) on the real shape: an Err-delivered 403 WITHOUT the
    /// signal is an honest Cedar denial — one call, no re-mint, the Err
    /// returned unchanged.
    #[tokio::test]
    async fn ruling_v_an_err_delivered_403_without_the_signal_surfaces_single_shot() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run_delivered(vec![(None, Err(StatusCode::FORBIDDEN))]);
        let (inner, entry) = fresh_inner("fine-bearer", "agent-sub-rv-err3");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            panic!("a policy denial must never re-mint");
            #[allow(unreachable_code)]
            std::future::ready(Ok::<_, (StatusCode, String)>(fresh_inner("x", "y")))
        })
        .await;
        assert_eq!(resp.unwrap_err(), (StatusCode::FORBIDDEN, "Unauthorized".to_string()));
        assert_eq!(seen.lock().unwrap().len(), 1, "single-shot");
    }

    /// The 401 leg on the real shape: `check_auth` returns a 401 as
    /// `Err((401, ..))` too — the documented budget-of-one re-exchange
    /// (line "a 401 on the inner call means the Bearer was rejected
    /// mid-TTL") applies to it exactly as to an Ok-shaped 401.
    #[tokio::test]
    async fn the_401_leg_reads_an_err_delivered_401_and_re_exchanges_once() {
        let (state, _auth) = dispatch_state("https://auth-issuer.example.com");
        let (seen, run) = scripted_run_delivered(vec![
            (None, Err(StatusCode::UNAUTHORIZED)),
            (None, Ok(StatusCode::OK)),
        ]);
        let (inner, entry) = fresh_inner("stale-bearer", "agent-sub-401-err");
        let resp = run_dispatch_inner(&state, "rv-agent", inner, entry, run, || {
            let (h, e) = fresh_inner("fresh-bearer", "agent-sub-401-err");
            std::future::ready(Ok::<_, (StatusCode, String)>((h, e)))
        })
        .await
        .expect("the 401 leg must read an Err-delivered 401 and re-exchange once");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["Bearer stale-bearer", "Bearer fresh-bearer"],
            "401 path: exactly one retry, on the fresh Bearer"
        );
    }
}
