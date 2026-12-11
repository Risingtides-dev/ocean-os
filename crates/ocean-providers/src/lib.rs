//! Ocean-owned provider registry, model mapping, auth resolution, and readiness.
//!
//! This crate is intentionally independent from Pi runtime/auth types. It owns the
//! provider/auth decision for Ocean callers; temporary adapters can translate the
//! resolved config into legacy runtime structs at the edge.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com/v1";
// DeepSeek V4 capacity. Both V4 models carry a 1M context window; the output cap
// is the API's own hard ceiling, reported verbatim in its 400 on an over-large
// request (verified live 2026-07-12: "the valid range of max_tokens is
// [1, 393216]"). These replaced a hardcoded 64k/8k, which was V3-era and made
// `compact_history` start eliding at 6% of the real window — throwing away
// context, and paying to re-summarize it, for no reason.
//
// `max_output_tokens` doubles as the headroom `trim_to_context_window` reserves
// for the reply, so it is deliberately NOT the 393,216 ceiling — reserving 38% of
// the window for an output that never comes would defeat the point. 64k is a
// generous reply budget that leaves ~936k for context.
const DEEPSEEK_CONTEXT_WINDOW: u32 = 1_000_000;
const DEEPSEEK_MAX_OUTPUT_TOKENS: u32 = 65_536;
const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
// OpenAI-compatible chat-completions endpoints. Both expose `/chat/completions`
// under these bases and stream reasoning separately (MiniMax via `<think>`
// tags / `reasoning_split`, Kimi via a thinking channel), so they ride the
// same streaming path as DeepSeek's reasoner models.
// MiniMax INTERNATIONAL platform. John's key is an intl key: verified live
// 2026-07-08 — 200 OK on api.minimax.io, 401 "invalid api key (2049)" on the
// mainland api.minimaxi.com host. Override with `OCEAN_MINIMAX_BASE_URL`
// (see `minimax_base_url`) to point back at the mainland platform.
const MINIMAX_BASE_URL: &str = "https://api.minimax.io/v1";
const MOONSHOT_BASE_URL: &str = "https://api.moonshot.ai/v1";
// Kimi CODING SUBSCRIPTION endpoint (the "kimi code" plan). Unlike the raw
// metered Moonshot API above, this speaks the Anthropic Messages wire protocol
// (verified live: POST {base}/v1/messages, x-api-key auth, returns signed
// thinking) and bills against the subscription, not per-token balance. This is
// what fixes the "insufficient balance" 429 for plan users (TASK-19).
const KIMI_CODING_BASE_URL: &str = "https://api.kimi.com/coding";
// Kimi K3's published context window is 1M tokens. Moonshot permits up to 1M
// completion tokens, but Ocean intentionally keeps its conservative 8K output
// reservation so one turn cannot consume the entire shared context by default.
const KIMI_K3_CONTEXT_WINDOW: u32 = 1_000_000;
const KIMI_MAX_OUTPUT_TOKENS: u32 = 8_192;
// Google Generative AI (Gemini). Routed through ocean-protocol's
// `google-generative-ai` provider, which targets the v1beta surface under
// this base — not an OpenAI-compatible endpoint.
const GOOGLE_BASE_URL: &str = "https://generativelanguage.googleapis.com";
// Z.AI / Zhipu GLM coding plan (OpenAI-compatible chat-completions; GLM-4/5
// family). The default targets the Z.AI coding plan; override the base with
// `OCEAN_GLM_BASE_URL` to reach the Zhipu coding plan or the bigmodel open
// platform instead.
const GLM_BASE_URL: &str = "https://api.z.ai/api/coding/paas/v4";
// Local inference (Ollama or any OpenAI-compatible server — e.g. a Mac Studio on
// the Tailscale mesh) served over `/v1`. Defaults to the localhost Ollama port;
// override with `OCEAN_LOCAL_BASE_URL` to point at a remote machine (tailnet).
const LOCAL_BASE_URL: &str = "http://127.0.0.1:11434/v1";

/// Stable provider identifier used by Ocean runtime components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderId {
    DeepSeek,
    OpenAi,
    /// OpenAI Codex over a ChatGPT subscription OAuth token (Responses API).
    OpenAiCodex,
    Anthropic,
    /// Claude Code over Anthropic Messages wire protocol, authenticated with a
    /// Claude Code OAuth bearer token (not an x-api-key).
    ClaudeCode,
    /// MiniMax (OpenAI-compatible chat-completions; M2 family).
    MiniMax,
    /// Moonshot AI / Kimi (OpenAI-compatible chat-completions; K2/K3 family).
    Kimi,
    /// Kimi CODING SUBSCRIPTION ("kimi code" plan): Anthropic-messages wire at
    /// api.kimi.com/coding, billed against the plan, not metered balance.
    KimiCoding,
    /// Z.AI / Zhipu GLM (OpenAI-compatible chat-completions; GLM-4/5 family).
    Glm,
    /// Google Generative AI (Gemini family; v1beta generativelanguage API).
    Google,
    /// Local inference — Ollama or any OpenAI-compatible `/v1` server (e.g. a Mac
    /// Studio reachable over the Tailscale mesh). Keyless; base URL from
    /// `OCEAN_LOCAL_BASE_URL` or the localhost Ollama default.
    Local,
    OpenAiCompatible,
    Fake,
}

impl ProviderId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::OpenAi => "openai",
            Self::OpenAiCodex => "openai-codex",
            Self::Anthropic => "anthropic",
            Self::ClaudeCode => "claude-code",
            Self::MiniMax => "minimax",
            Self::Kimi => "kimi",
            Self::KimiCoding => "kimi-coding",
            Self::Glm => "glm",
            Self::Google => "google",
            Self::Local => "local",
            Self::OpenAiCompatible => "openai-compatible",
            Self::Fake => "fake",
        }
    }

    pub fn credential_env_names(&self) -> &'static [&'static str] {
        match self {
            Self::DeepSeek => &["OCEAN_DEEPSEEK_API_KEY", "DEEPSEEK_API_KEY"],
            Self::OpenAi | Self::OpenAiCompatible => &["OCEAN_OPENAI_API_KEY", "OPENAI_API_KEY"],
            // Codex uses the OAuth token from auth.json / Codex CLI auth, not
            // an env API key.
            Self::OpenAiCodex => &[],
            // Claude Code env credentials are OAuth bearer access tokens.
            Self::ClaudeCode => &["OCEAN_CLAUDE_CODE_ACCESS_TOKEN", "CLAUDE_CODE_ACCESS_TOKEN"],
            Self::Anthropic => &["OCEAN_ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"],
            Self::MiniMax => &["OCEAN_MINIMAX_API_KEY", "MINIMAX_API_KEY"],
            Self::Kimi => &["OCEAN_MOONSHOT_API_KEY", "MOONSHOT_API_KEY", "KIMI_API_KEY"],
            Self::KimiCoding => &["OCEAN_KIMI_CODING_KEY", "KIMI_CODING_API_KEY"],
            Self::Glm => &[
                "OCEAN_GLM_API_KEY",
                "GLM_API_KEY",
                "ZAI_API_KEY",
                "ZHIPUAI_API_KEY",
                "BIGMODEL_API_KEY",
            ],
            // `GEMINI_API_KEY` is Google's own canonical env var (their SDKs
            // default to it). The GoogleProvider in ocean-protocol reads both
            // GOOGLE_API_KEY and GEMINI_API_KEY, so the registry's readiness
            // check must accept the same set — otherwise an operator who set
            // only GEMINI_API_KEY fails preflight ("missing credential") and
            // Gemini is silently unroutable even though the provider could auth.
            Self::Google => &["OCEAN_GOOGLE_API_KEY", "GOOGLE_API_KEY", "GEMINI_API_KEY"],
            // Local inference is keyless — Ollama/OpenAI-compatible servers on the
            // tailnet need no API credential. Missing-credential readiness must not
            // gate it, so `requires_credential` is false for `Local`, not `Fake` alone.
            Self::Local => &[],
            Self::Fake => &[],
        }
    }

    pub fn requires_credential(&self) -> bool {
        !matches!(self, Self::Fake | Self::Local)
    }
}

/// Source label for a resolved credential. Never contains the credential value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Env {
        name: String,
    },
    OceanAuthFile {
        path: String,
    },
    /// Codex CLI auth JSON (`OCEAN_CODEX_AUTH_FILE` / `$HOME/.codex/auth.json`),
    /// used as a fallback when the Ocean `openai-codex` OAuth block is absent or
    /// expired.
    CodexCliAuthFile {
        path: String,
    },
    NotRequired,
}

/// Non-secret credential kind: a regular API key vs an OAuth bearer token.
/// Lets Ocean pick a wire auth method (x-api-key vs Authorization: Bearer)
/// without inspecting the secret. See [`ResolvedCredential::kind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    ApiKey,
    OAuthBearer,
}

/// Secret-bearing credential wrapper. Debug/Display intentionally redact.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Resolved provider credential plus non-secret source label.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub secret: SecretString,
    pub source: CredentialSource,
    /// How this credential authenticates on the wire — API key vs OAuth bearer.
    pub kind: CredentialKind,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("secret", &self.secret)
            .field("source", &self.source)
            .field("kind", &self.kind)
            .finish()
    }
}

/// Resolved model/provider selection before credential lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub provider: ProviderId,
    pub model: String,
    pub base_url: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
}

/// Full runtime provider config for Ocean callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub selection: ModelSelection,
    pub credential: Option<ResolvedCredential>,
    /// ChatGPT account id, present only for the Codex OAuth provider. Sent as
    /// the `chatgpt-account-id` request header. Non-secret.
    pub account_id: Option<String>,
}

impl ProviderConfig {
    pub fn readiness(&self) -> ProviderReadiness {
        let credential_present = self.credential.is_some();
        let credential_source = self.credential.as_ref().map(|cred| cred.source.clone());
        let credential_kind = self.credential.as_ref().map(|cred| cred.kind.clone());
        let ok = credential_present || !self.selection.provider.requires_credential();
        ProviderReadiness {
            ok,
            provider: self.selection.provider.clone(),
            model: self.selection.model.clone(),
            base_url_host: base_url_host(&self.selection.base_url),
            credential_present,
            credential_source,
            credential_kind,
            error: (!ok).then_some(ProviderConfigError::MissingCredential {
                provider: self.selection.provider.as_str().to_string(),
            }),
        }
    }
}

/// Non-secret readiness status suitable for daemon APIs/logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReadiness {
    pub ok: bool,
    pub provider: ProviderId,
    pub model: String,
    pub base_url_host: String,
    pub credential_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<CredentialSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_kind: Option<CredentialKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderConfigError>,
}

/// Structured provider/auth configuration errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProviderConfigError {
    UnknownModel {
        model: String,
    },
    /// No model was selected anywhere — no `OCEAN_MODEL`, no persisted choice.
    /// The daemon never picks a model for you; you set it.
    NoModelSelected,
    MissingBaseUrl {
        provider: String,
    },
    MissingCredential {
        provider: String,
    },
    InvalidAuthFile {
        path: String,
        message: String,
    },
}

impl fmt::Display for ProviderConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownModel { model } => write!(f, "unknown model '{model}'"),
            Self::NoModelSelected => write!(
                f,
                "no model selected — set OCEAN_MODEL or pick one via POST /v1/model \
                 (the daemon never defaults to a model for you)"
            ),
            Self::MissingBaseUrl { provider } => {
                write!(f, "missing base URL for provider {provider}")
            }
            Self::MissingCredential { provider } => {
                write!(f, "missing credential for provider {provider}")
            }
            Self::InvalidAuthFile { path, message } => {
                write!(f, "invalid Ocean auth file {path}: {message}")
            }
        }
    }
}

impl std::error::Error for ProviderConfigError {}

/// Environment snapshot used for deterministic, unit-testable resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderEnv {
    pub vars: BTreeMap<String, String>,
    pub auth_file: Option<PathBuf>,
    /// Codex CLI auth JSON path (`OCEAN_CODEX_AUTH_FILE`, else
    /// `$HOME/.codex/auth.json`). Fallback credential source for `openai-codex`
    /// when the Ocean auth-file OAuth block is absent or expired.
    pub codex_auth_file: Option<PathBuf>,
}

impl ProviderEnv {
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars().collect(),
            auth_file: std::env::var_os("OCEAN_AUTH_FILE")
                .map(PathBuf::from)
                .or_else(default_ocean_auth_file),
            codex_auth_file: default_codex_auth_file(),
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }
}

/// Resolve full provider config from the current process environment.
pub fn resolve_provider_config_from_env() -> Result<ProviderConfig, ProviderConfigError> {
    resolve_provider_config(&ProviderEnv::from_process())
}

/// Resolve a single provider's credential from the current process
/// environment — env names first, then the Ocean auth file — without pulling
/// the full model-selection config. Public entry for non-turn features that
/// need a raw provider credential, e.g. the daemon's Realtime voice
/// client-secret mint (voice phases 2/3): the browser never holds the key,
/// the daemon resolves it here and mints an ephemeral upstream secret.
pub fn resolve_credential_from_env(
    provider: &ProviderId,
) -> Result<Option<ResolvedCredential>, ProviderConfigError> {
    resolve_credential(&ProviderEnv::from_process(), provider)
}

