//! Async daemon client for the shell. Mirrors the wire contract the blocking
//! `DaemonClient` in `main.rs` uses, but non-blocking so the render loop never
//! stalls on the network.
//!
//! Endpoints used in Phase 1:
//!   GET  /health                       liveness
//!   POST /v1/agent/sessions            eager session mint (scopes the stream)
//!   POST /v1/agent/turns               submit a turn (streams over SSE)
//!   GET  /v1/agent/events?session_id=  SSE of AgentTurnEvent
//!
//! Scoped event streams reconnect from Last-Event-ID. Synchronized session
//! replacement restarts the stream strictly after the daemon-issued fence.

use std::{path::PathBuf, time::Duration};

use futures::StreamExt;
use ocean_agent_sdk::{
    AgentSessionCreateRequest, AgentSessionCreateResponse, AgentSessionId, AgentTurnEvent,
    AgentTurnRequest, AgentTurnResponse,
};
use ocean_core::{
    CompactResponse, EventEnvelope, HealthResponse, PermissionDecision, PermissionDecisionRequest,
    PermissionId, PermissionMode, PermissionSettingsRequest, PermissionSettingsResponse, RequestId,
    SessionSyncResponse,
};
use ocean_observatory::{
    observer_token_for_child, observer_token_from_file, Cursor,
    EventEnvelope as ObservatoryEventEnvelope, EventPayload, ObservatorySnapshot,
};
use tokio::sync::mpsc;

use super::action::{Action, CompactFailure, HealthSource};

/// Submission certainty matters because a turn may contain side-effecting
/// tools. Only `DefinitelyUnsent` is safe to retry/restore automatically;
/// `OutcomeUnknown` means the daemon may already be executing the prompt.
#[derive(Debug)]
pub enum TurnSubmitError {
    DefinitelyUnsent(String),
    Rejected(String),
    SessionBusy,
    OutcomeUnknown(String),
}

impl std::fmt::Display for TurnSubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DefinitelyUnsent(message)
            | Self::Rejected(message)
            | Self::OutcomeUnknown(message) => f.write_str(message),
            Self::SessionBusy => f.write_str("session is still working"),
        }
    }
}

#[derive(Clone)]
pub struct DaemonClient {
    /// Short-lived health/control/session requests.
    http: reqwest::Client,
    /// Fire-and-ack turn submission. This client has a long deadman timeout for
    /// a wedged daemon, but normal turns return as soon as they are accepted and
    /// continue over SSE.
    turn_http: reqwest::Client,
    base: String,
}