/// Resolve the xAI API key for voice STT/TTS (voice phase 4). The daemon owns
/// the key so the surface never holds it. Resolution order: env `XAI_API_KEY`,
/// then the Ocean auth file `xai` block (providers/xai/api_key, xai/api_key,
/// xai/key) via the same `ProviderEnv` path the Realtime credential uses so a
/// custom `OCEAN_AUTH_FILE` is honored. Resolved per-request so key rotation
/// needs no daemon restart.
pub fn resolve_xai_api_key() -> Option<String> {
    // 1. Env var.
    if let Ok(key) = std::env::var("XAI_API_KEY") {
        let trimmed = key.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    // 2. Auth file xai block — reuse the same ProviderEnv path as
    //    resolve_credential so OCEAN_AUTH_FILE overrides work.
    let env = ProviderEnv::from_process();
    let path = env.auth_file?;
    let json = read_auth_json(&path).ok()?;
    auth_file_key(&json, "xai").map(str::to_string)
}

/// Resolve the API key dedicated to OpenAI Realtime voice. This intentionally
/// does not inspect the ordinary `openai` provider block or Codex OAuth: voice
/// credentials must never change, inherit, or masquerade as agent-model auth.
/// Resolution order is the voice-specific env aliases, then the
/// `openai-realtime` auth-file block. Resolved per request for key rotation.
pub fn resolve_openai_realtime_api_key() -> Option<String> {
    let env = ProviderEnv::from_process();
    resolve_openai_realtime_api_key_from_env(&env)
}

fn resolve_openai_realtime_api_key_from_env(env: &ProviderEnv) -> Option<String> {
    for name in ["OCEAN_OPENAI_REALTIME_API_KEY", "OPENAI_REALTIME_API_KEY"] {
        if let Some(key) = env.get(name).map(str::trim).filter(|key| !key.is_empty()) {
            return Some(key.to_string());
        }
    }
    let path = env.auth_file.as_ref()?;
    let json = read_auth_json(path).ok()?;
    auth_file_key(&json, "openai-realtime").map(str::to_string)
}

/// Resolve full provider config from a provided environment snapshot.
pub fn resolve_provider_config(env: &ProviderEnv) -> Result<ProviderConfig, ProviderConfigError> {
    let selection = resolve_model_selection(env)?;
    let credential = resolve_credential(env, &selection.provider)?;
    let account_id = if matches!(selection.provider, ProviderId::OpenAiCodex) {
        resolve_codex_account_id(env)
    } else {
        None
    };
    Ok(ProviderConfig {
        selection,
        credential,
        account_id,
    })
}

// ---------------------------------------------------------------------------
// Provider fallback / failover (OCEAN-275)
// ---------------------------------------------------------------------------
//
// Readiness already tells us whether *the selected* provider can serve a turn,
// but a degraded/credential-missing primary used to just fail the turn — nothing
// routed to a ready alternate. This block resolves an ordered list of ready
// *alternate* providers so a caller (the agent layer) can fail over at SELECTION
// time, and on a connect-failure before any output streamed. It deliberately
// does NOT decide *when* to fail over (that's the agent layer, which owns the
// turn lifecycle and the mid-stream-safety boundary); it only answers "given the
// environment, what ready providers could serve this request, in what order?".

/// Memory of providers that answered a turn with an auth rejection (401/403).
///
/// Readiness only proves a credential is *present*, never that it *works*. A key
/// that is present and dead therefore passes [`ProviderConfig::readiness`] and
/// becomes the chosen alternate — and because an auth rejection is not an
/// availability error, the agent layer will not fail over a second time, so the
/// turn dies on a provider we already knew was rejecting us.
///
/// This closes that hole with the cheapest possible evidence: a *memory of an
/// observed rejection*, recorded by the caller that actually saw the HTTP
/// response. It is not a probe — nothing here ever touches the network, so the
/// hot path pays a map lookup and nothing else.
///
/// A provider is re-proven for free: the TTL lapses, or a later turn on that
/// provider succeeds and [`clear`](Self::clear)s the entry.
///
/// The quarantine is an explicit **value the caller owns and passes in**, not a
/// process-global registry. Two parallel tests naming the same [`ProviderId`]
/// would cross-contaminate through a `static`, and this repo's tests must not
/// mutate process-global state. `now` is a parameter for the same reason: the
/// TTL boundary is then exercisable without sleeping or a wall clock.
#[derive(Debug)]
pub struct ProviderQuarantine {
    /// Keyed by [`ProviderId::as_str`] (the enum is not `Ord`/`Hash`, and this
    /// map is bounded by the number of provider variants, so it cannot grow).
    rejected_at: std::sync::Mutex<BTreeMap<&'static str, std::time::Instant>>,
    ttl: std::time::Duration,
}

impl ProviderQuarantine {
    /// How long an observed auth rejection suppresses a provider.
    ///
    /// Long enough that a dead key does not get re-picked turn after turn,
    /// short enough that rotating a key in and restarting nothing brings the
    /// provider back on its own.
    pub const DEFAULT_TTL: std::time::Duration = std::time::Duration::from_secs(300);

    pub fn new(ttl: std::time::Duration) -> Self {
        Self {
            rejected_at: std::sync::Mutex::new(BTreeMap::new()),
            ttl,
        }
    }

    /// Record that `provider` rejected our credential at `now`.
    pub fn note_auth_rejected(&self, provider: &ProviderId, now: std::time::Instant) {
        self.lock().insert(provider.as_str(), now);
    }

    /// Forget any rejection for `provider` — it just served a call, so whatever
    /// was wrong with the credential is not wrong now.
    pub fn clear(&self, provider: &ProviderId) {
        self.lock().remove(provider.as_str());
    }

    /// Whether `provider` rejected us within the TTL as of `now`.
    ///
    /// The boundary is exclusive: exactly `ttl` after the rejection the provider
    /// is eligible again.
    pub fn is_quarantined(&self, provider: &ProviderId, now: std::time::Instant) -> bool {
        self.lock()
            .get(provider.as_str())
            .is_some_and(|at| now.duration_since(*at) < self.ttl)
    }

    /// A poisoned lock carries no secret and no invariant worth failing a turn
    /// over — the worst case is a stale entry, so recover rather than panic.
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<&'static str, std::time::Instant>> {
        self.rejected_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for ProviderQuarantine {
    fn default() -> Self {
        Self::new(Self::DEFAULT_TTL)
    }
}

/// Env var holding the ordered fallback list (OCEAN-275), comma-separated model
/// aliases — e.g. `claude-sonnet-5,gpt-6.1-sol,deepseek-v4-pro`. Each alias is
/// resolved through the same [`resolve_provider_config`] path as a primary
/// selection, so anything valid for `OCEAN_MODEL` is valid here. Unset ⇒
/// [`DEFAULT_FALLBACK_ORDER`]. Unparseable/unknown entries are skipped (with a
/// warning), never fatal — a typo degrades the list, it doesn't break turns.
/// Mirrors the env-config pattern of `OCEAN_RETRY_*` (OCEAN-259) and the provider
/// timeout knobs (OCEAN-221): config, never code; absent ⇒ a sensible default.
pub const ENV_PROVIDER_FALLBACK: &str = "OCEAN_PROVIDER_FALLBACK";

/// Default cross-provider fallback order when [`ENV_PROVIDER_FALLBACK`] is unset.
///
/// One representative model alias per real, credential-backed provider, ordered
/// most- to least-capable. Only the entries whose credential is actually present
/// in the environment survive [`fallback_candidates`]; the rest are silently
/// unavailable. `Fake` is intentionally excluded — failing a production turn over
/// to a canned echo would hide an outage rather than route around it (an operator
/// who wants that can still list `fake` explicitly in the env override).
pub const DEFAULT_FALLBACK_ORDER: &[&str] = &[
    "claude-sonnet-5-5", // claude-code oauth
    "gpt-6.1-sol",       // openai-codex
    "deepseek-v4-pro",   // deepseek
    "gemini-3.8-flash",  // google
    "kimi-k3",           // kimi
    "minimax-m3",        // minimax
];

/// Parse the configured fallback order into a list of model aliases.
///
/// Returns the [`ENV_PROVIDER_FALLBACK`] entries (trimmed, empties dropped) when
/// set and non-empty, otherwise [`DEFAULT_FALLBACK_ORDER`]. A set-but-blank value
/// (e.g. `OCEAN_PROVIDER_FALLBACK=""` or all-commas) falls back to the default
/// rather than yielding an empty list, so an exported-but-empty var can never
/// silently disable failover.
fn fallback_order(env: &ProviderEnv) -> Vec<String> {
    if let Some(raw) = env.get(ENV_PROVIDER_FALLBACK) {
        let parsed: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    DEFAULT_FALLBACK_ORDER
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Resolve the ordered list of **ready alternate** provider configs for failover.
///
/// Walks the configured [`fallback_order`], resolving each model alias against the
/// same `env` snapshot the primary used (so credentials line up), and keeps only
/// configs that are *ready* (`readiness().ok` — credential present, or the
/// provider needs none). The result is:
/// - deduped by [`ProviderId`] (first ready alias per provider wins), since two
///   aliases on the same degraded provider are not independent failover targets;
/// - excludes `exclude_provider` (the primary), so we never "fail over" to the
///   same provider that just failed;
/// - excludes any provider `quarantine` saw reject our credential within its TTL
///   as of `now`. Readiness proves presence, not validity, and a present-but-dead
///   key is the one alternate guaranteed to fail — see [`ProviderQuarantine`].
///
/// An alias that doesn't resolve (unknown model, missing base url) is skipped — a
/// bad fallback entry must not break the turn (the agent layer logs the overall
/// failover decision; this crate stays dependency-light and silent). The returned
/// vec is in priority order; an empty vec means "no ready alternate exists".
pub fn fallback_candidates(
    env: &ProviderEnv,
    exclude_provider: &ProviderId,
    quarantine: &ProviderQuarantine,
    now: std::time::Instant,
) -> Vec<ProviderConfig> {
    let mut out: Vec<ProviderConfig> = Vec::new();
    for alias in fallback_order(env) {
        // Resolve this alias as if it were the selected model: same env, so the
        // OCEAN_MODEL override is the only thing that changes.
        let mut alias_env = env.clone();
        alias_env
            .vars
            .insert("OCEAN_MODEL".to_string(), alias.clone());
        // A fallback alias must route purely on the alias itself, not inherit an
        // OCEAN_PROVIDER pin meant for the primary (which would force every
        // candidate onto the same provider and defeat failover).
        alias_env.vars.remove("OCEAN_PROVIDER");
        let Ok(config) = resolve_provider_config(&alias_env) else {
            // Unknown model / missing base url for this entry — skip it.
            continue;
        };
        let provider = config.selection.provider.clone();
        if &provider == exclude_provider {
            continue;
        }
        if !config.readiness().ok {
            // Not ready (e.g. its own credential is missing) — not a usable
            // failover target right now. Skip silently; this is the common,
            // expected case for providers the operator hasn't configured.
            continue;
        }
        if quarantine.is_quarantined(&provider, now) {
            // Ready on paper — its credential is present — but we watched it
            // reject that credential inside the TTL. Routing a turn here is
            // routing it into a 401, which the agent layer will not fail over
            // again, so the turn would simply die.
            continue;
        }
        if out.iter().any(|c| c.selection.provider == provider) {
            continue;
        }
        out.push(config);
    }
    out
}

/// Resolve the single best ready alternate provider for failover, or `None` when
/// every configured fallback is unavailable.
///
/// Thin convenience over [`fallback_candidates`] returning just the first (
/// highest-priority) ready alternate. The agent layer uses this both at
/// selection time (primary not ready) and after a connect-failure (primary
/// returned an availability error before streaming any output).
pub fn resolve_fallback_config(
    env: &ProviderEnv,
    exclude_provider: &ProviderId,
    quarantine: &ProviderQuarantine,
    now: std::time::Instant,
) -> Option<ProviderConfig> {
    fallback_candidates(env, exclude_provider, quarantine, now)
        .into_iter()
        .next()
}

/// Read the ChatGPT account id from the same source that supplied the Codex
/// credential (valid Ocean `openai-codex` OAuth block, else Codex CLI auth
/// JSON), so the account id and the access token always come from the same
/// place. Returns `None` when no Codex auth source is available.
fn resolve_codex_account_id(env: &ProviderEnv) -> Option<String> {
    resolve_codex_auth(env)
        .ok()
        .flatten()
        .and_then(|auth| auth.account_id)
}

/// Codex auth resolved from the best available source: the raw access token, the
/// optional ChatGPT account id, and a non-secret source label. The token and
/// account id always come from the same source so a request never mixes an Ocean
/// OAuth token with a CLI account id (or vice versa).
struct CodexAuth {
    access_token: String,
    account_id: Option<String>,
    source: CredentialSource,
}

/// Resolve Codex auth from the first source with a usable OAuth access token:
/// 1. A valid (non-expired) `openai-codex` OAuth block in the Ocean auth file.
/// 2. The Codex CLI auth JSON at `OCEAN_CODEX_AUTH_FILE` (or
///    `$HOME/.codex/auth.json` when unset); shape
///    `{ "tokens": { "access_token": "...", "account_id": "..." } }`.
///
/// The Ocean auth file is the configured Ocean credential store, so a read or
/// parse failure there is surfaced as [`ProviderConfigError::InvalidAuthFile`];
/// the CLI fallback is best-effort and silently skipped on any error.
fn resolve_codex_auth(env: &ProviderEnv) -> Result<Option<CodexAuth>, ProviderConfigError> {
    // 1. Ocean auth-file `openai-codex` OAuth block.
    if let Some(path) = &env.auth_file {
        if path.exists() {
            let json = read_auth_json(path)?;
            // `oauth_access_token` rejects missing / expired blocks.
            if let Some(token) = oauth_access_token(&json, "openai-codex") {
                let account_id = json
                    .pointer("/openai-codex/accountId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                return Ok(Some(CodexAuth {
                    access_token: token.to_string(),
                    account_id,
                    source: CredentialSource::OceanAuthFile {
                        path: path.display().to_string(),
                    },
                }));
            }
        }
    }

    // 2. Codex CLI auth JSON fallback.
    if let Some(path) = &env.codex_auth_file {
        if path.exists() {
            // Best-effort: a malformed CLI file must not break Codex auth.
            if let Ok(json) = read_auth_json(path) {
                if let Some(token) = json
                    .pointer("/tokens/access_token")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let account_id = json
                        .pointer("/tokens/account_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string);
                    return Ok(Some(CodexAuth {
                        access_token: token.to_string(),
                        account_id,
                        source: CredentialSource::CodexCliAuthFile {
                            path: path.display().to_string(),
                        },
                    }));
                }
            }
        }
    }

    Ok(None)
}

/// A user-selectable model: the canonical id to pass to `OCEAN_MODEL` /
/// `POST /v1/model`, its provider, and a short human label for a picker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownModel {
    /// Canonical model id (also a valid alias for selection).
    pub id: String,
    /// Provider this model routes to (e.g. "deepseek", "openai-codex").
    pub provider: String,
    /// Short human-facing label for a dropdown.
    pub label: String,
    /// Ocean effort values this route encodes. Empty means no operator control.
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
}

// This list describes the production encoders, not credential availability.
// Advertise distinct effective levels only; never offer a knob a route ignores.
fn model_reasoning_efforts(id: &str, provider: &str) -> Vec<String> {
    let levels: &[&str] = match (provider, id) {
        ("openai", "gpt-6-sol" | "gpt-6-luna") => &["off", "low", "medium", "high", "xhigh", "max"],
        ("openai-codex" | "openai", id) if id.starts_with("gpt-6") => {
            &["low", "medium", "high", "xhigh", "max"]
        }
        ("openai-codex", _) => &["minimal", "low", "medium", "high"],
        ("claude-code" | "anthropic", "claude-sonnet-5-5") => {
            &["off", "low", "medium", "high", "xhigh", "max"]
        }
        (
            "claude-code" | "anthropic",
            "claude-opus-5-5" | "claude-code-fable-5-1" | "claude-fable-5-1",
        ) => &["low", "medium", "high", "xhigh", "max"],
        ("claude-code" | "anthropic", _) => &["off", "minimal", "low", "medium", "high"],
        ("deepseek", _) => &["off", "high", "max"],
        ("glm", "glm-5.3" | "glm-5.3-flash") => &["low", "high", "max"],
        ("minimax", "MiniMax-M3.1-Flash-Preview") => &["low", "medium", "high", "xhigh"],
        ("minimax", "MiniMax-M3") => &["off", "high"],
        ("kimi", "kimi-k3") => &["max"],
        ("kimi-coding", "k3") => &["off", "minimal", "low", "medium", "high", "max"],
        ("google", "gemini-3.1-pro-preview" | "gemini-3.8-flash") => &["low", "medium", "high"],
        ("google", id) if id.starts_with("gemini-3.") => &["minimal", "low", "medium", "high"],
        ("google", _) => &[],
        _ => &[],
    };
    levels.iter().map(|level| (*level).to_owned()).collect()
}

/// The catalogue of models the daemon knows how to route, for clients that
/// render a model picker. Kept in sync with the alias arms in
/// `resolve_model_selection`. (Availability still depends on the relevant
/// provider credential being present; this is the menu, not a guarantee.)
///
/// Every entry here MUST be routable by [`resolve_model_selection`] — the
/// `known_models_are_all_routable` test enforces that. The list deliberately
/// covers exactly the *production* (credential-backed) canonical model ids the
/// resolver recognizes; the keyless `fake`/`fake-ok`/`fake-tool`/`fake-surface`
/// test providers and the `openai-compatible` catch-all are intentionally
/// omitted so they never surface in the public `GET /v1/models` menu. The
/// `id` used here is the exact string the matching arm emits as
/// `selection.model` (i.e. what `GET /v1/models` reports as `current.model`
/// after that model is selected) — so `resolve_model_selection(id).model == id`
/// holds for every entry. ocean-acp builds the advertised mode ids from these
/// `id`s but sets the *selected* mode from `current.model`; if the two diverged
/// (e.g. a lowercase `minimax-m2` id vs the API-cased `MiniMax-M2` the resolver
/// returns) the selected mode would not appear in the advertised list and the
/// ACP/Zed picker would break. The `known_models_id_equals_resolved_model` test
/// enforces this invariant.
pub fn known_models() -> Vec<KnownModel> {
    let m = |id: &str, provider: &str, label: &str| KnownModel {
        id: id.to_string(),
        provider: provider.to_string(),
        label: label.to_string(),
        reasoning_efforts: model_reasoning_efforts(id, provider),
    };
    vec![
        m("gpt-6-luna", "openai-codex", "GPT-6 Luna (Codex)"),
        m("gpt-6-sol", "openai-codex", "GPT-6 Sol (Codex)"),
        m("claude-opus-5-5", "claude-code", "Claude Opus 5.5"),
        m("claude-sonnet-5-5", "claude-code", "Claude Sonnet 5.5"),
        m("MiniMax-M3", "minimax", "MiniMax M3"),
        m(
            "MiniMax-M3.1-Flash-Preview",
            "minimax",
            "MiniMax M3.1 Flash (M Plan Preview)",
        ),
        m(
            "MiniMax-M2.7-highspeed",
            "minimax",
            "MiniMax M2.7 Highspeed",
        ),
        m("gemini-3.8-flash", "google", "Gemini 3.8 Flash"),
        m("gemini-3.5-flash-lite", "google", "Gemini 3.5 Flash-Lite"),
        m(
            "gemini-3.1-pro-preview",
            "google",
            "Gemini 3.1 Pro (Preview)",
        ),
        // The live DeepSeek API serves exactly these two (verified against
        // GET /models 2026-07-12). `deepseek-chat` / `deepseek-reasoner` were
        // advertised here until DeepSeek scheduled them for hard retirement on
        // 2026-07-24 — they stay routable as forward aliases onto v4-flash in
        // `resolve_model_selection`, but the picker must stop offering models that
        // are about to stop existing.
        m("deepseek-v4-pro", "deepseek", "DeepSeek V4 Pro"),
        m("deepseek-v4-flash", "deepseek", "DeepSeek V4 Flash"),
        m("gpt-6.1-sol", "openai-codex", "GPT-6.1 Sol (Codex)"),
        m("gpt-6-astra", "openai-codex", "GPT-6 Astra (Codex)"),
        m("gpt-5.6-sol", "openai-codex", "GPT-5.6 Sol (Codex)"),
        m("gpt-5.6-terra", "openai-codex", "GPT-5.6 Terra (Codex)"),
        m("gpt-5.6-luna", "openai-codex", "GPT-5.6 Luna (Codex)"),
        m("gpt-5.5", "openai-codex", "GPT-5.5 (Codex)"),
        m("gpt-4o", "openai", "GPT-4o"),
        m("gpt-4o-mini", "openai", "GPT-4o Mini"),
        // Current Claude generation (verified against api.anthropic.com
        // 2026-07-08: all ids recognized on subscription OAuth; the old
        // 4-6/4-7 ids are retired from the menu but stay routable as legacy
        // arms so pinned sessions keep resolving). The plain ids route through
        // `ProviderId::ClaudeCode` — they assume the Claude Code OAuth login,
        // not a direct Anthropic API key. `claude-code-*` aliases are dropped
        // from the menu (they resolved to the same models); `fable` keeps its
        // `claude-code-fable-5` MENU id, though its wire id `claude-fable-5`
        // stays routable in the resolver (persisted session models replay it).
        m("claude-opus-5", "claude-code", "Claude Opus 5"),
        m("claude-sonnet-5", "claude-code", "Claude Sonnet 5"),
        m("claude-haiku-4-5", "claude-code", "Claude Haiku 4.5"),
        m("claude-code-fable-5", "claude-code", "Claude Code Fable 5"),
        m(
            "claude-code-fable-5-1",
            "claude-code",
            "Claude Code Fable 5.1",
        ),
        // MiniMax ids use the API casing the resolver returns as current.model
        // (`MiniMax-M2`, not the lowercase alias), so `id == current.model`
        // holds for every entry — ACP/Zed match the selected mode id against the
        // advertised list, and a lowercase alias here would never match. The
        // resolver lowercases the lookup key, so these still route correctly.
        m("MiniMax-M2.7", "minimax", "MiniMax M2.7"),
        m("MiniMax-M2", "minimax", "MiniMax M2"),
        m("k3", "kimi-coding", "Kimi K3 (coding plan)"),
        m("kimi-k3", "kimi", "Kimi K3"),
        m("kimi-k2.6", "kimi", "Kimi K2.6"),
        m("kimi-k2", "kimi", "Kimi K2"),
        m("glm-5.3", "glm", "GLM 5.3"),
        m("glm-5.3-flash", "glm", "GLM 5.3 Flash"),
        m("glm-5.2", "glm", "GLM 5.2"),
        m("glm-4.7", "glm", "GLM 4.7"),
        m("glm-4.6", "glm", "GLM 4.6"),
        m("glm-4.5", "glm", "GLM 4.5"),
        m("glm-4.5-flash", "glm", "GLM 4.5 Flash"),
    ]
}

/// A known model plus whether its provider credential is actually present in
/// the given environment — the difference between "the menu" and "what the
/// kitchen can cook". `credential_source` names where the credential came from
/// (env var / auth file) when present, so a picker can show it. Serialized
/// flat: `id`/`provider`/`label` stay top-level, keeping `GET /v1/models`
/// backward compatible (readiness is purely additive).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadyModel {
    #[serde(flatten)]
    pub model: KnownModel,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<CredentialSource>,
}

/// Per-model readiness for `GET /v1/models`: resolve each distinct provider's
/// credential once (env vars → Ocean auth file → Codex CLI fallback — the same
/// chain a real turn's selection uses) and stamp every model of that provider.
/// A resolver error (unreadable auth file, unroutable alias) marks the
/// provider not-ready rather than failing the listing.
///
/// Readiness is CONFIGURATION truth, not a liveness probe: a ready provider
/// can still 429/5xx at call time. It answers "could a turn select this model
/// right now", which is what a model picker needs.
pub fn known_models_with_readiness(env: &ProviderEnv) -> Vec<ReadyModel> {
    let mut by_provider: BTreeMap<String, (bool, Option<CredentialSource>)> = BTreeMap::new();
    known_models()
        .into_iter()
        .map(|mut m| {
            let mut probe = env.clone();
            probe.vars.insert("OCEAN_MODEL".into(), m.id.clone());
            if let Ok(selection) = resolve_model_selection(&probe) {
                m.provider = selection.provider.as_str().into();
                m.reasoning_efforts = model_reasoning_efforts(&selection.model, &m.provider);
            }
            let (ready, credential_source) = by_provider
                .entry(m.provider.clone())
                .or_insert_with(|| match resolve_provider_config(&probe) {
                    Ok(cfg) => {
                        let r = cfg.readiness();
                        (r.ok, r.credential_source)
                    }
                    Err(_) => (false, None),
                })
                .clone();
            ReadyModel {
                model: m,
                ready,
                credential_source,
            }
        })
        .collect()
}

/// Resolve model selection without reading credential values.
pub fn resolve_model_selection(env: &ProviderEnv) -> Result<ModelSelection, ProviderConfigError> {
    // No hardcoded model. The operator's choice flows in as OCEAN_MODEL (set
    // explicitly, or injected from the persisted last-used selection). A cold
    // machine with no choice anywhere may set OCEAN_DEFAULT_MODEL in its env —
    // still config, never code. If nothing is selected, we error rather than
    // silently pick one for you.
    let chosen = env
        .get("OCEAN_MODEL")
        .or_else(|| env.get("OCEAN_DEFAULT_MODEL"))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(chosen) = chosen else {
        return Err(ProviderConfigError::NoModelSelected);
    };
    let model = normalize_model_id(chosen);
    // Unversioned convenience names track the operator-requested current
    // generation. Explicit versioned ids below remain stable session pins.
    let model = match model.as_str() {
        "opus" | "claude-opus" | "claude-code-opus" | "cc-opus" => "claude-opus-5-5".into(),
        "sonnet" | "claude-sonnet" | "claude-code-sonnet" | "cc-sonnet" => {
            "claude-sonnet-5-5".into()
        }
        "fable" | "claude-code-fable" | "cc-fable" => "claude-code-fable-5-1".into(),
        "minimax" => "minimax-m3".into(),
        "kimi" => "kimi-k3".into(),
        "glm" => "glm-5.3".into(),
        "gemini" => "gemini-3.8-flash".into(),
        _ => model,
    };

    let provider_override = env.get("OCEAN_PROVIDER").map(str::trim);

    if let Some(provider) = provider_override {
        return model_for_explicit_provider(provider, model.as_str(), env);
    }

    match model.as_str() {
        // Official provider catalogues verified 2026-10-05. Explicit legacy
        // ids below remain stable; no persisted session is silently retargeted.
        "gpt-6-luna" | "gpt-6-sol" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            model.as_str(),
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "claude-opus-5-5" | "claude-sonnet-5-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            model.as_str(),
            ANTHROPIC_BASE_URL,
            1_000_000,
            128_000,
        )),
        "minimax-m3.1-flash-preview" => Ok(model_selection(
            ProviderId::MiniMax,
            "MiniMax-M3.1-Flash-Preview",
            minimax_base_url(env),
            1_000_000,
            8_192,
        )),
        "minimax-m3" => Ok(model_selection(
            ProviderId::MiniMax,
            "MiniMax-M3",
            minimax_base_url(env),
            1_000_000,
            8_192,
        )),
        "minimax-m2.7-highspeed" => Ok(model_selection(
            ProviderId::MiniMax,
            "MiniMax-M2.7-highspeed",
            minimax_base_url(env),
            204_800,
            8_192,
        )),
        "gemini-3.8-flash" | "gemini-3.5-flash-lite" | "gemini-3.1-pro-preview" => {
            Ok(model_selection(
                ProviderId::Google,
                model.as_str(),
                GOOGLE_BASE_URL,
                1_048_576,
                65_536,
            ))
        }
        // `deepseek-chat` / `deepseek-reasoner` are RETIRED by DeepSeek after
        // 2026-07-24 15:59 UTC — after that they stop resolving at the API and any
        // session pinned to them dies. They are already only aliases for V4 Flash
        // (non-thinking / thinking), and `GET /models` no longer lists them at all
        // (verified live 2026-07-12: the API serves exactly deepseek-v4-pro and
        // deepseek-v4-flash). So they survive here purely as legacy aliases that
        // resolve FORWARD onto v4-flash, keeping pinned sessions alive across the
        // cutover — the same pattern the retired Claude 4-6/4-7 ids use. They are
        // dropped from `known_models()` so the picker stops advertising them.
        "deepseek-chat" | "deepseek-reasoner" | "deepseek-r1" | "deepseek-v4-flash" => {
            Ok(model_selection(
                ProviderId::DeepSeek,
                "deepseek-v4-flash",
                DEEPSEEK_BASE_URL,
                DEEPSEEK_CONTEXT_WINDOW,
                DEEPSEEK_MAX_OUTPUT_TOKENS,
            ))
        }
        "deepseek" | "deepseek-v4-pro" | "deepseek-v4" | "deepseek-pro" | "v4-pro" => {
            Ok(model_selection(
                ProviderId::DeepSeek,
                "deepseek-v4-pro",
                DEEPSEEK_BASE_URL,
                DEEPSEEK_CONTEXT_WINDOW,
                DEEPSEEK_MAX_OUTPUT_TOKENS,
            ))
        }
        "gpt-4o" => Ok(model_selection(
            ProviderId::OpenAi,
            "gpt-4o",
            OPENAI_BASE_URL,
            128_000,
            16_384,
        )),
        "gpt-4o-mini" => Ok(model_selection(
            ProviderId::OpenAi,
            "gpt-4o-mini",
            OPENAI_BASE_URL,
            128_000,
            16_384,
        )),
        // GPT-6 generation on the Codex backend. OpenAI's API page lists a
        // 1.05M window for both, but the ChatGPT Codex backend serves a 272k
        // default window (models list, client 0.159.2, 2026-10-04), so that is
        // what compaction must plan against. Max output 128k per OpenAI.
        "gpt-6.1-sol" | "gpt-6-1-sol" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-6.1-sol",
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "gpt-6-astra" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-6-astra",
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "gpt-5.6-sol" | "gpt-5-6-sol" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.6-sol",
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "gpt-5.6-terra" | "gpt-5-6-terra" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.6-terra",
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "gpt-5.6-luna" | "gpt-5-6-luna" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.6-luna",
            CODEX_BASE_URL,
            272_000,
            128_000,
        )),
        "gpt-5.5" | "gpt-5-5" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.5",
            CODEX_BASE_URL,
            // Served limit (Codex backend), not the advertised 400k.
            272_000,
            128_000,
        )),
        "gpt-5.4" | "gpt-5-4" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.4",
            CODEX_BASE_URL,
            400_000,
            128_000,
        )),
        "gpt-5.4-mini" | "gpt-5-4-mini" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.4-mini",
            CODEX_BASE_URL,
            400_000,
            128_000,
        )),
        "gpt-5.3-codex-spark" | "gpt-5-3-codex-spark" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            "gpt-5.3-codex-spark",
            CODEX_BASE_URL,
            400_000,
            128_000,
        )),
        // Current Claude generation (2026-07 refresh; verified live). These
        // route through `ProviderId::ClaudeCode` — i.e. they assume the Claude
        // Code OAuth login (CLAUDE_CODE_ACCESS_TOKEN / the auth-file
        // `claude-code` block), NOT a direct Anthropic API key. Same Anthropic
        // Messages wire + base URL; only the auth header differs (Bearer vs
        // x-api-key). The convenience aliases ("sonnet", "opus", "haiku") track
        // the newest ids. Direct-API-key auth for these ids is intentionally
        // not wired (provision later if a custom-model API path is needed).
        "claude-sonnet-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-sonnet-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-opus-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-opus-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-haiku-4-5" | "claude-haiku" | "haiku" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-haiku-4-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // LEGACY Claude ids — retired from the menu, kept routable so sessions
        // pinned before the refresh still resolve. Also OAuth (ClaudeCode).
        "claude-opus-4-8" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-opus-4-8",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-sonnet-4-6" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-sonnet-4-6",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-opus-4-7" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-opus-4-7",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // Claude Code (Anthropic Messages wire protocol, OAuth bearer auth).
        // selection.model preserves the public alias id; ocean-agent maps it to
        // the real Anthropic API model id. `claude-fable-5` (the wire id) must
        // stay routable: session records persist `Model.id`, and clients that
        // pin a session's model replay that id verbatim on later turns — every
        // other Claude arm already accepts its wire id, and fable missing it
        // instant-failed all fable-pinned sessions (2026-07-29 outage).
        "claude-code-fable-5" | "claude-fable-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-fable-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // Fable 5.1 — current point release. The plain wire id
        // `claude-fable-5-1` must resolve (pinned sessions replay it; see the
        // fable-5 wire-id outage fixed in #362). Unversioned `fable` now
        // tracks this current release; explicit 5.0 pins remain stable.
        "claude-code-fable-5-1" | "claude-fable-5-1" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-fable-5-1",
            ANTHROPIC_BASE_URL,
            1_000_000,
            128_000,
        )),
        "claude-code-opus-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-opus-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-code-opus-4-8" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-opus-4-8",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-code-sonnet-5" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-sonnet-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-code-haiku-4-5" | "claude-code-haiku" | "cc-haiku" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-haiku-4-5",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // LEGACY claude-code ids (see the anthropic legacy block above).
        "claude-code-sonnet-4-6" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-sonnet-4-6",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-code-opus-4-7" => Ok(model_selection(
            ProviderId::ClaudeCode,
            "claude-code-opus-4-7",
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // MiniMax M2 family. `normalize_model_id` lowercases the lookup key, but
        // MiniMax's API expects the original `MiniMax-…` casing, so the value we
        // pass through preserves it.
        "minimax-m2" => Ok(model_selection(
            ProviderId::MiniMax,
            "MiniMax-M2",
            minimax_base_url(env),
            200_000,
            8_192,
        )),
        "minimax-m2.7" | "minimax-m2-7" => Ok(model_selection(
            ProviderId::MiniMax,
            "MiniMax-M2.7",
            minimax_base_url(env),
            200_000,
            8_192,
        )),
        // Moonshot AI / Kimi family. Official OpenAI-compatible base; model ids
        // are lowercase so casing survives normalization as-is. Explicit
        // K2.x pins remain stable; the bare name now tracks K3.
        // Kimi coding SUBSCRIPTION (TASK-19): the "kimi code" plan endpoint,
        // Anthropic-messages, billed against the subscription. Distinct from the
        // raw metered `kimi-k3` below. `k3` is the plan's own model id.
        "kimi-coding" | "kimi-code" | "k3" | "kimi-for-coding" => Ok(model_selection(
            ProviderId::KimiCoding,
            "k3",
            KIMI_CODING_BASE_URL,
            KIMI_K3_CONTEXT_WINDOW,
            131_072,
        )),
        "kimi-k3" => Ok(model_selection(
            ProviderId::Kimi,
            "kimi-k3",
            MOONSHOT_BASE_URL,
            KIMI_K3_CONTEXT_WINDOW,
            KIMI_MAX_OUTPUT_TOKENS,
        )),
        "kimi-k2.6" | "kimi-k2-6" => Ok(model_selection(
            ProviderId::Kimi,
            "kimi-k2.6",
            MOONSHOT_BASE_URL,
            256_000,
            KIMI_MAX_OUTPUT_TOKENS,
        )),
        "kimi-k2" | "moonshot-v1" => Ok(model_selection(
            ProviderId::Kimi,
            "kimi-k2",
            MOONSHOT_BASE_URL,
            128_000,
            8_192,
        )),
        // Z.AI / Zhipu GLM family (OpenAI-compatible chat-completions). The
        // base defaults to the Z.AI coding plan; `glm_base_url(env)` applies an
        // `OCEAN_GLM_BASE_URL` override (non-empty wins, else the default), so
        // every GLM route — bare alias, explicit provider, and any fallback
        // alias — honors the same override.
        "glm-4.6" | "glm-4-6" => Ok(model_selection(
            ProviderId::Glm,
            "glm-4.6",
            glm_base_url(env),
            200_000,
            8_192,
        )),
        "glm-4.7" | "glm-4-7" => Ok(model_selection(
            ProviderId::Glm,
            "glm-4.7",
            glm_base_url(env),
            200_000,
            8_192,
        )),
        "glm-5.2" | "glm-5-2" => Ok(model_selection(
            ProviderId::Glm,
            "glm-5.2",
            glm_base_url(env),
            200_000,
            8_192,
        )),
        "glm-5.3" | "glm-5-3" => Ok(model_selection(
            ProviderId::Glm,
            "glm-5.3",
            glm_base_url(env),
            1_000_000,
            128_000,
        )),
        // GLM 5.3 Flash — the fast tier of the 5.3 generation, served by the
        // same Z.AI coding-plan base (verified live 2026-09-04: 200 on
        // {base}/chat/completions with model "glm-5.3-flash").
        "glm-5.3-flash" | "glm-5-3-flash" => Ok(model_selection(
            ProviderId::Glm,
            "glm-5.3-flash",
            glm_base_url(env),
            1_000_000,
            128_000,
        )),
        "glm-4.5" | "glm-4-5" => Ok(model_selection(
            ProviderId::Glm,
            "glm-4.5",
            glm_base_url(env),
            200_000,
            8_192,
        )),
        "glm-4.5-flash" | "glm-4-5-flash" => Ok(model_selection(
            ProviderId::Glm,
            "glm-4.5-flash",
            glm_base_url(env),
            200_000,
            8_192,
        )),
        // Google Gemini family. Routed through ocean-protocol's
        // `google-generative-ai` provider (not OpenAI-compatible). Model ids
        // are lowercase, so casing survives normalization as-is.
        "gemini-2.0-flash" | "gemini-2-0-flash" => Ok(model_selection(
            ProviderId::Google,
            "gemini-2.0-flash",
            GOOGLE_BASE_URL,
            1_000_000,
            8_192,
        )),
        "fake" | "fake-ok" => Ok(model_selection(
            ProviderId::Fake,
            "fake-ok",
            "fake://local",
            1_000,
            1_000,
        )),
        // OCEAN-130: a keyless Fake variant that deterministically emits ONE
        // tool call, so the permission gate's release path (block→decide→
        // proceed) can be live-tested over HTTP with no external LLM key. Like
        // `fake-ok` it needs no credential; the model id is preserved as
        // `fake-tool` so the agent layer can route it through the real loop with
        // an injected `FakeToolProvider`.
        "fake-tool" => Ok(model_selection(
            ProviderId::Fake,
            "fake-tool",
            "fake://local",
            1_000,
            1_000,
        )),
        // OCEAN-150: a keyless Fake variant that deterministically emits ONE
        // `surface_patch` tool call, so the daemon's SurfacePatch SSE bridge
        // (runtime side effect → `AgentTurnEvent::SurfacePatch` on
        // `/v1/agent/events`) can be live-tested over HTTP with no external key.
        "fake-surface" => Ok(model_selection(
            ProviderId::Fake,
            "fake-surface",
            "fake://local",
            1_000,
            1_000,
        )),
        other if env.get("OCEAN_OPENAI_BASE_URL").is_some() => Ok(model_selection(
            ProviderId::OpenAiCompatible,
            other,
            env.get("OCEAN_OPENAI_BASE_URL").unwrap_or(OPENAI_BASE_URL),
            128_000,
            16_384,
        )),
        other => Err(ProviderConfigError::UnknownModel {
            model: other.to_string(),
        }),
    }
}