impl DaemonClient {
    pub fn new(base_url: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(1800))
            .build()?;
        // Turn submission is infrequent and non-idempotent. Reusing an idle
        // HTTP/1 connection lets a server-side keep-alive close race the next
        // POST: the daemon can accept the turn while reqwest reports that the
        // acknowledgement connection closed. A fresh localhost connection per
        // submission removes that false outcome-unknown path without retrying
        // any request that may have reached the daemon.
        let turn_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(1800))
            .pool_max_idle_per_host(0)
            .build()?;
        Ok(Self {
            http,
            turn_http,
            base: base_url.trim_end_matches('/').to_string(),
        })
    }
    /// The daemon's base URL (e.g. `http://127.0.0.1:4780`).
    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub async fn health(&self) -> Result<HealthResponse, String> {
        self.http
            .get(format!("{}{HEALTH_PATH}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<HealthResponse>()
            .await
            .map_err(|e| e.to_string())
    }

    /// Session mint with mid-blip retry — see [`Self::agent_turn_retrying`] for
    /// the policy (connect-class failures only).
    pub async fn create_agent_session_retrying(
        &self,
        workspace_root: &str,
        model: Option<&str>,
        on_retry: impl FnMut(usize, usize),
    ) -> Result<AgentSessionCreateResponse, String> {
        let req = session_create_request(workspace_root, model);
        let url = format!("{}{SESSIONS_PATH}", self.base);
        self.post_json_retrying(&url, &req, on_retry).await
    }

    /// Submit a fire-and-ack turn, riding out a daemon restart without risking
    /// duplicate side effects. Only connect failures are retried; they prove no
    /// HTTP connection existed. Once connected, any timeout, transport, decode,
    /// or 5xx failure has an unknown outcome and must not be replayed. The daemon
    /// normally acknowledges immediately while output continues over SSE; the
    /// long timeout is only a deadman for a wedged acknowledgement path.
    pub async fn agent_turn_retrying(
        &self,
        req: &AgentTurnRequest,
        mut on_retry: impl FnMut(usize, usize),
    ) -> Result<AgentTurnResponse, TurnSubmitError> {
        const RETRY_DELAYS_MS: &[u64] = &[500, 1000, 2000, 3000, 4000, 5000];
        let total = RETRY_DELAYS_MS.len() + 1;
        let url = format!("{}{AGENT_TURNS_PATH}", self.base);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let response = match self.turn_http.post(&url).json(req).send().await {
                Ok(response) => response,
                Err(error) if error.is_connect() && attempt < total => {
                    on_retry(attempt, total);
                    tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt - 1])).await;
                    continue;
                }
                Err(error) if error.is_connect() => {
                    return Err(TurnSubmitError::DefinitelyUnsent(format!(
                        "daemon unreachable after {attempt} attempts: {error}"
                    )));
                }
                Err(_) => {
                    return Err(TurnSubmitError::OutcomeUnknown(
                        "turn response was interrupted after the request connected".into(),
                    ));
                }
            };

            let status = response.status();
            // Ocean uses HTTP 408 only after the runtime has actually executed
            // and emitted a failed TurnFinished. Its JSON body is therefore a
            // normal known terminal response, not an admission rejection.
            if status_proves_turn_rejection(status) {
                let rejection = response.json::<AgentTurnResponse>().await.ok();
                if status == reqwest::StatusCode::CONFLICT
                    && rejection.as_ref().and_then(|body| body.error.as_deref())
                        == Some(SESSION_ACTIVE_OPERATION)
                {
                    return Err(TurnSubmitError::SessionBusy);
                }
                let message = match status {
                    reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                        "turn authorization was rejected".into()
                    }
                    reqwest::StatusCode::TOO_MANY_REQUESTS => {
                        "too many concurrent turns; try again shortly".into()
                    }
                    reqwest::StatusCode::CONFLICT => {
                        "turn conflicted with current session state".into()
                    }
                    reqwest::StatusCode::BAD_REQUEST
                    | reqwest::StatusCode::UNPROCESSABLE_ENTITY => {
                        "turn request was rejected".into()
                    }
                    _ => format!("turn rejected ({})", status.as_u16()),
                };
                return Err(TurnSubmitError::Rejected(message));
            }
            if status.is_server_error() {
                return Err(TurnSubmitError::OutcomeUnknown(format!(
                    "turn service returned {} after receiving the request",
                    status.as_u16()
                )));
            }
            return response.json::<AgentTurnResponse>().await.map_err(|_| {
                TurnSubmitError::OutcomeUnknown("turn acknowledgement could not be decoded".into())
            });
        }
    }

    /// POST `body` as JSON and decode a JSON response, retrying connect-class
    /// transport failures on [`RETRY_DELAYS_MS`] backoff. Used for session mint.
    async fn post_json_retrying<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        mut on_retry: impl FnMut(usize, usize),
    ) -> Result<T, String> {
        /// Backoff before attempts 2..=N (attempt 1 fires immediately).
        const RETRY_DELAYS_MS: &[u64] = &[500, 1000, 2000, 3000, 4000, 5000];
        let total = RETRY_DELAYS_MS.len() + 1;
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let sent = self.http.post(url).json(body).send().await;
            match sent.and_then(|r| r.error_for_status()) {
                Ok(resp) => return resp.json::<T>().await.map_err(|e| e.to_string()),
                // No connection was established: the daemon is down or
                // mid-restart and the request never landed — safe to retry.
                Err(e) if e.is_connect() && attempt < total => {
                    on_retry(attempt, total);
                    tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt - 1])).await;
                }
                Err(e) => {
                    return Err(if e.is_connect() {
                        format!("daemon unreachable after {attempt} attempts: {e}")
                    } else {
                        e.to_string()
                    });
                }
            }
        }
    }

    /// Subscribe to `/v1/agent/events` scoped to `session_id`, forwarding each
    /// decoded `AgentTurnEvent` onto the action channel. SELF-HEALING: when the
    /// stream drops (daemon restart, idle timeout, network blip), it reconnects
    /// with the daemon's `Last-Event-ID` replay (OCEAN-129) so no deltas are
    /// lost — a dead stream was silently eating turn output before this.
    /// Returns the task handle so a superseding subscription (session switch)
    /// can abort this one.
    pub fn spawn_event_stream(
        &self,
        session_id: AgentSessionId,
        actions: mpsc::UnboundedSender<Action>,
        replay_first: bool,
        initial_last_event_id: Option<String>,
        binding_generation: u64,
        stream_generation: u64,
    ) -> tokio::task::JoinHandle<()> {
        let http = self.http.clone();
        // `replay=1` (OCEAN-305): a scoped subscriber with no Last-Event-ID gets
        // the session's buffered history replayed — closing the race where the
        // subscription lands moments after the turn's first deltas.
        // Replay only for a FRESH chat (mint path): it closes the race where
        // the subscription lands after the turn's first deltas. A resumed chat
        // already loaded its transcript from disk — replay would duplicate it.
        let url = format!(
            "{}{AGENT_EVENTS_PATH}?{AGENT_EVENTS_SESSION_QUERY}={}{}",
            self.base,
            session_id,
            if replay_first {
                format!("&{AGENT_EVENTS_REPLAY_QUERY}=1")
            } else {
                String::new()
            }
        );
        tokio::spawn(async move {
            let mut last_event_id = initial_last_event_id;
            loop {
                // The client's default 120s TOTAL timeout would kill a live
                // SSE body after 2 minutes (the original silent-stream-death
                // bug) — override per-request with an effectively-infinite cap.
                let mut req = http
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(60 * 60 * 24 * 365));
                if let Some(id) = &last_event_id {
                    req = req.header("Last-Event-ID", id.clone());
                }
                if let Ok(resp) = req.send().await.and_then(|r| r.error_for_status()) {
                    // Typed recovery: clears ONLY the SSE source — no
                    // connected/reconnected success text is rendered.
                    let _ = actions.send(Action::HealthRecovered(HealthSource::Sse));
                    let mut stream = resp.bytes_stream();
                    let mut buf = String::new();
                    while let Some(chunk) = stream.next().await {
                        let Ok(bytes) = chunk else { break };
                        buf.push_str(&String::from_utf8_lossy(&bytes));
                        while let Some(idx) = buf.find("\n\n") {
                            let frame = buf[..idx].to_string();
                            buf.drain(..idx + 2);
                            if let Some(id) = parse_sse_id(&frame) {
                                last_event_id = Some(id);
                            }
                            if parse_sse_event(&frame) == Some(AGENT_STREAM_ERROR_EVENT) {
                                let _ = actions.send(Action::BoundAgentReplayResetRequired {
                                    session_id,
                                    binding_generation,
                                    stream_generation,
                                });
                                return;
                            } else if let Some(evt) = parse_sse_frame(&frame) {
                                let _ = actions.send(Action::BoundAgentEvent {
                                    session_id,
                                    binding_generation,
                                    stream_generation,
                                    event: Box::new(evt),
                                });
                            }
                        }
                    }
                }
                // Dropped (or failed to connect): mark the SSE source degraded,
                // brief backoff, then resubscribe with the last seen id so the
                // daemon replays what we missed. The typed transition persists
                // until THIS source reconnects — unrelated notices can't clear it.
                let _ = actions.send(Action::BoundAgentStreamGap {
                    session_id,
                    binding_generation,
                    stream_generation,
                });
                let _ = actions.send(Action::HealthDegraded {
                    source: HealthSource::Sse,
                    condition: "stream reconnecting".into(),
                });
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
    }

    /// Maintain a truthful daemon-wide Observatory projection: load the
    /// boot-bound local summary token, fetch an authoritative snapshot, then
    /// tail cursor-ordered lifecycle events. Any auth failure, daemon restart,
    /// reset, gap, or cursor discontinuity retains the last UI graph as stale
    /// and restarts from a fresh token + snapshot rather than guessing.
    pub fn spawn_observatory_stream(
        &self,
        actions: mpsc::UnboundedSender<Action>,
    ) -> tokio::task::JoinHandle<()> {
        let http = self.http.clone();
        let base = self.base.clone();
        let config_dir = ocean_config_dir();
        tokio::spawn(async move {
            // An environment token is a boot-bound launch credential. If it
            // receives 401 after daemon restart, permanently fall back to the
            // rotating secure token file for this TUI process.
            let mut allow_environment_token = true;
            loop {
                let token_dir = config_dir.clone();
                let use_environment = allow_environment_token;
                let token = match tokio::task::spawn_blocking(move || {
                    if use_environment {
                        observer_token_for_child(&token_dir)
                    } else {
                        observer_token_from_file(&token_dir)
                    }
                })
                .await
                {
                    Ok(Ok(Some(token))) => token,
                    _ => {
                        let _ = actions.send(Action::ObservatoryDisconnected);
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };

                let snapshot_response = http
                    .get(format!(
                        "{base}{OBSERVATORY_SNAPSHOT_PATH}?{OBSERVATORY_DETAIL_QUERY}={OBSERVATORY_SUMMARY}"
                    ))
                    .bearer_auth(&token)
                    .send()
                    .await;
                let snapshot = match snapshot_response {
                    Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                        allow_environment_token = false;
                        let _ = actions.send(Action::ObservatoryDisconnected);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Ok(response) => match response.error_for_status() {
                        Ok(response) => match response.json::<ObservatorySnapshot>().await {
                            Ok(snapshot) => snapshot,
                            Err(_) => {
                                let _ = actions.send(Action::ObservatoryDisconnected);
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                        },
                        Err(_) => {
                            let _ = actions.send(Action::ObservatoryDisconnected);
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        }
                    },
                    Err(_) => {
                        let _ = actions.send(Action::ObservatoryDisconnected);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                let mut cursor = snapshot.watermark_cursor;
                let daemon_instance_id = snapshot.daemon_instance_id.clone();
                let _ = actions.send(Action::ObservatorySnapshot(Box::new(snapshot)));

                let response = http
                    .get(format!(
                        "{base}{OBSERVATORY_EVENTS_PATH}?{OBSERVATORY_AFTER_QUERY}={}&{OBSERVATORY_SCOPE_QUERY}={OBSERVATORY_SUMMARY}",
                        cursor.as_string()
                    ))
                    .bearer_auth(&token)
                    .header(OBSERVATORY_RESUME_HEADER, cursor.as_string())
                    .timeout(Duration::from_secs(60 * 60 * 24 * 365))
                    .send()
                    .await;
                let response = match response {
                    Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                        allow_environment_token = false;
                        let _ = actions.send(Action::ObservatoryDisconnected);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Ok(response) => match response.error_for_status() {
                        Ok(response) => response,
                        Err(_) => {
                            let _ = actions.send(Action::ObservatoryDisconnected);
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        }
                    },
                    Err(_) => {
                        let _ = actions.send(Action::ObservatoryDisconnected);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };

                let mut stream = response.bytes_stream();
                let mut buffer = String::new();
                let mut rebaseline = false;
                while let Some(chunk) = stream.next().await {
                    let Ok(bytes) = chunk else { break };
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(index) = buffer.find("\n\n") {
                        let frame = buffer[..index].to_string();
                        buffer.drain(..index + 2);
                        let event = match parse_observatory_frame(&frame) {
                            ObservatoryFrame::KeepAlive => continue,
                            ObservatoryFrame::Rebaseline => {
                                rebaseline = true;
                                break;
                            }
                            ObservatoryFrame::Event(event) => event,
                        };
                        if !observatory_event_continues(&event, &daemon_instance_id, cursor) {
                            rebaseline = true;
                            break;
                        }
                        cursor = event.cursor;
                        let _ = actions.send(Action::ObservatoryEvent(event));
                    }
                    if rebaseline {
                        break;
                    }
                }
                let _ = actions.send(Action::ObservatoryDisconnected);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
    }
}

/// Match daemon config resolution without depending on the session-owning
/// `ocean-agent` crate: explicit override, XDG, HOME, then cwd fallback.
fn ocean_config_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("OCEAN_CONFIG_DIR") {
        return PathBuf::from(path);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("ocean-rs");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".config").join("ocean-rs");
    }
    PathBuf::from(".ocean-rs")
}

impl DaemonClient {
    /// Subscribe to the GLOBAL `/v1/events` stream (permission requests and
    /// decisions ride here, not on the agent stream), forwarding each decoded
    /// `EventEnvelope` onto the action channel. Fire-and-forget task.
    /// Feed the FLOW rail's host and factory cards. The host sample is the
    /// daemon's own machine (`GET /v1/host`), so a remote TUI reports the box
    /// the work runs on. The factory line is an optional read of an AgentsWorld
    /// control API (`AGENTSWORLD_URL`, else its default local address); any
    /// failure clears it, so nothing depends on AgentsWorld being there.
    pub fn spawn_flow_status_poll(
        &self,
        actions: mpsc::UnboundedSender<Action>,
    ) -> tokio::task::JoinHandle<()> {
        let http = self.http.clone();
        let base = self.base.clone();
        let factory_base = std::env::var("AGENTSWORLD_URL")
            .ok()
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| FACTORY_DEFAULT_URL.to_string());
        tokio::spawn(async move {
            let mut tick: u64 = 0;
            loop {
                let host = fetch_json(&http, &format!("{base}{HOST_PATH}"))
                    .await
                    .and_then(|body| serde_json::from_value(body).ok())
                    .map(Box::new);
                if actions.send(Action::FlowHost(host)).is_err() {
                    return;
                }
                if tick.is_multiple_of(FACTORY_EVERY_HOST_POLLS) {
                    let factory = fetch_json(&http, &format!("{factory_base}{FACTORY_LIVE_PATH}"))
                        .await
                        .and_then(|body| crate::shell::flow_panel::FactoryCounts::from_live(&body));
                    if actions.send(Action::FlowFactory(factory)).is_err() {
                        return;
                    }
                }
                tick = tick.wrapping_add(1);
                tokio::time::sleep(HOST_POLL_INTERVAL).await;
            }
        })
    }

    pub fn spawn_global_event_stream(&self, actions: mpsc::UnboundedSender<Action>) {
        let http = self.http.clone();
        let url = format!("{}{EVENTS_PATH}", self.base);
        tokio::spawn(async move {
            loop {
                let req = http
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(60 * 60 * 24 * 365));
                let resp = match req.send().await.and_then(|r| r.error_for_status()) {
                    Ok(r) => r,
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        continue; // self-heal: permissions must keep flowing
                    }
                };
                let mut stream = resp.bytes_stream();
                let mut buf = String::new();
                while let Some(chunk) = stream.next().await {
                    let Ok(bytes) = chunk else { break };
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(idx) = buf.find("\n\n") {
                        let frame = buf[..idx].to_string();
                        buf.drain(..idx + 2);
                        if let Some(env) = parse_sse_data::<EventEnvelope>(&frame) {
                            let _ = actions.send(Action::OceanEvent(Box::new(env)));
                        }
                    }
                }
                // Dropped: brief backoff, then resubscribe.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    }

    /// Reload a synchronized, identity-checked session baseline. This is the
    /// only recovery path after a compact outcome or replay anchor is uncertain.
    pub async fn refresh_compacted_session(
        &self,
        session_id: AgentSessionId,
    ) -> Result<SessionSyncResponse, CompactFailure> {
        let response = self
            .http
            .get(format!(
                "{}{}",
                self.base,
                SESSION_SYNC_PATH.replace("{id}", &session_id.0.to_string())
            ))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| CompactFailure {
                message: format!("session sync failed: {error}"),
                transcript_may_have_changed: true,
            })?;
        let status = response.status();
        let sync = response
            .json::<SessionSyncResponse>()
            .await
            .map_err(|error| CompactFailure {
                message: format!("session sync failed: {error}"),
                transcript_may_have_changed: true,
            })?;
        if sync.session_id != session_id.0 {
            return Err(CompactFailure {
                message: "session sync response named a different session".into(),
                transcript_may_have_changed: true,
            });
        }
        if !status.is_success() || !sync.ok {
            return Err(CompactFailure {
                message: sync
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("session sync failed ({status})")),
                transcript_may_have_changed: true,
            });
        }
        let snapshot = sync.snapshot.as_ref().ok_or_else(|| CompactFailure {
            message: "session sync response omitted its authoritative snapshot".into(),
            transcript_may_have_changed: true,
        })?;
        if snapshot.session_id != session_id.0 {
            return Err(CompactFailure {
                message: "session sync snapshot named a different session".into(),
                transcript_may_have_changed: true,
            });
        }
        crate::shell::sessions::history_from_sync_snapshot(snapshot).map_err(|message| {
            CompactFailure {
                message,
                transcript_may_have_changed: true,
            }
        })?;
        if sync
            .fence
            .as_ref()
            .and_then(|fence| fence.event_id)
            .is_none()
        {
            return Err(CompactFailure {
                message: "session sync response omitted its replay fence".into(),
                transcript_may_have_changed: true,
            });
        }
        Ok(sync)
    }

    /// Compact a bound session. The daemon returns the replacement transcript
    /// and replay fence from inside the same per-session operation lease; no
    /// independent GET is allowed across that synchronization seam.
    pub async fn compact_session(
        &self,
        session_id: AgentSessionId,
    ) -> Result<CompactResponse, CompactFailure> {
        let response = self
            .http
            .post(format!(
                "{}{}",
                self.base,
                SESSION_COMPACT_PATH.replace("{id}", &session_id.0.to_string())
            ))
            .send()
            .await
            .map_err(|error| CompactFailure {
                message: error.to_string(),
                // A pure connection failure proves the POST was not accepted;
                // every later transport failure has an unknown commit outcome.
                transcript_may_have_changed: !error.is_connect(),
            })?;
        let status = response.status();
        let compact = response
            .json::<CompactResponse>()
            .await
            .map_err(|error| CompactFailure {
                message: error.to_string(),
                // Without the typed body there is no proof the daemon rejected
                // before commit, regardless of the proxy/status code observed.
                transcript_may_have_changed: true,
            })?;
        if compact.session_id != session_id.0 {
            return Err(CompactFailure {
                message: "compact response named a different session".into(),
                transcript_may_have_changed: true,
            });
        }
        if !status.is_success() {
            let documented_precommit_rejection =
                !compact.ok && COMPACT_PRECOMMIT_REJECTIONS.contains(&status.as_u16());
            return Err(CompactFailure {
                message: if compact.stderr.trim().is_empty() {
                    format!("compact failed ({status})")
                } else {
                    compact.stderr.clone()
                },
                transcript_may_have_changed: !documented_precommit_rejection,
            });
        }
        if !compact.ok {
            return Err(CompactFailure {
                message: if compact.stderr.trim().is_empty() {
                    "compact failed".into()
                } else {
                    compact.stderr.clone()
                },
                transcript_may_have_changed: false,
            });
        }
        let snapshot = compact.sync.as_ref().ok_or_else(|| CompactFailure {
            message: "compact response omitted its authoritative snapshot".into(),
            transcript_may_have_changed: true,
        })?;
        if snapshot.session_id != session_id.0 {
            return Err(CompactFailure {
                message: "compact snapshot named a different session".into(),
                transcript_may_have_changed: true,
            });
        }
        crate::shell::sessions::history_from_sync_snapshot(snapshot).map_err(|message| {
            CompactFailure {
                message,
                transcript_may_have_changed: true,
            }
        })?;
        if compact
            .fence
            .as_ref()
            .and_then(|fence| fence.event_id)
            .is_none()
        {
            return Err(CompactFailure {
                message: "compact response omitted its replay fence".into(),
                transcript_may_have_changed: true,
            });
        }
        Ok(compact)
    }

    /// Cancel the daemon request backing the active turn. This mirrors the
    /// working MacBook TUI path from `5f3fddd6`: the agent turn id is also the
    /// daemon request id.
    pub async fn cancel_request(&self, request_id: RequestId) -> Result<String, String> {
        let response = self
            .http
            .post(format!(
                "{}{}",
                self.base,
                REQUEST_CANCEL_PATH.replace("{id}", &request_id.to_string())
            ))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let value = response
            .json::<serde_json::Value>()
            .await
            .map_err(|error| error.to_string())?;
        let ok = value
            .get(CANCEL_OK_KEY)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let message = value
            .get(CANCEL_MESSAGE_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("cancel request failed")
            .to_string();
        if status.is_success() && ok {
            Ok(message)
        } else {
            Err(message)
        }
    }

    /// `POST /v1/permissions/{id}/decision`, replaying the turn's decision
    /// token (OCEAN-185) so the daemon accepts the approval.
    pub async fn permission_decision(
        &self,
        permission_id: PermissionId,
        allow: bool,
        decision_token: Option<String>,
    ) -> Result<(), String> {
        let body = permission_decision_body(permission_id, allow, decision_token);
        self.http
            .post(format!(
                "{}{}",
                self.base,
                PERMISSION_DECISION_PATH.replace("{id}", &permission_id.to_string())
            ))
            .json(&body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Fetch the daemon-owned global approval policy for `/permissions`.
    pub async fn permission_settings(&self) -> Result<PermissionSettingsResponse, String> {
        let response = self
            .http
            .get(format!("{}{PERMISSION_SETTINGS_PATH}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<PermissionSettingsResponse>()
            .await
            .map_err(|e| e.to_string())?;
        if response.ok {
            Ok(response)
        } else {
            Err(response
                .error
                .unwrap_or_else(|| "daemon rejected permission settings read".into()))
        }
    }

    /// Persist a new daemon-owned approval policy. The response is authoritative
    /// because `OCEAN_YOLO` may mask the saved choice.
    pub async fn set_permission_mode(
        &self,
        mode: PermissionMode,
    ) -> Result<PermissionSettingsResponse, String> {
        let response = self
            .http
            .post(format!("{}{PERMISSION_SETTINGS_PATH}", self.base))
            .json(&PermissionSettingsRequest { mode })
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<PermissionSettingsResponse>()
            .await
            .map_err(|e| e.to_string())?;
        if response.ok {
            Ok(response)
        } else {
            Err(response
                .error
                .unwrap_or_else(|| "daemon rejected permission mode save".into()))
        }
    }
}

/// One entry from `GET /v1/models` — the daemon's model registry plus the
/// readiness stamp (is the provider's credential visible to the daemon?).
/// `ready` defaults to true so a pre-readiness daemon still yields a fully
/// selectable menu instead of an all-grey one.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct ModelEntry {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default = "bool_true")]
    pub ready: bool,
}

fn bool_true() -> bool {
    true
}

/// The daemon's currently-selected global model.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct CurrentModel {
    pub model: String,
}

/// Response shape of `GET /v1/models`.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct ModelsResponse {
    pub current: CurrentModel,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
}
/// Authoritative model pin for one daemon-owned session.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct SessionConfigResponse {
    pub session_id: AgentSessionId,
    pub model: String,
    #[serde(default)]
    pub config_revision: u64,
}

#[derive(serde::Serialize)]
struct SessionModelPatch<'a> {
    model: &'a str,
}

// The session wire this client depends on beyond session create. Each literal
// is held inside `docs/contracts/session-wire.json` by
// `session_stream_sync_and_config_are_inside_the_published_session_wire`.
const AGENT_EVENTS_PATH: &str = "/v1/agent/events";
/// The SSE frame name of the agent stream's reset-required signal.
const AGENT_STREAM_ERROR_EVENT: &str = "error";
/// The scoped extension that tells a synchronized client to call `/sync`.
pub(crate) const SESSION_CHANGED_EXTENSION: &str = "ocean.session_changed";
const TUI_CLIENT_TYPE: &str = "tui";
const SESSION_SYNC_PATH: &str = "/v1/sessions/{id}/sync";
const SESSION_CONFIG_PATH: &str = "/v1/agent/sessions/{id}/config";
const SESSION_CONFIG_ERROR_KEY: &str = "error";
/// The daemon's answer to a PATCH while the session's operation lease is held.
const SESSION_ACTIVE_OPERATION: &str = "session has an active operation; try again shortly";

fn session_config_url(base: &str, session_id: AgentSessionId) -> String {
    format!(
        "{base}{}",
        SESSION_CONFIG_PATH.replace("{id}", &session_id.to_string())
    )
}

// The rest of the daemon wire this client calls. Each literal is held inside
// `docs/contracts/session-wire.json` by
// `daemon_routes_are_inside_the_published_session_wire`, and the Observatory
// ones inside `docs/contracts/observatory-wire.json` by
// `observatory_client_is_inside_the_published_observatory_wire`.
const HEALTH_PATH: &str = "/health";
const SESSIONS_PATH: &str = "/v1/agent/sessions";
const AGENT_TURNS_PATH: &str = "/v1/agent/turns";
const AGENT_EVENTS_SESSION_QUERY: &str = "session_id";
const AGENT_EVENTS_REPLAY_QUERY: &str = "replay";
const SESSION_COMPACT_PATH: &str = "/v1/sessions/{id}/compact";
/// Compact statuses whose typed `ok:false` body proves the daemon refused
/// before touching the transcript.
const COMPACT_PRECOMMIT_REJECTIONS: [u16; 3] = [404, 409, 429];
const REQUEST_CANCEL_PATH: &str = "/v1/requests/{id}/cancel";
const CANCEL_OK_KEY: &str = "ok";
const CANCEL_MESSAGE_KEY: &str = "message";
const PERMISSION_DECISION_PATH: &str = "/v1/permissions/{id}/decision";
const PERMISSION_SETTINGS_PATH: &str = "/v1/settings/permissions";
const MODELS_PATH: &str = "/v1/models";
const MEMORY_PATH: &str = "/v1/memory";
const LSP_PATH: &str = "/v1/lsp";
const LSP_CWD_QUERY: &str = "cwd";
const EVENTS_PATH: &str = "/v1/events";
const HOST_PATH: &str = "/v1/host";
const HOST_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Where the `aw` console reaches AgentsWorld's control API by default.
const FACTORY_DEFAULT_URL: &str = "http://127.0.0.1:4795";
const FACTORY_LIVE_PATH: &str = "/api/v1/live";
/// The factory is read on every sixth host poll (every 30 seconds).
const FACTORY_EVERY_HOST_POLLS: u64 = 6;

/// One short, credential-free JSON read. Any failure is `None`: both FLOW
/// status cards are optional.
async fn fetch_json(http: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    let response = http
        .get(url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    serde_json::from_str(&response.text().await.ok()?).ok()
}

const OBSERVATORY_SNAPSHOT_PATH: &str = "/v1/observatory/snapshot";
const OBSERVATORY_EVENTS_PATH: &str = "/v1/observatory/events";
const OBSERVATORY_DETAIL_QUERY: &str = "detail";
const OBSERVATORY_AFTER_QUERY: &str = "after";
const OBSERVATORY_SCOPE_QUERY: &str = "scope";
/// The `detail` and `scope` value the TUI asks for on both Observatory routes.
const OBSERVATORY_SUMMARY: &str = "summary";
const OBSERVATORY_RESUME_HEADER: &str = "Last-Event-ID";
/// The Observatory frames that end a tail and force a fresh snapshot.
const OBSERVATORY_RESET_FRAME: &str = "reset";
const OBSERVATORY_ERROR_FRAME: &str = "error";

const SESSION_MODEL_RETRY_DELAY: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 500 });

/// One retained memory from `GET /v1/memory`, for the `/memory` browser.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MemoryEntry {
    pub kind: String,
    pub text: String,
}

/// Response shape of `GET /v1/memory`.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MemoryResponse {
    #[serde(default)]
    pub memories: Vec<MemoryEntry>,
}

impl DaemonClient {
    /// `GET /v1/models` — the registry with per-model readiness, for the
    /// `/models` picker overlay.
    pub async fn models(&self) -> Result<ModelsResponse, String> {
        self.http
            .get(format!("{}{MODELS_PATH}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<ModelsResponse>()
            .await
            .map_err(|e| e.to_string())
    }

    /// Read the model actually pinned to a session. The TUI never infers this
    /// from the daemon-wide `/v1/models.current` fallback.
    pub async fn session_config(
        &self,
        session_id: AgentSessionId,
    ) -> Result<SessionConfigResponse, String> {
        self.http
            .get(session_config_url(&self.base, session_id))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|error| error.to_string())?
            .json::<SessionConfigResponse>()
            .await
            .map_err(|error| error.to_string())
    }

    /// Persist a model selection on the daemon-owned session and return the
    /// authoritative catalog-resolved model/provider pair.
    pub async fn set_session_model(
        &self,
        session_id: AgentSessionId,
        model: &str,
    ) -> Result<SessionConfigResponse, String> {
        let response = self
            .http
            .patch(session_config_url(&self.base, session_id))
            .json(&SessionModelPatch { model })
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let payload = response
            .json::<serde_json::Value>()
            .await
            .map_err(|error| format!("invalid session model response: {error}"))?;
        if !status.is_success() {
            return Err(payload
                .get(SESSION_CONFIG_ERROR_KEY)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("daemon rejected session model")
                .to_string());
        }
        serde_json::from_value(payload)
            .map_err(|error| format!("invalid session model response: {error}"))
    }

    /// Persist a model as soon as the daemon-owned session operation lease is
    /// idle. A running turn legitimately makes PATCH return 409; treating that
    /// as a terminal save failure made the picker snap back to the old model.
    /// The caller owns/aborts this future when a newer pick or session binding
    /// supersedes it, so only the latest generation may release queued work.
    pub async fn set_session_model_when_idle(
        &self,
        session_id: AgentSessionId,
        model: &str,
        mut on_wait: impl FnMut(),
    ) -> Result<SessionConfigResponse, String> {
        let mut announced_wait = false;
        loop {
            match self.set_session_model(session_id, model).await {
                Err(error) if error == SESSION_ACTIVE_OPERATION => {
                    if !announced_wait {
                        announced_wait = true;
                        on_wait();
                    }
                    tokio::time::sleep(SESSION_MODEL_RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }

    /// `GET /v1/memory` — the operator's retained memories, for `/memory`.
    pub async fn memory(&self) -> Result<MemoryResponse, String> {
        self.http
            .get(format!("{}{MEMORY_PATH}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<MemoryResponse>()
            .await
            .map_err(|e| e.to_string())
    }

    /// `POST /v1/voice/stt` — daemon-owned xAI batch transcription. The TUI
    /// sends a bounded WAV and never handles provider credentials itself.
    pub async fn transcribe_voice(&self, wav: Vec<u8>) -> Result<String, String> {
        let response = self
            .http
            .post(format!("{}{STT_PATH}", self.base))
            .header(reqwest::header::CONTENT_TYPE, STT_CONTENT_TYPE)
            .body(wav)
            .send()
            .await
            .map_err(|error| format!("dictation could not reach the daemon: {error}"))?;
        let status = response.status();
        let payload = response
            .json::<serde_json::Value>()
            .await
            .map_err(|error| format!("dictation response was not valid JSON: {error}"))?;
        if !status.is_success() {
            return Err(payload
                .get(VOICE_ERROR_KEY)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("dictation transcription failed")
                .to_string());
        }
        let text = payload
            .get(STT_TEXT_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            Err("no speech heard — try again".into())
        } else {
            Ok(text)
        }
    }

    /// `GET /v1/lsp?cwd=<workspace>` — language servers relevant to the
    /// workspace + their install/ready state, for the `/lsp` panel.
    pub async fn lsp(&self, cwd: &str) -> Result<LspResponse, String> {
        self.http
            .get(format!("{}{LSP_PATH}", self.base))
            .query(&[(LSP_CWD_QUERY, cwd)])
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string())?
            .json::<LspResponse>()
            .await
            .map_err(|e| e.to_string())
    }
}

/// One language server from `GET /v1/lsp`, for the `/lsp` panel.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct LspServer {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub ready: bool,
}

/// Response shape of `GET /v1/lsp`.
#[derive(Debug, Clone, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct LspResponse {
    #[serde(default)]
    pub servers: Vec<LspServer>,
}

/// Pull the `id:` line out of one SSE frame (for Last-Event-ID replay).
fn parse_sse_id(frame: &str) -> Option<String> {
    frame.lines().find_map(|l| {
        l.strip_prefix("id:")
            .map(|rest| rest.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

fn parse_sse_event(frame: &str) -> Option<&str> {
    frame.lines().find_map(|line| {
        line.strip_prefix("event:")
            .map(str::trim)
            .filter(|event| !event.is_empty())
    })
}

enum ObservatoryFrame {
    KeepAlive,
    Event(Box<ObservatoryEventEnvelope>),
    Rebaseline,
}

/// Whether a decoded Observatory envelope extends the current baseline.
///
/// The daemon signals a live-tail hole with a typed `StreamGap` envelope
/// (Gate 1 manifest §2.1 Property 4, §7.2), and §2.1 says the client "must
/// request a fresh snapshot after a gap"; a `StreamReset` means the same.
/// Either one ends the baseline by name, as does a daemon restart or a cursor
/// that does not follow the last one applied.
fn observatory_event_continues(
    event: &ObservatoryEventEnvelope,
    daemon_instance_id: &str,
    cursor: Cursor,
) -> bool {
    match event.payload {
        EventPayload::StreamGap { .. } | EventPayload::StreamReset { .. } => false,
        _ => {
            event.daemon_instance_id == daemon_instance_id
                && event.cursor.is_consecutive_after(cursor)
        }
    }
}

fn parse_observatory_frame(frame: &str) -> ObservatoryFrame {
    if matches!(
        parse_sse_event(frame),
        Some(OBSERVATORY_RESET_FRAME | OBSERVATORY_ERROR_FRAME)
    ) {
        return ObservatoryFrame::Rebaseline;
    }
    // Keepalive/comment frames carry no data. Any data frame on this typed
    // stream that fails schema decoding is a continuity break: rebaseline now
    // rather than waiting for a later cursor gap to expose it. (Gap signals
    // are typed envelopes and never land here; this is the backstop for a
    // frame the TUI's schema does not know, including the untyped
    // `"kind":"stream.gap"` frame daemons before the typed gap sent.)
    if !frame.lines().any(|line| line.starts_with("data:")) {
        return ObservatoryFrame::KeepAlive;
    }
    parse_sse_data::<ObservatoryEventEnvelope>(frame)
        .map(Box::new)
        .map(ObservatoryFrame::Event)
        .unwrap_or(ObservatoryFrame::Rebaseline)
}

/// Decode one SSE frame's `data:` payload as `T`.
fn parse_sse_data<T: serde::de::DeserializeOwned>(frame: &str) -> Option<T> {
    let mut data = String::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
        }
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_str::<T>(&data).ok()
}

/// Pull the `data:` payload(s) out of one SSE frame and decode the JSON
/// `AgentTurnEvent`. Ignores `id:`/`event:`/comment lines.
/// The `POST /v1/agent/sessions` body this client sends. Its keys are held
/// inside `docs/contracts/session-wire.json` by
/// `session_client_is_inside_the_published_session_wire`.
fn session_create_request(workspace_root: &str, model: Option<&str>) -> AgentSessionCreateRequest {
    AgentSessionCreateRequest {
        workspace_root: workspace_root.to_string(),
        project_id: None,
        model: model.map(str::to_string),
        client_type: Some(TUI_CLIENT_TYPE.into()),
        title: None,
    }
}

/// The `POST /v1/permissions/{id}/decision` body this client sends.
fn permission_decision_body(
    permission_id: PermissionId,
    allow: bool,
    decision_token: Option<String>,
) -> PermissionDecisionRequest {
    PermissionDecisionRequest {
        permission_id,
        decision: if allow {
            PermissionDecision::Allow
        } else {
            PermissionDecision::Deny { reason: None }
        },
        decision_token,
    }
}

// The voice wire dictation depends on. Each literal is held inside
// `docs/contracts/voice-wire.json` by
// `stt_client_is_inside_the_published_voice_wire`.
const STT_PATH: &str = "/v1/voice/stt";
const STT_CONTENT_TYPE: &str = "audio/wav";
const STT_TEXT_KEY: &str = "text";
const VOICE_ERROR_KEY: &str = "error";

fn status_proves_turn_rejection(status: reqwest::StatusCode) -> bool {
    status.is_client_error() && status != reqwest::StatusCode::REQUEST_TIMEOUT
}

fn parse_sse_frame(frame: &str) -> Option<AgentTurnEvent> {
    let mut data = String::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
        }
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_str::<AgentTurnEvent>(&data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(json: &str) -> serde_json::Value {
        serde_json::from_str(json).expect("contract parses")
    }

    fn strings(value: &serde_json::Value) -> Vec<String> {
        value
            .as_array()
            .unwrap_or_else(|| panic!("{value} is a list"))
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    fn object_keys(value: serde_json::Value) -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    /// Consumer half of the voice contract: dictation posts to a published
    /// route, labels its body with a WAV type the daemon accepts, and reads
    /// only published response and error keys.
    #[test]
    fn stt_client_is_inside_the_published_voice_wire() {
        let voice = contract(include_str!("../../../../docs/contracts/voice-wire.json"));
        assert!(
            strings(&voice["routes"]).contains(&format!("POST {STT_PATH}")),
            "{STT_PATH} is a published voice route"
        );
        assert!(
            strings(&voice["stt"]["wav_content_types"]).contains(&STT_CONTENT_TYPE.to_string()),
            "{STT_CONTENT_TYPE} is a published STT WAV type"
        );
        assert!(
            strings(&voice["stt"]["response_keys"]).contains(&STT_TEXT_KEY.to_string()),
            "{STT_TEXT_KEY} is a published STT response key"
        );
        assert_eq!(voice["error_key"], VOICE_ERROR_KEY);
    }

    /// Consumer half of the session contract. The TUI decodes agent events
    /// with the shared `AgentTurnEvent`, so it must know every published
    /// event type (a published type the decoder rejects as an unknown variant
    /// would be dropped silently by `parse_sse_frame`), every variant the TUI
    /// branches on must be published, and the session-create body it sends
    /// and the response it decodes must stay inside the published keys.
    #[test]
    fn session_client_is_inside_the_published_session_wire() {
        let session = contract(include_str!("../../../../docs/contracts/session-wire.json"));
        assert_eq!(session["agent_event_tag"], "type");
        let published = strings(&session["agent_event_types"]);
        for name in &published {
            // A bare tag usually lacks the variant's fields; what matters is
            // that the failure is never "unknown variant".
            if let Err(error) =
                serde_json::from_value::<AgentTurnEvent>(serde_json::json!({ "type": name }))
            {
                assert!(
                    !error.to_string().contains("unknown variant"),
                    "the TUI's event decoder does not know published type {name}: {error}"
                );
            }
        }

        // Every agent-event variant the TUI names in its source, in snake_case.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut named = std::collections::BTreeSet::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (at, needle) in text.match_indices("AgentTurnEvent::") {
                    let name: String = text[at + needle.len()..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
                        continue;
                    }
                    let mut snake = String::new();
                    for (i, c) in name.chars().enumerate() {
                        if c.is_ascii_uppercase() && i > 0 {
                            snake.push('_');
                        }
                        snake.push(c.to_ascii_lowercase());
                    }
                    named.insert(snake);
                }
            }
        }
        assert!(
            named.contains("turn_finished"),
            "the scan found the TUI's matches"
        );
        for name in &named {
            assert!(
                published.contains(name),
                "the TUI branches on unpublished agent event {name}"
            );
        }

        let request_fields = strings(&session["session_create_request_fields"]);
        let sent = serde_json::to_value(session_create_request("/w", Some("m"))).unwrap();
        for key in object_keys(sent) {
            assert!(
                request_fields.contains(&key),
                "the TUI sends unpublished session-create field {key}"
            );
        }
        let response_keys = strings(&session["session_create_response_keys"]);
        let decoded = serde_json::to_value(AgentSessionCreateResponse {
            session_id: AgentSessionId(uuid::Uuid::nil()),
            cwd: "/w".into(),
            client_type: Some("tui".into()),
        })
        .unwrap();
        for key in object_keys(decoded) {
            assert!(
                response_keys.contains(&key),
                "the TUI decodes unpublished session-create key {key}"
            );
        }
    }

    /// Consumer half of the rest of the session contract: the agent stream
    /// route and its reset-required frame name, the sync invalidation
    /// extension, the client type, and the sync and config routes, bodies,
    /// error key and busy answer the TUI relies on.
    #[test]
    fn session_stream_sync_and_config_are_inside_the_published_session_wire() {
        let session = contract(include_str!("../../../../docs/contracts/session-wire.json"));
        assert_eq!(
            session["agent_events_route"],
            format!("GET {AGENT_EVENTS_PATH}")
        );
        assert_eq!(
            session["agent_events_error"]["event"],
            AGENT_STREAM_ERROR_EVENT
        );
        assert_eq!(
            session["session_changed_extension"],
            SESSION_CHANGED_EXTENSION
        );
        assert!(
            strings(&session["session_create_client_types"]["known"])
                .contains(&TUI_CLIENT_TYPE.to_string()),
            "{TUI_CLIENT_TYPE} is a published client type"
        );

        let sync = &session["session_sync"];
        assert_eq!(sync["route"], format!("GET {SESSION_SYNC_PATH}"));
        let decoded = serde_json::to_value(SessionSyncResponse {
            ok: true,
            session_id: uuid::Uuid::nil(),
            snapshot: Some(ocean_core::SessionSyncSnapshot {
                session_id: uuid::Uuid::nil(),
                model: "m".into(),
                provider: "p".into(),
                config_revision: 1,
                transcript: Vec::new(),
                truncated_messages: 1,
                truncated_text_bytes: 1,
            }),
            fence: Some(ocean_core::SessionEventFence {
                event_id: Some(uuid::Uuid::nil()),
            }),
            error: Some("e".into()),
        })
        .unwrap();
        for (value, field) in [
            (&decoded, "response_fields"),
            (&decoded["snapshot"], "snapshot_fields"),
            (&decoded["fence"], "fence_fields"),
        ] {
            let published = strings(&sync[field]);
            for key in object_keys(value.clone()) {
                assert!(
                    published.contains(&key),
                    "the TUI decodes unpublished sync key {key} ({field})"
                );
            }
        }

        let config = &session["session_config"];
        let routes = strings(&config["routes"]);
        for method in ["GET", "PATCH"] {
            let route = format!("{method} {SESSION_CONFIG_PATH}");
            assert!(routes.contains(&route), "{route} is published");
        }
        let request_fields = strings(&config["patch_request_fields"]);
        for key in object_keys(serde_json::to_value(SessionModelPatch { model: "m" }).unwrap()) {
            assert!(
                request_fields.contains(&key),
                "the TUI sends unpublished config field {key}"
            );
        }
        let response_keys = strings(&config["response_keys"]);
        let decoded = serde_json::to_value(SessionConfigResponse {
            session_id: AgentSessionId(uuid::Uuid::nil()),
            model: "m".into(),
            config_revision: 1,
        })
        .unwrap();
        for key in object_keys(decoded) {
            assert!(
                response_keys.contains(&key),
                "the TUI decodes unpublished config key {key}"
            );
        }
        assert_eq!(config["error_key"], SESSION_CONFIG_ERROR_KEY);
        assert_eq!(config["busy"]["status"], 409);
        assert_eq!(config["busy"]["error"], SESSION_ACTIVE_OPERATION);
    }

    /// Records the field (struct) or variant (unit enum) names a `Deserialize`
    /// derive hands its deserializer, renames applied: the same probe the
    /// daemon's contract tests use, so both sides read names from the types.
    struct SerdeNames<'a>(&'a mut Option<&'static [&'static str]>);

    impl<'de> serde::Deserializer<'de> for SerdeNames<'_> {
        type Error = serde::de::value::Error;

        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("serde name probe"))
        }

        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = Some(fields);
            Err(serde::de::Error::custom("serde name probe"))
        }

        fn deserialize_enum<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            variants: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = Some(variants);
            Err(serde::de::Error::custom("serde name probe"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map identifier ignored_any
        }
    }

    fn serde_names<T: serde::de::DeserializeOwned>() -> Vec<String> {
        let mut captured = None;
        let _ = T::deserialize(SerdeNames(&mut captured));
        captured
            .unwrap_or_else(|| panic!("{} exposes no derived names", std::any::type_name::<T>()))
            .iter()
            .map(|name| (*name).to_string())
            .collect()
    }

    /// Assert every name is in the published list.
    fn inside<S: AsRef<str>>(
        published: &serde_json::Value,
        names: impl IntoIterator<Item = S>,
        what: &str,
    ) {
        let published = strings(published);
        for name in names {
            assert!(
                published.iter().any(|p| p == name.as_ref()),
                "the TUI relies on unpublished {what} {:?}",
                name.as_ref()
            );
        }
    }

    fn codes(value: &serde_json::Value) -> Vec<u16> {
        value
            .as_array()
            .unwrap_or_else(|| panic!("{value} is a list"))
            .iter()
            .map(|v| u16::try_from(v.as_u64().unwrap()).unwrap())
            .collect()
    }

    /// Every `Type::Variant` the TUI's source names, as written.
    fn named_variants(prefix: &str) -> std::collections::BTreeSet<String> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut named = std::collections::BTreeSet::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (at, needle) in text.match_indices(prefix) {
                    let name: String = text[at + needle.len()..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect();
                    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                        named.insert(name);
                    }
                }
            }
        }
        named
    }

    fn snake_case(name: &str) -> String {
        let mut snake = String::new();
        for (i, c) in name.chars().enumerate() {
            if c.is_ascii_uppercase() && i > 0 {
                snake.push('_');
            }
            snake.push(c.to_ascii_lowercase());
        }
        snake
    }

    /// Consumer half of the daemon-control part of the session contract:
    /// every route the TUI calls besides the session stream, sync, config and
    /// dictation is published, with the bodies it sends and the keys and
    /// statuses it relies on.
    #[test]
    fn daemon_routes_are_inside_the_published_session_wire() {
        let session = contract(include_str!("../../../../docs/contracts/session-wire.json"));
        assert_eq!(
            session["session_create_route"],
            format!("POST {SESSIONS_PATH}")
        );

        let host = &session["host"];
        assert_eq!(host["route"], format!("GET {HOST_PATH}"));
        inside(
            &host["response_fields"],
            serde_names::<crate::shell::flow_panel::HostStatus>(),
            "host key",
        );

        let health = &session["health"];
        assert_eq!(health["route"], format!("GET {HEALTH_PATH}"));
        inside(
            &health["response_fields"],
            serde_names::<HealthResponse>(),
            "health key",
        );

        // Turns: the shared request and acknowledgement, the busy answer the
        // TUI matches, and a deliberate branch for every published status.
        let turn = &session["agent_turn"];
        assert_eq!(turn["route"], format!("POST {AGENT_TURNS_PATH}"));
        inside(
            &turn["request_fields"],
            serde_names::<AgentTurnRequest>(),
            "turn field",
        );
        inside(
            &turn["response_fields"],
            serde_names::<AgentTurnResponse>(),
            "turn key",
        );
        assert_eq!(turn["busy"]["status"], 409);
        assert_eq!(turn["busy"]["error"], SESSION_ACTIVE_OPERATION);
        for code in codes(&turn["statuses"]) {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(
                status.is_success()
                    || status.is_server_error()
                    || status_proves_turn_rejection(status),
                "published turn status {code} has no deliberate branch"
            );
        }

        inside(
            &session["agent_events_query_fields"],
            [AGENT_EVENTS_SESSION_QUERY, AGENT_EVENTS_REPLAY_QUERY],
            "agent events query",
        );

        let compact = &session["session_compact"];
        assert_eq!(compact["route"], format!("POST {SESSION_COMPACT_PATH}"));
        inside(
            &compact["response_fields"],
            serde_names::<CompactResponse>(),
            "compact key",
        );
        for code in COMPACT_PRECOMMIT_REJECTIONS {
            assert!(
                codes(&compact["statuses"]).contains(&code),
                "the TUI treats unpublished compact status {code} as a pre-commit refusal"
            );
        }

        let cancel = &session["request_cancel"];
        assert_eq!(cancel["route"], format!("POST {REQUEST_CANCEL_PATH}"));
        inside(
            &cancel["response_fields"],
            [CANCEL_OK_KEY, CANCEL_MESSAGE_KEY],
            "cancel key",
        );

        let decision = &session["permission_decision"];
        assert_eq!(
            decision["route"],
            format!("POST {PERMISSION_DECISION_PATH}")
        );
        for allow in [true, false] {
            let body = serde_json::to_value(permission_decision_body(
                uuid::Uuid::nil(),
                allow,
                Some("t".into()),
            ))
            .unwrap();
            inside(
                &decision["request_fields"],
                object_keys(body.clone()),
                "decision field",
            );
            inside(
                &decision["decisions"],
                [body["decision"].as_str().unwrap()],
                "decision",
            );
        }

        let settings = &session["permission_settings"];
        for method in ["GET", "POST"] {
            inside(
                &settings["routes"],
                [format!("{method} {PERMISSION_SETTINGS_PATH}")],
                "settings route",
            );
        }
        inside(
            &settings["request_fields"],
            serde_names::<PermissionSettingsRequest>(),
            "settings field",
        );
        inside(
            &settings["response_fields"],
            serde_names::<PermissionSettingsResponse>(),
            "settings key",
        );
        inside(
            &settings["modes"],
            serde_names::<PermissionMode>(),
            "permission mode",
        );

        let models = &session["models"];
        assert_eq!(models["route"], format!("GET {MODELS_PATH}"));
        let decoded = serde_json::to_value(ModelsResponse {
            current: CurrentModel { model: "m".into() },
            models: vec![ModelEntry {
                id: "i".into(),
                provider: "p".into(),
                label: "l".into(),
                ready: true,
            }],
        })
        .unwrap();
        inside(
            &models["response_fields"],
            object_keys(decoded.clone()),
            "models key",
        );
        inside(
            &models["current_fields"],
            object_keys(decoded["current"].clone()),
            "current-model key",
        );
        inside(
            &models["model_fields"],
            object_keys(decoded["models"][0].clone()),
            "model key",
        );

        let memory = &session["memory"];
        assert_eq!(memory["route"], format!("GET {MEMORY_PATH}"));
        let decoded = serde_json::to_value(MemoryResponse {
            memories: vec![MemoryEntry {
                kind: "k".into(),
                text: "t".into(),
            }],
        })
        .unwrap();
        inside(
            &memory["response_fields"],
            object_keys(decoded.clone()),
            "memory key",
        );
        inside(
            &memory["memory_fields"],
            object_keys(decoded["memories"][0].clone()),
            "memory entry key",
        );

        let lsp = &session["lsp"];
        assert_eq!(lsp["route"], format!("GET {LSP_PATH}"));
        inside(&lsp["query_fields"], [LSP_CWD_QUERY], "lsp query");
        let decoded = serde_json::to_value(LspResponse {
            servers: vec![LspServer {
                name: "n".into(),
                command: "c".into(),
                extensions: Vec::new(),
                ready: true,
            }],
        })
        .unwrap();
        inside(
            &lsp["response_fields"],
            object_keys(decoded.clone()),
            "lsp key",
        );
        inside(
            &lsp["server_fields"],
            object_keys(decoded["servers"][0].clone()),
            "lsp server key",
        );

        // GET /v1/events: the shared decoder knows every published event type,
        // every event the TUI branches on is published, and the envelope it
        // decodes is inside the published fields.
        let events = &session["events"];
        assert_eq!(events["route"], format!("GET {EVENTS_PATH}"));
        assert_eq!(events["event_tag"], "type");
        let published = strings(&events["event_types"]);
        for name in &published {
            if let Err(error) = serde_json::from_value::<ocean_core::OceanEvent>(
                serde_json::json!({ "type": name }),
            ) {
                assert!(
                    !error.to_string().contains("unknown variant"),
                    "the TUI's event decoder does not know published type {name}: {error}"
                );
            }
        }
        let named = named_variants("OceanEvent::");
        assert!(
            named.contains("PermissionRequest"),
            "the scan found the TUI's matches"
        );
        for name in &named {
            assert!(
                published.contains(&snake_case(name)),
                "the TUI branches on unpublished event {name}"
            );
        }
        let mut envelope = EventEnvelope::new(ocean_core::OceanEvent::SessionCreated);
        envelope.session_id = Some(uuid::Uuid::nil());
        envelope.request_id = Some(uuid::Uuid::nil());
        envelope.permission_id = Some(uuid::Uuid::nil());
        envelope.origin = Some("o".into());
        let mut decoded = serde_json::to_value(envelope).unwrap();
        decoded.as_object_mut().unwrap().remove("type");
        inside(
            &events["envelope_fields"],
            object_keys(decoded),
            "envelope key",
        );
    }

    /// Consumer half of the Observatory contract: the two routes, the query
    /// fields and values, the bearer scheme and the `401` the TUI answers by
    /// dropping its environment token, the frames it rebaselines on, the
    /// typed `StreamGap` envelope the tail sends for a hole (decoded and
    /// rebaselined on by name, not by a decode failure), the snapshot and
    /// envelope it decodes, and the payload kinds it names.
    #[test]
    fn observatory_client_is_inside_the_published_observatory_wire() {
        let wire = contract(include_str!(
            "../../../../docs/contracts/observatory-wire.json"
        ));
        assert_eq!(
            wire["auth_scheme"], "Bearer",
            "reqwest's bearer_auth sends Bearer"
        );

        let snapshot = &wire["snapshot"];
        assert_eq!(
            snapshot["route"],
            format!("GET {OBSERVATORY_SNAPSHOT_PATH}")
        );
        inside(
            &snapshot["query_fields"],
            [OBSERVATORY_DETAIL_QUERY],
            "snapshot query",
        );
        inside(
            &snapshot["detail_values"],
            [OBSERVATORY_SUMMARY],
            "detail value",
        );
        assert!(codes(&snapshot["statuses"]).contains(&401));
        inside(
            &snapshot["response_fields"],
            serde_names::<ObservatorySnapshot>(),
            "snapshot key",
        );

        let events = &wire["events"];
        assert_eq!(events["route"], format!("GET {OBSERVATORY_EVENTS_PATH}"));
        inside(
            &events["query_fields"],
            [OBSERVATORY_AFTER_QUERY, OBSERVATORY_SCOPE_QUERY],
            "events query",
        );
        inside(
            &events["scope_values"],
            [OBSERVATORY_SUMMARY],
            "scope value",
        );
        assert!(events["resume_header"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case(OBSERVATORY_RESUME_HEADER));
        assert!(codes(&events["statuses"]).contains(&401));
        inside(
            &events["envelope_fields"],
            serde_names::<ObservatoryEventEnvelope>(),
            "envelope key",
        );

        let frames = strings(&events["frames"]);
        inside(
            &events["frames"],
            [OBSERVATORY_RESET_FRAME, OBSERVATORY_ERROR_FRAME],
            "frame",
        );
        for frame in &frames {
            let parsed = parse_observatory_frame(&format!("event: {frame}\ndata: {{}}"));
            assert!(
                matches!(parsed, ObservatoryFrame::Rebaseline),
                "a published {frame} frame without an envelope must rebaseline"
            );
        }
        let gap_kind = events["gap_kind"].as_str().unwrap();
        let gap_payload_kind = events["gap_payload_kind"].as_str().unwrap();
        inside(&events["event_kinds"], [gap_kind], "gap kind");
        inside(
            &events["payload_kinds"],
            [gap_payload_kind],
            "gap payload kind",
        );
        let gap = observatory_gap_frame(gap_kind, gap_payload_kind);
        let ObservatoryFrame::Event(event) = parse_observatory_frame(&gap) else {
            panic!("the published gap frame is an envelope the TUI decodes: {gap}");
        };
        assert!(
            matches!(event.payload, EventPayload::StreamGap { .. }),
            "the published gap frame decodes as StreamGap"
        );
        assert!(
            !observatory_event_continues(&event, "d", Cursor::new(1)),
            "a gap ends the baseline even when its cursor follows the last one"
        );

        assert_eq!(events["payload_tag"], "kind");
        let named = named_variants("EventPayload::");
        assert!(
            named.contains("StreamGap"),
            "the scan found the TUI's matches"
        );
        inside(&events["payload_kinds"], named, "payload kind");
    }

    #[test]
    fn only_pre_execution_4xx_statuses_are_rejections() {
        assert!(status_proves_turn_rejection(
            reqwest::StatusCode::BAD_REQUEST
        ));
        assert!(status_proves_turn_rejection(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(
            !status_proves_turn_rejection(reqwest::StatusCode::REQUEST_TIMEOUT),
            "Ocean 408 is emitted only after turn execution"
        );
        assert!(!status_proves_turn_rejection(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        ));
    }

    #[test]
    fn parses_data_frame_ignoring_id_and_comments() {
        // A TurnFinished event framed the way the daemon emits it: an `id:`
        // line, a comment, then the `data:` JSON payload.
        let frame = ": keep-alive\nid: abc-123\ndata: {\"type\":\"turn_started\",\"turn_id\":\"00000000-0000-0000-0000-000000000001\",\"session_id\":\"00000000-0000-0000-0000-000000000002\"}";
        let evt = parse_sse_frame(frame).expect("should decode data payload");
        assert!(matches!(evt, AgentTurnEvent::TurnStarted { .. }));
    }

    #[test]
    fn none_when_no_data_line() {
        assert!(parse_sse_frame(": just a comment\nid: x").is_none());
    }

    #[test]
    fn recognizes_agent_stream_error_event() {
        let frame = "event: error\ndata: {\"error\":\"subscriber lagged\"}";
        assert_eq!(parse_sse_event(frame), Some("error"));
        assert!(parse_sse_frame(frame).is_none());
    }

    /// A live-tail gap frame shaped like the daemon's `gap_envelope`, with
    /// the top-level kind and payload variant names given by the contract.
    fn observatory_gap_frame(kind: &str, payload_kind: &str) -> String {
        let data = serde_json::json!({
            "schema_version": 1,
            "cursor": "2",
            "event_id": "gap",
            "observatory_id": "o",
            "daemon_instance_id": "d",
            "occurred_at": "2026-09-26T00:00:00Z",
            "recorded_at": "2026-09-26T00:00:00Z",
            "kind": kind,
            "truth": "derived",
            "producer": { "kind": "daemon", "id": "ocean-daemon" },
            "topology": {
                "execution_id": "", "root_execution_id": "",
                "parent_execution_id": null, "edge_id": null,
                "session_id": "", "turn_id": "", "request_id": "",
            },
            "correlation": { "tool_call_id": null, "permission_id": null },
            "visibility": "metadata",
            "payload": {
                "kind": payload_kind,
                "data": { "from_cursor": "1", "to_cursor": "3", "reason": "cursor_jump" },
            },
        });
        format!("event: message\ndata: {data}")
    }

    /// The baseline survives only a consecutive, same-instance, non-signal
    /// envelope; a typed gap or reset ends it by name.
    #[test]
    fn observatory_continuity_rebaselines_on_gap_by_name() {
        let ObservatoryFrame::Event(gap) =
            parse_observatory_frame(&observatory_gap_frame("stream_gap", "StreamGap"))
        else {
            panic!("a typed gap decodes");
        };
        assert!(!observatory_event_continues(&gap, "d", Cursor::new(1)));

        let mut ordinary = gap.clone();
        ordinary.kind = ocean_observatory::EventKind::ExecutionHeartbeat;
        ordinary.payload = EventPayload::ExecutionHeartbeat {};
        assert!(observatory_event_continues(&ordinary, "d", Cursor::new(1)));
        assert!(!observatory_event_continues(&ordinary, "d", Cursor::new(0)));
        assert!(!observatory_event_continues(
            &ordinary,
            "other",
            Cursor::new(1)
        ));

        let mut reset = ordinary.clone();
        reset.payload = EventPayload::StreamReset { reason: "r".into() };
        assert!(!observatory_event_continues(&reset, "d", Cursor::new(1)));

        // The untyped frame older daemons sent still rebaselines, through
        // the undecodable-data backstop.
        let legacy = "event: message\ndata: {\"cursor\":\"2\",\"kind\":\"stream.gap\",\"payload\":{\"from_cursor\":\"1\",\"to_cursor\":\"3\",\"reason\":\"cursor_jump\"}}";
        assert!(matches!(
            parse_observatory_frame(legacy),
            ObservatoryFrame::Rebaseline
        ));
    }

    #[test]
    fn observatory_frames_rebaseline_on_reset_or_malformed_typed_data() {
        assert!(matches!(
            parse_observatory_frame(": keep-alive"),
            ObservatoryFrame::KeepAlive
        ));
        assert!(matches!(
            parse_observatory_frame("event: reset\ndata: {}"),
            ObservatoryFrame::Rebaseline
        ));
        assert!(matches!(
            parse_observatory_frame("event: message\ndata: {\"schema_version\":1}"),
            ObservatoryFrame::Rebaseline
        ));
    }

    #[tokio::test]
    async fn session_model_round_trip_uses_authoritative_config_routes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind session config server");
        let address = listener.local_addr().expect("mock address");
        let session_id = AgentSessionId(uuid::Uuid::from_u128(31));
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for model in ["claude-opus-4-6", "kimi-k3"] {
                let (mut socket, _) = listener.accept().await.expect("accept config request");
                let mut request = vec![0u8; 8192];
                let read = socket
                    .read(&mut request)
                    .await
                    .expect("read config request");
                requests.push(String::from_utf8_lossy(&request[..read]).to_string());
                let body = serde_json::json!({
                    "session_id": session_id,
                    "model": model,
                    "provider": if model == "kimi-k3" { "kimi" } else { "anthropic" },
                    "model_source": "session"
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write config response");
            }
            requests
        });

        let client = DaemonClient::new(&format!("http://{address}")).expect("client");
        let loaded = client
            .session_config(session_id)
            .await
            .expect("load config");
        assert_eq!(loaded.session_id, session_id);
        assert_eq!(loaded.model, "claude-opus-4-6");
        let saved = client
            .set_session_model(session_id, "kimi-k3")
            .await
            .expect("save config");
        assert_eq!(saved.session_id, session_id);
        assert_eq!(saved.model, "kimi-k3");

        let requests = server.await.expect("mock server completed");
        assert!(requests[0].starts_with(&format!(
            "GET /v1/agent/sessions/{session_id}/config HTTP/1.1"
        )));
        assert!(requests[1].starts_with(&format!(
            "PATCH /v1/agent/sessions/{session_id}/config HTTP/1.1"
        )));
        assert!(requests[1].contains(r#"{"model":"kimi-k3"}"#));
    }

    #[tokio::test]
    async fn session_model_waits_through_active_operation_conflicts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind model retry server");
        let address = listener.local_addr().expect("mock address");
        let session_id = AgentSessionId(uuid::Uuid::from_u128(32));
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for attempt in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept model patch");
                let mut request = vec![0u8; 8192];
                let read = socket.read(&mut request).await.expect("read model patch");
                requests.push(String::from_utf8_lossy(&request[..read]).to_string());
                let (status, body) = if attempt < 2 {
                    (
                        "409 Conflict",
                        serde_json::json!({
                            "ok": false,
                            "error": SESSION_ACTIVE_OPERATION,
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        serde_json::json!({
                            "session_id": session_id,
                            "model": "gpt-5.6-sol",
                            "provider": "openai-codex",
                            "model_source": "session",
                        })
                        .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write model patch response");
            }
            requests
        });

        let client = DaemonClient::new(&format!("http://{address}")).expect("client");
        let mut wait_notices = 0;
        let saved = client
            .set_session_model_when_idle(session_id, "gpt-5.6-sol", || wait_notices += 1)
            .await
            .expect("model persists after turn settles");

        assert_eq!(saved.model, "gpt-5.6-sol");
        assert_eq!(wait_notices, 1, "waiting is announced once, not per poll");
        let requests = server.await.expect("mock server completed");
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.starts_with(&format!(
            "PATCH /v1/agent/sessions/{session_id}/config HTTP/1.1"
        ))));
    }

    #[tokio::test]
    async fn busy_409_decodes_typed_body_without_exposing_raw_http_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock turn server");
        let address = listener.local_addr().expect("mock address");
        let session_id = AgentSessionId(uuid::Uuid::from_u128(41));
        let turn_id = uuid::Uuid::from_u128(42);
        let body = serde_json::json!({
            "ok": false,
            "turn_id": turn_id,
            "session_id": session_id,
            "status": "failed",
            "event_id_prefix": turn_id,
            "error": "session has an active operation; try again shortly"
        })
        .to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept turn request");
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request).await.expect("read turn request");
            let response = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write busy response");
        });

        let client = DaemonClient::new(&format!("http://{address}")).expect("client");
        let request = AgentTurnRequest {
            session_id: Some(session_id),
            prompt: "second prompt".into(),
            cwd: "/tmp".into(),
            guidance: None,
            project_id: None,
            client_type: Some("tui".into()),
            agent: None,
            role: None,
            thinking_level: None,
            model_id: None,
            images: None,
            decision_token: None,
            client_context: None,
            advisor: None,
        };
        let error = client
            .agent_turn_retrying(&request, |_, _| {})
            .await
            .expect_err("busy session must reject the second turn");

        assert!(matches!(error, TurnSubmitError::SessionBusy));
        assert_eq!(error.to_string(), "session is still working");
        server.await.expect("mock server completed");
    }

    #[tokio::test]
    async fn turn_posts_do_not_reuse_idle_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock turn server");
        let address = listener.local_addr().expect("mock address");
        let session_id = AgentSessionId(uuid::Uuid::from_u128(51));
        let server = tokio::spawn(async move {
            // Keep the first socket open after its response. A pooled client
            // would reuse it for the second POST and hang here waiting for a
            // new accept; the turn client must instead open a fresh socket.
            let mut open_sockets = Vec::new();
            for turn in 0..2u128 {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept())
                        .await
                        .expect("turn client opened a fresh connection")
                        .expect("accept turn request");
                let mut request = [0u8; 8192];
                let _ = socket.read(&mut request).await.expect("read turn request");
                let turn_id = uuid::Uuid::from_u128(52 + turn);
                let body = serde_json::json!({
                    "ok": true,
                    "turn_id": turn_id,
                    "session_id": session_id,
                    "status": "running",
                    "event_id_prefix": turn_id.to_string()[..8].to_string()
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write turn acknowledgement");
                open_sockets.push(socket);
            }
        });

        let client = DaemonClient::new(&format!("http://{address}")).expect("client");
        let request = AgentTurnRequest {
            session_id: Some(session_id),
            prompt: "ack test".into(),
            cwd: "/tmp".into(),
            guidance: None,
            project_id: None,
            client_type: Some("tui".into()),
            agent: None,
            role: None,
            thinking_level: None,
            model_id: None,
            images: None,
            decision_token: None,
            client_context: None,
            advisor: None,
        };
        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_secs(2),
                client.agent_turn_retrying(&request, |_, _| {}),
            )
            .await
            .expect("turn acknowledgement arrived")
            .expect("turn accepted");
        }
        server.await.expect("mock server completed");
    }

    #[tokio::test]
    async fn fenced_stream_sends_last_event_id_and_routes_error_to_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock SSE server");
        let address = listener.local_addr().expect("mock address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept SSE request");
            let mut request = vec![0u8; 8192];
            let mut used = 0usize;
            loop {
                let read = socket
                    .read(&mut request[used..])
                    .await
                    .expect("read request");
                if read == 0 {
                    break;
                }
                used += read;
                if request[..used]
                    .windows(4)
                    .any(|window| window == b"\r\n\r\n")
                {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: error\ndata: {\"code\":\"anchor_unavailable\",\"reset_required\":true}\n\n",
                )
                .await
                .expect("write SSE response");
            String::from_utf8_lossy(&request[..used]).to_ascii_lowercase()
        });

        let client = DaemonClient::new(&format!("http://{address}")).expect("client");
        let session_id = AgentSessionId(uuid::Uuid::from_u128(9001));
        let fence = uuid::Uuid::from_u128(9002).to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let stream = client.spawn_event_stream(session_id, tx, false, Some(fence.clone()), 7, 11);

        let reset = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(Action::BoundAgentReplayResetRequired {
                    session_id: got,
                    binding_generation,
                    stream_generation,
                }) = rx.recv().await
                {
                    break (got, binding_generation, stream_generation);
                }
            }
        })
        .await
        .expect("reset action arrived");
        assert_eq!(reset, (session_id, 7, 11));
        let request = server.await.expect("mock server completed");
        assert!(
            request.contains(&format!("last-event-id: {fence}")),
            "request carried fence header: {request}"
        );
        stream.abort();
    }

    /// Live end-to-end against the local daemon: mint a session, subscribe its
    /// stream, submit a tiny turn, and require streamed events to arrive and
    /// decode. Ignored by default (needs the daemon on :4780).
    /// Run: cargo test -p ocean-tui -- --ignored --nocapture live_turn_streams
    #[tokio::test]
    #[ignore]
    async fn live_turn_streams_events() {
        let client = DaemonClient::new("http://127.0.0.1:4780").expect("client");
        client.health().await.expect("daemon must be up");

        let ws = "/tmp/ocean-tui-live-test";
        std::fs::create_dir_all(ws).unwrap();
        let sess = client
            .create_agent_session_retrying(ws, None, |_, _| {})
            .await
            .expect("mint session");
        println!("session: {}", sess.session_id);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _stream = client.spawn_event_stream(sess.session_id, tx, true, None, 1, 1);

        let req = AgentTurnRequest {
            session_id: Some(sess.session_id),
            prompt: "reply with exactly: ok".into(),
            cwd: ws.into(),
            guidance: None,
            project_id: None,
            client_type: Some("tui".into()),
            agent: None,
            role: None,
            thinking_level: None,
            model_id: None,
            images: None,
            decision_token: None,
            client_context: None,
            advisor: None,
        };
        let client2 = client.clone();
        let turn = tokio::spawn(async move { client2.agent_turn_retrying(&req, |_, _| {}).await });

        let mut got_started = false;
        let mut text = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await;
            let Ok(Some(action)) = ev else { break };
            match action {
                Action::BoundAgentEvent { event: evt, .. } => match *evt {
                    AgentTurnEvent::TurnStarted { .. } => got_started = true,
                    AgentTurnEvent::AssistantTextDelta { ref delta, .. } => {
                        text.push_str(delta);
                    }
                    AgentTurnEvent::TurnFinished { .. } => break,
                    _ => {}
                },
                Action::Status(s) => println!("status: {s}"),
                Action::Error(e) => panic!("stream error: {e}"),
                _ => {}
            }
        }
        let resp = turn.await.unwrap().expect("turn HTTP ok");
        println!("turn ok={} streamed text: {text:?}", resp.ok);
        assert!(got_started, "no TurnStarted arrived on the session stream");
        assert!(!text.is_empty(), "no assistant text streamed");
    }
}