fn normalize_model_id(model: &str) -> String {
    model
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch == ' ' || ch == '_' { '-' } else { ch })
        .collect()
}

/// Restore MiniMax's case-sensitive API model id from a lowercased alias:
/// `minimax-m2` -> `MiniMax-M2`, `minimax-m2.7` -> `MiniMax-M2.7`. Anything that
/// doesn't match the `minimax-m…` shape passes through unchanged.
fn minimax_api_casing(model: &str) -> String {
    match model.to_ascii_lowercase().strip_prefix("minimax-m") {
        Some(rest) => format!("MiniMax-M{}", rest.to_ascii_uppercase()),
        None => model.to_string(),
    }
}

/// Resolve the GLM base URL for the current environment: a non-empty
/// `OCEAN_GLM_BASE_URL` override wins, otherwise the Z.AI coding plan default
/// ([`GLM_BASE_URL`]). Mirrors how `OCEAN_OPENAI_BASE_URL` threads through
/// resolution — a set-but-blank value is treated as unset so a misconfigured
/// override can never yield an empty base URL and break a turn.
fn glm_base_url(env: &ProviderEnv) -> &str {
    match env
        .get("OCEAN_GLM_BASE_URL")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(override_url) => override_url,
        None => GLM_BASE_URL,
    }
}

/// Resolve the MiniMax base URL: a non-empty `OCEAN_MINIMAX_BASE_URL` override
/// wins, otherwise the international platform default ([`MINIMAX_BASE_URL`]).
/// Same blank-is-unset rule as [`glm_base_url`].
fn minimax_base_url(env: &ProviderEnv) -> &str {
    match env
        .get("OCEAN_MINIMAX_BASE_URL")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(override_url) => override_url,
        None => MINIMAX_BASE_URL,
    }
}

/// Resolve the local inference base URL: a non-empty `OCEAN_LOCAL_BASE_URL`
/// override wins (this is how a remote tailnet peer — e.g. a Mac Studio running
/// Ollama — is selected), otherwise the localhost Ollama default. Same
/// blank-is-unset rule as the other base-url resolvers.
fn local_base_url(env: &ProviderEnv) -> &str {
    match env
        .get("OCEAN_LOCAL_BASE_URL")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(override_url) => override_url,
        None => LOCAL_BASE_URL,
    }
}

fn model_for_explicit_provider(
    provider: &str,
    model: &str,
    env: &ProviderEnv,
) -> Result<ModelSelection, ProviderConfigError> {
    let (context_window, max_output_tokens) = match model {
        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6-luna" | "gpt-6-sol" => (
            if matches!(provider, "openai-codex" | "codex") {
                272_000
            } else {
                1_050_000
            },
            128_000,
        ),
        "claude-opus-5-5" | "claude-sonnet-5-5" | "claude-fable-5-1" | "claude-code-fable-5-1" => {
            (1_000_000, 128_000)
        }
        "glm-5.3" | "glm-5.3-flash" => (1_000_000, 128_000),
        "minimax-m3" | "minimax-m3.1-flash-preview" => (1_000_000, 8_192),
        "minimax-m2.7-highspeed" => (204_800, 8_192),
        "gemini-3.8-flash" | "gemini-3.5-flash-lite" | "gemini-3.1-pro-preview" => {
            (1_048_576, 65_536)
        }
        _ => (0, 0),
    };
    if context_window != 0 {
        let route = match provider {
            "openai" => Some((ProviderId::OpenAi, OPENAI_BASE_URL)),
            "openai-codex" | "codex" => Some((ProviderId::OpenAiCodex, CODEX_BASE_URL)),
            "anthropic" => Some((ProviderId::Anthropic, ANTHROPIC_BASE_URL)),
            "claude-code" => Some((ProviderId::ClaudeCode, ANTHROPIC_BASE_URL)),
            "glm" | "zhipu" | "zhipuai" => Some((ProviderId::Glm, glm_base_url(env))),
            "minimax" => Some((ProviderId::MiniMax, minimax_base_url(env))),
            "google" | "gemini" => Some((ProviderId::Google, GOOGLE_BASE_URL)),
            _ => None,
        };
        if let Some((id, base)) = route {
            let wire = match model {
                "minimax-m3" => "MiniMax-M3",
                "minimax-m3.1-flash-preview" => "MiniMax-M3.1-Flash-Preview",
                "minimax-m2.7-highspeed" => "MiniMax-M2.7-highspeed",
                _ => model,
            };
            return Ok(model_selection(
                id,
                wire,
                base,
                context_window,
                max_output_tokens,
            ));
        }
    }
    match provider {
        "deepseek" => Ok(model_selection(
            ProviderId::DeepSeek,
            model,
            DEEPSEEK_BASE_URL,
            DEEPSEEK_CONTEXT_WINDOW,
            DEEPSEEK_MAX_OUTPUT_TOKENS,
        )),
        "openai" => Ok(model_selection(
            ProviderId::OpenAi,
            model,
            OPENAI_BASE_URL,
            128_000,
            16_384,
        )),
        "openai-codex" | "codex" => Ok(model_selection(
            ProviderId::OpenAiCodex,
            model,
            CODEX_BASE_URL,
            400_000,
            128_000,
        )),
        "anthropic" => Ok(model_selection(
            ProviderId::Anthropic,
            model,
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        "claude-code" => Ok(model_selection(
            ProviderId::ClaudeCode,
            model,
            ANTHROPIC_BASE_URL,
            200_000,
            16_384,
        )),
        // MiniMax's API is case-sensitive on model ids (`MiniMax-M2`), but `model`
        // arrives lowercased (normalize_model_id). Restore the API casing for
        // known forms so the explicit-provider path matches the bare-alias path —
        // without this, `OCEAN_PROVIDER=minimax OCEAN_MODEL=minimax-m2` sends
        // `minimax-m2` and MiniMax rejects it, while the bare alias works.
        "minimax" => Ok(model_selection(
            ProviderId::MiniMax,
            minimax_api_casing(model),
            minimax_base_url(env),
            200_000,
            8_192,
        )),
        "kimi" | "moonshot" => {
            let context_window = if model == "kimi-k3" {
                KIMI_K3_CONTEXT_WINDOW
            } else {
                256_000
            };
            Ok(model_selection(
                ProviderId::Kimi,
                model,
                MOONSHOT_BASE_URL,
                context_window,
                KIMI_MAX_OUTPUT_TOKENS,
            ))
        }
        "glm" | "zhipu" | "zhipuai" => Ok(model_selection(
            ProviderId::Glm,
            model,
            glm_base_url(env),
            200_000,
            8_192,
        )),
        "google" | "gemini" => Ok(model_selection(
            ProviderId::Google,
            model,
            GOOGLE_BASE_URL,
            1_000_000,
            8_192,
        )),
        // Local inference: route any model id straight through to the tailnet
        // Ollama/OpenAI-compatible server. `OCEAN_PROVIDER=local OCEAN_MODEL=xxx`
        // (plus an optional `OCEAN_LOCAL_BASE_URL`) is how a caller pins the
        // Mac Studio without hardcoding its model catalogue.
        "local" | "ollama" | "local-openai" => Ok(model_selection(
            ProviderId::Local,
            model,
            local_base_url(env),
            128_000,
            16_384,
        )),
        "openai-compatible" => {
            let base = env.get("OCEAN_OPENAI_BASE_URL").ok_or_else(|| {
                ProviderConfigError::MissingBaseUrl {
                    provider: provider.into(),
                }
            })?;
            Ok(model_selection(
                ProviderId::OpenAiCompatible,
                model,
                base,
                128_000,
                16_384,
            ))
        }
        "fake" => Ok(model_selection(
            ProviderId::Fake,
            model,
            "fake://local",
            1_000,
            1_000,
        )),
        other => Err(ProviderConfigError::UnknownModel {
            model: format!("{other}:{model}"),
        }),
    }
}

fn model_selection(
    provider: ProviderId,
    model: impl Into<String>,
    base_url: impl Into<String>,
    context_window: u32,
    max_output_tokens: u32,
) -> ModelSelection {
    ModelSelection {
        provider,
        model: model.into(),
        base_url: base_url.into(),
        context_window,
        max_output_tokens,
    }
}

fn resolve_credential(
    env: &ProviderEnv,
    provider: &ProviderId,
) -> Result<Option<ResolvedCredential>, ProviderConfigError> {
    if !provider.requires_credential() {
        return Ok(None);
    }

    // Codex auth has its own resolution chain (valid Ocean `openai-codex` OAuth
    // block, else Codex CLI auth JSON) that also keeps the account id in sync,
    // so delegate to the dedicated helper.
    if matches!(provider, ProviderId::OpenAiCodex) {
        return Ok(resolve_codex_auth(env)?.map(|auth| ResolvedCredential {
            secret: SecretString::new(auth.access_token)
                .expect("resolve_codex_auth only yields non-empty tokens"),
            source: auth.source,
            kind: CredentialKind::OAuthBearer,
        }));
    }

    // 1. Plain API keys and provider-specific env credentials.
    for name in provider.credential_env_names() {
        if let Some(secret) = env.get(name).and_then(SecretString::new) {
            let kind = if matches!(provider, ProviderId::ClaudeCode) {
                CredentialKind::OAuthBearer
            } else {
                CredentialKind::ApiKey
            };
            return Ok(Some(ResolvedCredential {
                secret,
                source: CredentialSource::Env {
                    name: (*name).into(),
                },
                kind,
            }));
        }
    }

    let Some(path) = &env.auth_file else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }

    let json = read_auth_json(path)?;
    let source = CredentialSource::OceanAuthFile {
        path: path.display().to_string(),
    };

    // Claude Code authenticates with the OAuth access token from a `claude-code`
    // block (the `anthropic-oauth` block name is accepted as a synonym);
    // everyone else uses a plain api_key.
    let (secret, kind) = if matches!(provider, ProviderId::ClaudeCode) {
        let token = oauth_access_token(&json, "claude-code")
            .or_else(|| oauth_access_token(&json, "anthropic-oauth"));
        (token, CredentialKind::OAuthBearer)
    } else {
        (
            auth_file_key(&json, provider.as_str()),
            CredentialKind::ApiKey,
        )
    };
    Ok(secret
        .and_then(SecretString::new)
        .map(|secret| ResolvedCredential {
            secret,
            source,
            kind,
        }))
}

fn auth_file_key<'a>(json: &'a serde_json::Value, provider: &str) -> Option<&'a str> {
    json.pointer(&format!("/providers/{provider}/api_key"))
        .or_else(|| json.pointer(&format!("/{provider}/api_key")))
        .or_else(|| json.pointer(&format!("/{provider}/key")))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Pull an OAuth access token from an auth.json block of `type: "oauth"`.
/// Used so the OpenAI provider can authenticate with the Codex OAuth login
/// (bearer token) when no plain api_key is configured.
fn oauth_access_token<'a>(json: &'a serde_json::Value, block: &str) -> Option<&'a str> {
    let entry = json.pointer(&format!("/{block}"))?;
    if entry.pointer("/type").and_then(serde_json::Value::as_str) != Some("oauth") {
        return None;
    }
    let token = entry
        .pointer("/access")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    // Reject expired blocks. `expires` is milliseconds since epoch when large,
    // seconds otherwise; a missing `expires` means "accept" (no expiry known).
    if let Some(expires) = entry
        .pointer("/expires")
        .and_then(serde_json::Value::as_i64)
    {
        let now_secs = unix_epoch_secs();
        let expires_secs = if expires >= 1_000_000_000_000 {
            expires / 1_000
        } else {
            expires
        };
        if expires_secs <= now_secs {
            return None;
        }
    }
    Some(token)
}

/// Current wall clock as Unix seconds, saturating to 0 if the clock is somehow
/// before the epoch (only on a badly misconfigured system).
fn unix_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn default_ocean_auth_file() -> Option<PathBuf> {
    if let Some(config) = std::env::var_os("OCEAN_CONFIG_DIR") {
        return Some(PathBuf::from(config).join("auth.json"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("ocean-rs").join("auth.json"));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/ocean-rs/auth.json"))
}

/// Default Codex CLI auth file: `OCEAN_CODEX_AUTH_FILE` when set, otherwise
/// `$HOME/.codex/auth.json` (the Codex CLI's own default location). Mirrors the
/// `auth_file` resolution pattern — the path is populated (when HOME is set) and
/// the reader checks existence.
fn default_codex_auth_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("OCEAN_CODEX_AUTH_FILE") {
        return Some(PathBuf::from(path));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex/auth.json"))
}

/// Read and parse an auth JSON file. Read/parse failures are surfaced as
/// [`ProviderConfigError::InvalidAuthFile`] so a malformed configured file is
/// visible rather than silently dropping credentials.
fn read_auth_json(path: &Path) -> Result<serde_json::Value, ProviderConfigError> {
    let text =
        std::fs::read_to_string(path).map_err(|err| ProviderConfigError::InvalidAuthFile {
            path: path.display().to_string(),
            message: err.to_string(),
        })?;
    serde_json::from_str(&text).map_err(|err| ProviderConfigError::InvalidAuthFile {
        path: path.display().to_string(),
        message: err.to_string(),
    })
}

fn base_url_host(base_url: &str) -> String {
    base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or(base_url)
        .to_string()
}

/// Longest [`lock_auth_file`] waits on another process's file lock.
pub const AUTH_FILE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

fn process_auth_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Held while one writer owns `auth.json`. Dropping it releases both halves.
pub struct AuthFileGuard {
    // Field order is drop order: the file lock releases before the mutex, so
    // no other thread in this process can reach flock while this one still
    // holds it.
    _file: Option<std::fs::File>,
    _process: std::sync::MutexGuard<'static, ()>,
}

/// Take the lock every read-modify-write of Ocean's `auth.json` holds: fresh
/// logins and logouts (`ocean-oauth`, from the TUI or the daemon) and the
/// turn-time token refresh (`ocean-agent::oauth_refresh`).
///
/// Two halves: a process-wide mutex (threads in one process), then an
/// exclusive `flock` on `.auth.json.lock` beside the file (separate processes —
/// a TUI `/login` racing the daemon's refresher). Hold it only around the
/// synchronous read → merge → write, never across a network call or an
/// `.await`; a writer that did slow work first must re-read under the lock and
/// merge only its own block, or it resurrects a block another writer removed.
///
/// If the lock file cannot be opened (read-only or missing directory) the
/// process half still serializes this process; the write that follows fails
/// loudly on its own if the directory really is unusable. The file half waits
/// at most [`AUTH_FILE_LOCK_WAIT`]: callers run on async workers, and a stopped
/// process holding the lock must not park one forever — past the deadline the
/// write proceeds under the process half alone, as it did before this lock.
pub fn lock_auth_file(auth_file: &Path) -> AuthFileGuard {
    let process = process_auth_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = auth_file.parent().unwrap_or_else(|| Path::new("."));
    let file = std::fs::create_dir_all(dir)
        .ok()
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(".auth.json.lock"))
                .ok()
        })
        .filter(|file| {
            let deadline = std::time::Instant::now() + AUTH_FILE_LOCK_WAIT;
            loop {
                if fs2::FileExt::try_lock_exclusive(file).is_ok() {
                    return true;
                }
                if std::time::Instant::now() >= deadline {
                    eprintln!(
                        "ocean: auth.json lock held elsewhere for {}s; writing without it",
                        AUTH_FILE_LOCK_WAIT.as_secs()
                    );
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
    AuthFileGuard {
        _file: file,
        _process: process,
    }
}

/// A temp path beside `auth_file` that no other write — in this process or
/// another — shares: pid, a process-wide counter, and the clock. Two writers
/// sharing one temp name can interleave into, or rename away, each other's
/// half-written file.
pub fn auth_file_temp_path(auth_file: &Path) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let dir = auth_file.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!(".auth.json.tmp-{}-{n}-{nanos}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn minimax_api_casing_restores_case_sensitive_id() {
        // The explicit-provider path must send the API-cased id (the bare-alias
        // path already does), or MiniMax rejects the request.
        assert_eq!(minimax_api_casing("minimax-m2"), "MiniMax-M2");
        assert_eq!(minimax_api_casing("MiniMax-M2"), "MiniMax-M2");
        assert_eq!(minimax_api_casing("minimax-m2.7"), "MiniMax-M2.7");
        // Non-minimax shapes pass through unchanged.
        assert_eq!(minimax_api_casing("something-else"), "something-else");
    }

    fn env(vars: &[(&str, &str)]) -> ProviderEnv {
        ProviderEnv {
            vars: vars
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            auth_file: None,
            codex_auth_file: None,
        }
    }

    #[test]
    fn maps_deepseek_v4_flash_to_deepseek_provider() {
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "deepseek-v4-flash")])).unwrap();
        assert_eq!(selection.provider, ProviderId::DeepSeek);
        assert_eq!(selection.model, "deepseek-v4-flash");
        assert_eq!(selection.base_url, DEEPSEEK_BASE_URL);
    }

    // DeepSeek hard-retires `deepseek-chat` / `deepseek-reasoner` on 2026-07-24;
    // after that the API stops resolving them and any session still pinned to one
    // dies mid-conversation. They must therefore resolve FORWARD onto the model
    // that actually exists, not pass through as themselves.
    #[test]
    fn retiring_deepseek_aliases_resolve_forward_onto_v4_flash() {
        for legacy in ["deepseek-chat", "deepseek-reasoner", "deepseek-r1"] {
            let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", legacy)])).unwrap();
            assert_eq!(
                selection.model, "deepseek-v4-flash",
                "{legacy:?} must forward onto a model that still exists after 2026-07-24"
            );
            assert_eq!(selection.provider, ProviderId::DeepSeek);
        }
    }

    // The registry's capacity numbers feed `compact_history` / `trim_to_context_window`.
    // They were 64k/8k (V3-era) against a model that holds 1M and emits up to 393,216
    // tokens — so history was being elided at 6% of the real window.
    #[test]
    fn deepseek_advertises_v4_capacity_not_v3() {
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "deepseek-v4-pro")])).unwrap();
        assert_eq!(selection.context_window, 1_000_000);
        // Reply headroom, deliberately well under the API's 393,216 hard ceiling.
        assert_eq!(selection.max_output_tokens, 65_536);
        assert!(
            selection.max_output_tokens < 393_216,
            "max_output_tokens is reserved headroom, not the API ceiling"
        );
    }

    #[test]
    fn maps_deepseek_v4_pro_to_official_deepseek_model() {
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "deepseek-v4-pro")])).unwrap();
        assert_eq!(selection.provider, ProviderId::DeepSeek);
        assert_eq!(selection.model, "deepseek-v4-pro");
        assert_eq!(selection.base_url, DEEPSEEK_BASE_URL);
    }

    #[test]
    fn normalizes_spaced_deepseek_v4_pro_alias_to_pro_not_flash() {
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "DeepSeek V4 Pro")])).unwrap();
        assert_eq!(selection.provider, ProviderId::DeepSeek);
        assert_eq!(selection.model, "deepseek-v4-pro");
    }

    #[test]
    fn maps_kimi_k3_to_moonshot_with_published_context_and_conservative_output() {
        let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", "kimi-k3")])).unwrap();
        assert_eq!(selection.provider, ProviderId::Kimi);
        assert_eq!(selection.model, "kimi-k3");
        assert_eq!(selection.base_url, MOONSHOT_BASE_URL);
        assert_eq!(selection.context_window, 1_000_000);
        assert_eq!(selection.max_output_tokens, 8_192);

        let legacy = resolve_model_selection(&env(&[("OCEAN_MODEL", "kimi-k2.6")])).unwrap();
        assert_eq!(
            legacy.model, "kimi-k2.6",
            "explicit old model remains backward compatible"
        );
        assert_eq!(legacy.context_window, 256_000);
    }

    #[test]
    fn maps_gemini_2_0_flash_to_google_provider() {
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "gemini-2.0-flash")])).unwrap();
        assert_eq!(selection.provider, ProviderId::Google);
        assert_eq!(selection.model, "gemini-2.0-flash");
        assert_eq!(selection.base_url, GOOGLE_BASE_URL);
        assert_eq!(selection.context_window, 1_000_000);
        assert_eq!(selection.max_output_tokens, 8_192);
    }

    #[test]
    fn gemini_alias_routes_to_google_provider() {
        let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", "gemini")])).unwrap();
        assert_eq!(selection.provider, ProviderId::Google);
        assert_eq!(selection.model, "gemini-3.8-flash");
    }

    #[test]
    fn explicit_google_provider_routes_to_google() {
        let selection = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "google"),
            ("OCEAN_MODEL", "gemini-2.0-flash"),
        ]))
        .unwrap();
        assert_eq!(selection.provider, ProviderId::Google);
        assert_eq!(selection.base_url, GOOGLE_BASE_URL);
    }

    #[test]
    fn gemini_resolves_full_config_with_google_credential() {
        // A gemini model id (provider="google") must resolve to a ready
        // ProviderConfig: the Gemini-targeting api host plus a credential drawn
        // from the Google key env. This is the end-to-end registry guarantee
        // OCEAN-169 was about — without it, a Gemini turn fails at runtime.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("GOOGLE_API_KEY", "g-secret"),
        ]))
        .unwrap();
        assert_eq!(config.selection.provider, ProviderId::Google);
        assert_eq!(config.selection.model, "gemini-2.0-flash");
        assert_eq!(config.selection.base_url, GOOGLE_BASE_URL);
        let credential = config
            .credential
            .as_ref()
            .expect("google key should resolve");
        assert_eq!(credential.secret.expose(), "g-secret");
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "GOOGLE_API_KEY".into()
            }
        );
        let readiness = config.readiness();
        assert!(readiness.ok);
        assert!(readiness.credential_present);
        assert_eq!(readiness.base_url_host, "generativelanguage.googleapis.com");
    }

    #[test]
    fn gemini_is_ready_with_canonical_gemini_api_key() {
        // The GoogleProvider (ocean-protocol) reads GEMINI_API_KEY, so the
        // registry readiness check must accept it too — otherwise an operator
        // with only GEMINI_API_KEY set fails preflight and Gemini is silently
        // unroutable despite the provider being able to authenticate.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("GEMINI_API_KEY", "gemini-secret"),
        ]))
        .unwrap();
        let credential = config
            .credential
            .as_ref()
            .expect("GEMINI_API_KEY should resolve");
        assert_eq!(credential.secret.expose(), "gemini-secret");
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "GEMINI_API_KEY".into()
            }
        );
        assert!(config.readiness().ok);
    }

    #[test]
    fn unknown_model_does_not_silently_become_openai() {
        let err =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "not-a-known-model")])).unwrap_err();
        assert_eq!(
            err,
            ProviderConfigError::UnknownModel {
                model: "not-a-known-model".into()
            }
        );
    }

    #[test]
    fn explicit_openai_compatible_requires_base_url() {
        let err = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "openai-compatible"),
            ("OCEAN_MODEL", "custom-model"),
        ]))
        .unwrap_err();
        assert_eq!(
            err,
            ProviderConfigError::MissingBaseUrl {
                provider: "openai-compatible".into()
            }
        );
    }

    #[test]
    fn local_provider_routes_to_tailnet_base_url_keylessly() {
        // `OCEAN_PROVIDER=local` + `OCEAN_LOCAL_BASE_URL` pins a remote Ollama
        // (e.g. a Mac Studio on the Tailscale mesh) with no API credential.
        let sel = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "local"),
            ("OCEAN_MODEL", "qwen4-uncensored:35b-a3b-q4km"),
            ("OCEAN_LOCAL_BASE_URL", "http://100.113.218.15:11434/v1"),
        ]))
        .unwrap();
        assert_eq!(sel.provider, ProviderId::Local);
        assert_eq!(sel.model, "qwen4-uncensored:35b-a3b-q4km");
        assert_eq!(sel.base_url, "http://100.113.218.15:11434/v1");

        // Keyless: no credential is required, and readiness is ok.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_PROVIDER", "local"),
            ("OCEAN_MODEL", "qwen4-uncensored:35b-a3b-q4km"),
            ("OCEAN_LOCAL_BASE_URL", "http://100.113.218.15:11434/v1"),
        ]))
        .unwrap();
        assert!(config.credential.is_none());
        assert!(
            config.readiness().ok,
            "keyless local provider must be ready"
        );
    }

    #[test]
    fn local_provider_defaults_to_localhost_ollama() {
        let sel = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "local"),
            ("OCEAN_MODEL", "mimo-v2.6:9b-nvfp4"),
        ]))
        .unwrap();
        assert_eq!(sel.provider, ProviderId::Local);
        assert_eq!(sel.base_url, "http://127.0.0.1:11434/v1");

        // The `ollama` alias routes the same way.
        let alias = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "ollama"),
            ("OCEAN_MODEL", "mimo-v2.6:9b-nvfp4"),
        ]))
        .unwrap();
        assert_eq!(alias.provider, ProviderId::Local);
        assert_eq!(alias.base_url, "http://127.0.0.1:11434/v1");
    }

    #[test]
    fn local_provider_requires_no_credential() {
        assert!(!ProviderId::Local.requires_credential());
        assert!(ProviderId::Local.credential_env_names().is_empty());
    }

    #[test]
    fn env_credential_wins_and_is_redacted() {
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "deepseek-chat"),
            ("OCEAN_DEEPSEEK_API_KEY", "secret-value"),
        ]))
        .unwrap();
        let credential = config.credential.unwrap();
        assert_eq!(credential.secret.expose(), "secret-value");
        assert_eq!(format!("{:?}", credential.secret), "<redacted>");
        assert_eq!(format!("{}", credential.secret), "<redacted>");
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "OCEAN_DEEPSEEK_API_KEY".into()
            }
        );
    }

    #[test]
    fn realtime_voice_credential_is_isolated_from_agent_openai_auth() {
        let dir =
            std::env::temp_dir().join(format!("ocean-realtime-auth-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        fs::write(
            &path,
            r#"{"openai":{"api_key":"agent-key"},"openai-codex":{"type":"oauth","access":"oauth-agent"},"openai-realtime":{"api_key":"voice-key"}}"#,
        )
        .unwrap();

        let voice_env = ProviderEnv {
            vars: BTreeMap::new(),
            auth_file: Some(path.clone()),
            codex_auth_file: None,
        };
        assert_eq!(
            resolve_openai_realtime_api_key_from_env(&voice_env).as_deref(),
            Some("voice-key")
        );

        fs::write(
            &path,
            r#"{"openai":{"api_key":"agent-key"},"openai-codex":{"type":"oauth","access":"oauth-agent"}}"#,
        )
        .unwrap();
        assert_eq!(resolve_openai_realtime_api_key_from_env(&voice_env), None);

        let env_override = ProviderEnv {
            vars: BTreeMap::from([("OPENAI_REALTIME_API_KEY".into(), "voice-env-key".into())]),
            ..voice_env
        };
        assert_eq!(
            resolve_openai_realtime_api_key_from_env(&env_override).as_deref(),
            Some("voice-env-key")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn anthropic_base_url_has_no_version_suffix() {
        // ocean-protocol's Anthropic provider appends `/v1/messages`; the
        // registry base must therefore be the host root, not `/v1`.
        let selection =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "claude-sonnet-4-6")])).unwrap();
        assert_eq!(selection.provider, ProviderId::ClaudeCode);
        assert_eq!(selection.base_url, "https://api.anthropic.com");

        let claude_code =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "claude-code-sonnet-4-6")])).unwrap();
        assert_eq!(claude_code.provider, ProviderId::ClaudeCode);
        assert_eq!(claude_code.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn opus_aliases_track_opus_5_5_and_legacy_4_8_stays_routable() {
        // The convenience aliases follow the newest Opus generation.
        for alias in ["opus", "claude-opus", "claude-opus-5"] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.provider, ProviderId::ClaudeCode, "{alias}");
            assert_eq!(
                s.model,
                if alias == "claude-opus-5" {
                    "claude-opus-5"
                } else {
                    "claude-opus-5-5"
                },
                "{alias}"
            );
        }
        for alias in ["claude-code-opus", "cc-opus"] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.model, "claude-opus-5-5", "{alias}");
        }
        // Pinned sessions on the retired ids keep resolving (off the menu).
        let legacy = resolve_model_selection(&env(&[("OCEAN_MODEL", "claude-opus-4-8")])).unwrap();
        assert_eq!(legacy.provider, ProviderId::ClaudeCode);
        assert_eq!(legacy.model, "claude-opus-4-8");
        let legacy_cc =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "claude-code-opus-4-8")])).unwrap();
        assert_eq!(legacy_cc.model, "claude-code-opus-4-8");
    }

    #[test]
    fn fable_wire_id_round_trips_through_the_resolver() {
        // Session records persist `Model.id` ("claude-fable-5"), and clients
        // that pin a session's model replay that id as the next turn's model
        // spec. Every fable spelling — menu id, shorthands, AND the wire id —
        // must therefore resolve; the wire id missing here bricked every
        // fable-pinned session on 2026-07-29.
        for alias in [
            "claude-code-fable-5",
            "claude-code-fable",
            "cc-fable",
            "fable",
            "claude-fable-5",
        ] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.provider, ProviderId::ClaudeCode, "{alias}");
            assert_eq!(
                s.model,
                if alias.ends_with("-5") {
                    "claude-code-fable-5"
                } else {
                    "claude-code-fable-5-1"
                },
                "{alias}"
            );
        }

        // 5.1 — current point release. Both the menu alias and the wire id
        // (already pinned by live loops, events.md 02-09-26) resolve to the
        // 5.1 menu id; unversioned `fable` follows this release.
        for alias in ["claude-code-fable-5-1", "claude-fable-5-1"] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.provider, ProviderId::ClaudeCode, "{alias}");
            assert_eq!(s.model, "claude-code-fable-5-1", "{alias}");
        }
    }

    #[test]
    fn gpt_6_codex_models_resolve_with_codex_backend_limits() {
        for (alias, id) in [
            ("gpt-6.1-sol", "gpt-6.1-sol"),
            ("gpt-6-1-sol", "gpt-6.1-sol"),
            ("gpt-6-astra", "gpt-6-astra"),
        ] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.provider, ProviderId::OpenAiCodex, "{alias}");
            assert_eq!(s.model, id, "{alias}");
            assert_eq!(s.base_url, CODEX_BASE_URL, "{alias}");
            assert_eq!(s.context_window, 272_000, "{alias}");
            assert_eq!(s.max_output_tokens, 128_000, "{alias}");
        }
    }

    #[test]
    fn gpt_5_5_resolves_with_codex_backend_served_limit() {
        // The Codex backend serves a 272k default window, not the 400k the
        // registry used to advertise — a session trusting the old number can
        // overfill and fail. Pin both spellings to the served limit.
        for alias in ["gpt-5.5", "gpt-5-5"] {
            let s = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)])).unwrap();
            assert_eq!(s.provider, ProviderId::OpenAiCodex, "{alias}");
            assert_eq!(s.model, "gpt-5.5", "{alias}");
            assert_eq!(s.base_url, CODEX_BASE_URL, "{alias}");
            assert_eq!(s.context_window, 272_000, "{alias}");
            assert_eq!(s.max_output_tokens, 128_000, "{alias}");
        }
    }

    #[test]
    fn default_fallback_routes_codex_to_gpt_6_1_sol() {
        // gpt-5.4 is no longer served to ChatGPT accounts, so the codex slot in
        // the default order is gpt-6.1-sol. With only a Codex credential ready,
        // a degraded deepseek primary fails over to it.
        let dir = std::env::temp_dir().join(format!("ocean-sol-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cli_path = dir.join("codex-auth.json");
        fs::write(
            &cli_path,
            r#"{"tokens":{"access_token":"cli-token","account_id":"cli-acct"}}"#,
        )
        .unwrap();
        let e = ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "deepseek-v4-pro".into())]),
            auth_file: None,
            codex_auth_file: Some(cli_path),
        };
        assert!(DEFAULT_FALLBACK_ORDER.contains(&"gpt-6.1-sol"));
        assert!(!DEFAULT_FALLBACK_ORDER.contains(&"gpt-5.4"));
        let alt = unquarantined_fallback(&e, &ProviderId::DeepSeek)
            .expect("a ready codex alternate should be found");
        assert_eq!(alt.selection.provider, ProviderId::OpenAiCodex);
        assert_eq!(alt.selection.model, "gpt-6.1-sol");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ocean_auth_file_can_supply_key() {
        let dir = std::env::temp_dir().join(format!("ocean-providers-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        fs::write(
            &path,
            r#"{"providers":{"deepseek":{"api_key":"file-secret"}}}"#,
        )
        .unwrap();

        let config = resolve_provider_config(&ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "deepseek-chat".into())]),
            auth_file: Some(path.clone()),
            codex_auth_file: None,
        })
        .unwrap();
        let credential = config.credential.unwrap();
        assert_eq!(credential.secret.expose(), "file-secret");
        assert_eq!(
            credential.source,
            CredentialSource::OceanAuthFile {
                path: path.display().to_string()
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpt5_routes_to_codex_with_oauth_token_and_account_id() {
        let dir = std::env::temp_dir().join(format!("ocean-oauth-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        fs::write(
            &path,
            r#"{"openai-codex":{"type":"oauth","access":"oauth-bearer-token","refresh":"rt_x","expires":9999999999999,"accountId":"acct-123"}}"#,
        )
        .unwrap();

        let config = resolve_provider_config(&ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "gpt-5.5".into())]),
            auth_file: Some(path.clone()),
            codex_auth_file: None,
        })
        .unwrap();
        let credential = config.credential.expect("oauth token should resolve");
        assert_eq!(credential.secret.expose(), "oauth-bearer-token");
        assert_eq!(config.selection.provider, ProviderId::OpenAiCodex);
        assert_eq!(config.selection.model, "gpt-5.5");
        assert_eq!(config.selection.base_url, CODEX_BASE_URL);
        assert_eq!(config.account_id.as_deref(), Some("acct-123"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn readiness_reports_missing_credential_without_secret() {
        let config = resolve_provider_config(&env(&[("OCEAN_MODEL", "deepseek-chat")])).unwrap();
        let readiness = config.readiness();
        assert!(!readiness.ok);
        assert!(!readiness.credential_present);
        assert_eq!(readiness.provider, ProviderId::DeepSeek);
        assert_eq!(
            readiness.error,
            Some(ProviderConfigError::MissingCredential {
                provider: "deepseek".into()
            })
        );
    }

    #[test]
    fn fake_provider_is_ready_without_credential() {
        let config = resolve_provider_config(&env(&[("OCEAN_MODEL", "fake-ok")])).unwrap();
        let readiness = config.readiness();
        assert!(readiness.ok);
        assert!(!readiness.credential_present);
    }

    // ---- known_models() <-> resolve_model_selection() (OCEAN-369) ---------

    #[test]
    fn readiness_reflects_which_providers_have_credentials() {
        // Only deepseek gets a key: its models are ready, everyone else's are
        // not, and the flat serde shape keeps id/provider/label at top level.
        let env = env(&[("DEEPSEEK_API_KEY", "sk-test")]);
        let listed = known_models_with_readiness(&env);
        assert_eq!(listed.len(), known_models().len());
        for entry in &listed {
            let expect = entry.model.provider == "deepseek";
            assert_eq!(
                entry.ready, expect,
                "model {:?} (provider {}) readiness should be {expect}",
                entry.model.id, entry.model.provider,
            );
        }
        let json = serde_json::to_value(&listed[0]).unwrap();
        assert!(json.get("id").is_some(), "flatten keeps id top-level");
        assert!(json.get("ready").is_some());
    }

    #[test]
    fn kimi_coding_routes_to_the_subscription_endpoint() {
        // TASK-19: the coding-plan aliases must route to the api.kimi.com/coding
        // Anthropic endpoint, NOT the raw metered Moonshot API (that mis-route is
        // what returns "insufficient balance" for subscription users).
        for alias in ["kimi-coding", "kimi-code", "k3", "kimi-for-coding"] {
            let sel = resolve_model_selection(&env(&[("OCEAN_MODEL", alias)]))
                .unwrap_or_else(|e| panic!("{alias} not routable: {e}"));
            assert_eq!(sel.provider, ProviderId::KimiCoding, "alias {alias}");
            assert_eq!(sel.model, "k3", "alias {alias}");
            assert_eq!(sel.base_url, "https://api.kimi.com/coding", "alias {alias}");
        }
        // The raw metered path stays on Moonshot, unchanged.
        let raw = resolve_model_selection(&env(&[("OCEAN_MODEL", "kimi-k3")])).unwrap();
        assert_eq!(raw.provider, ProviderId::Kimi);
        assert_eq!(raw.base_url, "https://api.moonshot.ai/v1");
    }

    #[test]
    fn readiness_catalog_efforts_follow_effective_api_key_provider() {
        let api_key = known_models_with_readiness(&env(&[
            ("OCEAN_PROVIDER", "openai"),
            ("OPENAI_API_KEY", "test-key"),
        ]));
        for id in ["gpt-6-sol", "gpt-6-luna"] {
            let entry = api_key.iter().find(|entry| entry.model.id == id).unwrap();
            assert_eq!(entry.model.provider, "openai");
            assert!(entry.ready);
            assert_eq!(
                entry.model.reasoning_efforts,
                ["off", "low", "medium", "high", "xhigh", "max"]
            );
        }
        for id in ["gpt-6.1-sol", "gpt-6-astra"] {
            let entry = api_key.iter().find(|entry| entry.model.id == id).unwrap();
            assert!(!entry
                .model
                .reasoning_efforts
                .iter()
                .any(|level| level == "off"));
        }
        let anthropic = known_models_with_readiness(&env(&[
            ("OCEAN_PROVIDER", "anthropic"),
            ("ANTHROPIC_API_KEY", "test-key"),
        ]));
        let opus = anthropic
            .iter()
            .find(|entry| entry.model.id == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.model.provider, "anthropic");
        assert_eq!(
            opus.model.reasoning_efforts,
            ["low", "medium", "high", "xhigh", "max"]
        );
        let subscription = known_models_with_readiness(&env(&[]));
        for id in ["gpt-6-sol", "gpt-6-luna"] {
            let entry = subscription
                .iter()
                .find(|entry| entry.model.id == id)
                .unwrap();
            assert_eq!(entry.model.provider, "openai-codex");
            assert!(!entry
                .model
                .reasoning_efforts
                .iter()
                .any(|level| level == "off"));
        }
    }

    #[test]
    fn model_effort_catalog_matches_distinct_production_controls() {
        let catalog = known_models();
        let efforts = |id: &str| {
            catalog
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .reasoning_efforts
                .clone()
        };
        for id in [
            "gpt-6.1-sol",
            "gpt-6-astra",
            "claude-opus-5-5",
            "claude-code-fable-5-1",
        ] {
            assert_eq!(efforts(id), ["low", "medium", "high", "xhigh", "max"]);
        }
        for id in [
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
            "claude-code-fable-5",
        ] {
            assert_eq!(efforts(id), ["off", "minimal", "low", "medium", "high"]);
        }
        assert_eq!(efforts("glm-5.3"), ["low", "high", "max"]);
        assert_eq!(efforts("gpt-5.6-sol"), ["minimal", "low", "medium", "high"]);
        assert_eq!(
            efforts("claude-sonnet-5-5"),
            ["off", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(efforts("gemini-3.8-flash"), ["low", "medium", "high"]);
        assert_eq!(efforts("kimi-k3"), ["max"]);
        assert_eq!(
            efforts("k3"),
            ["off", "minimal", "low", "medium", "high", "max"]
        );
        assert!(model_reasoning_efforts("gemini-2.0-flash", "google").is_empty());
        assert!(!catalog.iter().any(|model| model.id == "gemini-2.0-flash"));
        let retired =
            resolve_model_selection(&env(&[("OCEAN_MODEL", "gemini-2.0-flash")])).unwrap();
        assert_eq!(retired.model, "gemini-2.0-flash");
        assert!(efforts("gpt-4o").is_empty());
        assert!(efforts("MiniMax-M2.7").is_empty());
        for model in catalog {
            let wire = serde_json::to_value(&model).unwrap();
            assert!(wire["reasoning_efforts"].is_array());
        }
        let legacy: KnownModel = serde_json::from_value(serde_json::json!({
            "id": "legacy", "provider": "legacy", "label": "Legacy"
        }))
        .unwrap();
        assert!(legacy.reasoning_efforts.is_empty());
    }

    #[test]
    fn known_models_are_all_routable() {
        // Every model the public picker advertises must actually route through
        // resolve_model_selection (passed as OCEAN_MODEL, the way a client
        // round-trips a picked id), and reach the provider the menu declares.
        // Otherwise GET /v1/models lists a model that fails the moment it's
        // selected.
        for known in known_models() {
            let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", &known.id)]))
                .unwrap_or_else(|e| panic!("known model {:?} is not routable: {e}", known.id));
            assert_eq!(
                selection.provider.as_str(),
                known.provider,
                "known model {:?} routed to provider {} but the menu declares {}",
                known.id,
                selection.provider.as_str(),
                known.provider,
            );
        }
    }

    #[test]
    fn known_models_id_equals_resolved_model() {
        // The ACP invariant (OCEAN-369 Codex follow-up): ocean-acp advertises
        // mode ids from KnownModel.id but sets the *selected* mode from the
        // resolver's current.model. If those diverge for any model, the selected
        // mode id isn't in the advertised list and Zed/ACP pickers break. So
        // every advertised id must satisfy resolve_model_selection(id).model == id.
        // This is exactly what would have caught the lowercase `minimax-m2` id vs
        // the API-cased `MiniMax-M2` the resolver returns.
        for known in known_models() {
            let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", &known.id)]))
                .unwrap_or_else(|e| panic!("known model {:?} is not routable: {e}", known.id));
            assert_eq!(
                selection.model, known.id,
                "known_models() id {:?} != resolve_model_selection's current.model {:?} \
                 — ACP would advertise {:?} but select {:?}, breaking the picker",
                known.id, selection.model, known.id, selection.model,
            );
        }
    }

    #[test]
    fn no_routable_production_model_is_missing_from_known_models() {
        // The inverse guard: enumerate every production (credential-backed)
        // canonical model id resolve_model_selection can route via its bare-alias
        // arms, and assert the public picker lists each one. Keyless `fake*`
        // variants and the `openai-compatible` catch-all are intentionally
        // excluded from the menu and so are not listed here. If a new production
        // arm is added to resolve_model_selection, add it here AND to
        // known_models() — this test is the tripwire that forces that.
        let routable_production_ids = [
            "gpt-6-luna",
            "gpt-6-sol",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "MiniMax-M3",
            "MiniMax-M3.1-Flash-Preview",
            "MiniMax-M2.7-highspeed",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
            "gemini-3.1-pro-preview",
            // `deepseek-chat` / `deepseek-reasoner` are absent for the same reason
            // the retired Claude 4-6/4-7 ids are: DeepSeek retires them 2026-07-24,
            // so they stay ROUTABLE as forward aliases onto v4-flash (pinned
            // sessions survive the cutover) but must not be in the menu.
            "deepseek-v4-flash",
            "deepseek-v4-pro",
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
            // Current Claude generation (2026-07 refresh + Opus 5 release).
            // The retired 4-6/4-7/4-8 ids stay ROUTABLE (legacy arms, pinned
            // sessions) but are deliberately NOT in the menu, so they're
            // absent here too.
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
            "claude-code-fable-5",
            "claude-code-fable-5-1",
            // API-cased ids: `resolve_model_selection` returns these as
            // current.model, and known_models() advertises the same string.
            "MiniMax-M2",
            "MiniMax-M2.7",
            "k3",
            "kimi-k3",
            "kimi-k2.6",
            "kimi-k2",
            "glm-5.3",
            "glm-5.3-flash",
            "glm-5.2",
            "glm-4.7",
            "glm-4.6",
            "glm-4.5",
            "glm-4.5-flash",
        ];
        let listed: std::collections::BTreeSet<String> =
            known_models().into_iter().map(|m| m.id).collect();
        for id in routable_production_ids {
            // Sanity: each really is routable (canonical id round-trips).
            resolve_model_selection(&env(&[("OCEAN_MODEL", id)]))
                .unwrap_or_else(|e| panic!("expected {id:?} to be routable: {e}"));
            assert!(
                listed.contains(id),
                "routable production model {id:?} is missing from known_models()"
            );
        }
        // Every listed id must be one of the enumerated production ids — catches
        // a fake/test variant accidentally leaking into the public menu.
        let production: std::collections::BTreeSet<&str> =
            routable_production_ids.into_iter().collect();
        for id in &listed {
            assert!(
                production.contains(id.as_str()),
                "known_models() lists {id:?}, which is not an enumerated production model \
                 (a fake/test variant must never appear in the public picker)"
            );
        }
    }

    // ---- Fallback / failover (OCEAN-275) ----------------------------------

    /// Failover as it behaves on a fresh process: nothing has rejected us yet.
    /// The tests below this pair assert ordering and readiness, which the
    /// quarantine does not participate in; the quarantine has its own tests.
    fn unquarantined_candidates(env: &ProviderEnv, exclude: &ProviderId) -> Vec<ProviderConfig> {
        fallback_candidates(
            env,
            exclude,
            &ProviderQuarantine::default(),
            std::time::Instant::now(),
        )
    }

    fn unquarantined_fallback(env: &ProviderEnv, exclude: &ProviderId) -> Option<ProviderConfig> {
        resolve_fallback_config(
            env,
            exclude,
            &ProviderQuarantine::default(),
            std::time::Instant::now(),
        )
    }

    #[test]
    fn fallback_picks_a_ready_alternate_when_primary_provider_is_degraded() {
        // Primary = deepseek (its key is intentionally absent → degraded), but a
        // Claude Code OAuth bearer IS present. The default order leads with
        // claude-sonnet-5 (now ClaudeCode), so the first ready alternate must be
        // ClaudeCode.
        let e = env(&[
            ("OCEAN_MODEL", "deepseek-v4-pro"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
        ]);
        let alt = unquarantined_fallback(&e, &ProviderId::DeepSeek)
            .expect("a ready claude-code alternate should be found");
        assert_eq!(alt.selection.provider, ProviderId::ClaudeCode);
        assert!(alt.readiness().ok);
        assert!(alt.credential.is_some());
    }

    #[test]
    fn fallback_is_empty_when_every_alternate_is_degraded() {
        // Only the deepseek key is set, and deepseek is the excluded primary, so
        // no *alternate* provider has a credential → no failover target. This is
        // the "all providers degraded → clear error" precondition the agent layer
        // turns into an explicit error rather than a silent hang.
        let e = env(&[
            ("OCEAN_MODEL", "deepseek-v4-pro"),
            ("OCEAN_DEEPSEEK_API_KEY", "ds-secret"),
        ]);
        assert!(unquarantined_fallback(&e, &ProviderId::DeepSeek).is_none());
        assert!(unquarantined_candidates(&e, &ProviderId::DeepSeek).is_empty());
    }

    #[test]
    fn fallback_never_routes_back_to_the_excluded_primary() {
        // Claude Code bearer present; if the primary is ALSO ClaudeCode, the
        // claude entry must be excluded — failing over to the provider that just
        // failed is pointless. With no other key set, there's no alternate at all.
        let e = env(&[
            ("OCEAN_MODEL", "claude-opus-4-7"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
        ]);
        let alt = unquarantined_fallback(&e, &ProviderId::ClaudeCode);
        assert!(
            alt.is_none(),
            "claude-code is the primary; it must not be its own fallback"
        );
    }

    #[test]
    fn fallback_dedupes_by_provider_and_honors_priority_order() {
        // Both deepseek and Claude Code bearers present. Primary = google
        // (degraded). Default order is claude-code, then codex, then deepseek…
        // → the first ready alternate is ClaudeCode, and the candidate list holds
        // at most one entry per provider.
        let e = env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
            ("OCEAN_DEEPSEEK_API_KEY", "ds-secret"),
        ]);
        let candidates = unquarantined_candidates(&e, &ProviderId::Google);
        assert_eq!(
            candidates.first().map(|c| c.selection.provider.clone()),
            Some(ProviderId::ClaudeCode),
            "highest-priority ready alternate should be first"
        );
        // deepseek is also ready and must appear, exactly once.
        let providers: Vec<_> = candidates.iter().map(|c| &c.selection.provider).collect();
        assert!(providers.contains(&&ProviderId::DeepSeek));
        let deepseek_count = providers
            .iter()
            .filter(|p| ***p == ProviderId::DeepSeek)
            .count();
        assert_eq!(deepseek_count, 1, "no duplicate provider entries");
    }

    #[test]
    fn env_override_reorders_and_restricts_the_fallback_list() {
        // Operator pins the order to deepseek-first. Both deepseek and anthropic
        // are ready; primary = google. The override must put deepseek first even
        // though the default order leads with anthropic.
        let e = env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            (
                "OCEAN_PROVIDER_FALLBACK",
                "deepseek-v4-pro, claude-opus-4-7",
            ),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("OCEAN_DEEPSEEK_API_KEY", "ds-secret"),
        ]);
        let alt = unquarantined_fallback(&e, &ProviderId::Google).unwrap();
        assert_eq!(alt.selection.provider, ProviderId::DeepSeek);
        assert_eq!(alt.selection.model, "deepseek-v4-pro");
    }

    #[test]
    fn blank_env_override_falls_back_to_the_default_order() {
        // An exported-but-empty override must not silently disable failover; it
        // falls back to the default order (claude-code-first here).
        let e = env(&[
            ("OCEAN_MODEL", "deepseek-v4-pro"),
            ("OCEAN_PROVIDER_FALLBACK", "  , ,"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
        ]);
        let alt = unquarantined_fallback(&e, &ProviderId::DeepSeek).unwrap();
        assert_eq!(alt.selection.provider, ProviderId::ClaudeCode);
    }

    #[test]
    fn unknown_fallback_entries_are_skipped_not_fatal() {
        // A typo'd alias in the override is skipped; the next valid+ready entry
        // still wins.
        let e = env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("OCEAN_PROVIDER_FALLBACK", "not-a-model, claude-opus-4-7"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
        ]);
        let alt = unquarantined_fallback(&e, &ProviderId::Google).unwrap();
        assert_eq!(alt.selection.provider, ProviderId::ClaudeCode);
    }

    // ---- Auth-rejection quarantine ---------------------------------------

    /// Env with two ready alternates for a degraded google primary: claude-code
    /// (first in the default order) and deepseek (third).
    fn two_ready_alternates() -> ProviderEnv {
        env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
            ("OCEAN_DEEPSEEK_API_KEY", "ds-secret"),
        ])
    }

    // The whole point: a provider whose credential is PRESENT — so readiness
    // says yes — is still skipped once we have watched it reject that
    // credential. Presence was never validity.
    #[test]
    fn a_provider_that_rejected_our_credential_is_skipped_despite_being_ready() {
        let e = two_ready_alternates();
        let now = std::time::Instant::now();
        let quarantine = ProviderQuarantine::default();

        // Precondition: claude-code is the top candidate and is fully ready.
        let top = resolve_fallback_config(&e, &ProviderId::Google, &quarantine, now).unwrap();
        assert_eq!(top.selection.provider, ProviderId::ClaudeCode);
        assert!(top.readiness().ok, "its credential is present");

        quarantine.note_auth_rejected(&ProviderId::ClaudeCode, now);

        let alt = resolve_fallback_config(&e, &ProviderId::Google, &quarantine, now)
            .expect("the next un-rejected ready provider must still serve");
        assert_eq!(
            alt.selection.provider,
            ProviderId::DeepSeek,
            "failover must step past the provider that rejected us, not onto it"
        );
        let providers: Vec<_> = fallback_candidates(&e, &ProviderId::Google, &quarantine, now)
            .into_iter()
            .map(|c| c.selection.provider)
            .collect();
        assert!(!providers.contains(&ProviderId::ClaudeCode));
    }

    // A provider nobody rejected is untouched — the quarantine suppresses only
    // what it actually observed.
    #[test]
    fn an_unrejected_provider_is_unaffected_by_another_providers_quarantine() {
        let e = two_ready_alternates();
        let now = std::time::Instant::now();
        let quarantine = ProviderQuarantine::default();
        quarantine.note_auth_rejected(&ProviderId::DeepSeek, now);

        let alt = resolve_fallback_config(&e, &ProviderId::Google, &quarantine, now).unwrap();
        assert_eq!(
            alt.selection.provider,
            ProviderId::ClaudeCode,
            "quarantining deepseek must not disturb the claude-code candidate"
        );
    }

    // The TTL boundary, both sides, on an injected clock — no sleeping, no wall
    // clock, no flake.
    #[test]
    fn quarantine_lapses_at_the_ttl_boundary() {
        let ttl = std::time::Duration::from_secs(60);
        let quarantine = ProviderQuarantine::new(ttl);
        let t0 = std::time::Instant::now();
        quarantine.note_auth_rejected(&ProviderId::ClaudeCode, t0);

        assert!(quarantine.is_quarantined(&ProviderId::ClaudeCode, t0));
        assert!(
            quarantine.is_quarantined(
                &ProviderId::ClaudeCode,
                t0 + ttl - std::time::Duration::from_millis(1)
            ),
            "still suppressed one millisecond before the TTL"
        );
        assert!(
            !quarantine.is_quarantined(&ProviderId::ClaudeCode, t0 + ttl),
            "exactly at the TTL the provider is eligible again"
        );

        // And the candidate list follows the same boundary.
        let e = two_ready_alternates();
        assert_eq!(
            resolve_fallback_config(&e, &ProviderId::Google, &quarantine, t0)
                .map(|c| c.selection.provider),
            Some(ProviderId::DeepSeek)
        );
        assert_eq!(
            resolve_fallback_config(&e, &ProviderId::Google, &quarantine, t0 + ttl)
                .map(|c| c.selection.provider),
            Some(ProviderId::ClaudeCode),
            "a lapsed quarantine restores the provider's priority"
        );
    }

    // Re-proving is free the other way too: a later successful call clears the
    // entry without waiting out the TTL.
    #[test]
    fn a_successful_call_clears_the_quarantine() {
        let quarantine = ProviderQuarantine::default();
        let now = std::time::Instant::now();
        quarantine.note_auth_rejected(&ProviderId::ClaudeCode, now);
        assert!(quarantine.is_quarantined(&ProviderId::ClaudeCode, now));
        quarantine.clear(&ProviderId::ClaudeCode);
        assert!(!quarantine.is_quarantined(&ProviderId::ClaudeCode, now));
    }

    // Quarantining the only ready alternate empties the candidate list. That is
    // correct and deliberate: the agent layer turns an empty list into the
    // explicit "all providers degraded" error, which is a far more honest signal
    // than routing the turn into a key we know is being rejected.
    #[test]
    fn quarantining_the_last_ready_alternate_empties_the_candidate_list() {
        let e = env(&[
            ("OCEAN_MODEL", "gemini-2.0-flash"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "cc-bearer"),
        ]);
        let now = std::time::Instant::now();
        let quarantine = ProviderQuarantine::default();
        quarantine.note_auth_rejected(&ProviderId::ClaudeCode, now);

        assert!(fallback_candidates(&e, &ProviderId::Google, &quarantine, now).is_empty());
        assert!(resolve_fallback_config(&e, &ProviderId::Google, &quarantine, now).is_none());
    }

    // ---- GLM provider (Zhipu AI) -----------------------------------------

    #[test]
    fn glm_routes_and_resolves_zhipuai_credential() {
        // GLM routes through a new OpenAI-compatible provider and resolves a
        // credential from any of the Zhipu/GLM env names (ZHIPUAI_API_KEY here).
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "glm-4.6"),
            ("ZHIPUAI_API_KEY", "glm-secret"),
        ]))
        .unwrap();
        assert_eq!(config.selection.provider, ProviderId::Glm);
        assert_eq!(config.selection.model, "glm-4.6");
        assert_eq!(config.selection.base_url, GLM_BASE_URL);
        assert_eq!(config.selection.context_window, 200_000);
        assert_eq!(config.selection.max_output_tokens, 8_192);
        let credential = config
            .credential
            .as_ref()
            .expect("ZHIPUAI_API_KEY should resolve a GLM credential");
        assert_eq!(credential.secret.expose(), "glm-secret");
        assert_eq!(credential.kind, CredentialKind::ApiKey);
        assert!(config.readiness().ok);
    }

    #[test]
    fn glm_45_flash_routes_to_glm_provider() {
        let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", "glm-4.5-flash")])).unwrap();
        assert_eq!(selection.provider, ProviderId::Glm);
        assert_eq!(selection.model, "glm-4.5-flash");
        assert_eq!(selection.base_url, GLM_BASE_URL);
    }

    #[test]
    fn glm_default_base_is_the_zai_coding_plan() {
        // The default GLM base targets the Z.AI coding plan (OpenAI-compatible
        // chat-completions), not the legacy bigmodel open platform. Asserted
        // literally so a future const edit can't silently drift the default,
        // and a blank OCEAN_GLM_BASE_URL is treated as unset (can't yield an
        // empty base).
        assert_eq!(GLM_BASE_URL, "https://api.z.ai/api/coding/paas/v4");
        let selection = resolve_model_selection(&env(&[("OCEAN_MODEL", "glm-4.6")])).unwrap();
        assert_eq!(selection.provider, ProviderId::Glm);
        assert_eq!(selection.base_url, "https://api.z.ai/api/coding/paas/v4");
        let blank = resolve_model_selection(&env(&[
            ("OCEAN_MODEL", "glm-4.6"),
            ("OCEAN_GLM_BASE_URL", "   "),
        ]))
        .unwrap();
        assert_eq!(
            blank.base_url, "https://api.z.ai/api/coding/paas/v4",
            "a blank override must fall back to the default base"
        );
    }

    #[test]
    fn ocean_glm_base_url_override_wins_on_every_glm_route() {
        // A non-empty override must win on both the known-id path
        // (resolve_model_selection) and the explicit-provider path
        // (model_for_explicit_provider via OCEAN_PROVIDER), mirroring how
        // OCEAN_OPENAI_BASE_URL threads through resolution.
        const ZHIPU_CODING: &str = "https://open.bigmodel.cn/api/coding/paas/v4";
        let known = resolve_model_selection(&env(&[
            ("OCEAN_MODEL", "glm-4.5"),
            ("OCEAN_GLM_BASE_URL", ZHIPU_CODING),
        ]))
        .unwrap();
        assert_eq!(known.base_url, ZHIPU_CODING);
        let explicit = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "glm"),
            ("OCEAN_MODEL", "glm-4.5"),
            ("OCEAN_GLM_BASE_URL", ZHIPU_CODING),
        ]))
        .unwrap();
        assert_eq!(explicit.provider, ProviderId::Glm);
        assert_eq!(explicit.base_url, ZHIPU_CODING);
        // The zhipu/zhipuai synonyms hit the same explicit arm and the same
        // override.
        let synonym = resolve_model_selection(&env(&[
            ("OCEAN_PROVIDER", "zhipuai"),
            ("OCEAN_MODEL", "glm-4.5"),
            ("OCEAN_GLM_BASE_URL", ZHIPU_CODING),
        ]))
        .unwrap();
        assert_eq!(synonym.base_url, ZHIPU_CODING);
    }

    #[test]
    fn zai_api_key_resolves_a_ready_glm_credential() {
        // ZAI_API_KEY is promoted above ZHIPUAI_API_KEY (the default base is
        // now z.ai), so it alone must authenticate a ready GLM config.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "glm-4.6"),
            ("ZAI_API_KEY", "zai-secret"),
        ]))
        .unwrap();
        let credential = config
            .credential
            .as_ref()
            .expect("ZAI_API_KEY should resolve a GLM credential");
        assert_eq!(credential.secret.expose(), "zai-secret");
        assert_eq!(credential.kind, CredentialKind::ApiKey);
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "ZAI_API_KEY".into()
            }
        );
        assert!(config.readiness().ok);
    }

    #[test]
    fn current_glm_models_route_and_round_trip_through_known_models() {
        // New GLM ids route to ProviderId::Glm with the coding-plan base and
        // the published context limits and conservative 8k reply budget, their hyphen aliases normalize to the same
        // canonical id, and they survive the known_models round-trip.
        for (id, hyphen) in [
            ("glm-4.7", "glm-4-7"),
            ("glm-5.2", "glm-5-2"),
            ("glm-5.3", "glm-5-3"),
            ("glm-5.3-flash", "glm-5-3-flash"),
        ] {
            let sel = resolve_model_selection(&env(&[("OCEAN_MODEL", id)])).unwrap();
            assert_eq!(sel.provider, ProviderId::Glm);
            assert_eq!(sel.model, id);
            assert_eq!(sel.base_url, GLM_BASE_URL);
            assert_eq!(
                sel.context_window,
                if id.starts_with("glm-5.3") {
                    1_000_000
                } else {
                    200_000
                }
            );
            assert_eq!(
                sel.max_output_tokens,
                if id.starts_with("glm-5.3") {
                    128_000
                } else {
                    8_192
                }
            );
            let hyphenated = resolve_model_selection(&env(&[("OCEAN_MODEL", hyphen)])).unwrap();
            assert_eq!(hyphenated.model, id);
            assert_eq!(hyphenated.provider, ProviderId::Glm);
        }
        let listed: std::collections::BTreeSet<String> =
            known_models().into_iter().map(|m| m.id).collect();
        assert!(listed.contains("glm-4.7"), "glm-4.7 must be in the picker");
        assert!(listed.contains("glm-5.2"), "glm-5.2 must be in the picker");
        assert!(listed.contains("glm-5.3"), "glm-5.3 must be in the picker");
        assert!(
            listed.contains("glm-5.3-flash"),
            "glm-5.3-flash must be in the picker"
        );
    }

    #[test]
    fn glm_env_order_picks_glm_api_key_over_zai_api_key() {
        // credential_env_names order is OCEAN_GLM_API_KEY, GLM_API_KEY,
        // ZAI_API_KEY, ZHIPUAI_API_KEY, BIGMODEL_API_KEY. When both GLM_API_KEY
        // and ZAI_API_KEY are set, the earlier name wins and is reported as the
        // credential source.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "glm-4.6"),
            ("GLM_API_KEY", "glm-first"),
            ("ZAI_API_KEY", "zai-second"),
        ]))
        .unwrap();
        let credential = config
            .credential
            .as_ref()
            .expect("credential should resolve");
        assert_eq!(credential.secret.expose(), "glm-first");
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "GLM_API_KEY".into()
            }
        );
    }

    // ---- Claude Code provider (Anthropic Messages + OAuth bearer) --------

    #[test]
    fn claude_code_alias_routes_with_oauth_and_is_listed() {
        let dir =
            std::env::temp_dir().join(format!("ocean-claude-code-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        fs::write(
            &path,
            r#"{"claude-code":{"type":"oauth","access":"cc-bearer-token","refresh":"rt_cc","expires":9999999999999}}"#,
        )
        .unwrap();

        let config = resolve_provider_config(&ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "claude-code-sonnet-5".into())]),
            auth_file: Some(path.clone()),
            codex_auth_file: None,
        })
        .unwrap();
        assert_eq!(config.selection.provider, ProviderId::ClaudeCode);
        // selection.model preserves the public alias id; ocean-agent maps it to
        // the real Anthropic API model id.
        assert_eq!(config.selection.model, "claude-code-sonnet-5");
        assert_eq!(config.selection.base_url, ANTHROPIC_BASE_URL);
        let credential = config
            .credential
            .as_ref()
            .expect("claude-code oauth block should resolve");
        assert_eq!(credential.secret.expose(), "cc-bearer-token");
        assert_eq!(credential.kind, CredentialKind::OAuthBearer);
        assert!(config.readiness().ok);

        // The public Claude aliases are advertised in the model picker. The plain
        // ids (claude-sonnet-5 etc.) are the menu entries now; claude-code-* are
        // legacy aliases kept routable but off the menu (except fable).
        let listed: std::collections::BTreeSet<String> =
            known_models().into_iter().map(|m| m.id).collect();
        assert!(listed.contains("claude-sonnet-5"));
        assert!(listed.contains("claude-opus-5"));
        assert!(listed.contains("claude-haiku-4-5"));
        assert!(listed.contains("claude-code-fable-5"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_code_accepts_anthropic_oauth_block_synonym() {
        let dir =
            std::env::temp_dir().join(format!("ocean-claude-code-syn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        fs::write(
            &path,
            r#"{"anthropic-oauth":{"type":"oauth","access":"syn-bearer","refresh":"rt","expires":9999999999999}}"#,
        )
        .unwrap();

        let config = resolve_provider_config(&ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "claude-code-opus-4-7".into())]),
            auth_file: Some(path.clone()),
            codex_auth_file: None,
        })
        .unwrap();
        assert_eq!(config.selection.provider, ProviderId::ClaudeCode);
        let credential = config
            .credential
            .as_ref()
            .expect("anthropic-oauth synonym should resolve");
        assert_eq!(credential.secret.expose(), "syn-bearer");
        assert_eq!(credential.kind, CredentialKind::OAuthBearer);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_code_env_bearer_token_is_used() {
        // With no auth file, an env bearer token authenticates Claude Code.
        let config = resolve_provider_config(&env(&[
            ("OCEAN_MODEL", "claude-code-sonnet-4-6"),
            ("CLAUDE_CODE_ACCESS_TOKEN", "env-bearer"),
        ]))
        .unwrap();
        let credential = config
            .credential
            .as_ref()
            .expect("env bearer token should resolve");
        assert_eq!(credential.secret.expose(), "env-bearer");
        assert_eq!(credential.kind, CredentialKind::OAuthBearer);
        assert_eq!(
            credential.source,
            CredentialSource::Env {
                name: "CLAUDE_CODE_ACCESS_TOKEN".into()
            }
        );
    }

    // ---- Codex OAuth fallback to Codex CLI auth JSON ---------------------

    #[test]
    fn expired_codex_oauth_ignored_codex_cli_fallback_supplies_token_and_account_id() {
        let dir = std::env::temp_dir().join(format!("ocean-codex-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Ocean auth file carries an EXPIRED openai-codex OAuth block, so it must
        // be ignored in favor of the Codex CLI fallback below.
        let ocean_path = dir.join("auth.json");
        fs::write(
            &ocean_path,
            r#"{"openai-codex":{"type":"oauth","access":"ocean-bearer-expired","refresh":"rt","expires":1,"accountId":"ocean-acct-should-not-win"}}"#,
        )
        .unwrap();

        // Codex CLI auth JSON (the shape the Codex CLI writes), pointed at by
        // OCEAN_CODEX_AUTH_FILE (modeled here via ProviderEnv.codex_auth_file).
        let cli_path = dir.join("codex-auth.json");
        fs::write(
            &cli_path,
            r#"{"tokens":{"access_token":"cli-token","account_id":"cli-acct-456"}}"#,
        )
        .unwrap();

        let config = resolve_provider_config(&ProviderEnv {
            vars: BTreeMap::from([("OCEAN_MODEL".into(), "gpt-5.4".into())]),
            auth_file: Some(ocean_path.clone()),
            codex_auth_file: Some(cli_path.clone()),
        })
        .unwrap();
        assert_eq!(config.selection.provider, ProviderId::OpenAiCodex);
        let credential = config
            .credential
            .as_ref()
            .expect("codex cli fallback should resolve a credential");
        assert_eq!(credential.secret.expose(), "cli-token");
        assert_eq!(credential.kind, CredentialKind::OAuthBearer);
        assert_eq!(
            credential.source,
            CredentialSource::CodexCliAuthFile {
                path: cli_path.display().to_string()
            }
        );
        // account id must come from the SAME source as the token (CLI fallback).
        assert_eq!(config.account_id.as_deref(), Some("cli-acct-456"));

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod auth_lock_tests {
    use super::lock_auth_file;

    /// The flock half is what serializes a TUI login against the daemon: a
    /// second, independent open of the lock file cannot take it while held.
    #[test]
    fn the_file_half_excludes_another_opener_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        let guard = lock_auth_file(&auth);
        let other = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(".auth.json.lock"))
            .unwrap();
        assert!(fs2::FileExt::try_lock_exclusive(&other).is_err());
        drop(guard);
        assert!(fs2::FileExt::try_lock_exclusive(&other).is_ok());
    }
}

#[cfg(test)]
mod model_refresh_tests {
    use super::*;

    #[test]
    fn current_models_keep_auth_routes_and_served_capacities() {
        for (model, provider, context) in [
            ("gpt-6.1-sol", "openai", 1_050_000),
            ("gpt-6-luna", "openai-codex", 272_000),
            ("claude-sonnet-5-5", "anthropic", 1_000_000),
            ("claude-opus-5-5", "claude-code", 1_000_000),
            ("MiniMax-M3", "minimax", 1_000_000),
            ("MiniMax-M3.1-Flash-Preview", "minimax", 1_000_000),
            ("gemini-3.8-flash", "google", 1_048_576),
            ("glm-5.3", "glm", 1_000_000),
        ] {
            let env = ProviderEnv {
                vars: BTreeMap::from([
                    ("OCEAN_MODEL".into(), model.into()),
                    ("OCEAN_PROVIDER".into(), provider.into()),
                ]),
                ..Default::default()
            };
            let selection = resolve_model_selection(&env).unwrap();
            assert_eq!(selection.model, model);
            assert_eq!(selection.provider.as_str(), provider);
            assert_eq!(selection.context_window, context);
        }
    }

    #[test]
    fn retired_codex_menu_ids_and_fallbacks_stay_routable_for_pinned_sessions() {
        let menu = known_models();
        for id in ["gpt-5.4", "gpt-5.4-mini", "gpt-5.3-codex-spark"] {
            assert!(!menu.iter().any(|model| model.id == id));
            assert!(!DEFAULT_FALLBACK_ORDER.contains(&id));
            let env = ProviderEnv {
                vars: BTreeMap::from([("OCEAN_MODEL".into(), id.into())]),
                ..Default::default()
            };
            assert_eq!(resolve_model_selection(&env).unwrap().model, id);
        }
        for id in [
            "claude-sonnet-5-5",
            "gpt-6.1-sol",
            "gemini-3.8-flash",
            "kimi-k3",
            "minimax-m3",
        ] {
            assert!(DEFAULT_FALLBACK_ORDER.contains(&id));
        }
    }
    #[test]
    fn convenience_aliases_follow_current_models_without_retargeting_versioned_pins() {
        for (alias, current, pin, previous) in [
            ("opus", "claude-opus-5-5", "claude-opus-5", "claude-opus-5"),
            (
                "sonnet",
                "claude-sonnet-5-5",
                "claude-sonnet-5",
                "claude-sonnet-5",
            ),
            (
                "fable",
                "claude-code-fable-5-1",
                "claude-fable-5",
                "claude-code-fable-5",
            ),
            (
                "gemini",
                "gemini-3.8-flash",
                "gemini-2.0-flash",
                "gemini-2.0-flash",
            ),
            ("minimax", "MiniMax-M3", "MiniMax-M2", "MiniMax-M2"),
            ("kimi", "kimi-k3", "kimi-k2.6", "kimi-k2.6"),
            ("glm", "glm-5.3", "glm-4.6", "glm-4.6"),
        ] {
            for (input, expected) in [(alias, current), (pin, previous)] {
                let env = ProviderEnv {
                    vars: BTreeMap::from([("OCEAN_MODEL".into(), input.into())]),
                    ..Default::default()
                };
                assert_eq!(resolve_model_selection(&env).unwrap().model, expected);
            }
        }
    }
    #[test]
    fn glm53_reserves_published_output_on_both_resolver_paths() {
        for id in ["glm-5.3", "glm-5.3-flash"] {
            for explicit_provider in [false, true] {
                let mut vars = BTreeMap::from([("OCEAN_MODEL".into(), id.into())]);
                if explicit_provider {
                    vars.insert("OCEAN_PROVIDER".into(), "glm".into());
                }
                let selection = resolve_model_selection(&ProviderEnv {
                    vars,
                    ..Default::default()
                })
                .unwrap();
                assert_eq!(selection.context_window, 1_000_000);
                assert_eq!(selection.max_output_tokens, 128_000);
            }
        }
    }
}
