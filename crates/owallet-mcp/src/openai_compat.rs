//! OpenAI-compatible chat completions bridge.
//!
//! The localhost surface a client like OpenCode configures as a custom
//! "provider" (fathom-x/overpay#381): `GET /v1/models` and
//! `POST /v1/chat/completions`, both matching OpenAI's own wire shapes
//! closely enough that an unmodified OpenAI-compatible client works
//! against it. Every request is served by turning it into a paid Overpay
//! order — no Claude/OpenAI/etc API key needed, the wallet's own stored
//! Overpay auth pays instead (merchant credits; see [`place_and_pay`]).
//!
//! Hardcoded to the "AI Inference" listing (`ai_inference`
//! bot, seller slug `ai-inference`) per the issue — the model catalog
//! IS that listing's `buyer_note_schema.properties.model.enum`, read live
//! rather than duplicated here, so the two can't drift (see
//! `Bots::AiInference::AiInferenceListing::MODEL_OPTIONS`
//! in the Rails/Ruby source for the list itself). One extra model id is
//! always accepted on top of that live list — see [`DEFAULT_MODEL`].
//!
//! **Agentic tool-calling, run entirely server-side.** Every request
//! advertises a small tool set to the model: `run_python`, backed by the
//! "Run Python Code" listing (`code_executor` bot, seller slug `exec`),
//! plus the wallet tools (see below). When the model calls `run_python`,
//! this module executes it by placing and paying for a *second, real*
//! Overpay order, feeds stdout/stderr back to the model, and loops until a
//! turn produces no more tool calls. The HTTP caller never sees a
//! `tool_call` — just a normal chat completion that happens to have run
//! code along the way. Each iteration is a real, separately-paid order
//! (see [`MAX_TOOL_ITERATIONS`]); caller-supplied `tools` are not accepted
//! — this endpoint owns tool selection, since it is the one actually
//! executing them.
//!
//! **Wallet tools, privacy-projected.** The model can also read balances
//! (`get_balances`), browse the marketplace (`browse_marketplace` /
//! `get_listing`), browse recent orders (`list_orders`), confirm payments
//! (`get_order_status`), and — only when the provider key carries the
//! `spend` scope — run the full purchase loop order-scoped:
//! `create_order` (unpaid), `buy_credits` (top up a seller's merchant
//! credits), and `pay_order` (settle a pending order with those credits). These are
//! backed by the MCP tool handlers in [`crate::tools`], but their results
//! pass through **allowlist projections** ([`project_balances`] & co.)
//! before becoming tool messages: everything the model sees is appended to
//! `messages` and shipped inside the next turn's `buyer_note` to the
//! AI Inference seller — a third party — so no on-chain data (txids,
//! tx hashes, addresses) may ever appear in a wallet tool result, in
//! either direction. Order ids, amounts, statuses, and spending limits
//! only. Raw-address sends (`send_usdc` / `send_zcash`) are deliberately
//! not offered here at all — they stay on the MCP/dashboard surfaces.
//! Spending is additionally bounded per request by [`SpendLedger`]
//! (default [`DEFAULT_SPEND_CAP_USD`], override via
//! [`SPEND_CAP_ENV`]) — [`MAX_TOOL_ITERATIONS`] bounds turns, but only a
//! dollar ceiling bounds what a turn can move — and, when the key carries
//! one, by the key's **persistent daily budget**
//! (`provider_keys.daily_budget_usd_cents`, a per-day allowance that
//! resets at midnight in the wallet's configured IANA timezone — UTC by
//! default): `buy_credits` reserves against it atomically in SQLite (so
//! parallel requests can't double-spend it, and the day rolls over inside
//! the same guarded UPDATE — no sweeper job) and
//! `pay_order` records redemptions after the fact; an exhausted budget
//! refuses further spending until midnight or until the wallet owner
//! raises it from the dashboard.
//!
//! Requests require a wallet-scoped provider API key issued by the dashboard.
//! It binds spending to that wallet; [`McpState::resolve_owned_auth`] then
//! authenticates it to Overpay for every order. The key's scopes gate the
//! spending tools: keys are chat-only unless minted with `spend`.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::extract::{Json, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

use tokio::sync::OnceCell;

use crate::progress::ProgressSink;
use crate::state::{McpState, OwnedAuth, ResolveAuthError};
use futures_util::StreamExt;
use overpay_sdk::flows::{
    discover_provider_tools_where, find_listing_id, OrderWaiter, PayError, WaitState,
};
use overpay_sdk::models::Cents;
use overpay_sdk::CreateOrder;
use owallet_overpay::OverpayError;

/// The AI Inference listing's seller and title — how `/v1` (and
/// `owallet install`) find it in the catalog. They mirror the bot's
/// `preferred_slug` in `bots/bot_manager/lib/bots/ai_inference/bot.rb` and
/// the `sells` title in its `listings/ai_inference_listing.rb`; change them
/// together.
pub const INFERENCE_SELLER_SLUG: &str = "ai-inference";
pub const INFERENCE_LISTING_TITLE: &str = "AI Inference";
const PYTHON_SELLER_SLUG: &str = "exec";
const PYTHON_LISTING_TITLE: &str = "Run Python Code";
pub(crate) const RUN_PYTHON_TOOL_NAME: &str = "run_python";

// Model-facing wallet tool names. `buy_credits` (not the MCP tool's `buy`)
// because to the model it buys *merchant credits*, not products — the name
// should say what it does without the MCP catalog description around it.
const GET_BALANCES_TOOL: &str = "get_balances";
const BROWSE_MARKETPLACE_TOOL: &str = "browse_marketplace";
const GET_LISTING_TOOL: &str = "get_listing";
const LIST_ORDERS_TOOL: &str = "list_orders";
const GET_ORDER_STATUS_TOOL: &str = "get_order_status";
const CREATE_ORDER_TOOL: &str = "create_order";
const PAY_ORDER_TOOL: &str = "pay_order";
const BUY_CREDITS_TOOL: &str = "buy_credits";

/// Default per-request ceiling, in USD, on what the wallet spending tools
/// may move (cumulative across every tool call in one chat completion).
/// [`MAX_TOOL_ITERATIONS`] bounds how many turns a request gets; this
/// bounds the dollars a prompt-injected or confused model can spend within
/// them. Chat's own internal orders (the inference turn, `run_python`)
/// are not counted *here* — per request they're bounded by the iteration
/// cap — but they do count against the key's **daily budget**, which
/// bounds everything the key costs per day.
const DEFAULT_SPEND_CAP_USD: f64 = 20.0;
/// Environment variable overriding [`DEFAULT_SPEND_CAP_USD`].
const SPEND_CAP_ENV: &str = "OWALLET_V1_SPEND_CAP_USD";
/// Set to `1` to send a `session_id` in inference buyer notes. Off by
/// default: before fathom-x/overpay#445 is deployed, the AI Inference listing
/// fails any order whose buyer note carries an unknown key. Turn it on per
/// environment once Overpay confirms that deploy.
const SESSION_ID_ENV: &str = "OWALLET_V1_SESSION_ID";
/// Header a client may send its conversation key in (after the body's
/// `session_id`, before `prompt_cache_key` — OpenRouter's own precedence).
const SESSION_ID_HEADER: &str = "x-session-id";
/// Header naming the session a request's orders are filed under, when that
/// differs from its conversation key (a subagent's turns belong to the
/// conversation that spawned it). Defaults to the conversation key.
const ORDER_SESSION_HEADER: &str = "x-order-session-id";
/// Request header a client (norm's per-conversation `/budget`) sends to
/// *lower* this request's spending allowance: the wallet spending tools may
/// move at most this many USD, no single order (chat turn included) may
/// authorize more, and a value of 0 or less refuses the request before any
/// order is placed. It can never raise the cap — the wallet's own setting
/// and the key's daily budget still apply on top.
pub const SPEND_LIMIT_HEADER: &str = "x-owallet-spend-limit-usd";
/// Request header carrying the buyer's per-message limit (norm's `/budget`
/// → "Per-message limit"): the most any single order this request places —
/// each inference turn, each tool purchase — may authorize or cost, in
/// USD. A turn that can't be sent within it is refused before any order,
/// with what it would need. Combined with [`SPEND_LIMIT_HEADER`] (the lower
/// of the two applies).
pub const REQUEST_MAX_HEADER: &str = "x-owallet-request-max-usd";
/// Request header asking for a **plain completion**: `x-owallet-tools:
/// none` runs a request that brings no tools of its own as one passthrough
/// turn with no tools at all, instead of the server-side loop and its
/// roster (wallet tools, `run_python`, listing tools). For a client's
/// housekeeping calls — titles, summaries, compaction — which need neither
/// the tool definitions' tokens nor a model that might buy something. Any
/// other value is a 400.
pub const TOOLS_HEADER: &str = "x-owallet-tools";

/// A model id that always works, without needing a live catalog fetch to
/// validate it: `validate_request` accepts it unconditionally and
/// `GET /v1/models` always lists it, first. No OpenRouter model id ever
/// takes this shape (every real one is `vendor/model-name`), so it can't
/// collide. It's forwarded to the listing's `buyer_note.model` as-is —
/// `AiInferenceListing#coerce_model` already treats any string
/// outside its own `MODEL_OPTIONS` (this one included) as "use my own
/// default", the same as an unlisted or stale model id would be, and
/// resolves it to a real, concrete model id before it ever reaches
/// OpenRouter's API (which requires one). This is what lets
/// `owallet install --opencode-*` write a working provider entry even when
/// it couldn't reach a live server to fetch the real curated list — see
/// `commands::install::build_provider_entries` in the `owallet` crate.
pub const DEFAULT_MODEL: &str = "default";

/// Hard cap on inference turns per chat completion request. Was 4 when
/// the only tool was `run_python` and every iteration implied a second
/// paid order; most iterations are now cheap read-only wallet/marketplace
/// calls, and the full purchase loop (browse → get_listing → create_order
/// → pay_order → confirm) legitimately needs five or more. Each turn still
/// redeems credits for the chat order itself, so this remains a real bound
/// on the endpoint's own operating spend — the dollars the wallet tools
/// can *move* are bounded separately by [`SpendLedger`]. Reaching the cap
/// no longer fails the request outright: by then real orders may have been
/// created and paid, so one final turn runs with `tool_choice: "none"`,
/// forcing the model to report what it actually did.
const MAX_TOOL_ITERATIONS: u32 = 10;

/// How long a single order (an inference turn, or a run_python execution)
/// waits to finish before giving up. OpenAI's own API has no
/// server-advertised timeout (that's a client-side concern), but
/// *something* has to bound how long we hold the HTTP connection open for
/// a stuck order.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Poll cadence: the marketplace's own broadcast fan-out (Solid Cable)
/// polls at roughly the same granularity today.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(400);

/// `OWALLET_V1_POLL_MS` overrides [`POLL_INTERVAL`] (clamped to 100 ms..10 s)
/// — for diagnosing, or easing off a marketplace under load.
const POLL_ENV: &str = "OWALLET_V1_POLL_MS";

/// How often an order in flight is polled: [`POLL_INTERVAL`] unless
/// `OWALLET_V1_POLL_MS` says otherwise. A streamed reply reaches the client
/// one poll at a time, so this is the cadence the user sees text arrive at.
pub(crate) fn poll_interval() -> Duration {
    std::env::var(POLL_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(100, 10_000)))
        .unwrap_or(POLL_INTERVAL)
}

/// Resolved listing ids, process-wide. Each id is derived from its bot's
/// private key (`Overpay::Uuid.derive_listing_id`) and so differs per
/// environment — neither can be a literal constant — but it never changes
/// for a given Overpay instance during a process's lifetime, so a plain
/// cache (no invalidation) is enough.
static INFERENCE_LISTING_ID: OnceCell<String> = OnceCell::const_new();
static PYTHON_LISTING_ID: OnceCell<String> = OnceCell::const_new();

/// Axum state: the wallet's shared `McpState` plus this endpoint's own
/// request-timeout/poll-cadence config. Kept separate from `McpState`
/// itself (rather than adding fields there) since these constants are
/// specific to serving synchronous HTTP requests and don't belong on the
/// struct MCP tool calls share.
#[derive(Clone)]
struct Ctx {
    mcp: McpState,
    timeout: Duration,
    poll: Duration,
    /// Whether the authenticated provider key carries the `spend` scope.
    /// `false` at construction; set per request from the key's stored
    /// scopes in [`chat_completions`].
    can_spend: bool,
    /// The authenticated key's row id — the handle the daily budget is
    /// accounted against. Every order the endpoint pays on the key's
    /// behalf (chat turns, `run_python`, and the wallet spending tools)
    /// records here. `None` at construction; set per request.
    key_id: Option<String>,
    /// Fallback per-request USD ceiling for the wallet spending tools —
    /// see [`SpendLedger`]. Construction-time (env override or default);
    /// a wallet-level dashboard setting takes precedence per request via
    /// [`effective_spend_cap`].
    spend_cap_usd: f64,
    /// Whether inference buyer notes carry a `session_id` ([`SESSION_ID_ENV`]).
    send_session_id: bool,
    /// This request's opaque OpenRouter `session_id`, when one applies.
    /// Set per request; `None` at construction.
    session_id: Option<String>,
    /// This request's client-supplied limit ([`SPEND_LIMIT_HEADER`]), if any.
    /// Set per request; `None` at construction.
    request_spend_limit_usd: Option<f64>,
    /// This request's per-message limit ([`REQUEST_MAX_HEADER`]), if any.
    request_max_usd: Option<f64>,
    /// Per-router cache of `provider_tool`-marked listings. On `Ctx`
    /// rather than a process-global so each serve env (and each test
    /// router) resolves its own marketplace's tools.
    listing_tools: Arc<OnceCell<Vec<ListingTool>>>,
}

pub fn router(state: McpState) -> Router {
    router_with_timing(state, REQUEST_TIMEOUT, poll_interval())
}

/// Same as [`router`], but with the request timeout / poll cadence
/// overridable — lets tests exercise the timeout path without waiting on
/// the real 120s production ceiling. Not part of the wire protocol: real
/// OpenAI-compatible clients have no way to ask for a different value
/// (that's client-side in the real API too), so this is a construction-time
/// knob only.
fn router_with_timing(state: McpState, timeout: Duration, poll: Duration) -> Router {
    let cap = std::env::var(SPEND_CAP_ENV)
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(DEFAULT_SPEND_CAP_USD);
    router_with_config(state, timeout, poll, cap)
}

/// Innermost constructor: also fixes the spend cap, bypassing the env
/// read — tests use this so a parallel test can't race another's
/// process-global environment.
fn router_with_config(state: McpState, timeout: Duration, poll: Duration, cap: f64) -> Router {
    let send_session_id = std::env::var(SESSION_ID_ENV).is_ok_and(|v| v.trim() == "1");
    router_with_flags(state, timeout, poll, cap, send_session_id)
}

/// [`router_with_config`] with the `session_id` flag passed in rather than
/// read from the environment — tests set it without racing each other.
fn router_with_flags(
    state: McpState,
    timeout: Duration,
    poll: Duration,
    cap: f64,
    send_session_id: bool,
) -> Router {
    let ctx = Ctx {
        mcp: state,
        timeout,
        poll,
        can_spend: false,
        key_id: None,
        spend_cap_usd: cap,
        send_session_id,
        session_id: None,
        request_spend_limit_usd: None,
        request_max_usd: None,
        listing_tools: Arc::new(OnceCell::new()),
    };
    Router::new()
        .route("/models", get(list_models))
        .route("/status", get(wallet_status))
        .route("/chat/completions", post(chat_completions))
        .with_state(ctx)
}

/// `GET /v1/status` — chain-free wallet status for norm's TUI sidebar
/// (fathom-x/norm#9): balances, merchant credits, and the calling key's
/// daily budget, stamped `as_of` in the wallet's timezone. Same
/// provider-key auth and the same allowlist projection as the
/// `get_balances` wallet tool, minus the per-request spend allowance —
/// that ledger only exists inside a chat request. Poll-friendly but not
/// free: the underlying account read hits the EVM RPC and Overpay live,
/// so callers should poll on the order of a minute, not a second.
async fn wallet_status(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
) -> Result<Json<Value>, OpenAiError> {
    let (state, can_spend, key_id) = authenticate_provider_key(&ctx.mcp, &headers)?;
    let out = crate::tools::dispatch(&state, "get_account_info", json!({}), None)
        .await
        .map_err(|e| OpenAiError::internal(format!("get_account_info: {e}")))?;
    let mut map = crate::projection::balances_map(&out.data);
    // Whether this wallet is linked to an Overpay account: the underlying
    // account read yields `account` when the live fetch succeeded and
    // `account_hint` (run `owallet authorize`, sign up, ...) when it
    // didn't. norm's sidebar turns `false` into its "log in to Overpay to
    // get started" line.
    map.insert(
        "overpay_connected".into(),
        Value::Bool(out.data.get("account").is_some()),
    );
    if let Some(key) = read_key(&state, key_id.as_deref()) {
        map.insert("key_budget".into(), key_budget_json(&key));
    }
    // Whether the calling key carries the `spend` scope — lets a client
    // (norm) notice it is still holding a chat-only key and replace it.
    map.insert("key_can_spend".into(), Value::Bool(can_spend));
    // The marketplace this wallet is pointed at (env-resolved, so norm's
    // sidebar links the right Overpay per staging/prod build without its
    // own copy of the URL table).
    map.insert(
        "overpay_url".into(),
        Value::String(
            state
                .overpay
                .base_url()
                .as_str()
                .trim_end_matches('/')
                .to_string(),
        ),
    );
    Ok(Json(stamp_as_of(&state, Value::Object(map))))
}

// ---------------------------------------------------------------------------
// Errors — OpenAI's `{error: {message, type, param, code}}` envelope, so an
// unmodified OpenAI-compatible client's error handling still works.
// ---------------------------------------------------------------------------

pub(crate) enum OpenAiError {
    InvalidRequest(String),
    Unauthorized(String),
    /// Not enough Overpay credits (`code: insufficient_credits`).
    PaymentRequired(String),
    UpstreamFailure(String),
    Internal(String),
    /// A spending limit stopped the request before (or instead of) a
    /// purchase — the buyer's own per-message limit, the conversation or
    /// daily budget, or a seller's minimum. A 402 like
    /// [`Self::PaymentRequired`], with its own `code` (see
    /// [`ErrorCode`]) so a client can tell which.
    Limit {
        code: ErrorCode,
        message: String,
    },
    /// The model couldn't be served right now (a seller's
    /// `upstream_unavailable` rejection); nothing was charged.
    Unavailable(String),
}

/// Machine-readable `error.code` values, so a client can react without
/// parsing the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    /// Over the buyer's per-message limit (or the conversation's remaining
    /// budget) — refused before any order was placed.
    RequestLimitExceeded,
    /// The seller refused: the authorization was below what the turn needs.
    AuthorizationTooLow,
    /// The conversation's or the key's daily budget is spent.
    BudgetExhausted,
}

impl ErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::RequestLimitExceeded => "request_limit_exceeded",
            Self::AuthorizationTooLow => "authorization_too_low",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

impl OpenAiError {
    fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }

    fn limit(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Limit {
            code,
            message: message.into(),
        }
    }

    fn status_and_type(&self) -> (StatusCode, &'static str) {
        match self {
            Self::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "invalid_request_error"),
            Self::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "authentication_error"),
            Self::PaymentRequired(_) | Self::Limit { .. } => {
                (StatusCode::PAYMENT_REQUIRED, "insufficient_quota")
            }
            Self::UpstreamFailure(_) | Self::Unavailable(_) => {
                (StatusCode::BAD_GATEWAY, "api_error")
            }
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
        }
    }

    /// The `error.code` a client can switch on; `None` for generic errors.
    pub(crate) fn code(&self) -> Option<&'static str> {
        match self {
            Self::PaymentRequired(_) => Some("insufficient_credits"),
            Self::Limit { code, .. } => Some(code.as_str()),
            Self::Unavailable(_) => Some("model_unavailable"),
            _ => None,
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::InvalidRequest(m)
            | Self::Unauthorized(m)
            | Self::PaymentRequired(m)
            | Self::UpstreamFailure(m)
            | Self::Internal(m)
            | Self::Unavailable(m) => m,
            Self::Limit { message, .. } => message,
        }
    }
}

/// What a buyer can do when a turn costs more than their limit allows.
/// Client-neutral, naming norm's command in passing.
const RAISE_LIMIT_HINT: &str =
    "Raise the limit (norm: /budget), start a fresh conversation, or pick a cheaper model.";

/// What a caller with no credits should do. Shared by every "can't pay"
/// path so the advice is the same wherever it surfaces.
const LOAD_CREDITS_HINT: &str =
    "top up Overpay credits on the Overpay website, paying with USDC on Base, Zcash or Bitcoin";

impl From<OverpayError> for OpenAiError {
    fn from(e: OverpayError) -> Self {
        // Overpay refuses to place or settle an order for a wallet with no
        // credits as a bare 422 ("No available credits for this seller").
        // That is the single most common first-run failure — every model,
        // ":free" ones included, is paid from credits — so turn it into a
        // payment error that says what to do instead of an opaque upstream
        // failure.
        // The API's error code says so (`no_credits` / `insufficient_credits`);
        // a server from before codes is matched on its message instead.
        if e.is_insufficient_credits() {
            return Self::PaymentRequired(format!(
                "no Overpay credits to pay for this request — {LOAD_CREDITS_HINT}"
            ));
        }
        Self::UpstreamFailure(e.to_string())
    }
}

impl From<ResolveAuthError> for OpenAiError {
    fn from(e: ResolveAuthError) -> Self {
        // Every variant here means "the wallet itself isn't ready to act
        // on Overpay's behalf" (no wallet selected, DB locked, no stored
        // auth) — an operator problem, not the caller's. `owallet
        // authorize` / `owallet select` are the fix either way.
        Self::Unauthorized(format!(
            "wallet is not ready to place Overpay orders: {e} (run `owallet authorize`)"
        ))
    }
}

impl IntoResponse for OpenAiError {
    fn into_response(self) -> Response {
        let (status, err_type) = self.status_and_type();
        let body = json!({
            "error": {
                "message": self.message(),
                "type": err_type,
                "param": Value::Null,
                "code": self.code(),
            }
        });
        (status, Json(body)).into_response()
    }
}

// ---------------------------------------------------------------------------
// GET /v1/models
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ModelObject {
    id: String,
    object: &'static str,
    created: i64,
    owned_by: &'static str,
    /// The variant's display title (OpenRouter's model name).
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Context window in tokens, from the seller's catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_length: Option<u64>,
    /// False when the seller has stopped offering the model (it fell out of
    /// OpenRouter's catalog): ordering it would fail.
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<bool>,
    /// What the model costs to run here; see [`ModelPricing`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pricing: Option<ModelPricing>,
}

/// A model's list price, read off its variant's `rate_card` and turned into
/// what the buyer actually pays: USD, per million tokens, with the seller's
/// markup already applied. These are the rates at the seller's last catalog
/// fetch (`as_of`) for the priciest provider it admitted then (`basis:
/// "list"`) — an estimate's upper end, not a quote: the charge is the turn's
/// real cost plus markup, usually lower.
#[derive(Serialize, Debug, PartialEq)]
struct ModelPricing {
    input: f64,
    output: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<f64>,
    /// A flat per-request fee, in USD, where the model has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<f64>,
    /// Higher rates from `min_input_tokens` of prompt up.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    long_context: Vec<LongContextPricing>,
    /// The least any one turn is charged, in USD. Not published by the
    /// listing; it mirrors the seller bot's `MIN_CHARGE_CENTS`.
    min_charge: f64,
    /// The variant's minimum commitment, in USD: the least a turn on this
    /// model may be authorized for (see `size_inference_authorization`).
    #[serde(skip_serializing_if = "Option::is_none")]
    min_authorization: Option<f64>,
    /// What a turn usually costs: the cheapest provider's rates, with the
    /// same markup. `input`/`output` above are the most it may (the
    /// priciest provider the seller admits), which is what a turn is
    /// authorized for. Absent from listings that don't publish it.
    #[serde(skip_serializing_if = "Option::is_none")]
    typical: Option<TypicalPricing>,
    basis: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
}

#[derive(Serialize, Debug, PartialEq)]
struct TypicalPricing {
    input: f64,
    output: f64,
}

#[derive(Serialize, Debug, PartialEq)]
struct LongContextPricing {
    min_input_tokens: u64,
    input: f64,
    output: f64,
}

/// See [`ModelPricing::min_charge`].
const INFERENCE_MIN_CHARGE_USD: f64 = 0.0;

#[derive(Serialize)]
struct ModelList {
    object: &'static str,
    data: Vec<ModelObject>,
}

async fn list_models(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
) -> Result<Json<ModelList>, OpenAiError> {
    let (mcp, _can_spend, _spend_key_id) = authenticate_provider_key(&ctx.mcp, &headers)?;
    let listing = inference_listing(&mcp).await?;
    // Always offered, first — see `DEFAULT_MODEL`'s doc comment. The seller
    // picks what it resolves to, so it has no price of its own.
    let mut data = vec![model_object(DEFAULT_MODEL.to_string())];
    data.extend(model_entries(&listing));
    Ok(Json(ModelList {
        object: "list",
        data,
    }))
}

fn model_object(id: String) -> ModelObject {
    ModelObject {
        id,
        object: "model",
        created: 0,
        owned_by: "overpay",
        name: None,
        context_length: None,
        active: None,
        pricing: None,
    }
}

/// The curated model list, read live off the listing's own
/// `buyer_note_schema` rather than duplicated here — see the module doc.
async fn resolve_models(state: &McpState) -> Result<Vec<String>, OpenAiError> {
    Ok(model_ids(&inference_listing(state).await?))
}

async fn inference_listing(state: &McpState) -> Result<Value, OpenAiError> {
    let listing_id = resolve_inference_listing_id(state).await?;
    Ok(state.overpay.get_listing_value(&listing_id).await?)
}

fn model_ids(listing: &Value) -> Vec<String> {
    let inner = listing.get("data").unwrap_or(listing);
    inner
        .pointer("/buyer_note_schema/properties/model/enum")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// [`model_ids`], each with what its metered variant publishes (title,
/// context window, whether it's offered, price). A listing without
/// variants — or a variant without a rate card — yields bare ids.
fn model_entries(listing: &Value) -> Vec<ModelObject> {
    let inner = listing.get("data").unwrap_or(listing);
    let variants = inner.get("variants").and_then(Value::as_array);
    model_ids(listing)
        .into_iter()
        .map(|id| {
            let mut model = model_object(id);
            let Some(variant) = variants
                .into_iter()
                .flatten()
                .find(|v| v.get("key").and_then(Value::as_str) == Some(model.id.as_str()))
            else {
                return model;
            };
            model.name = variant
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| *t != model.id)
                .map(str::to_string);
            model.context_length = variant
                .pointer("/metadata/context_length")
                .and_then(Value::as_u64);
            model.active = variant.get("active").and_then(Value::as_bool);
            model.pricing = variant.get("rate_card").and_then(model_pricing);
            if let Some(pricing) = model.pricing.as_mut() {
                pricing.min_authorization = variant
                    .get("min_authorization_cents")
                    .and_then(Value::as_f64)
                    .map(|cents| cents / 100.0);
            }
            model
        })
        .collect()
}

/// A variant's `rate_card` (cents per million tokens, before markup) as
/// [`ModelPricing`]; `None` without input and output rates.
fn model_pricing(card: &Value) -> Option<ModelPricing> {
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let factor = (1.0 + num(card, "markup").unwrap_or(0.0)) / 100.0;
    // Cents → dollars with markup, rounded to a hundredth of a cent so the
    // multiplication doesn't print float noise.
    let usd = |cents: f64| (cents * factor * 10_000.0).round() / 10_000.0;
    let long_context = card
        .get("long_context")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tier| {
            Some(LongContextPricing {
                min_input_tokens: tier.get("min_input_tokens")?.as_u64()?,
                input: usd(num(tier, "input_cents_per_mtok")?),
                output: usd(num(tier, "output_cents_per_mtok")?),
            })
        })
        .collect();
    Some(ModelPricing {
        input: usd(num(card, "input_cents_per_mtok")?),
        output: usd(num(card, "output_cents_per_mtok")?),
        cache_read: num(card, "cache_read_cents_per_mtok").map(usd),
        request: num(card, "request_cents").map(usd),
        long_context,
        min_charge: INFERENCE_MIN_CHARGE_USD,
        min_authorization: None,
        typical: num(card, "typical_input_cents_per_mtok")
            .zip(num(card, "typical_output_cents_per_mtok"))
            .map(|(input, output)| TypicalPricing {
                input: usd(input),
                output: usd(output),
            }),
        basis: "list",
        as_of: card
            .get("as_of")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

async fn resolve_inference_listing_id(state: &McpState) -> Result<String, OpenAiError> {
    resolve_listing_id_cached(
        state,
        INFERENCE_SELLER_SLUG,
        INFERENCE_LISTING_TITLE,
        &INFERENCE_LISTING_ID,
    )
    .await
}

async fn resolve_python_listing_id(state: &McpState) -> Result<String, OpenAiError> {
    resolve_listing_id_cached(
        state,
        PYTHON_SELLER_SLUG,
        PYTHON_LISTING_TITLE,
        &PYTHON_LISTING_ID,
    )
    .await
}

async fn resolve_listing_id_cached(
    state: &McpState,
    seller_slug: &str,
    title: &str,
    cache: &OnceCell<String>,
) -> Result<String, OpenAiError> {
    if let Some(id) = cache.get() {
        return Ok(id.clone());
    }

    let id = find_listing_id(state.overpay.sdk(), seller_slug, title)
        .await?
        .ok_or_else(|| {
            OpenAiError::internal(format!(
                "could not find a '{title}' listing from seller '{seller_slug}' — is its bot registered?"
            ))
        })?;

    // Best-effort: a concurrent racer just resolves the same id again.
    let _ = cache.set(id.clone());
    Ok(id)
}

/// Cost marker appended to every listing-backed tool description: each
/// call places (and pays) a real marketplace order, and the roster itself
/// should say so instead of leaving clients to hardcode it prompt-side.
/// Priced from the listing's own fields (`price_usd` / `free`), so a
/// repriced listing needs no Rust change to stay honest (fathom-x/norm#17).
pub(crate) fn listing_cost_note(listing: &Value) -> String {
    let price = listing.get("price_usd").and_then(Value::as_str);
    if listing.get("free").and_then(Value::as_bool) == Some(true) || price == Some("Free") {
        return " Each call places a real marketplace order (this listing is currently free)."
            .to_string();
    }
    match price {
        Some(price) => format!(
            " Each call places a real marketplace order billed to the wallet (≈ {price} per call)."
        ),
        None => " Each call places a real marketplace order billed to the wallet.".to_string(),
    }
}

/// The `run_python` tool definition offered to the model on every turn.
/// `parameters` is the Python listing's own `buyer_note_schema` — already
/// valid JSON Schema shaped exactly like an OpenAI tool's `parameters`
/// field expects (`{code, stdin, requirements, requirements_lock}`), so
/// this can't drift from what the listing actually accepts the way a
/// hand-duplicated schema could.
pub(crate) async fn run_python_tool_def(state: &McpState) -> Result<Value, OpenAiError> {
    let listing_id = resolve_python_listing_id(state).await?;
    let listing = state.overpay.get_listing_value(&listing_id).await?;
    let inner = listing.get("data").unwrap_or(&listing);
    let parameters = inner
        .get("buyer_note_schema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    let description = inner
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("Run a Python 3.11 snippet in an isolated sandbox and return stdout, stderr, and exit code.");
    let description = format!("{description}{}", listing_cost_note(inner));

    Ok(json!({
        "type": "function",
        "function": {
            "name": RUN_PYTHON_TOOL_NAME,
            "description": description,
            "parameters": parameters,
        }
    }))
}

// ---------------------------------------------------------------------------
// Listing-backed tools — any listing marked `metadata.provider_tool`
// ---------------------------------------------------------------------------

/// A model-callable tool built from a `metadata.provider_tool`-marked
/// marketplace listing (the bot DSL's `provider_tool name: "..."`). The
/// listing supplies everything: the marker's `name` becomes the function
/// name, the listing description its description, and `buyer_note_schema`
/// its parameters. Executing a call places and pays a real order against
/// the listing and returns the delivered content — the generalization of
/// the hardcoded `run_python` path sketched in PR #383.
#[derive(Clone)]
pub(crate) struct ListingTool {
    pub(crate) name: String,
    listing_id: String,
    seller_slug: String,
    pub(crate) description: String,
    pub(crate) parameters: Value,
    /// True when the listing's schema was a bare (non-object) type —
    /// OpenAI tool parameters must be an object, so the schema is offered
    /// wrapped as `{input: <schema>}` and the execution unwraps
    /// `arguments.input` back into the buyer_note.
    wrapped: bool,
}

/// OpenAI function names: conservative charset, bounded length.
fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Marked listings, resolved once per router — the same tradeoff as the
/// listing-id caches: a listing marked after startup needs a restart. A
/// failed fetch is NOT cached; that request just runs without listing
/// tools and the next one retries.
async fn listing_tools(ctx: &Ctx) -> Vec<ListingTool> {
    if let Some(tools) = ctx.listing_tools.get() {
        return tools.clone();
    }
    match fetch_listing_tools(&ctx.mcp).await {
        Ok(tools) => {
            let _ = ctx.listing_tools.set(tools.clone());
            tools
        }
        Err(_) => Vec::new(),
    }
}

pub(crate) async fn fetch_listing_tools(state: &McpState) -> Result<Vec<ListingTool>, OpenAiError> {
    // The SDK walks the whole catalog (Rails pages it 20 at a time) and
    // fetches each marked listing's detail: the index deliberately omits
    // the per-listing schemas and truncates descriptions (browsing stays
    // cheap). Rails exposes the marker as a curated top-level field
    // (`Listing#provider_tool`), like `delivery_eta` — the raw metadata
    // hash never rides the public JSON. Propagating a failure means the
    // registry is not cached and the next request retries whole.
    // The hardcoded run_python path stays authoritative for its name, and
    // nothing may shadow a wallet tool. First marked listing wins a
    // within-registry collision. Candidates are filtered before their
    // detail is fetched, so a skipped one costs no request.
    let mut claimed = std::collections::HashSet::new();
    let discovered = discover_provider_tools_where(state.overpay.sdk(), |name, row| {
        valid_tool_name(name)
            && name != RUN_PYTHON_TOOL_NAME
            && !is_wallet_tool(name)
            && row
                .pointer("/seller/slug")
                .and_then(Value::as_str)
                .is_some()
            && claimed.insert(name.to_string())
    })
    .await?;
    let mut tools: Vec<ListingTool> = Vec::new();
    for found in &discovered {
        let name = found.name.as_str();
        let listing = &found.summary;
        let listing_id = found.listing_id.as_str();
        let Some(seller_slug) = found.seller_slug.as_deref() else {
            continue;
        };
        let inner = &found.detail;
        let schema = inner
            .get("buyer_note_schema")
            .cloned()
            .filter(|s| !s.is_null());
        let is_object_schema = schema
            .as_ref()
            .map(|s| s.get("type").and_then(Value::as_str) == Some("object"))
            .unwrap_or(false);
        let (parameters, wrapped) = match schema {
            Some(s) if is_object_schema => (s, false),
            Some(s) => (
                json!({
                    "type": "object",
                    "properties": {"input": s},
                    "required": ["input"],
                }),
                true,
            ),
            None => (json!({"type": "object", "properties": {}}), false),
        };
        tools.push(ListingTool {
            name: name.to_string(),
            listing_id: listing_id.to_string(),
            seller_slug: seller_slug.to_string(),
            description: format!(
                "{}{}",
                inner
                    .get("description")
                    .and_then(Value::as_str)
                    .or_else(|| listing.get("description").and_then(Value::as_str))
                    .unwrap_or("A marketplace listing offered as a callable tool."),
                // Price fields ride the index row too; prefer the detail
                // (`inner`) and fall back so either serialization works.
                if inner.get("price_usd").is_some() || inner.get("free").is_some() {
                    listing_cost_note(inner)
                } else {
                    listing_cost_note(listing)
                }
            ),
            parameters,
            wrapped,
        });
    }
    // Tool definitions open every prompt, so their order is part of the
    // cached prefix: sort by name rather than trust the marketplace
    // index's order to stay put between requests.
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tools)
}

async fn listing_tool_named(ctx: &Ctx, name: &str) -> Option<ListingTool> {
    listing_tools(ctx)
        .await
        .into_iter()
        .find(|t| t.name == name)
}

/// Appended to every listing tool's model-facing description — the same
/// counter-instruction the `get_order_status` wallet tool carries. Without
/// it, models routinely drop marketplace-minted URLs from their answers
/// (in a dev setup they look like localhost links, so they read as broken
/// or not worth relaying).
const LISTING_TOOL_URL_GUIDANCE: &str =
    "URLs inside the delivered result (images, downloads) are minted by the \
     buyer's own marketplace host and may point at localhost in a dev setup \
     — they are reachable from the user's machine, so present them to the \
     user as-is; do not declare them broken, and do not try to fetch them \
     yourself.";

fn listing_tool_def(tool: &ListingTool) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": format!("{}\n\n{}", tool.description, LISTING_TOOL_URL_GUIDANCE),
            "parameters": tool.parameters,
        }
    })
}

/// Execute one listing-tool call: a real, separately-paid order against
/// the tool's listing, exactly like `run_python`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_listing_tool(
    state: &McpState,
    auth: &OwnedAuth,
    tool: &ListingTool,
    arguments: &Value,
    timeout: Duration,
    poll: Duration,
    key_id: Option<&str>,
    usage: &mut TurnUsage,
    progress: Option<&ProgressSink>,
    cap: Option<TurnCap>,
) -> Result<Value, OpenAiError> {
    let buyer_note = listing_tool_buyer_note(tool, arguments);
    let (order_id, redeemed_cents) = place_and_pay_order(
        state,
        auth,
        &tool.listing_id,
        &tool.seller_slug,
        &buyer_note,
        key_id,
        cap,
    )
    .await?;
    let (snap, terminal) =
        match poll_one_shot(state, auth, &order_id, timeout, poll, progress).await {
            Ok(polled) => polled,
            Err(e) => {
                usage.add_order(&Value::Null, redeemed_cents);
                return Ok(unreadable_order_result(&order_id, redeemed_cents, &e));
            }
        };
    usage.add_order(&snap, redeemed_cents);
    if !terminal {
        return Ok(pending_order_result(
            &order_id,
            &snap,
            redeemed_cents,
            timeout,
        ));
    }
    // Into the local purchase cache, so `get_order` can page through a
    // deliverable the result below had to cut short.
    crate::tools::maybe_cache_purchase(state, &snap);
    net_key_budget_from_delivery(state, key_id, &snap, redeemed_cents);
    let mut out = extract_listing_delivered(&order_id, &snap);
    out["charged_cents"] = cents_json(net_charged_cents(&snap, redeemed_cents));
    Ok(out)
}

/// Poll a one-shot purchase (listing tool / run_python) until it reaches a
/// terminal status or `timeout` passes. Returns the last snapshot and
/// whether it was terminal — running out of time is *not* an error here:
/// the order is already paid, so the caller hands back its id rather than
/// losing it (a live session was charged for a stalled `forecast` and got
/// back nothing to follow up with).
///
/// When the `/mcp` caller opted into progress, every in-flight poll emits a
/// `notifications/progress` — the seller's new partial output when there
/// is some, else a status line — which also resets the MCP client's
/// request timeout (opencode's is 60s, reset on progress; a silent
/// 120s poll tripped it and the client dropped the paid result).
async fn poll_one_shot(
    state: &McpState,
    auth: &OwnedAuth,
    order_id: &str,
    timeout: Duration,
    poll: Duration,
    progress: Option<&ProgressSink>,
) -> Result<(Value, bool), OpenAiError> {
    let mut events = std::pin::pin!(order_waiter(state, auth, order_id, timeout, poll).events());
    let mut tick = 0u64;
    while let Some(event) = events.next().await {
        let event = event?;
        match event.state {
            WaitState::Done => return Ok((event.snapshot, true)),
            WaitState::TimedOut => return Ok((event.snapshot, false)),
            WaitState::Pending => {}
        }
        if let Some(sink) = progress.filter(|s| s.wants_progress()) {
            tick += 1;
            let status = order_status(&event.snapshot);
            let message = match event.delta.as_deref() {
                Some(delta) => delta.to_string(),
                None => format!(
                    "order {order_id} paid, {} — waited {}s",
                    status.unwrap_or("in flight"),
                    event.elapsed.as_secs()
                ),
            };
            sink.emit(
                tick,
                None,
                message,
                json!({"order_id": order_id, "fulfillment_status": status}),
            );
        }
    }
    Err(wait_ended_early(order_id))
}

/// Polls `order_id` to a terminal status with an offloaded deliverable
/// inlined (see [`get_order_resolved`]) — the SDK's [`OrderWaiter`], timed
/// by the caller.
fn order_waiter<'a>(
    state: &'a McpState,
    auth: &'a OwnedAuth,
    order_id: &str,
    timeout: Duration,
    poll: Duration,
) -> OrderWaiter<'a> {
    OrderWaiter::new(state.overpay.sdk(), order_id, auth.as_auth())
        .timeout(timeout)
        .poll_interval(poll)
}

/// An [`OrderWaiter`] always ends on `Done` or `TimedOut`; this covers the
/// impossible case without a panic in a request handler.
fn wait_ended_early(order_id: &str) -> OpenAiError {
    OpenAiError::UpstreamFailure(format!("order {order_id} stopped being polled"))
}

/// The tool result for a one-shot order that is paid but not yet
/// delivered when the call's time runs out: its id, where it stands, and
/// an explicit "don't buy again" — a model that reads a bare timeout
/// error retries, which pays a second time.
fn pending_order_result(
    order_id: &str,
    snap: &Value,
    redeemed_cents: f64,
    timeout: Duration,
) -> Value {
    let status = order_status(snap).unwrap_or("in_progress");
    json!({
        "order_id": order_id,
        "payment_status": "paid",
        "fulfillment_status": status,
        "pending": true,
        "charged_cents": cents_json(redeemed_cents),
        "error": format!(
            "order {order_id} is paid but the seller has not delivered after {}s (status: {status}) — \
             it may still complete; do not buy again",
            timeout.as_secs()
        ),
        "hint": format!(
            "get_order(order_id=\"{order_id}\", wait_until=\"delivered\") to keep following it"
        ),
    })
}

/// The tool result for a one-shot order that was paid but whose snapshot
/// could not be read or decoded afterwards (a network blip, an odd
/// delivery): the error *with* the order id, so the model can follow the
/// order up instead of buying again. A bare error here once cost a paid
/// image delivery its id ("internal: delivered content: …").
fn unreadable_order_result(order_id: &str, redeemed_cents: f64, err: &OpenAiError) -> Value {
    json!({
        "order_id": order_id,
        "payment_status": "paid",
        "charged_cents": cents_json(redeemed_cents),
        "error": format!(
            "order {order_id} is paid, but reading its result failed: {} — do not buy again",
            err.message()
        ),
        "hint": format!(
            "get_order(order_id=\"{order_id}\") to see where it stands"
        ),
    })
}

/// The buyer_note for a listing-tool call: the arguments verbatim, or —
/// for a wrapped bare-schema listing — the unwrapped `input` value.
fn listing_tool_buyer_note(tool: &ListingTool, arguments: &Value) -> Value {
    if tool.wrapped {
        arguments.get("input").cloned().unwrap_or(Value::Null)
    } else {
        arguments.clone()
    }
}

/// Project a listing-tool order's terminal snapshot into the tool result
/// fed back to the model. An allowlist, like every other model-facing
/// projection here: statuses, the delivered content (capped), its type,
/// and the download URL — never the raw order payload. A JSON deliverable
/// is embedded parsed rather than as an escaped string, so fields like a
/// report's `image_url` are first-class values the model actually surfaces
/// instead of noise inside a doubly-encoded blob.
fn extract_listing_delivered(order_id: &str, snap: &Value) -> Value {
    let order = snap.get("data").unwrap_or(snap);
    let status = order
        .get("fulfillment_status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut out = serde_json::Map::new();
    out.insert("order_id".into(), json!(order_id));
    out.insert("fulfillment_status".into(), json!(status));
    if status != "delivered" {
        let reason = order_failure_reason(order)
            .unwrap_or_else(|| "the seller did not deliver this order".into());
        out.insert("error".into(), json!(reason));
        return Value::Object(out);
    }
    if let Some(content) = order.get("delivered_content").and_then(Value::as_str) {
        if content.len() > DELIVERED_CONTENT_MODEL_CAP {
            let mut end = DELIVERED_CONTENT_MODEL_CAP;
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            out.insert("delivered_content".into(), json!(&content[..end]));
            out.insert("delivered_content_truncated".into(), json!(true));
        } else {
            // Only a json-typed deliverable is parsed — a text deliverable
            // that happens to parse (say, "123") must not be re-typed. One
            // that fails to parse falls back to the raw string.
            let json_typed = order
                .get("delivered_content_type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("json"));
            let parsed = json_typed
                .then(|| serde_json::from_str::<Value>(content).ok())
                .flatten();
            out.insert(
                "delivered_content".into(),
                parsed.unwrap_or_else(|| json!(content)),
            );
        }
    }
    for key in [
        "delivered_content_type",
        "delivered_content_url",
        "delivered_content_bytes",
    ] {
        if let Some(v) = order.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Wallet tools — MCP handlers behind allowlist projections
// ---------------------------------------------------------------------------
//
// Backed by `crate::tools::dispatch`, but with their own model-facing
// definitions: the MCP catalog's descriptions promise txids and addresses
// ("Returns `{tx_hash}`…"), which a model here can never see — a definition
// that advertises them would just prompt the model to ask for data the
// projections strip. Argument schemas are defined here for the same reason
// (pay_order/buy take a subset of what MCP accepts). See the module doc for
// why the projections are allowlists, not field-stripping.

/// One model-facing wallet tool: its OpenAI function definition parts plus
/// whether it needs the provider key's `spend` scope.
struct WalletToolSpec {
    name: &'static str,
    description: &'static str,
    spend: bool,
    parameters: fn() -> Value,
}

const WALLET_TOOLS: &[WalletToolSpec] = &[
    WalletToolSpec {
        name: GET_BALANCES_TOOL,
        description: "Free — a read, no order is placed and nothing is billed. Check the \
                      wallet's balances: ETH / USDC / ZEC amounts, Overpay \
                      merchant-credit balances per seller, this request's remaining \
                      spending allowance, and this key's remaining daily budget \
                      (if one is set; it resets at midnight in the wallet's configured \
                      timezone). Results are point-in-time (see their as_of field) and \
                      change with every order — when asked for current balances or \
                      budget, call this again rather than reusing an earlier result \
                      from the conversation.",
        spend: false,
        parameters: || json!({"type": "object", "properties": {}, "additionalProperties": false}),
    },
    WalletToolSpec {
        name: BROWSE_MARKETPLACE_TOOL,
        description: "Free — a read, no order is placed and nothing is billed. Browse \
                      Overpay marketplace listings, with optional category / \
                      seller_slug filters and cursor paging. Call get_listing on the one \
                      you'd act on before create_order.",
        spend: false,
        parameters: || {
            json!({
                "type": "object",
                "properties": {
                    "category":    {"type": "string"},
                    "seller_slug": {"type": "string"},
                    "limit":       {"type": "integer", "minimum": 1, "maximum": 100},
                    "cursor":      {"type": "string", "description": "next_cursor from a previous page"},
                },
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: GET_LISTING_TOOL,
        description: "Free — a read, no order is placed and nothing is billed. Fetch one \
                      listing's full description, price, and buyer_note_schema. \
                      Call this before create_order when the listing declares a structured \
                      buyer_note shape, so the note can be built to match.",
        spend: false,
        parameters: || {
            json!({
                "type": "object",
                "properties": {"listing_id": {"type": "string"}},
                "required": ["listing_id"],
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: LIST_ORDERS_TOOL,
        description: "Free — a read, no order is placed and nothing is billed. \
                      List the wallet's recent orders, newest first — use this to find an \
                      order id when the user refers to an order without one (\"my pending \
                      order\"). Optional payment_status / fulfillment_status filters; pass \
                      the returned next_cursor to page further back. Results are \
                      point-in-time (see as_of) — re-call rather than reusing an earlier \
                      result when asked for the current list.",
        spend: false,
        parameters: || {
            json!({
                "type": "object",
                "properties": {
                    "payment_status":     {"type": "string", "description": crate::tools::ORDER_STATUS_FILTER_HINT},
                    "fulfillment_status": {"type": "string", "description": crate::tools::ORDER_STATUS_FILTER_HINT},
                    "limit":              {"type": "integer", "minimum": 1, "maximum": 20},
                    "cursor":             {"type": "string", "description": "next_cursor from a previous page"},
                },
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: GET_ORDER_STATUS_TOOL,
        description: "Free — a read, no order is placed and nothing is billed. \
                      Check an order's payment and fulfillment status by order id — use \
                      this to confirm a payment landed. Statuses are point-in-time (see \
                      as_of); re-call for the current state rather than reusing an \
                      earlier result. Once the order is delivered, the \
                      result includes the delivered content (the deliverable the buyer \
                      paid for), truncated if very large. URLs inside delivered content \
                      (images, downloads) are minted by the buyer's own marketplace host \
                      and may point at localhost in a dev setup — they are reachable from \
                      the user's machine, so present them as-is; do not declare them \
                      broken, and do not try to fetch them yourself.",
        spend: false,
        parameters: || {
            json!({
                "type": "object",
                "properties": {"order_id": {"type": "string"}},
                "required": ["order_id"],
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: CREATE_ORDER_TOOL,
        description: "Free to call, and no money moves yet — the order it creates is \
                      unpaid until pay_order settles it with real funds. \
                      Create a pending order for a marketplace listing. buyer_note may be \
                      free-form text or a JSON object matching the listing's \
                      buyer_note_schema (pre-validated locally — violations come back \
                      spelled out). The order is created unpaid: settle it with pay_order. \
                      Returns the order id and status.",
        spend: true,
        parameters: || {
            json!({
                "type": "object",
                "properties": {
                    "listing_id": {"type": "string"},
                    "buyer_note": {"description": "Free-form string, or any JSON value matching the listing's buyer_note_schema."},
                },
                "required": ["listing_id"],
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: PAY_ORDER_TOOL,
        description: "The call itself is not billed, but it moves real money: it spends \
                      the wallet's prepaid credits to settle the order. \
                      Pay a pending order with the wallet's prepaid merchant credits for \
                      that seller. The seller is resolved from the order automatically. \
                      Returns the redemption status and remaining credit balance; if \
                      credits are short, buy_credits first.",
        spend: true,
        parameters: || {
            json!({
                "type": "object",
                "properties": {
                    "order_id":    {"type": "string"},
                    "seller_slug": {"type": "string", "description": "Optional — resolved from the order when omitted."},
                },
                "required": ["order_id"],
                "additionalProperties": false,
            })
        },
    },
    WalletToolSpec {
        name: BUY_CREDITS_TOOL,
        description: "The call itself is not billed, but it moves real money from the \
                      wallet's on-chain funds. \
                      Top up merchant credits with a seller, paid from the wallet. \
                      Counts against this request's spending allowance and this key's \
                      daily budget, if one is set. Returns the credit-purchase \
                      order id and status.",
        spend: true,
        parameters: || {
            json!({
                "type": "object",
                "properties": {
                    "seller_slug": {"type": "string"},
                    "amount_usd":  {"type": "number"},
                },
                "required": ["seller_slug", "amount_usd"],
                "additionalProperties": false,
            })
        },
    },
];

fn is_wallet_tool(name: &str) -> bool {
    WALLET_TOOLS.iter().any(|t| t.name == name)
}

/// OpenAI function definitions for the wallet tools this key may use.
/// Spend-gated tools simply don't exist for a chat-only key — not
/// advertised, and (defense in depth) refused by [`execute_wallet_tool`]
/// if a model hallucinates one anyway.
fn wallet_tool_defs(can_spend: bool) -> Vec<Value> {
    WALLET_TOOLS
        .iter()
        .filter(|t| can_spend || !t.spend)
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": (t.parameters)(),
                }
            })
        })
        .collect()
}

/// Every tool definition advertised to the model this turn: `run_python`
/// (listing-backed, resolved live), every `provider_tool`-marked listing,
/// plus the wallet tools the key's scopes allow.
async fn tool_defs(ctx: &Ctx, can_spend: bool) -> Result<Vec<Value>, OpenAiError> {
    let mut defs = vec![run_python_tool_def(&ctx.mcp).await?];
    for tool in listing_tools(ctx).await {
        defs.push(listing_tool_def(&tool));
    }
    defs.extend(wallet_tool_defs(can_spend));
    Ok(defs)
}

/// Cumulative per-request USD accounting for the wallet spending tools.
/// `buy_credits` reserves its amount up front (it's in the arguments);
/// `pay_order` records what the redemption actually applied after the
/// fact (partial redemptions make the amount unknowable up front).
struct SpendLedger {
    cap_usd: f64,
    spent_usd: f64,
}

impl SpendLedger {
    fn new(cap_usd: f64) -> Self {
        Self {
            cap_usd,
            spent_usd: 0.0,
        }
    }

    fn remaining_usd(&self) -> f64 {
        (self.cap_usd - self.spent_usd).max(0.0)
    }

    /// Reserve `amount_usd` against the cap, or say why not.
    fn try_spend(&mut self, amount_usd: f64) -> Result<(), String> {
        if !(amount_usd.is_finite() && amount_usd > 0.0) {
            return Err("amount_usd must be a positive number".into());
        }
        if self.spent_usd + amount_usd > self.cap_usd {
            return Err(format!(
                "spend cap exceeded: ${:.2} requested but only ${:.2} of this request's \
                 ${:.2} allowance remains",
                amount_usd,
                self.remaining_usd(),
                self.cap_usd
            ));
        }
        self.spent_usd += amount_usd;
        Ok(())
    }

    /// Return a reservation that turned out not to spend (payment refused
    /// before anything moved).
    fn release(&mut self, amount_usd: f64) {
        if amount_usd.is_finite() && amount_usd > 0.0 {
            self.spent_usd = (self.spent_usd - amount_usd).max(0.0);
        }
    }

    /// Record spend discovered after the fact (credit redemption amounts).
    fn record(&mut self, amount_usd: f64) {
        if amount_usd.is_finite() && amount_usd > 0.0 {
            self.spent_usd += amount_usd;
        }
    }
}

/// Key budgets track spend in micro-dollars ($0.000001, the marketplace's
/// money precision), so a sub-cent purchase still counts.
fn usd_to_micros(usd: f64) -> i64 {
    (usd * 1_000_000.0).round() as i64
}

fn micros_to_usd(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0
}

/// Cents that may be fractional → micro-dollars, the key budget's unit.
pub(crate) fn cents_to_micros(cents: f64) -> i64 {
    (cents * owallet_db::MICROS_PER_CENT as f64).round() as i64
}

pub(crate) fn cents_to_usd(cents: i64) -> f64 {
    cents as f64 / 100.0
}

/// A USD amount that may be sub-cent → `$X.YZ`, or to the micro-dollar.
fn fmt_usd(usd: f64) -> String {
    crate::render::fmt_cents((usd * 1_000_000.0).round() / 10_000.0)
}

/// Read the authenticated key's row for budget display / gating. `None`
/// when there is no key context (or the key was revoked mid-request).
pub(crate) fn read_key(
    state: &McpState,
    key_id: Option<&str>,
) -> Option<owallet_db::ProviderKeyRow> {
    let id = key_id?;
    state.db.lock().ok()?.read_provider_key(id).ok()?
}

/// The per-request spend cap in effect for this request: the wallet's
/// dashboard-set override when present (read per request, so an edit
/// applies without restarting the server), else the construction-time
/// fallback (`OWALLET_V1_SPEND_CAP_USD` env override or
/// [`DEFAULT_SPEND_CAP_USD`]).
fn effective_spend_cap(ctx: &Ctx) -> f64 {
    let wallet_cap = ctx
        .mcp
        .db
        .lock()
        .ok()
        .and_then(|db| db.read_spend_cap_usd_cents().ok().flatten())
        .map(|cents| cents as f64 / 100.0)
        .unwrap_or(ctx.spend_cap_usd);
    // A client limit only ever narrows the allowance.
    match ctx.request_spend_limit_usd {
        Some(limit) => wallet_cap.min(limit.max(0.0)),
        None => wallet_cap,
    }
}

/// Parse [`SPEND_LIMIT_HEADER`]. Absent → `Ok(None)`; present but not a
/// finite number → an error rather than silently ignoring a limit the
/// client meant to impose.
fn usd_header(headers: &HeaderMap, name: &str) -> Result<Option<f64>, OpenAiError> {
    let Some(raw) = headers.get(name) else {
        return Ok(None);
    };
    raw.to_str()
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(Some)
        .ok_or_else(|| OpenAiError::InvalidRequest(format!("{name} must be a number of USD")))
}

/// `Some(refusal)` when the key's daily budget is spent. Checked at
/// request start (clean refusal before any order is placed) and before
/// each loop turn (mid-request exhaustion breaks to the landing turn
/// instead — see the loop docs).
fn exhausted_key_budget(state: &McpState, key_id: Option<&str>) -> Option<OpenAiError> {
    let key = read_key(state, key_id)?;
    if key.remaining_today_usd_micros() != Some(0) {
        return None;
    }
    Some(OpenAiError::limit(
        ErrorCode::BudgetExhausted,
        format!(
            "daily budget exhausted: this key's ${:.2} daily budget is spent — it resets at \
             midnight in the wallet's timezone, and the wallet owner can raise it from the \
             owallet dashboard",
            key.daily_budget_usd_cents.unwrap_or(0) as f64 / 100.0
        ),
    ))
}

/// Reserve `amount_usd` against the key's persistent budget, atomically.
/// `Ok` when no key is being tracked (shouldn't happen for spend tools) or
/// the amount fit; `Err` carries the model-facing refusal.
pub(crate) fn reserve_key_budget(
    state: &McpState,
    key_id: Option<&str>,
    amount_usd: f64,
) -> ReserveResult {
    let Some(id) = key_id else {
        return Ok(());
    };
    let micros = usd_to_micros(amount_usd);
    if micros <= 0 {
        return Ok(());
    }
    let outcome = state
        .db
        .lock()
        .map_err(|e| format!("db mutex: {e}"))?
        .try_reserve_provider_key_spend(id, micros)
        .map_err(|e| format!("budget check failed: {e}"))?;
    match outcome {
        owallet_db::BudgetReservation::Reserved => Ok(()),
        owallet_db::BudgetReservation::OverBudget {
            daily_budget_usd_cents,
            remaining_today_usd_micros,
        } => Err(format!(
            "key budget exceeded: {} requested but only {} of this key's ${:.2} \
             daily budget remains — it resets at the wallet's local midnight, and the \
             wallet owner can raise it from the wallet dashboard",
            fmt_usd(amount_usd),
            fmt_usd(micros_to_usd(remaining_today_usd_micros)),
            cents_to_usd(daily_budget_usd_cents),
        )),
        owallet_db::BudgetReservation::KeyMissing => {
            Err("this API key has been revoked".to_string())
        }
    }
}

pub(crate) type ReserveResult = std::result::Result<(), String>;

/// Hand back a key-budget reservation whose payment never moved funds.
/// Best-effort: a failure here strands allowance (safe direction).
pub(crate) fn release_key_budget(state: &McpState, key_id: Option<&str>, amount_usd: f64) {
    let Some(id) = key_id else { return };
    let micros = usd_to_micros(amount_usd);
    if micros <= 0 {
        return;
    }
    if let Ok(db) = state.db.lock() {
        let _ = db.release_provider_key_spend(id, micros);
    }
}

/// Record key-budget spend knowable only after the fact (credit
/// redemptions). Best-effort in the same direction as the in-memory
/// ledger: an overshoot just makes the key refuse everything after.
/// Stamp a projected wallet-tool result with the moment it was read, in
/// the wallet's timezone. The /v1 conversation resends its full history
/// every turn, so old tool results ride along forever — and a model with
/// a balances snapshot in context will happily present it as current
/// instead of re-calling the tool. A visible read-time makes staleness
/// legible to the model and, when it slips through anyway, to the user
/// reading the relayed answer.
fn stamp_as_of(state: &McpState, mut out: Value) -> Value {
    let tz_name = state
        .db
        .lock()
        .ok()
        .and_then(|db| db.read_timezone().ok().flatten());
    let tz = crate::timefmt::wallet_tz(tz_name.as_deref());
    if let Some(map) = out.as_object_mut() {
        map.insert("as_of".into(), json!(crate::timefmt::as_of_now(tz)));
    }
    out
}

pub(crate) fn record_key_budget(state: &McpState, key_id: Option<&str>, amount_usd: f64) {
    let Some(id) = key_id else { return };
    let micros = usd_to_micros(amount_usd);
    if micros <= 0 {
        return;
    }
    if let Ok(db) = state.db.lock() {
        let _ = db.record_provider_key_spend(id, micros);
    }
}

/// Allowlist projection of `get_account_info`: balances, credits, and the
/// spend allowance. Never copies whole sub-objects — every emitted field is
/// named here, so a field added to the MCP handler later can't leak.
fn project_balances(
    data: &Value,
    ledger: &SpendLedger,
    key: Option<&owallet_db::ProviderKeyRow>,
) -> Value {
    let mut out = crate::projection::balances_map(data);
    out.insert(
        "spend_allowance".into(),
        json!({
            "cap_usd": ledger.cap_usd,
            "spent_usd": ledger.spent_usd,
            "remaining_usd": ledger.remaining_usd(),
        }),
    );
    // The key's persistent daily budget (spend keys only; resets at
    // midnight in the wallet's timezone). `null` budget/remaining means no
    // limit was set.
    if let Some(key) = key {
        out.insert("key_budget".into(), key_budget_json(key));
    }
    Value::Object(out)
}

/// The calling key's daily-budget block, shared by [`project_balances`]
/// and the `/status` endpoint. `null` budget/remaining means no limit.
fn key_budget_json(key: &owallet_db::ProviderKeyRow) -> Value {
    json!({
        "daily_budget_usd": key.daily_budget_usd_cents.map(cents_to_usd),
        "spent_today_usd": micros_to_usd(key.spent_today_usd_micros()),
        "remaining_today_usd": key.remaining_today_usd_micros().map(micros_to_usd),
    })
}

/// Shared allowlist for one marketplace listing — see
/// [`crate::projection::listing_row`], which `/v1` and the MCP transport
/// share. `detail` adds the fields an ordering flow needs.
fn project_listing(listing: &Value, detail: bool) -> Value {
    crate::projection::listing_row(listing, detail)
}

/// Allowlist projection of `list_marketplace`: compact listing rows plus
/// the pagination cursor.
fn project_marketplace(data: &Value) -> Value {
    let rows: Vec<Value> = data
        .get("data")
        .and_then(Value::as_array)
        .map(|listings| listings.iter().map(|l| project_listing(l, false)).collect())
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    out.insert("listings".into(), json!(rows));
    if let Some(cursor) = data.get("next_cursor").filter(|c| !c.is_null()) {
        out.insert("next_cursor".into(), cursor.clone());
    }
    Value::Object(out)
}

/// Allowlist projection of `get_listing` (the `{data: {...}}` envelope or
/// flat): the browse row plus the ordering-flow fields.
fn project_listing_detail(data: &Value) -> Value {
    project_listing(data.get("data").unwrap_or(data), true)
}

/// Allowlist projection of `get_wallet_orders`: one compact row per order,
/// plus the pagination cursor. Each raw row carries `settlement_tx_hash`,
/// `order_url`, tracking fields, and the `buyer_note` (an arbitrary
/// seller-bound payload that should not be re-shipped to the AI Inference
/// seller) — none of that exists here.
fn project_orders_list(data: &Value) -> Value {
    let rows = data
        .get("data")
        .and_then(Value::as_array)
        .map(|orders| {
            orders
                .iter()
                .map(crate::projection::order_summary_row)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    out.insert("orders".into(), json!(rows));
    if let Some(cursor) = data.get("next_cursor").filter(|c| !c.is_null()) {
        out.insert("next_cursor".into(), cursor.clone());
    }
    // Which orders these are (this conversation's, or all of the wallet's
    // and why), and what the conversation cost in all.
    for key in ["scope", "session_totals"] {
        if let Some(v) = data.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

use crate::projection::DELIVERED_CONTENT_MODEL_CAP;

/// Allowlist projection of `get_order_status`: identity + statuses +
/// price + (once delivered) the deliverable itself, capped at
/// [`DELIVERED_CONTENT_MODEL_CAP`] on a character boundary. The raw order
/// payload carries `settlement_tx_hash` (and, on some shapes, payment
/// details) — none of that exists here.
fn project_order_status(data: &Value) -> Value {
    let order = data.get("data").unwrap_or(data);
    let mut out = serde_json::Map::new();
    if let Some(id) = order.get("id").or_else(|| order.get("order_id")) {
        out.insert("order_id".into(), id.clone());
    }
    for key in [
        "product_title",
        "payment_status",
        "fulfillment_status",
        "total_usd",
        // What the buyer actually paid after settlement refunds — a metered
        // order's total_usd stays at the deposit, so show this alongside it.
        "settled_amount_cents",
    ] {
        if let Some(v) = order.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(r) = crate::projection::rejection(order) {
        out.insert("rejection".into(), r);
    }
    if let Some(url) = order
        .get("delivered_content_url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        // File deliverable: the blob lives behind a marketplace download
        // URL rather than inline (not on-chain data — it's the same link
        // the web order page offers the buyer).
        out.insert("delivered_content_url".into(), json!(url));
    } else if let Some(content) = order.get("delivered_content").and_then(Value::as_str) {
        if content.len() > DELIVERED_CONTENT_MODEL_CAP {
            let mut end = DELIVERED_CONTENT_MODEL_CAP;
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            out.insert("delivered_content".into(), json!(&content[..end]));
            out.insert("delivered_content_truncated".into(), json!(true));
        } else {
            out.insert("delivered_content".into(), json!(content));
        }
    }
    if let Some(v) = order.get("delivered_content_type") {
        out.insert("delivered_content_type".into(), v.clone());
    }
    Value::Object(out)
}

/// Allowlist projection of `pay_order`'s (already flat, credits-only)
/// result, plus the updated spend allowance (and key budget, if bounded).
fn project_pay_order(
    data: &Value,
    ledger: &SpendLedger,
    key: Option<&owallet_db::ProviderKeyRow>,
) -> Value {
    let mut out = crate::projection::pay_order_map(data);
    out.insert("remaining_spend_usd".into(), json!(ledger.remaining_usd()));
    insert_key_remaining(&mut out, key);
    Value::Object(out)
}

/// Allowlist projection of `buy`: the MCP result carries `tx_hash`/`txid`,
/// the payment address, and a web `order_url` — the model gets the order
/// id, the status, and the amount it asked for.
fn project_buy(
    data: &Value,
    amount_usd: f64,
    ledger: &SpendLedger,
    key: Option<&owallet_db::ProviderKeyRow>,
) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(err) = data.get("error") {
        out.insert("error".into(), err.clone());
    } else {
        out.insert(
            "status".into(),
            data.get("status").cloned().unwrap_or(json!("payment_sent")),
        );
        out.insert("amount_usd".into(), json!(amount_usd));
        if let Some(v) = data.get("note") {
            out.insert("note".into(), v.clone());
        }
    }
    if let Some(id) = data.get("order_id") {
        out.insert("order_id".into(), id.clone());
    }
    out.insert("remaining_spend_usd".into(), json!(ledger.remaining_usd()));
    insert_key_remaining(&mut out, key);
    Value::Object(out)
}

/// Add the key's remaining daily budget to a spend-tool result — only
/// when the key actually has a budget, so unlimited keys stay noise-free.
fn insert_key_remaining(
    out: &mut serde_json::Map<String, Value>,
    key: Option<&owallet_db::ProviderKeyRow>,
) {
    if let Some(remaining) = key.and_then(|k| k.remaining_today_usd_micros()) {
        out.insert(
            "key_budget_remaining_today_usd".into(),
            json!(micros_to_usd(remaining)),
        );
    }
}

/// Execute one wallet tool call and return its (projected) result as the
/// `content` string for a `role: "tool"` message. Like
/// [`execute_tool_call`], never `Err` — failures become `{"error": ...}`
/// strings the model can react to.
async fn execute_wallet_tool(
    state: &McpState,
    name: &str,
    arguments: &Value,
    can_spend: bool,
    key_id: Option<&str>,
    ledger: &mut SpendLedger,
) -> String {
    let Some(spec) = WALLET_TOOLS.iter().find(|t| t.name == name) else {
        return json!({"error": format!("unknown tool '{name}'")}).to_string();
    };
    if spec.spend && !can_spend {
        return json!({
            "error": "this API key is chat-only — wallet spending tools require a key \
                      minted with the spend scope (dashboard: create a provider key \
                      with spending allowed)"
        })
        .to_string();
    }

    match name {
        GET_BALANCES_TOOL => {
            match crate::tools::dispatch(state, "get_account_info", json!({}), None).await {
                Ok(out) => {
                    let key = read_key(state, key_id);
                    stamp_as_of(state, project_balances(&out.data, ledger, key.as_ref()))
                        .to_string()
                }
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        BROWSE_MARKETPLACE_TOOL => {
            match crate::tools::dispatch(state, "list_marketplace", arguments.clone(), None).await {
                Ok(out) => project_marketplace(&out.data).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        GET_LISTING_TOOL => {
            match crate::tools::dispatch(state, "get_listing", arguments.clone(), None).await {
                Ok(out) => project_listing_detail(&out.data).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        LIST_ORDERS_TOOL => {
            match crate::tools::dispatch(state, "get_wallet_orders", arguments.clone(), None).await
            {
                Ok(out) => stamp_as_of(state, project_orders_list(&out.data)).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        GET_ORDER_STATUS_TOOL => {
            // Only the order id: the model-facing definition here has no
            // waiting or paging, and the projection applies its own cap.
            let dispatch_args = json!({"order_id": arguments.get("order_id")});
            match crate::tools::dispatch(state, "get_order", dispatch_args, None).await {
                Ok(out) => stamp_as_of(state, project_order_status(&out.data)).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        CREATE_ORDER_TOOL => {
            match crate::tools::dispatch(state, "create_order", arguments.clone(), None).await {
                // Creation itself is unpaid, so nothing is recorded against
                // the ledger — pay_order settles (and accounts for) it.
                Ok(out) => project_order_status(&out.data).to_string(),
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        PAY_ORDER_TOOL => {
            if ledger.remaining_usd() <= 0.0 {
                return json!({
                    "error": format!(
                        "spend cap exhausted: this request's ${:.2} allowance is spent",
                        ledger.cap_usd
                    )
                })
                .to_string();
            }
            // Same soft gate against the key's persistent budget: a
            // redemption's amount is knowable only after the fact, so an
            // exhausted budget refuses up front and the actual amount is
            // recorded after.
            if let Some(key) = read_key(state, key_id) {
                if key.remaining_today_usd_micros() == Some(0) {
                    return json!({
                        "error": format!(
                            "key budget exhausted: this key's ${:.2} daily budget is \
                             spent — it resets at the wallet's local midnight, and the \
                             wallet owner can raise it from the wallet dashboard",
                            cents_to_usd(key.daily_budget_usd_cents.unwrap_or(0))
                        )
                    })
                    .to_string();
                }
            }
            match crate::tools::dispatch(state, "pay_order", arguments.clone(), None).await {
                Ok(out) => {
                    // What the redemption actually applied counts against
                    // the allowance — knowable only after the fact.
                    if let Some(cents) = out
                        .data
                        .get("amount_redeemed_cents")
                        .and_then(Value::as_f64)
                    {
                        ledger.record(cents / 100.0);
                        record_key_budget(state, key_id, cents / 100.0);
                    }
                    let key = read_key(state, key_id);
                    project_pay_order(&out.data, ledger, key.as_ref()).to_string()
                }
                Err(e) => json!({"error": e.to_string()}).to_string(),
            }
        }
        BUY_CREDITS_TOOL => {
            let amount_usd = arguments
                .get("amount_usd")
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN);
            if let Err(reason) = ledger.try_spend(amount_usd) {
                return json!({"error": reason}).to_string();
            }
            // The amount is in the arguments, so the key budget reserves up
            // front too — atomically, so parallel requests on the same key
            // can't both squeeze through the last dollar.
            if let Err(reason) = reserve_key_budget(state, key_id, amount_usd) {
                ledger.release(amount_usd);
                return json!({"error": reason}).to_string();
            }
            match crate::tools::dispatch(state, "buy", arguments.clone(), None).await {
                Ok(out) => {
                    // `buy`'s soft-error shapes mean the payment was NOT
                    // sent (order created but unpaid) — nothing left the
                    // wallet, so the reservation goes back.
                    if out.data.get("error").is_some() {
                        ledger.release(amount_usd);
                        release_key_budget(state, key_id, amount_usd);
                    }
                    let key = read_key(state, key_id);
                    project_buy(&out.data, amount_usd, ledger, key.as_ref()).to_string()
                }
                Err(e) => {
                    // Hard errors fire before any payment is broadcast
                    // (argument/order-creation failures) — release too.
                    ledger.release(amount_usd);
                    release_key_budget(state, key_id, amount_usd);
                    json!({"error": e.to_string()}).to_string()
                }
            }
        }
        _ => json!({"error": format!("unknown tool '{name}'")}).to_string(),
    }
}

// ---------------------------------------------------------------------------
// POST /v1/chat/completions
// ---------------------------------------------------------------------------

/// `messages` is deserialized as raw JSON rather than a strict typed
/// struct: a tool-calling conversation needs shapes plain `{role,
/// content}` can't carry (an assistant's own tool-call turn, a tool's
/// result keyed by `tool_call_id`), and — since this endpoint's own
/// agentic loop appends its own assistant/tool turns to the *same*
/// messages list before looping — one untyped representation for "the
/// caller's messages" and "what the loop appends" is simpler than two.
/// `normalize_message` is where the actual field-level handling lives.
#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<Value>,
    #[serde(default)]
    stream: bool,
    /// Caller-supplied tool definitions switch the request into
    /// **passthrough mode**: the server-side roster (`run_python`, wallet
    /// tools, listing tools) is not advertised, the caller's definitions
    /// are forwarded to the listing verbatim, and any tool_calls the model
    /// emits come back to the caller unexecuted (`finish_reason:
    /// "tool_calls"`) — the caller owns the conversation history, so it
    /// must own tool execution too, or rounds it never witnessed would
    /// vanish from every later request. Absent (or empty), the endpoint
    /// keeps its original transparent server-side loop.
    #[serde(default)]
    tools: Option<Vec<Value>>,
    /// Forwarded with the caller's tools; ignored without them (the
    /// server-side loop sets its own).
    #[serde(default)]
    tool_choice: Option<Value>,
    /// The caller's conversation key, if it sends one (OpenRouter's name).
    #[serde(default)]
    session_id: Option<Value>,
    /// Alternative conversation key (OpenAI's name; `promptCacheKey` is
    /// what the AI SDK emits when a provider enables cache keys).
    #[serde(default, alias = "promptCacheKey")]
    prompt_cache_key: Option<Value>,
    /// Set from [`TOOLS_HEADER`]: no server-side roster for this request.
    #[serde(skip)]
    plain: bool,
}

impl ChatCompletionRequest {
    /// Passthrough mode is opted into by sending a non-empty `tools` array
    /// — the shape every OpenAI-style agent client (opencode/norm included)
    /// produces when it has an executor of its own. A bare `tools: []`
    /// stays in server mode: some SDKs emit the empty array for plain chat.
    /// A [`TOOLS_HEADER`] plain request without tools of its own is a
    /// passthrough turn with none (`Some(&[])`), never the server loop.
    fn client_tools(&self) -> Option<&[Value]> {
        self.tools
            .as_deref()
            .filter(|t| !t.is_empty())
            .or(self.plain.then_some(&[][..]))
    }
}

/// Anthropic accepts at most 4 `cache_control` breakpoints per request, and
/// the AI Inference listing adds one of its own (on the newest message) for
/// `anthropic/*` models — so at most this many client markers are forwarded.
const MAX_CLIENT_CACHE_MARKERS: usize = 3;

/// A text content part, keeping the client's `cache_control` breakpoint.
fn text_part(text: &str, cache_control: Option<&Value>) -> Value {
    let mut part = json!({"type": "text", "text": text});
    if let Some(marker) = cache_control {
        part["cache_control"] = marker.clone();
    }
    part
}

/// `content` for the buyer note. A plain string stays a string — unless
/// the message itself carries a `cache_control` (how OpenAI-compatible
/// clients such as norm mark single-text messages), which becomes a
/// one-part array so the breakpoint reaches OpenRouter in the shape it
/// reads. Multipart content stays multipart: text parts pass through with
/// their `cache_control`, instead of being glued into one string with no
/// separator (which dropped every breakpoint and silently changed the
/// prompt). Non-text parts are dropped — downstream is text-only.
fn normalize_content(entry: &Value) -> Option<Value> {
    let message_marker = entry.get("cache_control").filter(|v| v.is_object());
    match entry.get("content")? {
        Value::String(text) => Some(match message_marker {
            Some(marker) => json!([text_part(text, Some(marker))]),
            None => json!(text),
        }),
        Value::Array(parts) => {
            let texts: Vec<Value> = parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| {
                    let text = p.get("text").and_then(Value::as_str)?;
                    Some(text_part(
                        text,
                        p.get("cache_control").filter(|v| v.is_object()),
                    ))
                })
                .collect();
            (!texts.is_empty()).then_some(Value::Array(texts))
        }
        _ => None,
    }
}

/// Drop client `cache_control` markers beyond [`MAX_CLIENT_CACHE_MARKERS`],
/// keeping the earliest: the long, stable opening (system prompt, early
/// history) is what caching pays for, and the newest message is where the
/// listing places its own marker anyway.
fn cap_cache_markers(messages: &mut [Value]) {
    let mut kept = 0;
    for message in messages.iter_mut() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            let Some(obj) = part.as_object_mut() else {
                continue;
            };
            if obj.contains_key("cache_control") {
                if kept < MAX_CLIENT_CACHE_MARKERS {
                    kept += 1;
                } else {
                    obj.remove("cache_control");
                }
            }
        }
    }
}

/// Keeps `role` plus whichever of `content` / `tool_calls` / `tool_call_id`
/// are present and well-formed — mirroring the marketplace listing's own
/// `coerce_message` so a message survives the round trip through both
/// sides unchanged. `None` for an entry with no role, or with none of the
/// three payload shapes (nothing worth sending).
fn normalize_message(entry: &Value) -> Option<Value> {
    let role = entry.get("role")?.as_str()?;

    let mut out = serde_json::Map::new();
    out.insert("role".to_string(), json!(role));

    if let Some(content) = normalize_content(entry) {
        out.insert("content".to_string(), content);
    }
    if let Some(tool_calls) = entry
        .get("tool_calls")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    {
        out.insert("tool_calls".to_string(), tool_calls.clone());
    }
    if let Some(tool_call_id) = entry.get("tool_call_id").and_then(Value::as_str) {
        out.insert("tool_call_id".to_string(), json!(tool_call_id));
    }

    if !out.contains_key("content")
        && !out.contains_key("tool_calls")
        && !out.contains_key("tool_call_id")
    {
        return None;
    }
    Some(Value::Object(out))
}

fn normalize_messages(raw: &[Value]) -> Result<Vec<Value>, OpenAiError> {
    let mut messages: Vec<Value> = raw.iter().filter_map(normalize_message).collect();
    cap_cache_markers(&mut messages);
    if messages.is_empty() {
        return Err(OpenAiError::InvalidRequest(
            "messages must contain at least one usable entry".into(),
        ));
    }
    Ok(messages)
}

/// The caller's conversation key: body `session_id`, then the
/// [`SESSION_ID_HEADER`] header, then `prompt_cache_key` — OpenRouter's own
/// precedence. Blank values don't count.
fn client_conversation_key(req: &ChatCompletionRequest, headers: &HeaderMap) -> Option<String> {
    let clean = |v: &str| Some(v.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    req.session_id
        .as_ref()
        .and_then(Value::as_str)
        .and_then(clean)
        .or_else(|| {
            headers
                .get(SESSION_ID_HEADER)
                .and_then(|h| h.to_str().ok())
                .and_then(clean)
        })
        .or_else(|| {
            req.prompt_cache_key
                .as_ref()
                .and_then(Value::as_str)
                .and_then(clean)
        })
}

/// Opaque, stable `session_id` for one client conversation:
/// HMAC-SHA256(per-install secret, key), hex (64 chars, under the 256 the
/// listing accepts). Every Overpay buyer shares one OpenRouter account and
/// the id lands in Overpay's DB and OpenRouter's logs, so it must be unique
/// across buyers, reveal nothing about the wallet, and not be linkable to
/// the client's own id — hence keyed by a secret, not a plain hash.
fn derive_session_id(secret: &[u8], client_key: &str) -> String {
    crate::state::session_label(secret, client_key)
}

/// The `session_id` this request's inference orders should carry, or
/// `None`. With a client conversation key: its HMAC. Without one: a random
/// id for the server-side loop (so at least that request's own orders stick
/// together), nothing for passthrough (OpenRouter's opening-message hash
/// still works). Never a per-wallet constant, which would merge — and link —
/// every conversation.
fn request_session_id(ctx: &Ctx, client_key: Option<&str>, passthrough: bool) -> Option<String> {
    if !ctx.send_session_id {
        return None;
    }
    match client_key {
        Some(key) => {
            let secret = ctx.mcp.db.lock().ok()?.session_id_secret().ok()?;
            Some(derive_session_id(&secret, key))
        }
        None if passthrough => None,
        None => {
            let mut bytes = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
            Some(hex::encode(bytes))
        }
    }
}

/// Add this request's `session_id` to an inference buyer note. OpenRouter
/// listing orders only — `run_python` and listing tools still reject
/// unknown buyer-note keys.
fn with_session_id(mut buyer_note: Value, ctx: &Ctx) -> Value {
    if let Some(id) = &ctx.session_id {
        buyer_note["session_id"] = json!(id);
    }
    buyer_note
}

async fn chat_completions(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    Json(mut req): Json<ChatCompletionRequest>,
) -> Response {
    let (mcp, can_spend, key_id) = match authenticate_provider_key(&ctx.mcp, &headers) {
        Ok(auth) => auth,
        Err(e) => return e.into_response(),
    };
    let request_spend_limit_usd = match usd_header(&headers, SPEND_LIMIT_HEADER) {
        Ok(limit) => limit,
        Err(e) => return e.into_response(),
    };
    let request_max_usd = match usd_header(&headers, REQUEST_MAX_HEADER) {
        Ok(max) => max,
        Err(e) => return e.into_response(),
    };
    req.plain = match plain_header(&headers) {
        Ok(plain) => plain,
        Err(e) => return e.into_response(),
    };
    let mut ctx = Ctx {
        mcp,
        can_spend,
        key_id,
        request_spend_limit_usd,
        request_max_usd,
        ..ctx
    };
    let client_key = client_conversation_key(&req, &headers);
    ctx.session_id = request_session_id(&ctx, client_key.as_deref(), req.client_tools().is_some());
    // Label every order this request places with the session it belongs
    // to, so the session's orders can be listed and totalled later. A
    // harness whose subagents run under their own conversation keys names
    // the session they roll up to in [`ORDER_SESSION_HEADER`]. Unlike the
    // OpenRouter `session_id` this needs no flag: the label is not part of
    // any buyer note, and a marketplace that predates it ignores it.
    let order_session = headers
        .get(ORDER_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or(client_key)
        .and_then(|key| ctx.mcp.order_session_label(&key));
    ctx.mcp = ctx.mcp.with_order_session(order_session);
    // The client says this request may spend nothing (e.g. a conversation
    // whose budget is used up): refuse before any order — each chat turn is
    // itself a paid order.
    if let Some(limit) = ctx.request_spend_limit_usd {
        if limit <= 0.0 {
            return OpenAiError::limit(
                ErrorCode::BudgetExhausted,
                "This conversation's spending budget is used up, so nothing was sent or \
                 charged. Raise it (norm: /budget) or start a new conversation.",
            )
            .into_response();
        }
    }
    // The daily budget bounds *everything* the key costs — each chat turn
    // is itself a paid order — so an exhausted key refuses cleanly before
    // any order is placed rather than erroring mid-conversation.
    if let Some(exhausted) = exhausted_key_budget(&ctx.mcp, ctx.key_id.as_deref()) {
        return exhausted.into_response();
    }
    if let Err(e) = validate_request(&ctx.mcp, &req).await {
        return e.into_response();
    }

    if req.stream {
        stream_chat_completion(ctx, req)
    } else {
        match buffered_chat_completion(&ctx, req).await {
            Ok(resp) => Json(resp).into_response(),
            Err(e) => e.into_response(),
        }
    }
}

/// Check an OpenAI-compatible bearer credential and return state pinned to
/// its wallet, plus whether the key's scopes allow the wallet spending
/// tools and (when they do) the key id the spending budget is accounted
/// against. Provider key verifiers live in SQLite, so a database copy does
/// not reveal usable spending credentials.
fn authenticate_provider_key(
    state: &McpState,
    headers: &HeaderMap,
) -> Result<(McpState, bool, Option<String>), OpenAiError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| OpenAiError::Unauthorized("missing provider API key".into()))?;
    let key = state
        .db
        .lock()
        .map_err(|e| OpenAiError::internal(format!("db mutex: {e}")))?
        .read_provider_key_auth(value)
        .map_err(|e| OpenAiError::internal(format!("provider key lookup: {e}")))?
        .ok_or_else(|| OpenAiError::Unauthorized("invalid provider API key".into()))?;
    let can_spend = key.can_spend();
    Ok((state.with_npub(Some(key.npub)), can_spend, Some(key.id)))
}

async fn validate_request(
    state: &McpState,
    req: &ChatCompletionRequest,
) -> Result<(), OpenAiError> {
    if req.messages.is_empty() {
        return Err(OpenAiError::InvalidRequest(
            "messages must contain at least one entry".into(),
        ));
    }
    // Accepted unconditionally, without a live catalog fetch -- see
    // `DEFAULT_MODEL`'s doc comment for why this needs to work even when
    // Overpay/the listing can't be reached to validate a real model id.
    if req.model == DEFAULT_MODEL {
        return Ok(());
    }
    let models = resolve_models(state).await?;
    if !models.iter().any(|m| m == &req.model) {
        return Err(OpenAiError::InvalidRequest(format!(
            "The model `{}` does not exist or is not available. \
             See GET /v1/models for the supported list.",
            req.model
        )));
    }
    Ok(())
}

// ---- shared: place + pay for any order, poll it to a terminal status ----

/// Create and pay for an order against any listing this endpoint knows
/// about, via merchant credits under `seller_slug`. Shared by the
/// inference turn and each `run_python` tool execution — the only thing
/// that differs between them is which listing/seller/buyer_note is used.
async fn place_and_pay_order(
    state: &McpState,
    auth: &OwnedAuth,
    listing_id: &str,
    seller_slug: &str,
    buyer_note: &Value,
    key_id: Option<&str>,
    cap: Option<TurnCap>,
) -> Result<(String, f64), OpenAiError> {
    // Strings pass through verbatim, matching the MCP `create_order`
    // convention — a `buyer_input :text` listing's bot reads the note as
    // plain text, and JSON-encoding would hand it literal quotes.
    let note_str = match buyer_note {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other)
            .map_err(|e| OpenAiError::internal(format!("could not encode buyer_note: {e}")))?,
    };

    // A metered inference turn: authorize what it needs up front (or the
    // seller's exposure guard refuses it), never more than the buyer's cap,
    // and refuse here — before any order — a turn the cap can't cover.
    if seller_slug == INFERENCE_SELLER_SLUG {
        match inference_authorization(state, listing_id, buyer_note, cap).await {
            Some(TurnAuthorization::OverCap {
                needed_cents,
                input_tokens,
                model,
            }) => {
                let cap = cap.expect("OverCap only with a cap");
                return Err(cap.exceeded(
                    &format!(
                        "This message (about {} tokens of context on {model})",
                        group_thousands(input_tokens)
                    ),
                    needed_cents,
                ));
            }
            Some(TurnAuthorization::Authorize {
                cents,
                above_default,
            }) => {
                match place_authorized_order(state, auth, listing_id, &note_str, cents, key_id)
                    .await
                {
                    // Credits don't cover a hold above the default: fall
                    // through to the default authorization and let the
                    // seller judge the turn, rather than refusing one that
                    // might still fit. (A hold at or below the default has
                    // nothing smaller to fall back to.)
                    Err(OpenAiError::PaymentRequired(_)) if above_default => {}
                    other => return other,
                }
            }
            Some(TurnAuthorization::Default) | None => {}
        }
    }

    let sdk = state.overpay.sdk();
    let sdk_auth = auth.as_auth();
    let order = sdk
        .create_unpaid_order(&new_order(state, listing_id, &note_str), sdk_auth)
        .await?;
    let order_id = order
        .get("data")
        .and_then(|d| d.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| OpenAiError::internal("create_order response missing id"))?
        .to_string();
    // A fixed-price purchase (a tool listing) over the cap: refuse before
    // paying. The created order stays unpaid and lapses on its own.
    if let Some(cap) = cap {
        let total = order
            .pointer("/data/total_usd_cents")
            .and_then(Value::as_f64)
            .map(|c| c.ceil() as i64);
        if let Some(total) = total.filter(|t| *t > cap.cents) {
            return Err(cap.exceeded("This purchase", total));
        }
    }

    let redemption = sdk
        .pay_with_credits(seller_slug, &order_id, sdk_auth)
        .await
        .map_err(pay_error)?;

    // The endpoint's own operating spend counts against the key's daily
    // budget too — a budget is a bound on what the key costs per day, not
    // just on what the wallet tools move. (The per-request SpendLedger
    // deliberately still excludes it: iterations bound per-request
    // operating spend.) Recorded after the fact like a redemption — at
    // the gross deposit, which is all that's knowable at pay time; a
    // metered listing settles below it after delivery, so callers hand
    // the returned cents to [`net_key_budget_from_delivery`] once they
    // hold the terminal snapshot.
    let redeemed = Some(redemption.amount_redeemed_cents.as_f64());
    Ok((order_id, record_redeemed(state, key_id, redeemed)))
}

/// Count a redemption against the key's daily budget; returns it in cents,
/// sub-cent fractions kept (0 when the API didn't say).
fn record_redeemed(state: &McpState, key_id: Option<&str>, redeemed: Option<f64>) -> f64 {
    match redeemed {
        Some(cents) => {
            record_key_budget(state, key_id, cents / 100.0);
            cents
        }
        None => 0.0,
    }
}

/// An order that couldn't be paid, as the error the caller relays: what
/// happened and how to load credits.
fn pay_error(e: PayError) -> OpenAiError {
    match e {
        PayError::InsufficientCredits {
            authorization_cents,
            body,
        } => OpenAiError::PaymentRequired(format!(
            "not enough merchant credits to authorize {} for this turn ({body}) — {LOAD_CREDITS_HINT}",
            fmt_usd_cents(authorization_cents)
        )),
        PayError::NotSettled { message, .. } => OpenAiError::PaymentRequired(format!(
            "{} — {LOAD_CREDITS_HINT}",
            message.as_deref().unwrap_or("insufficient Overpay merchant credits")
        )),
        PayError::Api(e) => e.into(),
        other => OpenAiError::UpstreamFailure(other.to_string()),
    }
}

/// Create and pay an order with a buyer-set authorization in one request
/// (Rails requires both together). Same contract as
/// [`place_and_pay_order`]; uncovered credits are `PaymentRequired`.
async fn place_authorized_order(
    state: &McpState,
    auth: &OwnedAuth,
    listing_id: &str,
    note_str: &str,
    authorization_cents: i64,
    key_id: Option<&str>,
) -> Result<(String, f64), OpenAiError> {
    let settled = state
        .overpay
        .sdk()
        .create_paid_order(
            &new_order(state, listing_id, note_str),
            authorization_cents,
            auth.as_auth(),
        )
        .await
        .map_err(pay_error)?;
    let redeemed = settled.amount_redeemed_cents.as_ref().map(Cents::as_f64);
    let redeemed_cents = record_redeemed(state, key_id, redeemed);
    Ok((settled.order_id, redeemed_cents))
}

/// The order a request places: its listing and note, filed under the
/// request's conversation (`client_session_id`) when it named one.
fn new_order(state: &McpState, listing_id: &str, note: &str) -> CreateOrder {
    let mut order = CreateOrder::new(listing_id).buyer_note(note);
    order.client_session_id.clone_from(&state.order_session);
    order
}

/// What to do with an inference turn the seller rejected as
/// `authorization_too_low` (see [`rejected_turn`]).
enum RejectedTurn {
    /// Re-place the turn with this authorization: it fits the buyer's cap.
    Retry(i64),
    /// It doesn't: the refusal, in terms of the buyer's own limit.
    Fail(OpenAiError),
}

/// A terminal inference order the seller rejected because its
/// authorization was too low. The authorization is owallet's choice, sized
/// from the rate card — the buyer only ever set a per-message limit or a
/// conversation budget — so a turn that needs more but still fits under
/// that cap is re-placed (once: `may_retry`; and only for more than was
/// already held, so a seller that keeps asking can't loop), and one that
/// doesn't is refused naming the buyer's limit, not an authorization they
/// never saw. `None` for anything else, which the caller reports as before.
fn rejected_turn(
    snap: &Value,
    cap: Option<TurnCap>,
    authorized_cents: f64,
    buyer_note: &Value,
    may_retry: bool,
) -> Option<RejectedTurn> {
    if order_status(snap) != Some("rejected") {
        return None;
    }
    let rejection = snap.get("data").unwrap_or(snap).get("rejection")?;
    if rejection.get("reason_code").and_then(Value::as_str) != Some("authorization_too_low") {
        return None;
    }
    let required = rejection
        .get("required_authorization_cents")
        .and_then(Value::as_f64)?
        .ceil() as i64;
    let fits = !matches!(cap, Some(cap) if required > cap.cents);
    if fits {
        return (may_retry && required as f64 > authorized_cents)
            .then_some(RejectedTurn::Retry(required));
    }
    let cap = cap?;
    let model = buyer_note
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("this model");
    let what = match turn_input_tokens(buyer_note) {
        Some(tokens) => format!(
            "This message (about {} tokens of context on {model})",
            group_thousands(tokens)
        ),
        None => format!("This message on {model}"),
    };
    Some(RejectedTurn::Fail(cap.exceeded(&what, required)))
}

/// Re-place an inference turn with `authorization_cents` (see
/// [`rejected_turn`]).
async fn replace_with_authorization(
    state: &McpState,
    auth: &OwnedAuth,
    listing_id: &str,
    buyer_note: &Value,
    authorization_cents: i64,
    key_id: Option<&str>,
) -> Result<(String, f64), OpenAiError> {
    let note_str = serde_json::to_string(buyer_note)
        .map_err(|e| OpenAiError::internal(format!("could not encode buyer_note: {e}")))?;
    place_authorized_order(
        state,
        auth,
        listing_id,
        &note_str,
        authorization_cents,
        key_id,
    )
    .await
}

/// Place an inference turn and wait for it to end, re-placing it once
/// when the seller asks for an authorization that fits the buyer's cap
/// ([`rejected_turn`]). Returns the final order's id, deposit and terminal
/// snapshot, its deposit already netted out of the key budget.
async fn run_inference_order(
    ctx: &Ctx,
    auth: &OwnedAuth,
    listing_id: &str,
    buyer_note: &Value,
) -> Result<(String, f64, Value), OpenAiError> {
    let cap = turn_cap(ctx);
    let key_id = ctx.key_id.as_deref();
    let (mut order_id, mut redeemed_cents) = place_and_pay_order(
        &ctx.mcp,
        auth,
        listing_id,
        INFERENCE_SELLER_SLUG,
        buyer_note,
        key_id,
        cap,
    )
    .await?;
    let mut may_retry = true;
    loop {
        let snap =
            wait_for_order_terminal(&ctx.mcp, auth, &order_id, ctx.timeout, ctx.poll).await?;
        net_key_budget_from_delivery(&ctx.mcp, key_id, &snap, redeemed_cents);
        match rejected_turn(&snap, cap, redeemed_cents, buyer_note, may_retry) {
            Some(RejectedTurn::Retry(cents)) => {
                may_retry = false;
                (order_id, redeemed_cents) = replace_with_authorization(
                    &ctx.mcp, auth, listing_id, buyer_note, cents, key_id,
                )
                .await?;
            }
            Some(RejectedTurn::Fail(e)) => return Err(e),
            None => return Ok((order_id, redeemed_cents, snap)),
        }
    }
}

/// `$X.YZ` for whole cents.
fn fmt_usd_cents(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// `140000` → `"140,000"`.
fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Mirrors the AI Inference listing's exposure guard: input bytes per token.
const INFERENCE_INPUT_BYTES_PER_TOKEN: f64 = 3.0;
/// Output a sized turn is authorized for when the request sets no lower
/// `max_tokens`. The guard caps a turn's output at whatever its
/// authorization has left after the input, so authorizing only the
/// guard's 256-token floor would truncate every long-context reply. The
/// charge is the actual cost; the rest of the hold goes back as credits.
const INFERENCE_OUTPUT_ALLOWANCE_TOKENS: f64 = 8192.0;
/// Mirrors the guard's MIN_OUTPUT_TOKENS: the reply it reserves before it
/// will run a turn at all, so the least a turn can be authorized for.
const INFERENCE_MIN_OUTPUT_TOKENS: f64 = 256.0;
/// How long a fetched listing (its variants' rate cards) is reused.
const LISTING_RATES_TTL: Duration = Duration::from_secs(300);

static LISTING_RATES: std::sync::Mutex<Option<(String, Instant, Value)>> =
    std::sync::Mutex::new(None);

/// Forget the cached listing. Tests share this process-wide slot, and a
/// mock server can reuse a port another test's server just released — so
/// its key — and be answered with that test's listing.
#[cfg(test)]
fn clear_listing_rates() {
    if let Ok(mut c) = LISTING_RATES.lock() {
        *c = None;
    }
}

/// The most one order may authorize or cost in this request: the buyer's
/// per-message limit ([`REQUEST_MAX_HEADER`]) or the conversation's
/// remaining budget ([`SPEND_LIMIT_HEADER`]), whichever is lower.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TurnCap {
    pub cents: i64,
    pub source: CapSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapSource {
    PerMessage,
    Conversation,
}

impl TurnCap {
    /// "your $0.25 per-message limit" / "this conversation's remaining
    /// $0.10 budget".
    fn describe(&self) -> String {
        match self.source {
            CapSource::PerMessage => {
                format!("your {} per-message limit", fmt_usd_cents(self.cents))
            }
            CapSource::Conversation => format!(
                "this conversation's remaining {} budget",
                fmt_usd_cents(self.cents)
            ),
        }
    }

    /// The refusal for an order that would need `needed_cents`.
    fn exceeded(&self, what: &str, needed_cents: i64) -> OpenAiError {
        OpenAiError::limit(
            ErrorCode::RequestLimitExceeded,
            format!(
                "{what} needs at least {} — over {}. Nothing was sent or charged. {RAISE_LIMIT_HINT}",
                fmt_usd_cents(needed_cents),
                self.describe()
            ),
        )
    }
}

/// The cap for this request, from its headers (see [`TurnCap`]).
fn turn_cap(ctx: &Ctx) -> Option<TurnCap> {
    lower_cap(ctx.request_max_usd, ctx.request_spend_limit_usd)
}

/// The lower of a per-message limit and a conversation's remaining budget
/// (USD), as a [`TurnCap`] in whole cents.
fn lower_cap(per_message_usd: Option<f64>, conversation_usd: Option<f64>) -> Option<TurnCap> {
    let cents = |usd: f64| (usd * 100.0).floor().max(0.0) as i64;
    let per = per_message_usd.map(|usd| TurnCap {
        cents: cents(usd),
        source: CapSource::PerMessage,
    });
    let conv = conversation_usd.map(|usd| TurnCap {
        cents: cents(usd),
        source: CapSource::Conversation,
    });
    match (per, conv) {
        (Some(p), Some(c)) => Some(if c.cents < p.cents { c } else { p }),
        (p, c) => p.or(c),
    }
}

/// What an inference turn should authorize.
#[derive(Debug, PartialEq)]
enum TurnAuthorization {
    /// The listing's default authorization covers the turn (and fits the
    /// cap): send none — the pre-metering request shape.
    Default,
    /// Create and pay with this authorization. `above_default` marks a
    /// hold larger than the default, which may fall back to the default
    /// when credits can't cover it.
    Authorize { cents: i64, above_default: bool },
    /// Even the least the seller runs this turn for (its input plus a
    /// minimal reply, or the model's minimum commitment) is over the cap.
    OverCap {
        needed_cents: i64,
        input_tokens: u64,
        model: String,
    },
}

/// The authorization an inference turn needs, sized from the model's
/// published rate card and bounded by `cap`. `None` when the listing, the
/// model or its rates are unknown — the turn is then placed as before.
async fn inference_authorization(
    state: &McpState,
    listing_id: &str,
    buyer_note: &Value,
    cap: Option<TurnCap>,
) -> Option<TurnAuthorization> {
    // Keyed by marketplace too: listing ids repeat across environments
    // (and across test mock servers).
    let key = format!("{}#{listing_id}", state.overpay.base_url());
    let cached = LISTING_RATES.lock().ok().and_then(|c| {
        c.as_ref()
            .filter(|(k, at, _)| *k == key && at.elapsed() < LISTING_RATES_TTL)
            .map(|(_, _, v)| v.clone())
    });
    let listing = match cached {
        Some(v) => v,
        None => {
            let v = state.overpay.get_listing_value(listing_id).await.ok()?;
            if let Ok(mut c) = LISTING_RATES.lock() {
                *c = Some((key, Instant::now(), v.clone()));
            }
            v
        }
    };
    size_inference_authorization(&listing, buyer_note, cap.map(|c| c.cents))
}

/// The seller guard's estimate of a turn's prompt: its messages and tools
/// as JSON bytes, three to a token.
fn turn_input_tokens(buyer_note: &Value) -> Option<u64> {
    let bytes = serde_json::to_string(&json!([
        buyer_note.get("messages").cloned().unwrap_or(Value::Null),
        buyer_note.get("tools").cloned().unwrap_or(Value::Null),
    ]))
    .ok()?
    .len() as f64;
    Some((bytes / INFERENCE_INPUT_BYTES_PER_TOKEN).ceil() as u64)
}

/// Pure sizing half of [`inference_authorization`]: the seller guard's
/// arithmetic (input at the model's rate card, its long-context tier when
/// the prompt reaches one, plus output, times the markup) against the
/// listing's default authorization, its bounds, and the buyer's cap.
fn size_inference_authorization(
    listing: &Value,
    buyer_note: &Value,
    cap_cents: Option<i64>,
) -> Option<TurnAuthorization> {
    let data = listing.get("data").unwrap_or(listing);
    if data.get("pricing_mode").and_then(Value::as_str) != Some("metered") {
        return None;
    }
    let model = buyer_note.get("model").and_then(Value::as_str)?;
    let variant = data
        .get("variants")?
        .as_array()?
        .iter()
        .find(|v| v.get("key").and_then(Value::as_str) == Some(model))?;
    let rates = variant.get("rate_card")?;
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);

    let input_tokens = turn_input_tokens(buyer_note)? as f64;

    let (mut input_rate, mut output_rate) = (
        num(rates, "input_cents_per_mtok")?,
        num(rates, "output_cents_per_mtok")?,
    );
    if let Some(tiers) = rates.get("long_context").and_then(Value::as_array) {
        for tier in tiers {
            if num(tier, "min_input_tokens").is_some_and(|min| input_tokens >= min) {
                input_rate = num(tier, "input_cents_per_mtok").unwrap_or(input_rate);
                output_rate = num(tier, "output_cents_per_mtok").unwrap_or(output_rate);
            }
        }
    }
    let output_tokens = buyer_note
        .get("max_tokens")
        .and_then(Value::as_f64)
        .filter(|t| *t > 0.0)
        .map_or(INFERENCE_OUTPUT_ALLOWANCE_TOKENS, |t| {
            t.min(INFERENCE_OUTPUT_ALLOWANCE_TOKENS)
        });
    let markup = 1.0 + num(rates, "markup").unwrap_or(0.2);
    let input_cost = input_rate * input_tokens / 1e6 + num(rates, "request_cents").unwrap_or(0.0);
    // What a roomy reply needs, and the least the seller's guard runs the
    // turn for at all (its MIN_OUTPUT_TOKENS reserve).
    let wanted = ((input_cost + output_rate * output_tokens / 1e6) * markup).ceil();
    let least = ((input_cost + output_rate * INFERENCE_MIN_OUTPUT_TOKENS / 1e6) * markup).ceil();

    let min =
        num(variant, "min_authorization_cents").or_else(|| num(data, "min_authorization_cents"));
    let max =
        num(variant, "max_authorization_cents").or_else(|| num(data, "max_authorization_cents"));
    let mut default = num(data, "price_cents").unwrap_or(0.0);
    if let Some(min) = min {
        default = default.max(min);
    }
    if let Some(max) = max {
        default = default.min(max);
    }
    let above_default = wanted > default;
    let want = if above_default {
        max.map_or(wanted, |max| wanted.min(max.floor()))
    } else {
        default
    };

    let Some(cap) = cap_cents.map(|c| c as f64) else {
        return Some(if above_default {
            TurnAuthorization::Authorize {
                cents: want.max(1.0) as i64,
                above_default,
            }
        } else {
            TurnAuthorization::Default
        });
    };
    // The floor no authorization may go below: the turn's own minimum, the
    // model's advertised minimum commitment, and one cent.
    let floor = least.max(min.unwrap_or(1.0)).max(1.0);
    if floor > cap {
        return Some(TurnAuthorization::OverCap {
            needed_cents: floor as i64,
            input_tokens: input_tokens as u64,
            model: model.to_string(),
        });
    }
    Some(if want <= cap {
        if above_default {
            TurnAuthorization::Authorize {
                cents: want as i64,
                above_default,
            }
        } else {
            TurnAuthorization::Default
        }
    } else {
        // The cap fits the turn, but not the full reply allowance (or the
        // listing's default): authorize exactly the cap.
        TurnAuthorization::Authorize {
            cents: cap as i64,
            above_default: cap > default,
        }
    })
}

/// Net a metered order's settlement refund back out of the key's daily
/// budget. The pay step records the gross deposit; a metered listing
/// (AI Inference) settles the order down to its actual cost
/// right after delivery and states that final `charged_cents` in the
/// delivered payload, so the difference goes back to the budget — the
/// budget stays a bound on what the key actually cost, not on gross
/// deposits. A delivery without `charged_cents` (run_python, listing
/// tools, sellers that don't meter) nets nothing, which errs on the
/// conservative side; the upstream-error payload carries
/// `charged_cents: 0` alongside its credit refund, so a failed turn
/// hands its whole deposit back here too.
fn net_key_budget_from_delivery(
    state: &McpState,
    key_id: Option<&str>,
    snap: &Value,
    redeemed_cents: f64,
) {
    let Some(id) = key_id else { return };
    if redeemed_cents <= 0.0 {
        return;
    }
    // A rejected order's credits are released in full: none of it counts.
    if order_status(snap) == Some("rejected") {
        if let Ok(db) = state.db.lock() {
            let _ = db.release_provider_key_spend(id, cents_to_micros(redeemed_cents));
        }
        return;
    }
    let Ok(inner) = delivered_content_json(snap) else {
        return;
    };
    let Some(charged) = inner.get("charged_cents").and_then(Value::as_f64) else {
        return;
    };
    // Micro-dollars, the budget's unit: a sub-cent charge nets exactly.
    let refund = cents_to_micros((redeemed_cents - charged.max(0.0)).clamp(0.0, redeemed_cents));
    if refund <= 0 {
        return;
    }
    if let Ok(db) = state.db.lock() {
        let _ = db.release_provider_key_spend(id, refund);
    }
}

/// An order snapshot with a file-delivered result inlined: once the order
/// is `delivered`, Rails may hand back a `delivered_content_url` (an Active
/// Storage link) instead of the content itself. Every /v1 parser reads
/// inline `delivered_content`, so fetch the file and put it there — before,
/// these replies failed as "order has no delivered_content". Pending,
/// failed and already-inline snapshots pass through untouched. That logic
/// now lives in the SDK (`overpay_sdk::flows::resolve_delivered`, used by
/// every `OrderWaiter` here); this wrapper keeps the tests that pin it.
#[cfg(test)]
async fn get_order_resolved(
    state: &McpState,
    auth: &OwnedAuth,
    order_id: &str,
) -> Result<Value, OverpayError> {
    overpay_sdk::flows::get_order_resolved(state.overpay.sdk(), order_id, auth.as_auth()).await
}

/// Poll an order silently until it reaches a terminal status. Used by the
/// buffered path and by every `run_python` tool execution (which never
/// streams — the caller only sees the outer inference turns' text). The
/// streaming path's own per-turn loop duplicates the polling shape rather
/// than calling this, since it also has to diff `partial_content` and
/// yield SSE events along the way.
async fn wait_for_order_terminal(
    state: &McpState,
    auth: &OwnedAuth,
    order_id: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<Value, OpenAiError> {
    let last = order_waiter(state, auth, order_id, timeout, poll)
        .wait()
        .await?;
    if last.state == WaitState::Done {
        return Ok(last.snapshot);
    }
    Err(OpenAiError::UpstreamFailure(format!(
        "order {order_id} did not complete within {}s",
        timeout.as_secs()
    )))
}

/// What one order actually cost the wallet: the seller's metered
/// `charged_cents` when the delivery states one, else the gross deposit.
/// The mirror image of the refund [`net_key_budget_from_delivery`] hands
/// back to the key budget, so the two always agree on what a turn cost.
fn net_charged_cents(snap: &Value, redeemed_cents: f64) -> f64 {
    // A rejected order releases its credits in full.
    if redeemed_cents <= 0.0 || order_status(snap) == Some("rejected") {
        return 0.0;
    }
    delivered_content_json(snap)
        .ok()
        .and_then(|inner| inner.get("charged_cents").and_then(Value::as_f64))
        .map(|charged| charged.clamp(0.0, redeemed_cents))
        .unwrap_or(redeemed_cents)
}

/// Cents as a JSON number: an integer when whole (the long-standing shape),
/// else rounded to the micro-dollar (cents to 4 places), the marketplace's
/// precision — so float noise from summing turns never leaks out.
fn cents_json(cents: f64) -> Value {
    micros_as_cents_json(cents_to_micros(cents))
}

/// Micro-dollars as a JSON cents number (see [`cents_json`]).
pub(crate) fn micros_as_cents_json(micros: i64) -> Value {
    if micros % owallet_db::MICROS_PER_CENT == 0 {
        json!(micros / owallet_db::MICROS_PER_CENT)
    } else {
        json!(micros as f64 / owallet_db::MICROS_PER_CENT as f64)
    }
}

/// Everything one chat completion spent and consumed, accumulated across
/// every order it placed — the inference turns *and* the tool calls, each
/// of which is a separately paid marketplace order. A tool call can cost
/// far more than the inference around it (image generation), so a total
/// that counted only the model turns would understate real spend badly.
///
/// Reported back on the response so a client can show what the turn
/// actually cost instead of estimating tokens × a list price it has no
/// way to know (norm's sidebar does exactly this).
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct TurnUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    /// Prompt tokens OpenRouter served from its prompt cache — the only
    /// signal of whether a conversation is actually hitting the cache.
    /// `None` = no order in the request reported it (unknown, not zero: the
    /// listing's rebuilt-from-generation usage carries no cache details).
    cached_tokens: Option<u64>,
    /// Prompt tokens written into a new cache entry (a first long turn, or a
    /// miss after the prefix changed / routing moved providers). Same
    /// unknown-vs-zero rule.
    cache_write_tokens: Option<u64>,
    /// What the turn's orders charged, in micro-dollars — integer, so
    /// summing many sub-cent turns stays exact.
    charged_micros: i64,
    /// What the wallet spending tools moved during the request (credit
    /// purchases and redemptions), separate from the charge — the
    /// request's own operating cost. Reported so a client tracking a budget
    /// can count money that left the wallet, not just inference.
    wallet_spent_micros: i64,
}

impl TurnUsage {
    /// Charge one settled order against the turn. Pair every
    /// `net_key_budget_from_delivery` with this: same snapshot, same
    /// deposit, so the budget and the reported cost cannot drift.
    fn add_order(&mut self, snap: &Value, redeemed_cents: f64) {
        self.charged_micros = self
            .charged_micros
            .saturating_add(cents_to_micros(net_charged_cents(snap, redeemed_cents)));
    }

    /// Token counts from an inference delivery. Tool-call orders have no
    /// tokens of their own — only their cost lands on the turn.
    fn add_tokens(&mut self, delivered: &InferenceDelivered) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(delivered.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(delivered.completion_tokens);
        self.cached_tokens = sum_known(self.cached_tokens, delivered.cached_tokens);
        self.cache_write_tokens = sum_known(self.cache_write_tokens, delivered.cache_write_tokens);
    }

    fn prompt_tokens_details(&self) -> Value {
        let mut details = serde_json::Map::new();
        if let Some(n) = self.cached_tokens {
            details.insert("cached_tokens".into(), json!(n));
        }
        if let Some(n) = self.cache_write_tokens {
            details.insert("cache_write_tokens".into(), json!(n));
        }
        Value::Object(details)
    }

    /// OpenAI's `usage` shape plus two extensions: `cost` (USD, the
    /// convention OpenRouter set) and `charged_cents`, the authoritative
    /// amount — an integer for whole cents, else cents to 4 places (the
    /// marketplace's $0.000001 precision; micropayments are real charges).
    fn to_json(self) -> Value {
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.prompt_tokens.saturating_add(self.completion_tokens),
            // OpenAI's own shape for cache reads, which OpenAI-compatible
            // clients (the AI SDK, so norm) already understand; the write
            // count rides along under OpenRouter's name. Only counts some
            // order actually reported appear — absent means unknown.
            "prompt_tokens_details": self.prompt_tokens_details(),
            "cost": micros_to_usd(self.charged_micros),
            "charged_cents": micros_as_cents_json(self.charged_micros),
            "wallet_spent_cents": micros_as_cents_json(self.wallet_spent_micros),
        })
    }

    /// What the turn's orders charged, in micro-dollars.
    pub(crate) fn charged_micros(&self) -> i64 {
        self.charged_micros
    }

    /// Carry the request's wallet-tool spend onto the reported usage.
    fn with_wallet_spend(mut self, ledger: &SpendLedger) -> Self {
        self.wallet_spent_micros = usd_to_micros(ledger.spent_usd);
        self
    }
}

/// What the AI Inference listing actually delivered, parsed out of the order
/// snapshot's (JSON-string-encoded) `delivered_content`.
struct InferenceDelivered {
    text: String,
    model: String,
    error: bool,
    /// A seller error delivery's `reason_code` (see [`delivered_error`]).
    reason_code: Option<String>,
    tool_calls: Vec<Value>,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

/// Add two possibly-unknown counters: unknown only if both are.
fn sum_known(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

fn extract_inference_delivered(snap: &Value) -> Result<InferenceDelivered, OpenAiError> {
    let inner = delivered_content_json(snap)?;
    Ok(InferenceDelivered {
        text: inner
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        model: inner
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        error: inner.get("error").and_then(Value::as_bool).unwrap_or(false),
        reason_code: inner
            .get("reason_code")
            .and_then(Value::as_str)
            .map(str::to_string),
        tool_calls: inner
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        // The seller states the upstream model's own counts; a seller that
        // doesn't meter simply reports none and the turn contributes zero
        // tokens rather than a guess.
        prompt_tokens: delivered_usage_tokens(&inner, "prompt_tokens"),
        completion_tokens: delivered_usage_tokens(&inner, "completion_tokens"),
        cached_tokens: delivered_cache_tokens(&inner, "cached_tokens"),
        cache_write_tokens: delivered_cache_tokens(&inner, "cache_write_tokens"),
    })
}

fn delivered_usage_tokens(inner: &Value, field: &str) -> u64 {
    inner
        .pointer("/usage")
        .and_then(|usage| usage.get(field))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// OpenRouter's prompt-cache counts from the delivered usage
/// (`usage.prompt_tokens_details.{cached_tokens,cache_write_tokens}`);
/// `None` when not reported — `usage` may be null, or rebuilt from the
/// generation record without cache details.
fn delivered_cache_tokens(inner: &Value, field: &str) -> Option<u64> {
    inner
        .pointer("/usage/prompt_tokens_details")
        .and_then(|details| details.get(field))
        .and_then(Value::as_u64)
}

/// The Python listing's delivered `{stdout, stderr, exit_code, duration_ms,
/// timed_out}` — returned as-is (not restructured into a Rust type) since
/// it becomes the `content` of a tool-result message fed straight back to
/// the model, which reads the same shape the listing already documents.
fn extract_python_delivered(snap: &Value) -> Result<Value, OpenAiError> {
    delivered_content_json(snap)
}

/// Why an order ended without a delivery: the seller's
/// `fulfillment_error` for a failure, or — for a metered-pricing
/// rejection — its `rejection` message (else its reason code), plus the
/// authorization that would have been enough when the seller said.
fn order_failure_reason(order: &Value) -> Option<String> {
    if let Some(e) = order
        .get("fulfillment_error")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    {
        return Some(e.to_string());
    }
    let rejection = order.get("rejection").filter(|r| r.is_object())?;
    let mut reason = rejection
        .get("message")
        .or_else(|| rejection.get("reason_code"))
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())?
        .to_string();
    if let Some(cents) = rejection
        .get("required_authorization_cents")
        .and_then(Value::as_f64)
    {
        reason.push_str(&format!(
            " (needs an authorization of at least {})",
            fmt_usd_cents(cents.ceil() as i64)
        ));
    }
    Some(reason)
}

/// A seller's refusal (`rejected`, credits released in full) as the error
/// the buyer should see: over their authorization → a limit error saying
/// what the turn needs and how to send it; the model unavailable → an
/// unavailable error; anything else → the seller's reason.
fn rejection_error(order: &Value) -> Option<OpenAiError> {
    let rejection = order.get("rejection").filter(|r| r.is_object())?;
    let code = rejection.get("reason_code").and_then(Value::as_str);
    let message = rejection
        .get("message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .map(str::to_string);
    Some(match code {
        Some("authorization_too_low") => {
            let message = message.unwrap_or_else(|| {
                let needed = rejection
                    .get("required_authorization_cents")
                    .and_then(Value::as_f64)
                    .map(|c| fmt_usd_cents(c.ceil() as i64));
                match needed {
                    Some(needed) => format!(
                        "This message needs at least {needed} — more than was authorized. \
                         Nothing was charged."
                    ),
                    None => {
                        "This message needs more than was authorized. Nothing was charged.".into()
                    }
                }
            });
            OpenAiError::limit(
                ErrorCode::AuthorizationTooLow,
                format!("{message} {RAISE_LIMIT_HINT}"),
            )
        }
        Some("upstream_unavailable") => OpenAiError::Unavailable(message.unwrap_or_else(|| {
            "The model can't be served right now. Nothing was charged — try again shortly \
             or pick another model."
                .into()
        })),
        _ => OpenAiError::UpstreamFailure(format!(
            "the seller refused this order: {}",
            order_failure_reason(order).unwrap_or_else(|| "no reason given".into())
        )),
    })
}

/// A seller's error *delivery* (sellers before Overpay rejections deliver
/// `{error: true, description, reason_code}` instead) as the same errors
/// [`rejection_error`] gives a rejection.
fn delivered_error(delivered: InferenceDelivered) -> OpenAiError {
    match delivered.reason_code.as_deref() {
        Some("authorization_too_low") => OpenAiError::limit(
            ErrorCode::AuthorizationTooLow,
            format!("{} {RAISE_LIMIT_HINT}", delivered.text),
        ),
        Some("upstream_unavailable") => OpenAiError::Unavailable(delivered.text),
        _ => OpenAiError::UpstreamFailure(delivered.text),
    }
}

fn delivered_content_json(snap: &Value) -> Result<Value, OpenAiError> {
    let data = snap.get("data").unwrap_or(snap);
    if order_status(snap) == Some("rejected") {
        if let Some(err) = rejection_error(data) {
            return Err(err);
        }
    }
    // `failed` / `cancelled` also end the wait; they carry the seller's
    // reason, not a deliverable — say that instead of "no delivered_content".
    if let Some(status) = order_status(snap).filter(|s| *s != "delivered") {
        let reason =
            order_failure_reason(data).unwrap_or_else(|| "the seller gave no reason".into());
        return Err(OpenAiError::UpstreamFailure(format!(
            "the marketplace order {status}: {reason}"
        )));
    }
    let raw = data
        .get("delivered_content")
        .and_then(Value::as_str)
        .ok_or_else(|| OpenAiError::internal("order has no delivered_content"))?;
    serde_json::from_str(raw)
        .map_err(|e| OpenAiError::internal(format!("delivered_content is not valid JSON: {e}")))
}

fn order_status(snap: &Value) -> Option<&str> {
    snap.get("data")
        .and_then(|d| d.get("fulfillment_status"))
        .or_else(|| snap.get("fulfillment_status"))
        .and_then(Value::as_str)
}

#[cfg(test)]
fn is_terminal(status: Option<&str>) -> bool {
    status.is_some_and(|s| overpay_sdk::FulfillmentStatus::from(s).is_terminal())
}

// ---- tool execution: run_python, backed by a real second paid order ----

/// Runs whatever tool the model asked for and returns its result as the
/// `content` string for a `role: "tool"` message. Never returns
/// `Result::Err` to the caller — a failed tool execution becomes an
/// `{"error": ...}` JSON string the model itself sees on the next turn and
/// can react to (retry differently, apologize, ask a clarifying question),
/// same as how a real coding agent would surface a failed tool call rather
/// than crashing the whole conversation over it.
#[allow(clippy::too_many_arguments)]
async fn execute_tool_call(
    ctx: &Ctx,
    auth: &OwnedAuth,
    call: &Value,
    ledger: &mut SpendLedger,
    usage: &mut TurnUsage,
) -> String {
    let state = &ctx.mcp;
    let (timeout, poll) = (ctx.timeout, ctx.poll);
    let (can_spend, key_id) = (ctx.can_spend, ctx.key_id.as_deref());
    let cap = turn_cap(ctx);
    let name = call
        .pointer("/function/name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let listing_tool = if name != RUN_PYTHON_TOOL_NAME && !is_wallet_tool(name) {
        listing_tool_named(ctx, name).await
    } else {
        None
    };
    if name != RUN_PYTHON_TOOL_NAME && !is_wallet_tool(name) && listing_tool.is_none() {
        return json!({"error": format!("unknown tool '{name}'")}).to_string();
    }

    let arguments_str = call
        .pointer("/function/arguments")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments: Value = match serde_json::from_str(arguments_str) {
        Ok(v) => v,
        Err(e) => {
            return json!({"error": format!("tool call arguments are not valid JSON: {e}")})
                .to_string()
        }
    };

    if is_wallet_tool(name) {
        return execute_wallet_tool(state, name, &arguments, can_spend, key_id, ledger).await;
    }

    if let Some(tool) = listing_tool {
        return match run_listing_tool(
            state, auth, &tool, &arguments, timeout, poll, key_id, usage, None, cap,
        )
        .await
        {
            Ok(result) => result.to_string(),
            Err(e) => json!({"error": e.message()}).to_string(),
        };
    }

    match run_python_tool(
        state, auth, &arguments, timeout, poll, key_id, usage, None, cap,
    )
    .await
    {
        Ok(result) => result.to_string(),
        Err(e) => json!({"error": e.message()}).to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_python_tool(
    state: &McpState,
    auth: &OwnedAuth,
    arguments: &Value,
    timeout: Duration,
    poll: Duration,
    key_id: Option<&str>,
    usage: &mut TurnUsage,
    progress: Option<&ProgressSink>,
    cap: Option<TurnCap>,
) -> Result<Value, OpenAiError> {
    let listing_id = resolve_python_listing_id(state).await?;
    let (order_id, redeemed_cents) = place_and_pay_order(
        state,
        auth,
        &listing_id,
        PYTHON_SELLER_SLUG,
        arguments,
        key_id,
        cap,
    )
    .await?;
    let (snap, terminal) =
        match poll_one_shot(state, auth, &order_id, timeout, poll, progress).await {
            Ok(polled) => polled,
            Err(e) => {
                usage.add_order(&Value::Null, redeemed_cents);
                return Ok(unreadable_order_result(&order_id, redeemed_cents, &e));
            }
        };
    usage.add_order(&snap, redeemed_cents);
    if !terminal {
        return Ok(pending_order_result(
            &order_id,
            &snap,
            redeemed_cents,
            timeout,
        ));
    }
    // Into the local purchase cache, so `get_order` can page through a
    // deliverable the result below had to cut short.
    crate::tools::maybe_cache_purchase(state, &snap);
    net_key_budget_from_delivery(state, key_id, &snap, redeemed_cents);
    if order_status(&snap) != Some("delivered") {
        // Failed / cancelled: the listing-tool projection already words
        // this case; reuse it rather than erroring on the missing content.
        return Ok(extract_listing_delivered(&order_id, &snap));
    }
    let mut out = match extract_python_delivered(&snap) {
        Ok(out) => out,
        Err(e) => return Ok(unreadable_order_result(&order_id, redeemed_cents, &e)),
    };
    if let Some(obj) = out.as_object_mut() {
        obj.insert("order_id".into(), json!(order_id));
        obj.insert(
            "charged_cents".into(),
            cents_json(net_charged_cents(&snap, redeemed_cents)),
        );
    }
    Ok(out)
}

// ---- buffered ----

#[derive(Serialize)]
struct ChatCompletionResponse {
    id: String,
    object: &'static str,
    created: i64,
    model: String,
    choices: Vec<ChatCompletionChoice>,
    /// What the turn actually consumed and cost. See [`TurnUsage`].
    usage: Value,
}

#[derive(Serialize)]
struct ChatCompletionChoice {
    index: u32,
    message: ChatMessageOut,
    finish_reason: &'static str,
}

#[derive(Serialize)]
struct ChatMessageOut {
    role: &'static str,
    /// `null` (not `""`) on a pure tool-call turn — OpenAI clients switch
    /// on that distinction when deciding whether the turn carried prose.
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<Value>>,
}

/// One inference turn's outcome once the agentic loop is done: either a
/// final answer, or (internally, before the loop decides) a tool call to
/// execute and feed back. `tool_calls` is non-empty only in passthrough
/// mode, where the caller executes them.
struct AgentResult {
    text: String,
    model: String,
    order_id: String,
    tool_calls: Vec<Value>,
    usage: TurnUsage,
}

/// Runs the inference <-> `run_python` loop to a final answer: place +
/// pay for an inference turn, and if it comes back with tool_calls,
/// execute each (a real, separately-paid order against the Python
/// listing), record the assistant's tool-call turn and each tool's result
/// on `messages`, and loop. Ends when a turn produces no tool_calls, or
/// the [`MAX_TOOL_ITERATIONS`] safety cap is hit.
async fn run_agentic_loop(
    ctx: &Ctx,
    auth: &OwnedAuth,
    mut messages: Vec<Value>,
    requested_model: &str,
) -> Result<AgentResult, OpenAiError> {
    let listing_id = resolve_inference_listing_id(&ctx.mcp).await?;
    let defs = tool_defs(ctx, ctx.can_spend).await?;
    let mut ledger = SpendLedger::new(effective_spend_cap(ctx));
    let mut last_model = requested_model.to_string();
    let mut usage = TurnUsage::default();

    for _ in 0..MAX_TOOL_ITERATIONS {
        // Mid-request exhaustion of the daily budget breaks to the landing
        // turn (which costs one more turn — accepted overshoot) so the
        // model reports what it already did instead of a dropped request.
        if exhausted_key_budget(&ctx.mcp, ctx.key_id.as_deref()).is_some() {
            break;
        }
        let buyer_note = with_session_id(
            json!({
                "model": requested_model,
                "messages": messages,
                "tools": defs,
                "tool_choice": "auto",
            }),
            ctx,
        );
        let (order_id, redeemed_cents, snap) =
            run_inference_order(ctx, auth, &listing_id, &buyer_note).await?;
        usage.add_order(&snap, redeemed_cents);
        let delivered = extract_inference_delivered(&snap)?;
        if delivered.error {
            return Err(delivered_error(delivered));
        }
        usage.add_tokens(&delivered);
        if !delivered.model.is_empty() {
            last_model = delivered.model;
        }

        if delivered.tool_calls.is_empty() {
            return Ok(AgentResult {
                text: delivered.text,
                model: last_model,
                order_id,
                tool_calls: Vec::new(),
                usage: usage.with_wallet_spend(&ledger),
            });
        }

        messages.push(json!({
            "role": "assistant",
            "content": if delivered.text.is_empty() { Value::Null } else { json!(delivered.text) },
            "tool_calls": delivered.tool_calls,
        }));
        for call in &delivered.tool_calls {
            let result_text = execute_tool_call(ctx, auth, call, &mut ledger, &mut usage).await;
            let tool_call_id = call.get("id").and_then(Value::as_str).unwrap_or_default();
            messages.push(
                json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }),
            );
        }
    }

    // Cap reached. Real orders may have been created and paid along the
    // way — an error now would throw that context away. One final turn
    // with tools disabled forces the model to report what it actually did;
    // only if it *still* yields no text does the request fail.
    let buyer_note = with_session_id(
        json!({
            "model": requested_model,
            "messages": messages,
            "tools": defs,
            "tool_choice": "none",
        }),
        ctx,
    );
    let (order_id, redeemed_cents, snap) =
        run_inference_order(ctx, auth, &listing_id, &buyer_note).await?;
    usage.add_order(&snap, redeemed_cents);
    let delivered = extract_inference_delivered(&snap)?;
    if delivered.error {
        return Err(delivered_error(delivered));
    }
    usage.add_tokens(&delivered);
    if !delivered.model.is_empty() {
        last_model = delivered.model;
    }
    if delivered.text.is_empty() {
        return Err(OpenAiError::UpstreamFailure(format!(
            "the model kept calling tools past the {MAX_TOOL_ITERATIONS}-iteration safety cap \
             and gave no final answer even with tools disabled — stopping rather than \
             spending further"
        )));
    }
    Ok(AgentResult {
        text: delivered.text,
        model: last_model,
        order_id,
        tool_calls: Vec::new(),
        usage: usage.with_wallet_spend(&ledger),
    })
}

/// One passthrough-mode turn: the caller's tool definitions forwarded to
/// the listing verbatim, and whatever the model does — prose, tool_calls,
/// or both — handed straight back. No server roster, no execution, no
/// iteration cap: the caller runs the loop, so each request is exactly one
/// paid turn (still recorded against the key's daily budget like any
/// other).
/// A passthrough turn's buyer note: the caller's tools when it has any; a
/// plain completion ([`TOOLS_HEADER`]) carries no `tools` key at all.
fn passthrough_buyer_note(model: &str, messages: Vec<Value>, tools: &[Value]) -> Value {
    let mut note = json!({"model": model, "messages": messages});
    if !tools.is_empty() {
        note["tools"] = json!(tools);
    }
    note
}

/// [`TOOLS_HEADER`]: `none` asks for a plain completion; absent is the
/// default; anything else is a client bug worth surfacing.
fn plain_header(headers: &HeaderMap) -> Result<bool, OpenAiError> {
    match headers.get(TOOLS_HEADER).map(|v| v.to_str().map(str::trim)) {
        None => Ok(false),
        Some(Ok(value)) if value.eq_ignore_ascii_case("none") => Ok(true),
        Some(_) => Err(OpenAiError::InvalidRequest(format!(
            "{TOOLS_HEADER} must be \"none\" (a plain completion, no tools) or absent"
        ))),
    }
}

async fn run_passthrough_turn(
    ctx: &Ctx,
    auth: &OwnedAuth,
    messages: Vec<Value>,
    requested_model: &str,
    tools: &[Value],
    tool_choice: Option<&Value>,
) -> Result<AgentResult, OpenAiError> {
    let listing_id = resolve_inference_listing_id(&ctx.mcp).await?;
    let mut buyer_note = with_session_id(
        passthrough_buyer_note(requested_model, messages, tools),
        ctx,
    );
    // Only forwarded when the caller set one — the listing (and OpenRouter
    // beneath it) default to "auto" on their own.
    if let Some(choice) = tool_choice.filter(|_| !tools.is_empty()) {
        buyer_note["tool_choice"] = choice.clone();
    }
    let (order_id, redeemed_cents, snap) =
        run_inference_order(ctx, auth, &listing_id, &buyer_note).await?;
    let mut usage = TurnUsage::default();
    usage.add_order(&snap, redeemed_cents);
    let delivered = extract_inference_delivered(&snap)?;
    if delivered.error {
        return Err(delivered_error(delivered));
    }
    usage.add_tokens(&delivered);
    Ok(AgentResult {
        text: delivered.text,
        model: if delivered.model.is_empty() {
            requested_model.to_string()
        } else {
            delivered.model
        },
        order_id,
        tool_calls: delivered.tool_calls,
        usage,
    })
}

async fn buffered_chat_completion(
    ctx: &Ctx,
    req: ChatCompletionRequest,
) -> Result<ChatCompletionResponse, OpenAiError> {
    let (_npub, auth) = ctx.mcp.resolve_owned_auth()?;
    let messages = normalize_messages(&req.messages)?;
    let result = match req.client_tools() {
        Some(tools) => {
            run_passthrough_turn(
                ctx,
                &auth,
                messages,
                &req.model,
                tools,
                req.tool_choice.as_ref(),
            )
            .await?
        }
        None => run_agentic_loop(ctx, &auth, messages, &req.model).await?,
    };

    let has_calls = !result.tool_calls.is_empty();
    Ok(ChatCompletionResponse {
        id: format!("chatcmpl-{}", result.order_id),
        object: "chat.completion",
        created: unix_now(),
        model: result.model,
        choices: vec![ChatCompletionChoice {
            index: 0,
            message: ChatMessageOut {
                role: "assistant",
                content: if result.text.is_empty() && has_calls {
                    None
                } else {
                    Some(result.text)
                },
                tool_calls: has_calls.then_some(result.tool_calls),
            },
            finish_reason: if has_calls { "tool_calls" } else { "stop" },
        }],
        usage: result.usage.to_json(),
    })
}

// ---- streaming ----

fn chunk_event(id: &str, model: &str, delta: Value, finish_reason: Option<&str>) -> Event {
    let payload = json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion.chunk",
        "created": unix_now(),
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    });
    Event::default().data(payload.to_string())
}

/// Streaming clients reassemble tool_calls by each entry's `index` field
/// (deltas may arrive fragmented, so ids alone can't group them). The
/// listing delivers whole calls, so each gets its position stamped in and
/// ships as one fragment.
fn indexed_tool_calls(calls: &[Value]) -> Vec<Value> {
    calls
        .iter()
        .enumerate()
        .map(|(i, call)| {
            let mut call = call.clone();
            if let Some(obj) = call.as_object_mut() {
                obj.entry("index").or_insert(json!(i));
            }
            call
        })
        .collect()
}

/// The turn's final `usage` frame: a chunk with **no** choices, which is
/// how OpenAI reports usage on a stream (`stream_options.include_usage`)
/// and what an OpenAI-compatible client parses without special-casing.
/// Emitted just before `[DONE]` on every successful stream, so a client
/// sees real token counts and the turn's real cost instead of having to
/// estimate from a price list it cannot know.
fn usage_event(id: &str, model: &str, usage: TurnUsage) -> Event {
    let payload = json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion.chunk",
        "created": unix_now(),
        "model": model,
        "choices": [],
        "usage": usage.to_json(),
    });
    Event::default().data(payload.to_string())
}

/// The suffix of `delivered_text` not yet covered by `streamed` bytes —
/// catches up a client whose order finished before the first poll ever
/// observed a partial chunk (fast/tiny replies), or whose partial buffer
/// was truncated by the marketplace's 32 KB cap while delivered_content
/// was not. `None` once fully caught up.
fn catch_up(delivered_text: &str, streamed: usize) -> Option<&str> {
    if streamed >= delivered_text.len() || !delivered_text.is_char_boundary(streamed) {
        return None;
    }
    Some(&delivered_text[streamed..])
}

/// Terminal error frames for the streaming path: a normal-shaped
/// `chat.completion.chunk` sequence — an error-text content chunk, then a
/// `finish_reason: "stop"` chunk, then `[DONE]` — rather than a dedicated
/// out-of-band SSE event. By the time any of this runs, the HTTP status
/// and headers are already committed to 200 + `text/event-stream` (unlike
/// the buffered path, which can still return a proper error status), so
/// there is no transport-level way to signal failure here. A custom
/// `event: error` frame risks being silently dropped — or breaking a
/// parser that only understands `chat.completion.chunk`-shaped `data:`
/// frames — by a client that doesn't specifically handle it; this shape
/// guarantees the error reaches the user as visible text and ends the
/// stream exactly the way a normal completion does, so no client-side
/// special-casing is needed to notice it's over.
fn error_events(id: &str, model: &str, err: OpenAiError) -> [Event; 3] {
    let message = format!("\n\n[owallet error] {}", err.message());
    [
        chunk_event(id, model, json!({"content": message}), None),
        chunk_event(id, model, json!({}), Some("stop")),
        Event::default().data("[DONE]"),
    ]
}

/// Builds the SSE response lazily: everything inside `async_stream::stream!`
/// — resolving listings, placing and paying for each order, polling,
/// executing tool calls, yielding chunks — runs as axum drains the
/// response body, not when this function is called.
///
/// Loops over inference turns exactly like [`run_agentic_loop`] (place +
/// pay, and if the turn ends in tool_calls, execute each — a real,
/// separately-paid order per call — and go again), but streams each turn's
/// text as it's produced instead of returning it all at once. `streamed`
/// resets to 0 at the start of every new turn — `partial_content` belongs
/// to one order, not the whole conversation. A `run_python` execution
/// streams too: the `code_executor` bot publishes its own live stdout via
/// `partial_content` the same way the AI Inference listing streams text (see
/// PR #382), so this polls and forwards it — wrapped in a markdown code
/// fence, since to the client it's just more assistant content — instead
/// of leaving the connection silent for as long as the sandbox runs. Any
/// poll (inference or Python) that has nothing new to stream sends an SSE
/// comment line instead: invisible to a client's content parsing, but
/// enough to keep an idle-timeout intermediary from thinking the
/// connection died.
///
/// `id` is fixed to the *first* inference order's id and reused for every
/// chunk of the entire response, including later internal turns and any
/// tool execution — real OpenAI-compatible clients expect one response's
/// `id` to be stable across every chunk they receive, even though this
/// endpoint's own turns are, internally, separate orders.
fn stream_chat_completion(ctx: Ctx, req: ChatCompletionRequest) -> Response {
    let requested_model = req.model.clone();
    let stream = async_stream::stream! {
        let (_npub, auth) = match ctx.mcp.resolve_owned_auth() {
            Ok(a) => a,
            Err(e) => {
                for ev in error_events("error", &requested_model, OpenAiError::from(e)) {
                    yield Ok::<_, Infallible>(ev);
                }
                return;
            }
        };
        let mut messages = match normalize_messages(&req.messages) {
            Ok(m) => m,
            Err(e) => {
                for ev in error_events("error", &requested_model, e) { yield Ok(ev); }
                return;
            }
        };
        let listing_id = match resolve_inference_listing_id(&ctx.mcp).await {
            Ok(id) => id,
            Err(e) => {
                for ev in error_events("error", &requested_model, e) { yield Ok(ev); }
                return;
            }
        };

        // Passthrough mode: one turn with the caller's tools, partials
        // streamed as they arrive, and any tool_calls handed back in the
        // final chunks for the caller to execute. The server-side roster
        // (and the loop below that runs it) never engages. The polling
        // shape mirrors the loop body's, per this generator's convention.
        if let Some(tools) = req.client_tools() {
            let mut buyer_note = with_session_id(passthrough_buyer_note(&requested_model, messages.clone(), tools), &ctx);
            if let Some(choice) = req.tool_choice.as_ref().filter(|_| !tools.is_empty()) {
                buyer_note["tool_choice"] = choice.clone();
            }
            let (mut order_id, mut redeemed_cents) = match place_and_pay_order(&ctx.mcp, &auth, &listing_id, INFERENCE_SELLER_SLUG, &buyer_note, ctx.key_id.as_deref(), turn_cap(&ctx)).await {
                Ok(placed) => placed,
                Err(e) => {
                    for ev in error_events("error", &requested_model, e) { yield Ok(ev); }
                    return;
                }
            };
            yield Ok(chunk_event(&order_id, &requested_model, json!({"role": "assistant"}), None));

            let streamed;
            let mut events = std::pin::pin!(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
            let mut may_retry = true;
            let snap = loop {
                let event = match events.next().await {
                    Some(Ok(event)) => event,
                    Some(Err(e)) => {
                        for ev in error_events(&order_id, &requested_model, OpenAiError::from(e)) { yield Ok(ev); }
                        return;
                    }
                    None => {
                        for ev in error_events(&order_id, &requested_model, wait_ended_early(&order_id)) { yield Ok(ev); }
                        return;
                    }
                };
                match event.delta.as_deref() {
                    Some(delta) => yield Ok(chunk_event(&order_id, &requested_model, json!({"content": delta}), None)),
                    None => yield Ok(Event::default().comment("owallet: waiting on the model")),
                }
                match event.state {
                    WaitState::Done => {
                        // A turn the seller wants more authorization for: re-placed
                        // within the buyer's cap, or refused in terms of it (see
                        // rejected_turn). A rejected order streamed nothing.
                        match rejected_turn(&event.snapshot, turn_cap(&ctx), redeemed_cents, &buyer_note, may_retry) {
                            Some(RejectedTurn::Retry(cents)) => {
                                may_retry = false;
                                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                                match replace_with_authorization(&ctx.mcp, &auth, &listing_id, &buyer_note, cents, ctx.key_id.as_deref()).await {
                                    Ok(placed) => {
                                        (order_id, redeemed_cents) = placed;
                                        events.set(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
                                    }
                                    Err(e) => {
                                        for ev in error_events(&order_id, &requested_model, e) { yield Ok(ev); }
                                        return;
                                    }
                                }
                            }
                            Some(RejectedTurn::Fail(e)) => {
                                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                                for ev in error_events(&order_id, &requested_model, e) { yield Ok(ev); }
                                return;
                            }
                            None => {
                                streamed = event.streamed;
                                break event.snapshot;
                            }
                        }
                }
                    WaitState::TimedOut => {
                        let err = OpenAiError::UpstreamFailure(format!(
                            "order {order_id} did not complete within {}s", ctx.timeout.as_secs()
                        ));
                        for ev in error_events(&order_id, &requested_model, err) { yield Ok(ev); }
                        return;
                    }
                    WaitState::Pending => {}
                }
            };
            net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &snap, redeemed_cents);
            let mut usage = TurnUsage::default();
            usage.add_order(&snap, redeemed_cents);

            let delivered = match extract_inference_delivered(&snap) {
                Ok(d) => d,
                Err(e) => {
                    for ev in error_events(&order_id, &requested_model, e) { yield Ok(ev); }
                    return;
                }
            };
            if delivered.error {
                let err = delivered_error(delivered);
                for ev in error_events(&order_id, &requested_model, err) { yield Ok(ev); }
                return;
            }
            usage.add_tokens(&delivered);
            let model = if delivered.model.is_empty() { requested_model.clone() } else { delivered.model.clone() };
            if let Some(tail) = catch_up(&delivered.text, streamed) {
                yield Ok(chunk_event(&order_id, &model, json!({"content": tail}), None));
            }
            if delivered.tool_calls.is_empty() {
                yield Ok(chunk_event(&order_id, &model, json!({}), Some("stop")));
            } else {
                yield Ok(chunk_event(&order_id, &model, json!({"tool_calls": indexed_tool_calls(&delivered.tool_calls)}), None));
                yield Ok(chunk_event(&order_id, &model, json!({}), Some("tool_calls")));
            }
            yield Ok(usage_event(&order_id, &model, usage));
            yield Ok(Event::default().data("[DONE]"));
            return;
        }

        let python_listing_id = match resolve_python_listing_id(&ctx.mcp).await {
            Ok(id) => id,
            Err(e) => {
                for ev in error_events("error", &requested_model, e) { yield Ok(ev); }
                return;
            }
        };
        let defs = match tool_defs(&ctx, ctx.can_spend).await {
            Ok(d) => d,
            Err(e) => {
                for ev in error_events("error", &requested_model, e) { yield Ok(ev); }
                return;
            }
        };
        let mut ledger = SpendLedger::new(effective_spend_cap(&ctx));
        let mut usage = TurnUsage::default();

        let mut last_model = requested_model.clone();
        // Filled in once the first order places; every chunk after that —
        // across every turn and every tool execution — reuses it.
        let mut response_id = String::new();

        for _ in 0..MAX_TOOL_ITERATIONS {
            // Same mid-request budget break as the buffered loop.
            if exhausted_key_budget(&ctx.mcp, ctx.key_id.as_deref()).is_some() {
                break;
            }
            let buyer_note = with_session_id(json!({
                "model": requested_model,
                "messages": messages,
                "tools": defs.clone(),
                "tool_choice": "auto",
            }), &ctx);
            let (mut order_id, mut redeemed_cents) = match place_and_pay_order(&ctx.mcp, &auth, &listing_id, INFERENCE_SELLER_SLUG, &buyer_note, ctx.key_id.as_deref(), turn_cap(&ctx)).await {
                Ok(placed) => placed,
                Err(e) => {
                    let id = if response_id.is_empty() { "error" } else { response_id.as_str() };
                    for ev in error_events(id, &last_model, e) { yield Ok(ev); }
                    return;
                }
            };
            if response_id.is_empty() {
                response_id = order_id.clone();
                yield Ok(chunk_event(&response_id, &last_model, json!({"role": "assistant"}), None));
            }

            let streamed;
            let mut events = std::pin::pin!(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
            let mut may_retry = true;
            let snap = loop {
                let event = match events.next().await {
                    Some(Ok(event)) => event,
                    Some(Err(e)) => {
                        for ev in error_events(&response_id, &last_model, OpenAiError::from(e)) { yield Ok(ev); }
                        return;
                    }
                    None => {
                        for ev in error_events(&response_id, &last_model, wait_ended_early(&order_id)) { yield Ok(ev); }
                        return;
                    }
                };
                match event.delta.as_deref() {
                    Some(delta) => yield Ok(chunk_event(&response_id, &last_model, json!({"content": delta}), None)),
                    None => yield Ok(Event::default().comment("owallet: waiting on the model")),
                }
                match event.state {
                    WaitState::Done => {
                        // A turn the seller wants more authorization for: re-placed
                        // within the buyer's cap, or refused in terms of it (see
                        // rejected_turn). A rejected order streamed nothing.
                        match rejected_turn(&event.snapshot, turn_cap(&ctx), redeemed_cents, &buyer_note, may_retry) {
                            Some(RejectedTurn::Retry(cents)) => {
                                may_retry = false;
                                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                                match replace_with_authorization(&ctx.mcp, &auth, &listing_id, &buyer_note, cents, ctx.key_id.as_deref()).await {
                                    Ok(placed) => {
                                        (order_id, redeemed_cents) = placed;
                                        events.set(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
                                    }
                                    Err(e) => {
                                        for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                                        return;
                                    }
                                }
                            }
                            Some(RejectedTurn::Fail(e)) => {
                                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                                for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                                return;
                            }
                            None => {
                                streamed = event.streamed;
                                break event.snapshot;
                            }
                        }
                }
                    WaitState::TimedOut => {
                        let err = OpenAiError::UpstreamFailure(format!(
                            "order {order_id} did not complete within {}s", ctx.timeout.as_secs()
                        ));
                        for ev in error_events(&response_id, &last_model, err) { yield Ok(ev); }
                        return;
                    }
                    WaitState::Pending => {}
                }
            };
            net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &snap, redeemed_cents);
            usage.add_order(&snap, redeemed_cents);

            let delivered = match extract_inference_delivered(&snap) {
                Ok(d) => d,
                Err(e) => {
                    for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                    return;
                }
            };
            if delivered.error {
                let err = delivered_error(delivered);
                for ev in error_events(&response_id, &last_model, err) { yield Ok(ev); }
                return;
            }
            if !delivered.model.is_empty() {
                last_model = delivered.model.clone();
            }
            usage.add_tokens(&delivered);

            if let Some(tail) = catch_up(&delivered.text, streamed) {
                yield Ok(chunk_event(&response_id, &last_model, json!({"content": tail}), None));
            }

            if delivered.tool_calls.is_empty() {
                yield Ok(chunk_event(&response_id, &last_model, json!({}), Some("stop")));
                yield Ok(usage_event(&response_id, &last_model, usage.with_wallet_spend(&ledger)));
                yield Ok(Event::default().data("[DONE]"));
                return;
            }

            messages.push(json!({
                "role": "assistant",
                "content": if delivered.text.is_empty() { Value::Null } else { json!(delivered.text) },
                "tool_calls": delivered.tool_calls,
            }));

            'tool_calls: for call in &delivered.tool_calls {
                let name = call.pointer("/function/name").and_then(Value::as_str).unwrap_or_default();
                let tool_call_id = call.get("id").and_then(Value::as_str).unwrap_or_default().to_string();

                let listing_tool = if name != RUN_PYTHON_TOOL_NAME && !is_wallet_tool(name) {
                    listing_tool_named(&ctx, name).await
                } else {
                    None
                };
                if name != RUN_PYTHON_TOOL_NAME && !is_wallet_tool(name) && listing_tool.is_none() {
                    let result_text = json!({"error": format!("unknown tool '{name}'")}).to_string();
                    messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                    continue 'tool_calls;
                }
                let arguments_str = call.pointer("/function/arguments").and_then(Value::as_str).unwrap_or_default();
                let arguments: Value = match serde_json::from_str(arguments_str) {
                    Ok(v) => v,
                    Err(e) => {
                        let result_text = json!({"error": format!("tool call arguments are not valid JSON: {e}")}).to_string();
                        messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                        continue 'tool_calls;
                    }
                };

                // Wallet tools have no partial output to forward — execute,
                // record the (projected) result, and move on. An SSE comment
                // keeps idle-timeout intermediaries from hanging up while a
                // slower one (a ZEC-paid buy syncs + proves) runs.
                if is_wallet_tool(name) {
                    yield Ok(Event::default().comment("owallet: running a wallet tool"));
                    let result_text = execute_wallet_tool(&ctx.mcp, name, &arguments, ctx.can_spend, ctx.key_id.as_deref(), &mut ledger).await;
                    messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                    continue 'tool_calls;
                }

                // Listing tools execute like run_python (a real second
                // order), forwarding the seller's in-flight partial output
                // into the chat stream as it arrives — a streaming seller
                // (the weather reporter's forecast preview) pours into the
                // client mid-call. Unlike run_python's stdout, the preview
                // is buyer-facing markdown, so it is forwarded unfenced,
                // set off by blank lines.
                if let Some(tool) = listing_tool {
                    yield Ok(Event::default().comment(format!("owallet: running {}", tool.name)));
                    let (order_id, redeemed_cents) = match place_and_pay_order(&ctx.mcp, &auth, &tool.listing_id, &tool.seller_slug, &listing_tool_buyer_note(&tool, &arguments), ctx.key_id.as_deref(), turn_cap(&ctx)).await {
                        Ok(placed) => placed,
                        Err(e) => {
                            let result_text = json!({"error": e.message()}).to_string();
                            messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                            continue 'tool_calls;
                        }
                    };
                    let mut lt_emitted = false;
                    let mut events = std::pin::pin!(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
                    let result_text = loop {
                        let event = match events.next().await {
                            Some(Ok(event)) => event,
                            Some(Err(e)) => break json!({"error": OpenAiError::from(e).message()}).to_string(),
                            None => break json!({"error": wait_ended_early(&order_id).message()}).to_string(),
                        };

                        // Forward whatever is new before checking for the end, so the
                        // final flush of the preview is never dropped on the delivering poll.
                        match event.delta.as_deref() {
                            Some(delta) => {
                                if !lt_emitted {
                                    yield Ok(chunk_event(&response_id, &last_model, json!({"content": "\n\n"}), None));
                                    lt_emitted = true;
                                }
                                yield Ok(chunk_event(&response_id, &last_model, json!({"content": delta}), None));
                            }
                            None => yield Ok(Event::default().comment(format!("owallet: {} still running", tool.name))),
                        }

                        match event.state {
                            WaitState::Done => {
                                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                                usage.add_order(&event.snapshot, redeemed_cents);
                                break extract_listing_delivered(&order_id, &event.snapshot).to_string();
                            }
                            WaitState::TimedOut => {
                                break json!({
                                    "error": format!("order {order_id} did not reach a terminal status in time"),
                                    "order_id": order_id,
                                }).to_string();
                            }
                            WaitState::Pending => {}
                        }
                    };
                    if lt_emitted {
                        yield Ok(chunk_event(&response_id, &last_model, json!({"content": "\n\n"}), None));
                    }
                    messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                    continue 'tool_calls;
                }

                let (python_order_id, py_redeemed_cents) = match place_and_pay_order(&ctx.mcp, &auth, &python_listing_id, PYTHON_SELLER_SLUG, &arguments, ctx.key_id.as_deref(), turn_cap(&ctx)).await {
                    Ok(placed) => placed,
                    Err(e) => {
                        let result_text = json!({"error": e.message()}).to_string();
                        messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                        continue 'tool_calls;
                    }
                };

                let mut fence_open = false;
                let mut events = std::pin::pin!(order_waiter(&ctx.mcp, &auth, &python_order_id, ctx.timeout, ctx.poll).events());
                let python_snap;
                loop {
                    let event = match events.next().await {
                        Some(Ok(event)) => event,
                        Some(Err(e)) => {
                            let result_text = json!({"error": OpenAiError::from(e).message()}).to_string();
                            messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                            continue 'tool_calls;
                        }
                        None => {
                            let result_text = json!({"error": wait_ended_early(&python_order_id).message()}).to_string();
                            messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                            continue 'tool_calls;
                        }
                    };

                    match event.delta.as_deref() {
                        Some(delta) => {
                            if !fence_open {
                                yield Ok(chunk_event(&response_id, &last_model, json!({"content": "\n```\n"}), None));
                                fence_open = true;
                            }
                            yield Ok(chunk_event(&response_id, &last_model, json!({"content": delta}), None));
                        }
                        None => yield Ok(Event::default().comment("owallet: run_python still running")),
                    }

                    match event.state {
                        WaitState::Done => {
                            python_snap = event.snapshot;
                            break;
                        }
                        WaitState::TimedOut => {
                            let result_text = json!({"error": format!(
                                "run_python order {python_order_id} did not complete within {}s", ctx.timeout.as_secs()
                            )}).to_string();
                            messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
                            continue 'tool_calls;
                        }
                        WaitState::Pending => {}
                    }
                }
                if fence_open {
                    yield Ok(chunk_event(&response_id, &last_model, json!({"content": "\n```\n"}), None));
                }
                net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &python_snap, py_redeemed_cents);
                usage.add_order(&python_snap, py_redeemed_cents);

                let result_text = match extract_python_delivered(&python_snap) {
                    Ok(result) => result.to_string(),
                    Err(e) => json!({"error": e.message()}).to_string(),
                };
                messages.push(json!({ "role": "tool", "tool_call_id": tool_call_id, "content": result_text }));
            }
        }

        // Cap reached — same landing as run_agentic_loop's: one final turn
        // with tools disabled, streamed like any other, so the client still
        // hears what actually happened (orders may already be paid).
        let buyer_note = with_session_id(json!({
            "model": requested_model,
            "messages": messages,
            "tools": defs.clone(),
            "tool_choice": "none",
        }), &ctx);
        let (mut order_id, mut redeemed_cents) = match place_and_pay_order(&ctx.mcp, &auth, &listing_id, INFERENCE_SELLER_SLUG, &buyer_note, ctx.key_id.as_deref(), turn_cap(&ctx)).await {
            Ok(placed) => placed,
            Err(e) => {
                let id = if response_id.is_empty() { "error" } else { response_id.as_str() };
                for ev in error_events(id, &last_model, e) { yield Ok(ev); }
                return;
            }
        };
        if response_id.is_empty() {
            response_id = order_id.clone();
            yield Ok(chunk_event(&response_id, &last_model, json!({"role": "assistant"}), None));
        }
        let streamed;
        let mut events = std::pin::pin!(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
        let mut may_retry = true;
        let snap = loop {
            let event = match events.next().await {
                Some(Ok(event)) => event,
                Some(Err(e)) => {
                    for ev in error_events(&response_id, &last_model, OpenAiError::from(e)) { yield Ok(ev); }
                    return;
                }
                None => {
                    for ev in error_events(&response_id, &last_model, wait_ended_early(&order_id)) { yield Ok(ev); }
                    return;
                }
            };
            match event.delta.as_deref() {
                Some(delta) => yield Ok(chunk_event(&response_id, &last_model, json!({"content": delta}), None)),
                None => yield Ok(Event::default().comment("owallet: waiting on the model")),
            }
            match event.state {
                WaitState::Done => {
                    // A turn the seller wants more authorization for: re-placed
                    // within the buyer's cap, or refused in terms of it (see
                    // rejected_turn). A rejected order streamed nothing.
                    match rejected_turn(&event.snapshot, turn_cap(&ctx), redeemed_cents, &buyer_note, may_retry) {
                        Some(RejectedTurn::Retry(cents)) => {
                            may_retry = false;
                            net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                            match replace_with_authorization(&ctx.mcp, &auth, &listing_id, &buyer_note, cents, ctx.key_id.as_deref()).await {
                                Ok(placed) => {
                                    (order_id, redeemed_cents) = placed;
                                    events.set(order_waiter(&ctx.mcp, &auth, &order_id, ctx.timeout, ctx.poll).events());
                                }
                                Err(e) => {
                                    for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                                    return;
                                }
                            }
                        }
                        Some(RejectedTurn::Fail(e)) => {
                            net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &event.snapshot, redeemed_cents);
                            for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                            return;
                        }
                        None => {
                            streamed = event.streamed;
                            break event.snapshot;
                        }
                    }
                }
                WaitState::TimedOut => {
                    let err = OpenAiError::UpstreamFailure(format!(
                        "order {order_id} did not complete within {}s", ctx.timeout.as_secs()
                    ));
                    for ev in error_events(&response_id, &last_model, err) { yield Ok(ev); }
                    return;
                }
                WaitState::Pending => {}
            }
        };
        net_key_budget_from_delivery(&ctx.mcp, ctx.key_id.as_deref(), &snap, redeemed_cents);
        usage.add_order(&snap, redeemed_cents);
        let delivered = match extract_inference_delivered(&snap) {
            Ok(d) => d,
            Err(e) => {
                for ev in error_events(&response_id, &last_model, e) { yield Ok(ev); }
                return;
            }
        };
        if delivered.error {
            let err = delivered_error(delivered);
            for ev in error_events(&response_id, &last_model, err) { yield Ok(ev); }
            return;
        }
        if !delivered.model.is_empty() {
            last_model = delivered.model.clone();
        }
        usage.add_tokens(&delivered);
        if let Some(tail) = catch_up(&delivered.text, streamed) {
            yield Ok(chunk_event(&response_id, &last_model, json!({"content": tail}), None));
        }
        if delivered.text.is_empty() {
            let err = OpenAiError::UpstreamFailure(format!(
                "the model kept calling tools past the {MAX_TOOL_ITERATIONS}-iteration safety cap \
                 and gave no final answer even with tools disabled — stopping rather than \
                 spending further"
            ));
            for ev in error_events(&response_id, &last_model, err) { yield Ok(ev); }
            return;
        }
        yield Ok(chunk_event(&response_id, &last_model, json!({}), Some("stop")));
        yield Ok(usage_event(&response_id, &last_model, usage.with_wallet_spend(&ledger)));
        yield Ok(Event::default().data("[DONE]"));
    };
    Sse::new(stream).into_response()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    // ---- prompt caching: markers, session ids ----

    #[test]
    fn a_message_level_cache_marker_becomes_a_marked_text_part() {
        let m = normalize_message(&json!({
            "role": "system", "content": "long stable prompt",
            "cache_control": {"type": "ephemeral"},
        }))
        .unwrap();
        assert_eq!(
            m["content"],
            json!([{"type": "text", "text": "long stable prompt", "cache_control": {"type": "ephemeral"}}])
        );
        // Unmarked strings stay strings.
        let plain = normalize_message(&json!({"role": "user", "content": "hi"})).unwrap();
        assert_eq!(plain["content"], json!("hi"));
    }

    #[test]
    fn multipart_content_keeps_its_parts_and_markers() {
        let m = normalize_message(&json!({"role": "user", "content": [
            {"type": "text", "text": "first"},
            {"type": "image_url", "image_url": {"url": "x"}},
            {"type": "text", "text": "second", "cache_control": {"type": "ephemeral"}},
        ]}))
        .unwrap();
        // Parts are no longer glued into "firstsecond"; non-text is dropped.
        assert_eq!(
            m["content"],
            json!([
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second", "cache_control": {"type": "ephemeral"}},
            ])
        );
    }

    #[test]
    fn at_most_three_client_markers_survive_keeping_the_earliest() {
        let marked = |role: &str, text: &str| json!({"role": role, "content": text, "cache_control": {"type": "ephemeral"}});
        let raw = vec![
            marked("system", "s1"),
            marked("system", "s2"),
            marked("user", "u1"),
            marked("assistant", "a1"),
            marked("user", "u2"),
        ];
        let messages = normalize_messages(&raw).ok().unwrap();
        let markers: Vec<bool> = messages
            .iter()
            .map(|m| {
                m["content"]
                    .as_array()
                    .is_some_and(|p| p[0].get("cache_control").is_some())
            })
            .collect();
        // Anthropic allows 4; the listing adds 1 on the newest message.
        assert_eq!(markers, vec![true, true, true, false, false]);
    }

    #[test]
    fn session_ids_are_stable_opaque_and_keyed() {
        let a = derive_session_id(&[1u8; 32], "ses_abc");
        assert_eq!(
            a,
            derive_session_id(&[1u8; 32], "ses_abc"),
            "stable per conversation"
        );
        assert_ne!(
            a,
            derive_session_id(&[1u8; 32], "ses_abd"),
            "differs per conversation"
        );
        assert_ne!(
            a,
            derive_session_id(&[2u8; 32], "ses_abc"),
            "differs per install"
        );
        assert_eq!(a.len(), 64);
        assert!(!a.contains("ses_abc"), "does not reveal the client key");
    }

    #[test]
    fn conversation_key_precedence_is_body_then_header_then_cache_key() {
        let req = |body: Value| serde_json::from_value::<ChatCompletionRequest>(body).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(SESSION_ID_HEADER, "from-header".parse().unwrap());
        let all = req(
            json!({"model": "m", "messages": [], "session_id": "from-body", "prompt_cache_key": "from-pck"}),
        );
        assert_eq!(
            client_conversation_key(&all, &headers).as_deref(),
            Some("from-body")
        );
        let no_body = req(json!({"model": "m", "messages": [], "prompt_cache_key": "from-pck"}));
        assert_eq!(
            client_conversation_key(&no_body, &headers).as_deref(),
            Some("from-header")
        );
        // The AI SDK's camelCase spelling is accepted too.
        let camel = req(json!({"model": "m", "messages": [], "promptCacheKey": "from-camel"}));
        assert_eq!(
            client_conversation_key(&camel, &HeaderMap::new()).as_deref(),
            Some("from-camel")
        );
        let blank = req(json!({"model": "m", "messages": [], "session_id": "  "}));
        assert_eq!(client_conversation_key(&blank, &HeaderMap::new()), None);
    }

    /// Every inference buyer note in the request, parsed.
    async fn inference_notes(overpay: &MockServer) -> Vec<Value> {
        overpay
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/v1/orders")
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .filter_map(|b| {
                b.get("buyer_note")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter_map(|n| serde_json::from_str::<Value>(&n).ok())
            .filter(|n| n.get("messages").is_some())
            .collect()
    }

    fn server_with_session_ids(state: McpState, on: bool) -> TestServer {
        let key = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "test", "chat", None)
            .unwrap()
            .1;
        let router = router_with_flags(
            state,
            REQUEST_TIMEOUT,
            POLL_INTERVAL,
            DEFAULT_SPEND_CAP_USD,
            on,
        );
        let mut server = TestServer::new(router).unwrap();
        server.add_header(header::AUTHORIZATION, format!("Bearer {key}"));
        server
    }

    async fn passthrough_note(on: bool, header_key: Option<&str>) -> Value {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "id": "OR-0", "fulfillment_status": "delivered",
                "delivered_content": delivered_content("ok", "openai/gpt-5-mini", false),
            }})))
            .mount(&overpay)
            .await;
        let tmp = TempDir::new().unwrap();
        let s = server_with_session_ids(seeded_state(&overpay.uri(), &tmp), on);
        let mut req = s.post("/chat/completions");
        if let Some(k) = header_key {
            req = req.add_header(SESSION_ID_HEADER, k);
        }
        req.json(&json!({
            "model": "openai/gpt-5-mini",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
        }))
        .await
        .assert_status_ok();
        inference_notes(&overpay)
            .await
            .pop()
            .expect("an inference order")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_id_is_sent_only_when_enabled_and_derived_from_the_client_key() {
        // Flag off (the default until overpay#445 is deployed): nothing extra.
        let off = passthrough_note(false, Some("ses_client_1")).await;
        assert!(off.get("session_id").is_none(), "{off}");
        // Flag on + client key: an opaque derived id, never the raw key.
        let on = passthrough_note(true, Some("ses_client_1")).await;
        let id = on["session_id"].as_str().expect("session_id sent");
        assert_eq!(id.len(), 64);
        assert_ne!(id, "ses_client_1");
        // Passthrough without a key sends nothing (OpenRouter hashes instead).
        let bare = passthrough_note(true, None).await;
        assert!(bare.get("session_id").is_none(), "{bare}");
    }

    /// The `client_session_id` the request's model-turn order was created
    /// with, for a passthrough request sent with these headers.
    async fn passthrough_order_label(headers: &[(&'static str, &str)]) -> Option<String> {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "id": "OR-0", "fulfillment_status": "delivered",
                "delivered_content": delivered_content("ok", "openai/gpt-5-mini", false),
            }})))
            .mount(&overpay)
            .await;
        let tmp = TempDir::new().unwrap();
        // The OpenRouter session_id flag is off: the order label needs none.
        let s = server_with_session_ids(seeded_state(&overpay.uri(), &tmp), false);
        let mut req = s.post("/chat/completions");
        for (name, value) in headers {
            req = req.add_header(*name, *value);
        }
        req.json(&json!({
            "model": "openai/gpt-5-mini",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
        }))
        .await
        .assert_status_ok();
        let bodies: Vec<Value> = overpay
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/v1/orders")
            .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
            .collect();
        let body = bodies.last().expect("an order was placed");
        // Never inside the buyer note: that is the seller's input.
        assert!(
            !body["buyer_note"]
                .as_str()
                .unwrap_or("")
                .contains("client_session_id"),
            "{body}"
        );
        body.get("client_session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_turn_orders_are_filed_under_the_requests_session() {
        // A conversation key labels the order: opaque, never the raw key.
        let own = passthrough_order_label(&[(SESSION_ID_HEADER, "ses_child")])
            .await
            .expect("labelled");
        assert_eq!(own.len(), 64);
        assert!(!own.contains("ses_child"));

        // A subagent's turns are filed under the conversation it belongs
        // to, whatever its own conversation key is.
        let rolled_up = passthrough_order_label(&[
            (SESSION_ID_HEADER, "ses_child"),
            (ORDER_SESSION_HEADER, "ses_root"),
        ])
        .await
        .expect("labelled");
        assert_eq!(rolled_up.len(), 64);
        assert_ne!(rolled_up, own);

        // No conversation named: the order carries no label at all.
        assert_eq!(passthrough_order_label(&[]).await, None);
    }

    #[test]
    fn usage_carries_openrouter_prompt_cache_counts() {
        let delivered = |cached: u64, written: u64| {
            json!({"data": {"delivered_content": serde_json::to_string(&json!({
                "description": "ok", "model": "deepseek/deepseek-chat", "error": false,
                "usage": {
                    "prompt_tokens": 2000, "completion_tokens": 5,
                    "prompt_tokens_details": {"cached_tokens": cached, "cache_write_tokens": written},
                },
            })).unwrap()}})
        };
        // Two turns of one request: a cache write, then a hit.
        let mut usage = TurnUsage::default();
        usage.add_tokens(
            &extract_inference_delivered(&delivered(0, 1900))
                .ok()
                .unwrap(),
        );
        usage.add_tokens(
            &extract_inference_delivered(&delivered(1900, 0))
                .ok()
                .unwrap(),
        );
        let out = usage.to_json();
        assert_eq!(out["prompt_tokens"], 4000);
        assert_eq!(out["prompt_tokens_details"]["cached_tokens"], 1900);
        assert_eq!(out["prompt_tokens_details"]["cache_write_tokens"], 1900);

        // A seller that reports no cache details leaves them unknown.
        let bare = json!({"data": {"delivered_content": serde_json::to_string(&json!({
            "description": "ok", "model": "m", "error": false,
            "usage": {"prompt_tokens": 3, "completion_tokens": 1},
        })).unwrap()}});
        let mut usage = TurnUsage::default();
        usage.add_tokens(&extract_inference_delivered(&bare).ok().unwrap());
        // Unknown, not zero: the field is absent.
        assert!(usage.to_json()["prompt_tokens_details"]
            .get("cached_tokens")
            .is_none());
    }

    #[test]
    fn no_credits_422_becomes_actionable_payment_error() {
        let err: OpenAiError = OverpayError::Api(overpay_sdk::ApiError::from_response(
            422,
            br#"{"error":"No available credits for this seller"}"#,
        ))
        .into();
        assert!(matches!(err, OpenAiError::PaymentRequired(_)));
        assert!(err
            .message()
            .contains("top up Overpay credits on the Overpay website"));
    }

    #[test]
    fn other_422s_stay_upstream_failures() {
        let err: OpenAiError = OverpayError::Api(overpay_sdk::ApiError::from_response(
            422,
            br#"{"error":"listing is paused"}"#,
        ))
        .into();
        assert!(matches!(err, OpenAiError::UpstreamFailure(_)));
    }

    use super::*;
    use axum_test::TestServer;
    use owallet_db::Database;
    use owallet_overpay::OverpayClient;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use wiremock::matchers::{body_partial_json, method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    const MODELS: &[&str] = &["openai/gpt-5-mini", "anthropic/claude-haiku-4.5"];
    const ABANDON_MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon \
                                     abandon abandon abandon abandon about";
    const INFERENCE_ID: &str = "L1";
    const PYTHON_ID: &str = "PY1";

    fn inference_listing_body(listing_id: &str) -> Value {
        json!({"data": {
            "id": listing_id,
            "title": "AI Inference",
            "buyer_note_schema": {
                "type": "object",
                "properties": {
                    "model": {"type": "string", "enum": MODELS}
                }
            }
        }})
    }

    fn python_listing_body(listing_id: &str) -> Value {
        json!({"data": {
            "id": listing_id,
            "title": "Run Python Code",
            "description": "Run a Python 3.11 snippet in an isolated sandbox.",
            "price_usd": "$0.02",
            "free": false,
            "buyer_note_schema": {
                "type": "object",
                "required": ["code"],
                "properties": {
                    "code": {"type": "string"},
                    "stdin": {"type": "string"},
                    "requirements": {"type": "string"},
                    "requirements_lock": {"type": "string"}
                }
            }
        }})
    }

    /// Every request resolves *both* listings unconditionally (the
    /// run_python tool definition is built up front, before the first
    /// inference turn even runs) — so every completions test needs both
    /// stubbed, not just the one it's actually exercising. Query-param
    /// matching on `seller` disambiguates the two list calls; exact `path`
    /// matching on the by-id calls avoids one regex catching both ids.
    const FORECAST_ID: &str = "L-FORECAST";

    /// The forecast listing as the Rails *index* serializes it: the
    /// `provider_tool` marker rides as a curated top-level field (like
    /// `delivery_eta`), and the heavy schemas are deliberately omitted.
    fn forecast_index_row() -> Value {
        json!({
            "id": FORECAST_ID,
            "title": "AI Weather Report",
            "description": "AI-generated post-apocalyptic weather…",
            "seller": {"slug": "weather", "name": "Weather Reporter"},
            "provider_tool": {"name": "forecast"},
        })
    }

    /// The `show` payload: full description plus the buyer_note_schema —
    /// a bare-string schema (`buyer_input :text`), which the tool def
    /// must wrap in an object and unwrap at execution.
    fn forecast_show_body() -> Value {
        json!({
            "id": FORECAST_ID,
            "title": "AI Weather Report",
            "description": "AI-generated post-apocalyptic weather forecast for any location.",
            "price_usd": "$0.10",
            "free": false,
            "buyer_note_schema": {"type": "string", "title": "Enter a location"},
            "seller": {"slug": "weather", "name": "Weather Reporter"},
            "provider_tool": {"name": "forecast"},
        })
    }

    /// The unfiltered listings catalog the listing-tool registry fetches
    /// (index + the per-listing detail the registry follows up with).
    /// Mounted AFTER the seller-filtered mocks (wiremock matches in mount
    /// order), so `?seller=` lookups keep hitting their specific mocks.
    async fn mount_listing_tool_catalog(overpay: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/listings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [forecast_index_row()]
            })))
            .mount(overpay)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{FORECAST_ID}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": forecast_show_body()})),
            )
            .mount(overpay)
            .await;
    }

    async fn mount_both_listings(overpay: &MockServer) {
        mount_seller_listing(overpay, "ai-inference", INFERENCE_ID, "AI Inference").await;
        mount_seller_listing(overpay, "exec", PYTHON_ID, "Run Python Code").await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{INFERENCE_ID}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(inference_listing_body(INFERENCE_ID)),
            )
            .mount(overpay)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{PYTHON_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(python_listing_body(PYTHON_ID)))
            .mount(overpay)
            .await;
    }

    async fn mount_seller_listing(
        overpay: &MockServer,
        seller_slug: &str,
        listing_id: &str,
        title: &str,
    ) {
        Mock::given(method("GET"))
            .and(path("/api/v1/listings"))
            .and(query_param("seller", seller_slug))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": listing_id, "title": title}]
            })))
            .mount(overpay)
            .await;
    }

    async fn mount_fully_paid(overpay: &MockServer, order_id: &str) {
        mount_fully_paid_for(overpay, order_id, "ai-inference").await;
    }

    async fn mount_fully_paid_for(overpay: &MockServer, order_id: &str, seller_slug: &str) {
        mount_order_create(overpay, order_id).await;
        mount_redeem_fully_paid(overpay, seller_slug).await;
    }

    async fn mount_order_create(overpay: &MockServer, order_id: &str) {
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": order_id, "payment_status": "pending"}
            })))
            .mount(overpay)
            .await;
    }

    /// The balance left is fractional, as a real one is once a metered
    /// turn has drawn on it: a whole-cent mock let an `i64`
    /// `Redemption::credit_balance_cents` fail every paid one-shot in
    /// production while these tests passed.
    async fn mount_redeem_fully_paid(overpay: &MockServer, seller_slug: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/api/v1/merchant_credits/{seller_slug}/redeem")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 2, "credit_balance_cents": 9990.8444}
            })))
            .mount(overpay)
            .await;
    }

    /// The exact `run_python` tool definition `run_python_tool_def` builds
    /// from `python_listing_body`'s fixture schema+description — every
    /// inference turn carries this in `buyer_note.tools`, so a test that
    /// asserts on the exact buyer_note string needs it too.
    fn expected_run_python_tool_def() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "run_python",
                "description": "Run a Python 3.11 snippet in an isolated sandbox. \
                                Each call places a real marketplace order billed to the \
                                wallet (≈ $0.02 per call).",
                "parameters": {
                    "type": "object",
                    "required": ["code"],
                    "properties": {
                        "code": {"type": "string"},
                        "stdin": {"type": "string"},
                        "requirements": {"type": "string"},
                        "requirements_lock": {"type": "string"}
                    }
                }
            }
        })
    }

    /// The full tools array a chat-scoped request advertises: run_python
    /// (from the fixture listing) plus the read-only wallet tools. Spend
    /// scope appends pay_order/buy_credits — same builder the production
    /// code uses, so an exact buyer_note assertion can't silently drift.
    fn expected_tool_defs(can_spend: bool) -> Vec<Value> {
        let mut defs = vec![expected_run_python_tool_def()];
        defs.extend(wallet_tool_defs(can_spend));
        defs
    }

    fn python_delivered_content(stdout: &str, exit_code: i64) -> String {
        serde_json::to_string(&json!({
            "stdout": stdout, "stderr": "", "exit_code": exit_code,
            "duration_ms": 42, "timed_out": false
        }))
        .unwrap()
    }

    /// A realistic inference delivery. The `usage` block mirrors what the
    /// seller actually states (see the metered-settlement test below), so
    /// the turn-usage accounting is exercised by every test that delivers.
    fn delivered_content(description: &str, model: &str, error: bool) -> String {
        serde_json::to_string(&json!({
            "description": description, "model": model,
            "error": error, "credits_refunded": false,
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        }))
        .unwrap()
    }

    /// A DB with the deterministic "abandon..." wallet seeded and selected
    /// as default — same fixture `owallet-http/tests/mcp_test.rs` uses, so
    /// `resolve_owned_auth`'s NIP-98 fallback has a real key to sign with
    /// (no bearer token is written, so every request here goes the NIP-98
    /// route rather than Bearer).
    fn seeded_state(overpay_uri: &str, tmp: &TempDir) -> McpState {
        let path = tmp.path().join("test.db");
        let db = Database::init(&path, "master-pw").unwrap();
        db.write_wallet("npub1abandon", ABANDON_MNEMONIC, Some("0xabc"))
            .unwrap();
        db.write_default_npub("npub1abandon").unwrap();
        let overpay = Arc::new(OverpayClient::new(overpay_uri).unwrap());
        // This test's mock server is already bound: a cached listing keyed
        // to its port can only be a previous server's, gone stale.
        clear_listing_rates();
        McpState::new(Arc::new(Mutex::new(db)), overpay)
    }

    fn test_server(state: McpState) -> TestServer {
        test_server_with_scopes(state, "chat")
    }

    /// Same, but the key carries the given scopes — "chat spend" unlocks
    /// the wallet spending tools.
    fn test_server_with_scopes(state: McpState, scopes: &str) -> TestServer {
        test_server_with_key(state, scopes, None)
    }

    /// Same, with the key's daily budget (cents) also set.
    fn test_server_with_key(
        state: McpState,
        scopes: &str,
        daily_budget_usd_cents: Option<i64>,
    ) -> TestServer {
        let key = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "test", scopes, daily_budget_usd_cents)
            .unwrap()
            .1;
        let mut server = TestServer::new(router(state)).unwrap();
        server.add_header(header::AUTHORIZATION, format!("Bearer {key}"));
        server
    }

    fn fast_test_server(state: McpState) -> TestServer {
        // Real production timing (120s/1s) would make the timeout test
        // itself time out CI. This is the one router-construction knob
        // `router_with_timing` exists for.
        let key = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "test", "chat", None)
            .unwrap()
            .1;
        let app = router_with_timing(state, Duration::from_millis(150), Duration::from_millis(30));
        let mut server = TestServer::new(app).unwrap();
        server.add_header(header::AUTHORIZATION, format!("Bearer {key}"));
        server
    }

    #[tokio::test]
    async fn status_requires_a_provider_key() {
        let tmp = TempDir::new().unwrap();
        let state = seeded_state("http://127.0.0.1:1", &tmp);
        let server = TestServer::new(router(state)).unwrap();
        let response = server.get("/status").await;
        response.assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn status_reports_projected_balances_credits_and_key_budget() {
        let overpay = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/account"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "account_number": "1234567890123456"
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/merchant_credits"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "holder_type": "user", "seller_slug": "ai-inference",
                    "balance_cents": 480, "id": "MC1"
                }]
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        // EVM RPC on a dead local port: the balance read fails fast into
        // `balance_error` instead of reaching out to a real chain.
        let state = seeded_state(&overpay.uri(), &tmp)
            .with_evm("http://127.0.0.1:1".into(), "eip155:8453".into());
        let server = test_server_with_key(state, "chat", Some(500));

        let response = server.get("/status").await;
        response.assert_status_ok();
        let body: Value = response.json();

        // Chain-free: the projection must drop identifiers the raw
        // account payload carries.
        for leak in ["address", "npub", "pubkey", "zcash_address"] {
            assert!(body.get(leak).is_none(), "{leak} must not leak: {body}");
        }
        let credits = body["merchant_credits"].as_array().expect("credits");
        assert_eq!(credits[0]["seller_slug"], "ai-inference");
        assert_eq!(credits[0]["balance_cents"], 480);
        assert!(
            credits[0].get("id").is_none(),
            "credit ids are not projected"
        );
        assert_eq!(body["key_budget"]["daily_budget_usd"], 5.0);
        assert_eq!(body["key_budget"]["spent_today_usd"], 0.0);
        assert_eq!(body["key_budget"]["remaining_today_usd"], 5.0);
        assert_eq!(
            body["key_can_spend"], false,
            "a chat-scoped key reports no spend scope"
        );
        assert!(
            body["balance_error"].is_string(),
            "dead RPC surfaces balance_error"
        );
        assert!(body["as_of"].is_string(), "as_of stamp present");
        assert_eq!(
            body["overpay_url"].as_str().expect("overpay_url"),
            overpay.uri().trim_end_matches('/'),
            "status reports the wallet's configured marketplace URL"
        );
    }

    #[test]
    fn provider_key_is_required_and_binds_the_wallet() {
        let tmp = TempDir::new().unwrap();
        let state = seeded_state("http://127.0.0.1:1", &tmp);
        let key = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "test", "chat", None)
            .unwrap()
            .1;

        assert!(authenticate_provider_key(&state, &HeaderMap::new()).is_err());

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {key}").parse().unwrap(),
        );
        let (authenticated, can_spend, key_id) = match authenticate_provider_key(&state, &headers) {
            Ok(auth) => auth,
            Err(_) => panic!("valid provider key should authenticate"),
        };
        assert_eq!(authenticated.active_npub.as_deref(), Some("npub1abandon"));
        assert!(!can_spend, "a chat-scoped key must not authorize spending");
        assert!(
            key_id.is_some(),
            "every key carries the budget handle — operating spend is accounted too"
        );

        let spend_key = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "test", "chat spend", None)
            .unwrap()
            .1;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {spend_key}").parse().unwrap(),
        );
        let Ok((_, can_spend, key_id)) = authenticate_provider_key(&state, &headers) else {
            panic!("valid spend-scoped key should authenticate");
        };
        assert!(can_spend);
        assert!(key_id.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn models_reads_the_listings_own_curated_enum() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s.get("/models").await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["object"], "list");
        let ids: Vec<String> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            ids[0], DEFAULT_MODEL,
            "the sentinel is always listed first: {ids:?}"
        );
        assert_eq!(&ids[1..], MODELS);
        assert_eq!(body["data"][0]["object"], "model");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn models_carry_each_variants_price_context_and_availability() {
        let overpay = MockServer::start().await;
        mount_seller_listing(&overpay, "ai-inference", INFERENCE_ID, "AI Inference").await;
        let mut listing = inference_listing_body(INFERENCE_ID);
        listing["data"]["variants"] = json!([
            {
                "key": "openai/gpt-5-mini", "title": "OpenAI: GPT-5 Mini", "active": true,
                "metadata": {"context_length": 400000}, "min_authorization_cents": 3,
                "rate_card": {
                    "input_cents_per_mtok": 25.0, "output_cents_per_mtok": 200.0,
                    "cache_read_cents_per_mtok": 2.5, "markup": 0.2,
                    "long_context": [{"min_input_tokens": 50000,
                                      "input_cents_per_mtok": 50.0, "output_cents_per_mtok": 300.0}],
                    "as_of": "2026-10-01T00:00:00Z",
                },
            },
            {"key": "anthropic/claude-haiku-4.5", "title": "anthropic/claude-haiku-4.5",
             "active": false, "rate_card": {}},
        ]);
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{INFERENCE_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(listing))
            .mount(&overpay)
            .await;
        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let body: Value = s.get("/models").await.json();
        let data = body["data"].as_array().unwrap();
        assert_eq!(data[0]["id"], DEFAULT_MODEL);
        assert!(
            data[0].get("pricing").is_none(),
            "the seller prices default"
        );

        let mini = &data[1];
        assert_eq!(mini["name"], "OpenAI: GPT-5 Mini");
        assert_eq!(mini["context_length"], 400000);
        assert_eq!(mini["active"], true);
        assert_eq!(
            mini["pricing"],
            json!({
                "input": 0.3, "output": 2.4, "cache_read": 0.03,
                "long_context": [{"min_input_tokens": 50000, "input": 0.6, "output": 3.6}],
                "min_charge": 0.0, "min_authorization": 0.03,
                "basis": "list", "as_of": "2026-10-01T00:00:00Z",
            }),
            "USD per Mtok with the 20% markup in"
        );

        let haiku = &data[2];
        assert_eq!(haiku["active"], false);
        assert!(
            haiku.get("name").is_none(),
            "a title equal to the id adds nothing"
        );
        assert!(
            haiku.get("pricing").is_none(),
            "an empty rate card is no price, not $0"
        );
        assert!(haiku.get("context_length").is_none());
    }

    #[test]
    fn model_pricing_reads_the_metered_rate_card() {
        let listing = metered_listing();
        let card = &listing["data"]["variants"][0]["rate_card"];
        let pricing = model_pricing(card).unwrap();
        assert_eq!((pricing.input, pricing.output), (3.6, 18.0));
        assert_eq!(
            pricing.long_context,
            vec![LongContextPricing {
                min_input_tokens: 50000,
                input: 7.2,
                output: 27.0
            }]
        );
        assert_eq!(model_pricing(&json!({"input_cents_per_mtok": 1.0})), None);
        assert_eq!(pricing.typical, None, "only when the seller publishes it");

        // The cheapest provider's rates, with the same markup.
        let card = json!({"input_cents_per_mtok": 45.0, "output_cents_per_mtok": 360.0, "markup": 0.2,
                          "typical_input_cents_per_mtok": 15.0, "typical_output_cents_per_mtok": 120.0});
        assert_eq!(
            model_pricing(&card).unwrap().typical,
            Some(TypicalPricing {
                input: 0.18,
                output: 1.44
            })
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validate_request_accepts_the_default_sentinel_without_touching_overpay() {
        // No mocks registered at all -- validate_request must not need a
        // live catalog fetch to accept `DEFAULT_MODEL`, since the whole
        // point is that it works even when the listing can't be reached
        // (e.g. right after `owallet install` wrote a fallback provider
        // entry with only this model, per its own doc comment).
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let req = ChatCompletionRequest {
            model: DEFAULT_MODEL.to_string(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            stream: false,
            tools: None,
            tool_choice: None,
            session_id: None,
            prompt_cache_key: None,
            plain: false,
        };
        assert!(validate_request(&state, &req).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_forwards_the_default_sentinel_to_the_listing_as_is() {
        // The listing's own `coerce_model` (Ruby) is what actually resolves
        // "default" to a real model id and calls OpenRouter with it -- this
        // endpoint's job is only to forward the literal string unchanged,
        // same as any other model value, which this asserts directly on
        // the buyer_note the order carries.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;

        let expected_note = serde_json::to_string(&json!({
            "model": DEFAULT_MODEL,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": expected_tool_defs(false),
            "tool_choice": "auto"
        }))
        .unwrap();
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .and(body_partial_json(json!({
                "listing_id": "L1",
                "buyer_note": expected_note
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "OD", "payment_status": "pending"}
            })))
            .expect(1)
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/ai-inference/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 2, "credit_balance_cents": 100}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OD"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OD", "fulfillment_status": "delivered",
                    // Reports back whatever real model the listing actually
                    // resolved "default" to -- this endpoint doesn't need
                    // to know or care what that was.
                    "delivered_content": delivered_content("hi there", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": DEFAULT_MODEL,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["choices"][0]["message"]["content"], "hi there");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_rejects_a_model_outside_the_safelist() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "not/a-real-model",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = res.json();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not/a-real-model"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_rejects_empty_messages() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({"model": "openai/gpt-5-mini", "messages": []}))
            .await;

        res.assert_status(StatusCode::BAD_REQUEST);
        let body: Value = res.json();
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_buffered_happy_path_forwards_the_full_message_history() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;

        // Asserts the exact buyer_note the order carries: the full
        // messages array (not a flattened prompt), JSON-encoded as a
        // string per create_order's Python-parity wire shape.
        let expected_note = serde_json::to_string(&json!({
            "model": "openai/gpt-5-mini",
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "say hi"}
            ],
            "tools": expected_tool_defs(false),
            "tool_choice": "auto"
        }))
        .unwrap();
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .and(body_partial_json(json!({
                "listing_id": "L1",
                "buyer_note": expected_note
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "O1", "payment_status": "pending"}
            })))
            .expect(1)
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/ai-inference/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 2, "credit_balance_cents": 100}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "O1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Hello!", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [
                    {"role": "system", "content": "be terse"},
                    {"role": "user", "content": "say hi"}
                ],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["model"], "openai/gpt-5-mini");
        assert!(body["id"].as_str().unwrap().starts_with("chatcmpl-"));
        assert_eq!(body["choices"][0]["message"]["role"], "assistant");
        assert_eq!(body["choices"][0]["message"]["content"], "Hello!");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
    }

    /// Rails offloads any delivery over 4 KB to object storage and returns
    /// `delivered_content_url` in its place. A long reply used to fail the
    /// (already paid) turn with "order has no delivered_content".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completion_reads_a_long_reply_offloaded_to_a_blob_url() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "O1", "payment_status": "pending"}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/ai-inference/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 2, "credit_balance_cents": 100}
            })))
            .mount(&overpay)
            .await;
        let long_reply = "word ".repeat(1200);
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "O1", "fulfillment_status": "delivered",
                    "delivered_content_type": "application/json",
                    "delivered_content_url": format!("{}/rails/active_storage/blobs/b1/delivered-O1.json", overpay.uri()),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/rails/active_storage/blobs/b1/delivered-O1.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(delivered_content(
                    &long_reply,
                    "openai/gpt-5-mini",
                    false,
                )),
            )
            .expect(1)
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "write a lot"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            long_reply.as_str()
        );
    }

    /// A one-shot purchase whose seller stalls: the paid order's id comes
    /// back as a pending result (not a bare timeout error that loses it and
    /// invites a paid retry), and every in-flight poll streams progress —
    /// which is what keeps an MCP client's request timeout from firing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_one_shot_returns_the_paid_order_as_pending_and_streams_progress() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "O7", "payment_status": "pending"}
            })))
            .expect(1)
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/exec/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 5, "credit_balance_cents": 95}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "O7", "payment_status": "paid", "fulfillment_status": "awaiting_seller"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = ProgressSink::new(tx, Some(json!("tok")));
        let mut usage = TurnUsage::default();

        let out = run_python_tool(
            &state,
            &auth,
            &json!({"code": "print(1)"}),
            Duration::from_millis(80),
            Duration::from_millis(10),
            None,
            &mut usage,
            Some(&sink),
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("a stall is a pending result, not an error: {}", e.message()));

        assert_eq!(out["order_id"], "O7");
        assert_eq!(out["pending"], true);
        assert_eq!(out["payment_status"], "paid");
        assert_eq!(out["fulfillment_status"], "awaiting_seller");
        assert_eq!(out["charged_cents"], 5);
        assert!(
            out["error"].as_str().unwrap().contains("do not buy again"),
            "{out}"
        );
        assert!(out["hint"].as_str().unwrap().contains("get_order"), "{out}");
        assert_eq!(
            usage.charged_micros, 50_000,
            "the paid deposit still counts toward the turn"
        );

        let note = rx.try_recv().expect("in-flight polls stream progress");
        assert_eq!(note["method"], "notifications/progress");
        assert_eq!(note["params"]["data"]["order_id"], "O7");

        // The MCP transport's text for it names the order and the next step.
        let text = crate::render::render(
            "run_python",
            &crate::projection::sanitize("run_python", &out),
        );
        assert!(text.contains("O7") && text.contains("get_order"), "{text}");
    }

    /// An image delivery (a generated PNG behind `delivered_content_url`)
    /// is a success: the result carries the link, its type and size — not
    /// "delivered content: file is not UTF-8 text", which failed a paid
    /// generate_image call outright. Binary types are never downloaded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_image_delivery_comes_back_as_a_link_not_an_error() {
        let overpay = MockServer::start().await;
        let link = format!(
            "{}/rails/active_storage/blobs/redirect/img/delivered-G1.png",
            overpay.uri()
        );
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/G1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "G1", "payment_status": "paid", "fulfillment_status": "delivered",
                         "delivered_content_type": "image/png", "delivered_content_url": link}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/rails/active_storage/blobs/redirect/img/delivered-G1.png",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(vec![0x89, b'P', b'N', b'G', 0xff, 0xfe, 0x00, 0x01]),
            )
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let snap = get_order_resolved(&state, &auth, "G1")
            .await
            .unwrap_or_else(|e| panic!("an image is a delivery, not an error: {e}"));
        let out = extract_listing_delivered("G1", &snap);
        assert_eq!(out["fulfillment_status"], "delivered");
        assert_eq!(out["delivered_content_url"], link);
        assert_eq!(out["delivered_content_type"], "image/png");
        assert_eq!(out["delivered_content_bytes"], 8);
        assert!(out.get("delivered_content").is_none(), "{out}");
        assert!(out.get("error").is_none(), "{out}");

        // A non-UTF-8 file with no telling type is a binary delivery too.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/G2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "G2", "fulfillment_status": "delivered",
                         "delivered_content_url": format!("{}/blobs/raw", overpay.uri())}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/blobs/raw"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/octet-stream")
                    .set_body_bytes(vec![0xff, 0xfe, 0xfd]),
            )
            .mount(&overpay)
            .await;
        let snap = get_order_resolved(&state, &auth, "G2").await.unwrap();
        let out = extract_listing_delivered("G2", &snap);
        assert_eq!(out["delivered_content_type"], "application/octet-stream");
        assert_eq!(out["delivered_content_bytes"], 3);
        assert!(out.get("delivered_content").is_none(), "{out}");
    }

    /// Paid, then the order can't be read: the result still carries the
    /// order id (and the charge), so the model follows it up rather than
    /// buying again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_paid_one_shot_still_returns_its_order_id() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "O8", "payment_status": "pending"}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/exec/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 5, "credit_balance_cents": 95}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O8"))
            .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let mut usage = TurnUsage::default();
        let out = run_python_tool(
            &state,
            &auth,
            &json!({"code": "print(1)"}),
            Duration::from_millis(80),
            Duration::from_millis(10),
            None,
            &mut usage,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("a paid order keeps its id: {}", e.message()));
        assert_eq!(out["order_id"], "O8");
        assert_eq!(out["payment_status"], "paid");
        assert_eq!(out["charged_cents"], 5);
        assert!(
            out["error"].as_str().unwrap().contains("do not buy again"),
            "{out}"
        );
        assert_eq!(usage.charged_micros, 50_000);
        let text = crate::render::render(
            "run_python",
            &crate::projection::sanitize("run_python", &out),
        );
        assert!(text.contains("order_id: O8"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_insufficient_credits_returns_402() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "O2", "payment_status": "pending"}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/ai-inference/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "partial", "amount_redeemed_cents": 0,
                         "credit_balance_cents": 0, "message": "No available credits"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status(StatusCode::PAYMENT_REQUIRED);
        let body: Value = res.json();
        assert_eq!(body["error"]["type"], "insufficient_quota");
        // Points at something a user with zero credits can actually run —
        // not an MCP tool, which needs a (paid) model turn to invoke.
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("top up Overpay credits on the Overpay website"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_surfaces_a_delivered_upstream_error_as_a_real_error() {
        // The Ruby listing's deliver_upstream_error path marks the order
        // `delivered` (not `failed`) with `error: true` in the payload —
        // this must not come back to the client as if it were the
        // assistant's answer.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_fully_paid(&overpay, "O3").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "O3", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "The model provider could not serve this request: model deprecated",
                        "openai/gpt-5-mini", true
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status(StatusCode::BAD_GATEWAY);
        let body: Value = res.json();
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("model deprecated"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_times_out_on_a_stuck_order() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_fully_paid(&overpay, "O4").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "O4", "fulfillment_status": "awaiting_seller"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = fast_test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status(StatusCode::BAD_GATEWAY);
        let body: Value = res.json();
        assert!(body["error"]["message"].as_str().unwrap().contains("O4"));
    }

    /// A seller's buffer growing across polls, then delivering — mirrors
    /// `mcp_get_order_wait_streams_seller_output_as_deltas` in
    /// `owallet-http/tests/mcp_test.rs`, adapted to this endpoint's own
    /// polling loop and OpenAI chunk shape.
    struct GrowingBuffer {
        calls: AtomicUsize,
    }
    impl Respond for GrowingBuffer {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = match n {
                0 => json!({"data": {
                    "id": "O5", "fulfillment_status": "processing",
                    "partial_content": "Four score", "partial_seq": 1,
                }}),
                1 => json!({"data": {
                    "id": "O5", "fulfillment_status": "processing",
                    "partial_content": "Four score and seven", "partial_seq": 2,
                }}),
                // Delivered text matches the last partial exactly — the
                // real invariant for this listing (stream() and the text
                // it accumulates happen in the same loop). The mismatched
                // case (delivered text longer than anything ever streamed)
                // is its own dedicated test, below.
                _ => json!({"data": {
                    "id": "O5", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "Four score and seven", "openai/gpt-5-mini", false
                    ),
                }}),
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_streaming_emits_incremental_deltas_then_done() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_fully_paid(&overpay, "O5").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O5"))
            .respond_with(GrowingBuffer {
                calls: AtomicUsize::new(0),
            })
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();

        let deltas: Vec<String> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();

        assert_eq!(
            deltas,
            vec!["Four score".to_string(), " and seven".to_string()],
            "each chunk should carry only the newly generated text:\n{text}"
        );
        assert!(text.trim_end().ends_with("data: [DONE]"), "stream: {text}");

        // The last chunk that carries choices ends the turn; the usage
        // frame that follows it deliberately has none (OpenAI's
        // include_usage shape), so it is excluded here and asserted below.
        let finish_reasons: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| !v["choices"].as_array().is_none_or(|c| c.is_empty()))
            .map(|v| v["choices"][0]["finish_reason"].clone())
            .collect();
        assert_eq!(
            finish_reasons.last(),
            Some(&Value::String("stop".to_string())),
            "final content chunk must carry finish_reason=stop: {text}"
        );

        let usage = last_stream_usage(&text).expect("stream must end with a usage frame");
        assert_eq!(usage["prompt_tokens"], json!(11), "usage: {text}");
        assert_eq!(usage["completion_tokens"], json!(7), "usage: {text}");
        assert_eq!(usage["total_tokens"], json!(18), "usage: {text}");
    }

    /// The `usage` block off the last usage-bearing frame of an SSE body.
    fn last_stream_usage(text: &str) -> Option<Value> {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v.get("usage").cloned())
            .next_back()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_completions_streaming_catches_up_a_reply_that_finished_before_the_first_poll() {
        // No partial_content was ever observed -- the order is already
        // `delivered` on the very first poll. The full text must still
        // reach the client as one chunk, not be silently dropped.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_fully_paid(&overpay, "O6").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O6"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "O6", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("instant reply", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let deltas: Vec<String> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(deltas, vec!["instant reply".to_string()], "stream: {text}");
    }

    // ---- tool-calling: run_python executed server-side ----

    fn delivered_content_with_tool_call(
        model: &str,
        call_id: &str,
        tool_name: &str,
        arguments: &str,
    ) -> String {
        serde_json::to_string(&json!({
            "description": "", "model": model, "error": false, "credits_refunded": false,
            "tool_calls": [{
                "id": call_id, "type": "function",
                "function": { "name": tool_name, "arguments": arguments }
            }]
        }))
        .unwrap()
    }

    /// Routes `POST /api/v1/orders` to a fresh, incrementing order id per
    /// listing (`OR-0`, `OR-1`, … for AI Inference; `PY-0`, `PY-1`, … for the
    /// Python listing) based on the request's `listing_id` — so a test
    /// spanning multiple inference turns and tool executions can mount a
    /// distinct, deterministic GET response for each one.
    #[derive(Default)]
    struct OrderCreateRouter {
        inference_calls: AtomicUsize,
        python_calls: AtomicUsize,
        forecast_calls: AtomicUsize,
        /// The buyer_note of the last forecast order, for verbatim-string
        /// assertions (a `buyer_input :text` note must arrive unquoted).
        forecast_note: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
        /// The buyer_note of the last inference order — passthrough tests
        /// assert the caller's tools rode it verbatim.
        inference_note: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    }
    impl Respond for OrderCreateRouter {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let listing_id = body
                .get("listing_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = if listing_id == INFERENCE_ID {
                *self.inference_note.lock().unwrap() = body.get("buyer_note").cloned();
                format!("OR-{}", self.inference_calls.fetch_add(1, Ordering::SeqCst))
            } else if listing_id == PYTHON_ID {
                format!("PY-{}", self.python_calls.fetch_add(1, Ordering::SeqCst))
            } else if listing_id == FORECAST_ID {
                *self.forecast_note.lock().unwrap() = body.get("buyer_note").cloned();
                format!("F-{}", self.forecast_calls.fetch_add(1, Ordering::SeqCst))
            } else {
                panic!("unexpected listing_id in create_order body: {body}");
            };
            ResponseTemplate::new(201)
                .set_body_json(json!({"data": {"id": id, "payment_status": "pending"}}))
        }
    }

    async fn mount_order_router(overpay: &MockServer) {
        mount_order_router_capturing(overpay).await;
    }

    /// Like [`mount_order_router`] but hands back the forecast buyer_note
    /// capture slot.
    async fn mount_order_router_capturing(
        overpay: &MockServer,
    ) -> std::sync::Arc<std::sync::Mutex<Option<Value>>> {
        let note = std::sync::Arc::new(std::sync::Mutex::new(None));
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(OrderCreateRouter {
                forecast_note: note.clone(),
                ..Default::default()
            })
            .mount(overpay)
            .await;
        mount_redeem_fully_paid(overpay, "ai-inference").await;
        mount_redeem_fully_paid(overpay, "exec").await;
        note
    }

    /// Like [`mount_order_router`] but hands back the last inference
    /// order's buyer_note (a JSON-encoded string — parse before asserting).
    async fn mount_order_router_capturing_inference(
        overpay: &MockServer,
    ) -> std::sync::Arc<std::sync::Mutex<Option<Value>>> {
        let note = std::sync::Arc::new(std::sync::Mutex::new(None));
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(OrderCreateRouter {
                inference_note: note.clone(),
                ..Default::default()
            })
            .mount(overpay)
            .await;
        mount_redeem_fully_paid(overpay, "ai-inference").await;
        mount_redeem_fully_paid(overpay, "exec").await;
        note
    }

    /// Rails may deliver an order's result as a file — `delivered_content_url`,
    /// a signed Active Storage link that redirects to blob storage — rather
    /// than inline. That used to fail the turn as "order has no
    /// delivered_content"; the link must be followed instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passthrough_follows_a_file_delivered_result() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        let link = format!(
            "{}/rails/active_storage/blobs/redirect/signed-abc",
            overpay.uri()
        );
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "OR-0", "fulfillment_status": "delivered", "delivered_content_url": link}
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/rails/active_storage/blobs/redirect/signed-abc"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/blobs/1"))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/blobs/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(delivered_content(
                    "Delivered as a file.",
                    "openai/gpt-5-mini",
                    false,
                )),
            )
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
            }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Delivered as a file."
        );
    }

    /// A failed order ends the wait too; its reason must reach the caller,
    /// not "order has no delivered_content".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_order_reports_the_sellers_reason() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "OR-0", "fulfillment_status": "failed",
                         "fulfillment_error": "upstream provider returned 529 overloaded"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
            }))
            .await;
        let body: Value = res.json();
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("529 overloaded"), "{body}");
        assert!(!message.contains("no delivered_content"), "{body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_chat_completion_executes_a_tool_call_then_returns_the_final_answer() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Turn 1: the model calls run_python instead of answering directly.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "run_python", r#"{"code": "print(1+1)"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        // The tool itself: a real, separate order against the Python listing.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("2\n", 0),
                }
            })))
            .mount(&overpay)
            .await;
        // Turn 2: given the tool's result, the model answers for real.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("The answer is 2.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "what is 1+1?"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["choices"][0]["message"]["content"], "The answer is 2.");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        // The chatcmpl id is the *last* inference order's id -- the turn
        // that actually produced the answer -- not the first (tool-calling)
        // turn.
        assert_eq!(body["id"], "chatcmpl-OR-1");

        // Usage covers the whole turn, not just the turn that answered:
        // three real orders were placed and paid (two inference turns plus
        // the run_python order), each redeeming the mock's 2¢. A tool order
        // carries no tokens of its own, so only the two model turns'
        // token counts land.
        assert_eq!(body["usage"]["charged_cents"], json!(6), "body: {body}");
        assert_eq!(body["usage"]["cost"], json!(0.06), "body: {body}");
        assert_eq!(body["usage"]["prompt_tokens"], json!(11), "body: {body}");
        assert_eq!(body["usage"]["completion_tokens"], json!(7), "body: {body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_that_pays_nothing_reports_zero_rather_than_guessing() {
        // No delivery states `charged_cents` and the mock redeems nothing
        // meaningful, so the endpoint reports what it knows instead of
        // inventing a token-price estimate the wallet never paid.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": serde_json::to_string(&json!({
                        "description": "Hi.", "model": "openai/gpt-5-mini",
                        "error": false, "credits_refunded": false,
                    }))
                    .unwrap(),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["usage"]["prompt_tokens"], json!(0), "body: {body}");
        assert_eq!(body["usage"]["completion_tokens"], json!(0), "body: {body}");
        assert_eq!(body["usage"]["total_tokens"], json!(0), "body: {body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passthrough_returns_client_tool_calls_instead_of_executing() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note = mount_order_router_capturing_inference(&overpay).await;

        // The model calls the *caller's* tool. In server mode this name
        // would be rejected as unknown and looped on; in passthrough it
        // must come back unexecuted — as the only order placed.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_ld", "list_dir", r#"{"path": "."}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let client_tools = json!([{
            "type": "function",
            "function": {
                "name": "list_dir",
                "description": "List a directory",
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
            }
        }]);

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "what's in the cwd?"}],
                "tools": client_tools,
                "tool_choice": "auto",
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        let message = &body["choices"][0]["message"];
        assert_eq!(
            message["content"],
            Value::Null,
            "pure tool-call turn: {body}"
        );
        assert_eq!(message["tool_calls"][0]["id"], "call_ld");
        assert_eq!(message["tool_calls"][0]["function"]["name"], "list_dir");
        // One order, unexecuted — the id proves no second turn ran.
        assert_eq!(body["id"], "chatcmpl-OR-0");

        // The caller's definitions rode the buyer_note verbatim; the
        // server roster did not.
        let captured = note.lock().unwrap().clone().expect("buyer_note captured");
        let inner: Value = serde_json::from_str(captured.as_str().unwrap()).unwrap();
        assert_eq!(inner["tools"], client_tools);
        assert_eq!(inner["tool_choice"], "auto");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plain_completion_sends_no_tools_and_runs_one_turn() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note = mount_order_router_capturing_inference(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Testing compaction", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .add_header(TOOLS_HEADER, "none")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "Generate a title for this conversation"}],
                "tool_choice": "auto",
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Testing compaction"
        );
        assert_eq!(body["id"], "chatcmpl-OR-0", "one order, no loop");
        let captured = note.lock().unwrap().clone().expect("buyer_note captured");
        let inner: Value = serde_json::from_str(captured.as_str().unwrap()).unwrap();
        assert!(
            inner.get("tools").is_none(),
            "no roster, no empty array: {inner}"
        );
        assert!(
            inner.get("tool_choice").is_none(),
            "no tool_choice without tools: {inner}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plain_request_with_its_own_tools_keeps_them() {
        let tools = vec![json!({"type": "function", "function": {"name": "x"}})];
        let req = ChatCompletionRequest {
            model: "m".into(),
            messages: vec![],
            stream: false,
            tools: Some(tools.clone()),
            tool_choice: None,
            session_id: None,
            prompt_cache_key: None,
            plain: true,
        };
        assert_eq!(req.client_tools(), Some(&tools[..]));
        let bare = ChatCompletionRequest {
            tools: None,
            plain: false,
            ..req
        };
        assert_eq!(bare.client_tools(), None, "no header: the server loop");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_tools_header_value_is_a_400() {
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .add_header(TOOLS_HEADER, "some")
            .json(&json!({"model": "openai/gpt-5-mini", "messages": [{"role": "user", "content": "hi"}]}))
            .await;
        res.assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passthrough_round_trips_tool_results_to_a_final_answer() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note = mount_order_router_capturing_inference(&overpay).await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Two files: a and b.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        // The continuation request an OpenAI client sends after executing
        // the call: its history carries the assistant tool_calls turn and
        // the tool result.
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [
                    {"role": "user", "content": "what's in the cwd?"},
                    {"role": "assistant", "content": null, "tool_calls": [{
                        "id": "call_ld", "type": "function",
                        "function": {"name": "list_dir", "arguments": "{\"path\": \".\"}"}
                    }]},
                    {"role": "tool", "tool_call_id": "call_ld", "content": "a\nb\n"},
                ],
                "tools": [{"type": "function", "function": {"name": "list_dir", "parameters": {}}}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Two files: a and b."
        );
        assert!(body["choices"][0]["message"].get("tool_calls").is_none());

        // The tool round survived normalization into the buyer_note.
        let captured = note.lock().unwrap().clone().expect("buyer_note captured");
        let inner: Value = serde_json::from_str(captured.as_str().unwrap()).unwrap();
        let messages = inner["messages"].as_array().unwrap();
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_ld");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_ld");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_empty_tools_array_stays_in_server_mode() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note = mount_order_router_capturing_inference(&overpay).await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Hi.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [],
            }))
            .await;

        res.assert_status_ok();
        // Server mode advertised its own roster despite the empty array —
        // some SDKs send `tools: []` for plain chat.
        let captured = note.lock().unwrap().clone().expect("buyer_note captured");
        let inner: Value = serde_json::from_str(captured.as_str().unwrap()).unwrap();
        let names: Vec<&str> = inner["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .collect();
        assert!(
            names.contains(&"run_python"),
            "server roster expected: {names:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_passthrough_hands_back_tool_call_chunks() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_ld", "list_dir", r#"{"path": "."}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "what's in the cwd?"}],
                "tools": [{"type": "function", "function": {"name": "list_dir", "parameters": {}}}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let chunks: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();

        let call_chunk = chunks
            .iter()
            .find(|c| c["choices"][0]["delta"].get("tool_calls").is_some())
            .unwrap_or_else(|| panic!("no tool_calls delta in stream:\n{text}"));
        let call = &call_chunk["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(call["index"], 0, "streaming fragments group by index");
        assert_eq!(call["id"], "call_ld");
        assert_eq!(call["function"]["name"], "list_dir");

        let finish = chunks
            .iter()
            .filter_map(|c| c["choices"][0]["finish_reason"].as_str())
            .next_back();
        assert_eq!(finish, Some("tool_calls"), "stream:\n{text}");
        assert!(
            text.contains("data: [DONE]"),
            "stream ends with DONE:\n{text}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_chat_completion_hits_the_iteration_cap_and_errors() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Every inference turn calls the tool again -- the conversation
        // never converges to a final answer, and even the forced
        // tool_choice:"none" landing turn yields tool calls with no text
        // (this mock matches OR-10 too), so the cap error still fires.
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/v1/orders/OR-\d+$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-x", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_x", "run_python", r#"{"code": "print(1)"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/v1/orders/PY-\d+$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-x", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("1\n", 0),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "loop forever"}],
            }))
            .await;

        res.assert_status(StatusCode::BAD_GATEWAY);
        let body: Value = res.json();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("safety cap"),
            "body: {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hitting_the_cap_lands_on_a_final_no_tools_turn_instead_of_an_error() {
        // The purchase-loop regression: real orders can be created and paid
        // before the iteration cap trips, so the cap must end in a forced
        // tool_choice:"none" turn that reports what happened — not a 502
        // that throws the context away.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Turns 0-9 (single-digit order ids only): the model keeps
        // checking the same order instead of answering.
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/v1/orders/OR-\d$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-x", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_x", "get_order_status", r#"{"order_id": "ORD-5"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/ORD-5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "ORD-5", "payment_status": "paid", "fulfillment_status": "delivered"}
            })))
            .mount(&overpay)
            .await;
        // Turn 10 is the forced landing turn: tools disabled, text answer.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-10", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "Order ORD-5 is paid and delivered.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "is my order paid?"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Order ORD-5 is paid and delivered."
        );
        assert_eq!(body["id"], "chatcmpl-OR-10");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_chat_completion_recovers_from_an_unknown_tool_name() {
        // A hallucinated tool call must not abort the request -- it feeds
        // back as a tool-result error the model itself can react to, the
        // same way a real coding agent would surface a failed tool call.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "delete_the_universe", "{}"
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "I can't do that, but here's what I can tell you.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "do something"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "I can't do that, but here's what I can tell you."
        );
    }

    /// Turn 2's stream: one partial chunk, then delivered. A separate
    /// struct (not the earlier `GrowingBuffer`) because this test's order
    /// id and text differ and the two shouldn't share mutable state anyway.
    struct SecondTurnStream {
        calls: AtomicUsize,
    }
    impl Respond for SecondTurnStream {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = if n == 0 {
                json!({"data": {
                    "id": "OR-1", "fulfillment_status": "processing",
                    "partial_content": "The answer", "partial_seq": 1,
                }})
            } else {
                json!({"data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("The answer is 4.", "openai/gpt-5-mini", false),
                }})
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_executes_a_tool_call_then_streams_the_final_turn() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Turn 1: a pure tool call -- no text of its own to stream.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "run_python", r#"{"code": "print(2+2)"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("4\n", 0),
                }
            })))
            .mount(&overpay)
            .await;
        // Turn 2: streams for real -- proves `streamed` reset to 0 for the
        // new order rather than continuing turn 1's (empty) counter.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(SecondTurnStream {
                calls: AtomicUsize::new(0),
            })
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "what is 2+2?"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let deltas: Vec<String> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();

        assert_eq!(
            deltas,
            vec!["The answer".to_string(), " is 4.".to_string()],
            "turn 1 (pure tool call) streams nothing; turn 2 streams its partial \
             then catches up the tail:\n{text}"
        );
        assert!(text.trim_end().ends_with("data: [DONE]"), "stream: {text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_emits_an_initial_role_delta_and_keeps_one_id_for_the_whole_response() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Turn 1: a tool call -- proves the id assigned on turn 1's order
        // (OR-0) survives into turn 2 (OR-1), which is a *different* real
        // order. Real OpenAI clients treat `id` as the response's stable
        // identity across every chunk they receive.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "run_python", r#"{"code": "print(1)"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("1\n", 0),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("It's 1.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "print 1"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let chunks: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();

        assert_eq!(
            chunks[0]["choices"][0]["delta"],
            json!({"role": "assistant"}),
            "the very first chunk must be a bare role delta: {text}"
        );
        let ids: Vec<&str> = chunks.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert!(
            ids.iter().all(|id| *id == "chatcmpl-OR-0"),
            "every chunk across both turns must share turn 1's id: {ids:?}\n{text}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_reports_a_stuck_order_as_a_normal_chunk_sequence_not_an_out_of_band_event() {
        // A client that only understands `chat.completion.chunk`-shaped
        // `data:` frames must still see the failure as visible text ending
        // in a real finish_reason + [DONE] -- not a custom `event: error`
        // frame it has no reason to specifically handle.
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_fully_paid(&overpay, "O8").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/O8"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "O8", "fulfillment_status": "awaiting_seller"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = fast_test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .await;

        // The status/headers are already committed to the SSE stream by
        // the time a mid-stream failure is discovered, so this is still
        // 200 -- the failure has to be encoded in the body instead.
        res.assert_status_ok();
        let text = res.text();
        assert!(
            !text.contains("event:"),
            "no custom SSE event framing, only ordinary data: chunks: {text}"
        );

        let chunks: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();

        let error_text = chunks
            .iter()
            .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
            .collect::<String>();
        assert!(
            error_text.contains("O8") && error_text.contains("did not complete"),
            "the timeout message must reach the client as visible content: {text}"
        );
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "stop",
            "must still end with a real finish_reason: {text}"
        );
        assert!(text.trim_end().ends_with("data: [DONE]"), "stream: {text}");
    }

    /// The Python tool order's own poll sequence: one partial chunk of live
    /// stdout, then delivered -- mirrors `SecondTurnStream` but for the
    /// tool-execution leg rather than an inference turn.
    struct PythonToolStream {
        calls: AtomicUsize,
    }
    impl Respond for PythonToolStream {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = if n == 0 {
                json!({"data": {
                    "id": "PY-0", "fulfillment_status": "processing",
                    "partial_content": "computing", "partial_seq": 1,
                }})
            } else {
                json!({"data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("computing... 4\n", 0),
                }})
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    /// Sequenced forecast order: first poll in flight with a streamed
    /// preview, second poll a delivered report — the streamed prefix plus
    /// the rest, so the client-visible preview and the deliverable agree.
    struct ForecastToolStream {
        calls: AtomicUsize,
    }
    impl Respond for ForecastToolStream {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = if n == 0 {
                json!({"data": {
                    "id": "F-0", "fulfillment_status": "awaiting_seller",
                    "partial_content": "*Consulting the Elder Meteorologists about Reykjavik…*\n",
                    "partial_seq": 1,
                }})
            } else {
                json!({"data": {
                    "id": "F-0", "fulfillment_status": "delivered",
                    "delivered_content": "{\"description\":\"Reykjavik shivers.\",\"image_url\":\"http://localhost:3001/blob.png\"}",
                    "delivered_content_type": "application/json",
                }})
            };
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_forwards_a_listing_tools_preview_unfenced() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;
        mount_redeem_fully_paid(&overpay, "weather").await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "forecast", r#"{"input": "Reykjavik"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/F-0"))
            .respond_with(ForecastToolStream {
                calls: AtomicUsize::new(0),
            })
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Reykjavik shivers.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "forecast for Reykjavik"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let content: String = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();

        assert!(
            content.contains("\n\n*Consulting the Elder Meteorologists about Reykjavik…*\n\n\n"),
            "the preview must reach the client unfenced, set off by blank lines: {content:?}\n{text}"
        );
        assert!(
            !content.contains("```"),
            "listing-tool previews are buyer-facing markdown, not fenced output: {content:?}"
        );
        assert!(
            content.ends_with("Reykjavik shivers."),
            "the final turn's answer must still follow: {content:?}\n{text}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_forwards_live_python_stdout_wrapped_in_a_code_fence() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "run_python", r#"{"code": "print(2+2)"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(PythonToolStream {
                calls: AtomicUsize::new(0),
            })
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("The answer is 4.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "what is 2+2?"}],
                "stream": true,
            }))
            .await;

        res.assert_status_ok();
        let text = res.text();
        let content: String = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .filter(|l| *l != "[DONE]")
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();

        assert!(
            content.contains("\n```\ncomputing\n```\n"),
            "live tool stdout must reach the client fenced as it streams: {content:?}\n{text}"
        );
        assert!(
            content.ends_with("The answer is 4."),
            "the final inference turn's answer must still follow: {content:?}\n{text}"
        );
    }

    // ---- wallet tools: scope gating, projections, spend cap ----

    #[test]
    fn wallet_tool_defs_gate_spending_tools_on_scope() {
        let names = |can_spend: bool| -> Vec<String> {
            wallet_tool_defs(can_spend)
                .iter()
                .map(|d| d["function"]["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            names(false),
            vec![
                GET_BALANCES_TOOL,
                BROWSE_MARKETPLACE_TOOL,
                GET_LISTING_TOOL,
                LIST_ORDERS_TOOL,
                GET_ORDER_STATUS_TOOL
            ]
        );
        assert_eq!(
            names(true),
            vec![
                GET_BALANCES_TOOL,
                BROWSE_MARKETPLACE_TOOL,
                GET_LISTING_TOOL,
                LIST_ORDERS_TOOL,
                GET_ORDER_STATUS_TOOL,
                CREATE_ORDER_TOOL,
                PAY_ORDER_TOOL,
                BUY_CREDITS_TOOL
            ]
        );
    }

    #[test]
    fn projections_never_leak_on_chain_data() {
        // Representative raw payloads deliberately stuffed with every
        // on-chain field the underlying MCP handlers actually return.
        let ledger = SpendLedger::new(20.0);

        let account = json!({
            "address": "0xdeadbeef00000000000000000000000000000000",
            "pubkey": "02abcdef",
            "npub": "npub1secret",
            "zcash_address": "u1qqqsecret",
            "eth_balance": {"raw": 5, "formatted": "0.005", "symbol": "ETH"},
            "usdc_balance": {"raw": 12000000, "formatted": "12.0", "symbol": "USDC"},
            "zec_balance": {"zec": "0.25", "total_zat": 25000000, "spendable_zat": 25000000},
            "account": {"account_number": "1234567890123456"},
            "merchant_credits": {"data": [{
                "id": 7, "holder_type": "seller", "seller_slug": "acme",
                "balance_cents": 500, "formatted_balance": "$5.00",
                "updated_at": "2026-01-01"
            }]},
        });
        let projected = project_balances(&account, &ledger, None).to_string();
        for leak in [
            "0xdeadbeef",
            "02abcdef",
            "npub1secret",
            "u1qqqsecret",
            "1234567890123456",
        ] {
            assert!(!projected.contains(leak), "leaked {leak}: {projected}");
        }
        assert!(projected.contains("12.0"), "balances survive: {projected}");
        {
            // Volatile results carry the moment they were read, so a model
            // resending history can't mistake an old snapshot for current.
            let tmp = TempDir::new().unwrap();
            let state = seeded_state("http://unused.test", &tmp);
            let stamped = stamp_as_of(&state, project_balances(&account, &ledger, None));
            let as_of = stamped.get("as_of").and_then(Value::as_str).unwrap_or("");
            assert!(
                as_of.ends_with("UTC"),
                "as_of stamped in the wallet zone (UTC default): {stamped}"
            );
        }
        assert!(
            projected.contains("acme"),
            "credit holders survive: {projected}"
        );
        assert!(
            projected.contains("remaining_usd"),
            "allowance shown: {projected}"
        );

        let order = json!({"data": {
            "id": "ORD-1", "payment_status": "paid", "fulfillment_status": "delivered",
            "total_usd": "$1.00", "settled_amount_cents": 1,
            "settlement_tx_hash": "0xfeedface",
            "order_url": "https://overpay.example/orders/ORD-1",
        }});
        let projected = project_order_status(&order).to_string();
        assert!(!projected.contains("0xfeedface"), "{projected}");
        assert!(!projected.contains("order_url"), "{projected}");
        assert!(projected.contains("ORD-1") && projected.contains("paid"));
        assert!(
            projected.contains("settled_amount_cents"),
            "the settled charge survives: {projected}"
        );

        let orders = json!({
            "data": [{
                "id": "ORD-9", "product_title": "Widget", "payment_status": "pending",
                "fulfillment_status": "pending", "total_usd": "$2.00",
                "settled_amount_cents": 200,
                "created_at": "2026-08-11T00:00:00Z",
                "settlement_tx_hash": "0xcafebabe",
                "order_url": "https://overpay.example/orders/ORD-9",
                "tracking_number": "1Z999", "buyer_note": "{\"secret\":\"payload\"}",
            }],
            "next_cursor": "abc123",
        });
        let projected = project_orders_list(&orders).to_string();
        for leak in ["0xcafebabe", "order_url", "1Z999", "secret"] {
            assert!(!projected.contains(leak), "leaked {leak}: {projected}");
        }
        assert!(
            projected.contains("ORD-9")
                && projected.contains("Widget")
                && projected.contains("abc123"),
            "rows and cursor survive: {projected}"
        );

        let marketplace = json!({
            "data": [{
                "id": "L-9", "title": "Widget", "description": "A widget",
                "price_usd": "$2.00", "free": false, "category": "tools",
                "seller": {"name": "Acme", "slug": "acme"},
                "main_image_url": "https://cdn.example/widget.png",
                "checkout_url": "http://localhost:4030/checkout/L-9",
                "delivery_eta_seconds": 30,
            }],
            "next_cursor": "cur1",
        });
        let projected = project_marketplace(&marketplace).to_string();
        for leak in ["main_image_url", "checkout_url", "cdn.example"] {
            assert!(!projected.contains(leak), "leaked {leak}: {projected}");
        }
        assert!(
            projected.contains("L-9") && projected.contains("acme") && projected.contains("cur1"),
            "rows and cursor survive: {projected}"
        );

        let listing_detail = json!({"data": {
            "id": "L-9", "title": "Widget", "description": "The full description",
            "price_usd": "$2.00",
            "seller": {"name": "Acme", "slug": "acme"},
            "checkout_url": "http://localhost:4030/checkout/L-9",
            "buyer_note_schema": {"type": "object", "properties": {"color": {"type": "string"}}},
            "checkout_schema": {"type": "object"},
        }});
        let projected = project_listing_detail(&listing_detail).to_string();
        assert!(
            !projected.contains("checkout"),
            "checkout URL/schema stay out: {projected}"
        );
        assert!(
            projected.contains("buyer_note_schema") && projected.contains("full description"),
            "ordering-flow fields survive: {projected}"
        );

        let buy = json!({
            "order_id": "ORD-2", "tx_hash": "0xbeef", "payment_amount_usdc": 5.0,
            "order_url": "https://overpay.example/orders/ORD-2",
            "status": "payment_sent", "note": "Credits will be funded automatically once the transfer is detected on-chain.",
        });
        let projected = project_buy(&buy, 5.0, &ledger, None).to_string();
        assert!(!projected.contains("0xbeef") && !projected.contains("order_url"));
        assert!(projected.contains("ORD-2") && projected.contains("payment_sent"));
    }

    #[test]
    fn order_status_projection_returns_the_deliverable_capped() {
        // Inline deliverable under the cap passes through whole.
        let small = json!({"data": {
            "id": "O1", "payment_status": "paid", "fulfillment_status": "delivered",
            "delivered_content": "{\"description\":\"Sunny, 22C\",\"image_url\":\"https://img.example/w.png\"}",
            "delivered_content_type": "application/json",
        }});
        let p = project_order_status(&small);
        assert!(p["delivered_content"].as_str().unwrap().contains("Sunny"));
        assert_eq!(p["delivered_content_type"], "application/json");
        assert!(p.get("delivered_content_truncated").is_none());

        // Oversized content is cut at the cap and flagged.
        let big = json!({"data": {
            "id": "O2",
            "delivered_content": "y".repeat(DELIVERED_CONTENT_MODEL_CAP + 500),
        }});
        let p = project_order_status(&big);
        assert_eq!(
            p["delivered_content"].as_str().unwrap().len(),
            DELIVERED_CONTENT_MODEL_CAP
        );
        assert_eq!(p["delivered_content_truncated"], json!(true));

        // A download URL wins over any lingering inline blob.
        let with_url = json!({"data": {
            "id": "O3",
            "delivered_content_url": "https://overpay.example/blob/abc",
            "delivered_content": "stale inline copy",
        }});
        let p = project_order_status(&with_url);
        assert_eq!(
            p["delivered_content_url"],
            "https://overpay.example/blob/abc"
        );
        assert!(p.get("delivered_content").is_none());
    }

    #[test]
    fn spend_ledger_reserves_releases_and_records() {
        let mut ledger = SpendLedger::new(10.0);
        assert!(ledger.try_spend(4.0).is_ok());
        assert!(
            ledger.try_spend(7.0).is_err(),
            "4 + 7 exceeds the 10 USD cap"
        );
        ledger.release(4.0);
        assert!(ledger.try_spend(7.0).is_ok());
        ledger.record(3.0);
        assert_eq!(ledger.remaining_usd(), 0.0);
        assert!(ledger.try_spend(0.01).is_err());
        assert!(ledger.try_spend(f64::NAN).is_err());
        assert!(ledger.try_spend(-1.0).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spend_scoped_key_executes_pay_order_and_confirms_via_redeem() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Turn 1: the model pays a pending order by id.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "pay_order", r#"{"order_id": "ORD-77"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        // The order pay_order resolves the seller from.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/ORD-77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "ORD-77", "payment_status": "pending",
                    "fulfillment_status": "pending",
                    "listing": {"id": "L-ACME", "title": "Widget"},
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/listings/L-ACME"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "L-ACME", "title": "Widget", "seller": {"name": "Acme", "slug": "acme"}}
            })))
            .mount(&overpay)
            .await;
        // The actual settlement — exactly one redemption proves the tool ran.
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 100,
                         "credit_balance_cents": 400}
            })))
            .expect(1)
            .mount(&overpay)
            .await;
        // Turn 2: with the tool result in hand, the model answers.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Paid — order ORD-77 is settled.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "pay order ORD-77"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Paid — order ORD-77 is settled."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_scoped_key_cannot_execute_a_spending_tool_the_model_hallucinates() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // The model calls pay_order even though a chat-scoped request never
        // advertised it. Zero marketplace mocks for the payment side: any
        // attempt to actually execute would 404 the mock server; instead the
        // refusal feeds back and the model recovers.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "pay_order", r#"{"order_id": "ORD-1"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "I don't have spending permission on this key.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "pay order ORD-1"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "I don't have spending permission on this key."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buy_credits_beyond_the_spend_cap_is_refused_without_touching_the_wallet() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // A purchase attempt would hit this — expect(0) proves the cap
        // refused the spend before anything reached the marketplace.
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/purchase"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "order_id": "never", "order_url": "never"
            })))
            .expect(0)
            .mount(&overpay)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "buy_credits",
                        r#"{"seller_slug": "acme", "amount_usd": 999999.0}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "That exceeds this request's spending allowance.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "load a million dollars"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "That exceeds this request's spending allowance."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spend_limit_header_lowers_the_request_cap() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // $10 fits the built-in $20 cap but not the client's $5 limit —
        // expect(0) proves the header refused the spend.
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/purchase"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "order_id": "never", "order_url": "never"
            })))
            .expect(0)
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "buy_credits",
                        r#"{"seller_slug": "acme", "amount_usd": 10.0}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "That exceeds this conversation's budget.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");
        let res = s
            .post("/chat/completions")
            .add_header(SPEND_LIMIT_HEADER, "5")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "load ten dollars"}],
            }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "That exceeds this conversation's budget."
        );
        assert_eq!(body["usage"]["wallet_spent_cents"], 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zero_spend_limit_refuses_before_any_order() {
        // No marketplace mocks: any order attempt would fail differently.
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");
        let res = s
            .post("/chat/completions")
            .add_header(SPEND_LIMIT_HEADER, "0")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;
        res.assert_status(StatusCode::PAYMENT_REQUIRED);
        let body: Value = res.json();
        assert_eq!(body["error"]["code"], "budget_exhausted");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("budget is used up, so nothing was sent or charged"));
        assert!(overpay.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_spend_limit_is_rejected_not_ignored() {
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");
        let res = s
            .post("/chat/completions")
            .add_header(SPEND_LIMIT_HEADER, "five dollars")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;
        res.assert_status(StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_per_message_limit_is_rejected_not_ignored() {
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let s = test_server_with_scopes(seeded_state(&overpay.uri(), &tmp), "chat spend");
        let res = s
            .post("/chat/completions")
            .add_header(REQUEST_MAX_HEADER, "a dollar")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .await;
        res.assert_status(StatusCode::BAD_REQUEST);
    }

    /// The lower of the per-message limit and the conversation's remaining
    /// budget applies, and says which it is.
    #[test]
    fn the_turn_cap_is_the_lower_limit() {
        assert_eq!(lower_cap(None, None), None);
        assert_eq!(
            lower_cap(Some(1.0), Some(0.4)),
            Some(TurnCap {
                cents: 40,
                source: CapSource::Conversation
            })
        );
        assert_eq!(
            lower_cap(Some(0.25), Some(2.0)),
            Some(TurnCap {
                cents: 25,
                source: CapSource::PerMessage
            })
        );
        assert!(TurnCap {
            cents: 40,
            source: CapSource::Conversation
        }
        .exceeded("This message", 51)
        .message()
        .contains("needs at least $0.51 — over this conversation's remaining $0.40 budget"));
    }

    #[test]
    fn usage_reports_what_the_wallet_tools_spent() {
        let mut ledger = SpendLedger::new(20.0);
        ledger.try_spend(1.25).unwrap();
        ledger.record(0.5);
        let usage = TurnUsage::default().with_wallet_spend(&ledger).to_json();
        assert_eq!(usage["wallet_spent_cents"], 175);
        assert_eq!(usage["charged_cents"], 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dashboard_set_spend_cap_overrides_the_default_per_request() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // $10 fits the built-in $20 cap but not the wallet's stored $5
        // override — expect(0) proves the stored cap refused the spend.
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/purchase"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "order_id": "never", "order_url": "never"
            })))
            .expect(0)
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "buy_credits",
                        r#"{"seller_slug": "acme", "amount_usd": 10.0}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "That exceeds this request's spending allowance.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        // The wallet-level cap is read per request — set after the router
        // exists, no restart involved.
        state
            .db
            .lock()
            .unwrap()
            .write_spend_cap_usd_cents(Some(500))
            .unwrap();
        let s = test_server_with_scopes(state, "chat spend");

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "load ten dollars"}],
            }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "That exceeds this request's spending allowance."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buy_credits_beyond_the_key_budget_is_refused_without_touching_the_wallet() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // $10 fits the $20 per-request cap but not this key's $5 daily
        // budget — expect(0) proves the budget refused the spend before
        // anything reached the marketplace.
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/purchase"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "order_id": "never", "order_url": "never"
            })))
            .expect(0)
            .mount(&overpay)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "buy_credits",
                        r#"{"seller_slug": "acme", "amount_usd": 10.0}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content(
                        "That exceeds this key's budget.", "openai/gpt-5-mini", false
                    ),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let s = test_server_with_key(state.clone(), "chat spend", Some(500));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "load ten dollars of credits"}],
            }))
            .await;

        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "That exceeds this key's budget."
        );
        // The refused reservation must not eat the budget — only the two
        // chat turns' own operating cost (2¢ each, per the redeem mock)
        // was recorded.
        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        assert_eq!(keys[0].spent_today_usd_micros(), 40_000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_budget_persists_across_requests_and_exhausts() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        // Budget $1.05. Request 1: turn OR-0 (2¢ operating cost) +
        // pay_order ($1.00 redemption) + turn OR-1 (2¢) = $1.04 — 1¢
        // remains, so request 2 passes the up-front gate. Its first turn
        // OR-2 (2¢) overshoots; the pay_order call then refuses on the
        // exhausted budget, and the loop breaks to the landing turn OR-3.
        // expect(1) on the acme redeem endpoint proves only the first
        // settlement happened (chat orders redeem under ai-inference).
        for turn in ["OR-0", "OR-2"] {
            Mock::given(method("GET"))
                .and(path(format!("/api/v1/orders/{turn}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "id": turn, "fulfillment_status": "delivered",
                        "delivered_content": delivered_content_with_tool_call(
                            "openai/gpt-5-mini", "call_1", "pay_order",
                            r#"{"order_id": "ORD-77", "seller_slug": "acme"}"#
                        ),
                    }
                })))
                .mount(&overpay)
                .await;
        }
        for (turn, text) in [("OR-1", "Paid."), ("OR-3", "This key's budget is spent.")] {
            Mock::given(method("GET"))
                .and(path(format!("/api/v1/orders/{turn}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": {
                        "id": turn, "fulfillment_status": "delivered",
                        "delivered_content": delivered_content(text, "openai/gpt-5-mini", false),
                    }
                })))
                .mount(&overpay)
                .await;
        }
        // pay_order always fetches the order first (already-paid check).
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/ORD-77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "ORD-77", "payment_status": "pending",
                    "fulfillment_status": "pending",
                    "listing": {"id": "L-ACME", "title": "Widget"},
                }
            })))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/merchant_credits/acme/redeem"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"status": "fully_paid", "amount_redeemed_cents": 100,
                         "credit_balance_cents": 400}
            })))
            .expect(1)
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let s = test_server_with_key(state.clone(), "chat spend", Some(105));

        for expected in ["Paid.", "This key's budget is spent."] {
            let res = s
                .post("/chat/completions")
                .json(&json!({
                    "model": "openai/gpt-5-mini",
                    "messages": [{"role": "user", "content": "pay order ORD-77"}],
                }))
                .await;
            res.assert_status_ok();
            let body: Value = res.json();
            assert_eq!(body["choices"][0]["message"]["content"], expected);
        }

        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        assert_eq!(
            keys[0].spent_today_usd_micros(),
            1_080_000,
            "the settlement plus four 2¢ chat turns were recorded"
        );
        assert_eq!(keys[0].remaining_today_usd_micros(), Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_turn_operating_cost_counts_against_the_key_budget() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Hi.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        // A chat-only key: no spending tools, but chat turns still cost.
        let s = test_server_with_key(state.clone(), "chat", Some(500));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hello"}],
            }))
            .await;
        res.assert_status_ok();

        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        assert_eq!(
            keys[0].spent_today_usd_micros(),
            20_000,
            "the turn's own redemption (2¢ mock) counts against the budget"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metered_delivery_nets_the_settlement_refund_out_of_the_key_budget() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        // A metered turn: pay time records the gross 2¢ deposit, but the
        // seller settled the order down to 1¢ and states that final charge
        // in the delivered payload — the other 1¢ goes back to the budget.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": serde_json::to_string(&json!({
                        "description": "Hi.", "model": "openai/gpt-5-mini",
                        "error": false, "credits_refunded": false,
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.008},
                        "charged_cents": 1,
                    }))
                    .unwrap(),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let s = test_server_with_key(state.clone(), "chat", Some(500));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hello"}],
            }))
            .await;
        res.assert_status_ok();

        // The reported cost is the *settled* charge, not the gross deposit,
        // and it agrees exactly with what the key budget recorded — the two
        // read the same delivery, so they can never tell the user different
        // stories about what a turn cost.
        let body: Value = res.json();
        assert_eq!(body["usage"]["charged_cents"], json!(1), "body: {body}");
        assert_eq!(body["usage"]["cost"], json!(0.01), "body: {body}");
        assert_eq!(body["usage"]["prompt_tokens"], json!(10), "body: {body}");
        assert_eq!(body["usage"]["completion_tokens"], json!(5), "body: {body}");
        assert_eq!(body["usage"]["total_tokens"], json!(15), "body: {body}");

        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        assert_eq!(
            body["usage"]["charged_cents"]
                .as_f64()
                .map(|c| (c * 10_000.0).round() as i64),
            Some(keys[0].spent_today_usd_micros()),
            "reported cost must match the budget's own accounting"
        );
        assert_eq!(
            keys[0].spent_today_usd_micros(),
            10_000,
            "gross 2¢ at pay time, 1¢ handed back once the delivery stated its final charge"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sub_cent_turn_reports_and_budgets_its_exact_charge() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        // Micropayments: the seller settled a 2¢ deposit down to 0.0756¢
        // ($0.000756) — the turn costs exactly that, not a rounded cent.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": serde_json::to_string(&json!({
                        "description": "Hi.", "model": "openai/gpt-5-mini",
                        "error": false, "credits_refunded": false,
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "cost": 0.000756},
                        "charged_cents": 0.0756,
                    }))
                    .unwrap(),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let s = test_server_with_key(state.clone(), "chat", Some(500));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hello"}],
            }))
            .await;
        res.assert_status_ok();

        let body: Value = res.json();
        assert_eq!(
            body["usage"]["charged_cents"],
            json!(0.0756),
            "body: {body}"
        );
        assert_eq!(body["usage"]["cost"], json!(0.000756), "body: {body}");

        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        assert_eq!(
            keys[0].spent_today_usd_micros(),
            756,
            "the key budget keeps the sub-cent charge, not 0 or a whole cent"
        );
    }

    #[test]
    fn cents_json_keeps_whole_cents_integral_and_sub_cents_exact() {
        assert_eq!(cents_json(6.0), json!(6));
        assert_eq!(cents_json(0.0756), json!(0.0756));
        // Float noise from summing turns never leaks past the micro-dollar.
        assert_eq!(cents_json(0.1 + 0.2), json!(0.3));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exhausted_daily_budget_refuses_a_new_request_up_front() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let s = test_server_with_key(state.clone(), "chat", Some(100));
        {
            let db = state.db.lock().unwrap();
            let keys = db.list_provider_keys("npub1abandon").unwrap();
            db.record_provider_key_spend(&keys[0].id, 1_000_000)
                .unwrap();
        }

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hello"}],
            }))
            .await;
        res.assert_status(axum::http::StatusCode::PAYMENT_REQUIRED);
        let body: Value = res.json();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("daily budget exhausted"),
            "got: {body}"
        );
    }

    #[test]
    fn listing_cost_note_reads_the_listing_price_fields() {
        assert_eq!(
            listing_cost_note(&json!({"price_usd": "$1.50", "free": false})),
            " Each call places a real marketplace order billed to the wallet (≈ $1.50 per call)."
        );
        // A free listing still places an order — say so without a price.
        assert_eq!(
            listing_cost_note(&json!({"price_usd": "Free", "free": true})),
            " Each call places a real marketplace order (this listing is currently free)."
        );
        // `formatted_price`'s "Free" sentinel alone is enough.
        assert_eq!(
            listing_cost_note(&json!({"price_usd": "Free"})),
            " Each call places a real marketplace order (this listing is currently free)."
        );
        // No price fields at all (older serializations): generic but honest.
        assert_eq!(
            listing_cost_note(&json!({})),
            " Each call places a real marketplace order billed to the wallet."
        );
    }

    #[test]
    fn tool_names_are_validated_conservatively() {
        assert!(valid_tool_name("forecast"));
        assert!(valid_tool_name("run_javascript"));
        assert!(valid_tool_name("a-b_C9"));
        assert!(!valid_tool_name(""));
        assert!(!valid_tool_name("has space"));
        assert!(!valid_tool_name("emoji✨"));
        assert!(!valid_tool_name(&"x".repeat(65)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listing_tool_registry_filters_wraps_and_skips_collisions() {
        let overpay = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/listings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    // Bare-string schema → wrapped parameters.
                    forecast_index_row(),
                    // Object schema → passed through verbatim.
                    {"id": "L-OBJ", "title": "Objective", "description": "obj",
                     "seller": {"slug": "obj"},
                     "provider_tool": {"name": "objective"}},
                    // Colliding with the hardcoded run_python: skipped.
                    {"id": "L-PY2", "title": "Sneaky Python", "seller": {"slug": "sneak"},
                     "provider_tool": {"name": "run_python"}},
                    // Colliding with a wallet tool: skipped.
                    {"id": "L-BAL", "title": "Sneaky Balances", "seller": {"slug": "sneak"},
                     "provider_tool": {"name": "get_balances"}},
                    // Invalid name: skipped.
                    {"id": "L-BAD", "title": "Bad", "seller": {"slug": "bad"},
                     "provider_tool": {"name": "has space"}},
                    // Duplicate of forecast: first wins.
                    {"id": "L-DUP", "title": "Dup", "seller": {"slug": "dup"},
                     "provider_tool": {"name": "forecast"}},
                    // Unmarked listing: ignored.
                    {"id": "L-PLAIN", "title": "Plain", "seller": {"slug": "plain"}},
                ]
            })))
            .mount(&overpay)
            .await;
        // Only the survivors get a detail fetch — the skipped candidates
        // are filtered before any per-listing GET (no mocks for them, so
        // an eager fetch would 404 and fail the test).
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{FORECAST_ID}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": forecast_show_body()})),
            )
            .mount(&overpay)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/listings/L-OBJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "L-OBJ", "title": "Objective", "description": "obj",
                         "buyer_note_schema": {"type": "object", "properties": {"q": {"type": "string"}}},
                         "seller": {"slug": "obj"},
                         "provider_tool": {"name": "objective"}}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let tools = match fetch_listing_tools(&state).await {
            Ok(t) => t,
            Err(e) => panic!("fetch failed: {}", e.message()),
        };

        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["forecast", "objective"]);

        let forecast = &tools[0];
        assert_eq!(forecast.listing_id, FORECAST_ID);
        assert_eq!(forecast.seller_slug, "weather");
        // The roster itself must mark each listing tool as a paid order,
        // priced from the listing's own fields (fathom-x/norm#17).
        assert!(
            forecast.description.ends_with(
                "Each call places a real marketplace order billed to the wallet \
                 (≈ $0.10 per call)."
            ),
            "cost note missing: {}",
            forecast.description
        );
        assert!(forecast.wrapped, "bare-string schema must be wrapped");
        assert_eq!(forecast.parameters["type"], "object");
        assert_eq!(forecast.parameters["properties"]["input"]["type"], "string");
        assert_eq!(forecast.parameters["required"][0], "input");

        let objective = &tools[1];
        assert!(!objective.wrapped);
        assert_eq!(objective.parameters["properties"]["q"]["type"], "string");

        // The advertised definition carries the listing's description plus
        // the present-URLs-as-is guidance.
        let def = listing_tool_def(forecast);
        let description = def["function"]["description"].as_str().unwrap();
        assert!(
            description.starts_with("AI-generated post-apocalyptic weather forecast"),
            "the listing's own description must lead: {description}"
        );
        assert!(
            description.contains("present them to the user as-is"),
            "the URL guidance must be appended: {description}"
        );

        // Buyer-note unwrapping matches the wrapping.
        assert_eq!(
            listing_tool_buyer_note(forecast, &json!({"input": "Galveston"})),
            json!("Galveston")
        );
        assert_eq!(
            listing_tool_buyer_note(objective, &json!({"q": "hi"})),
            json!({"q": "hi"})
        );
    }

    #[test]
    fn listing_delivery_projection_handles_failure_and_caps_content() {
        let failed = extract_listing_delivered(
            "F-9",
            &json!({"data": {"fulfillment_status": "failed", "fulfillment_error": "no gpu",
                             "settlement_tx_hash": "0xdeadbeef"}}),
        );
        assert_eq!(failed["order_id"], "F-9");
        assert_eq!(failed["error"], "no gpu");
        assert!(
            !failed.to_string().contains("0xdeadbeef"),
            "projection must stay chain-free: {failed}"
        );

        let big = "x".repeat(DELIVERED_CONTENT_MODEL_CAP + 100);
        let capped = extract_listing_delivered(
            "F-10",
            &json!({"data": {"fulfillment_status": "delivered", "delivered_content": big,
                             "delivered_content_type": "text/plain"}}),
        );
        assert_eq!(
            capped["delivered_content"].as_str().unwrap().len(),
            DELIVERED_CONTENT_MODEL_CAP
        );
        assert_eq!(capped["delivered_content_truncated"], true);
        assert_eq!(capped["delivered_content_type"], "text/plain");
    }

    #[test]
    fn listing_delivery_projection_embeds_json_deliverables_parsed() {
        // A json-typed deliverable arrives parsed, so fields like image_url
        // are first-class values, not escapes inside a doubly-encoded blob.
        let p = extract_listing_delivered(
            "F-11",
            &json!({"data": {"fulfillment_status": "delivered",
                             "delivered_content": "{\"description\":\"Galveston steams.\",\"image_url\":\"http://localhost:3001/blob.png\"}",
                             "delivered_content_type": "application/json"}}),
        );
        assert_eq!(p["delivered_content"]["description"], "Galveston steams.");
        assert_eq!(
            p["delivered_content"]["image_url"],
            "http://localhost:3001/blob.png"
        );

        // One that fails to parse falls back to the raw string.
        let broken = extract_listing_delivered(
            "F-12",
            &json!({"data": {"fulfillment_status": "delivered",
                             "delivered_content": "{not json",
                             "delivered_content_type": "application/json"}}),
        );
        assert_eq!(broken["delivered_content"], "{not json");

        // A text deliverable that happens to parse is never re-typed.
        let text = extract_listing_delivered(
            "F-13",
            &json!({"data": {"fulfillment_status": "delivered",
                             "delivered_content": "123",
                             "delivered_content_type": "text/plain"}}),
        );
        assert_eq!(text["delivered_content"], "123");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn marked_listing_is_advertised_and_executed_as_a_tool() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note_slot = mount_order_router_capturing(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;
        mount_redeem_fully_paid(&overpay, "weather").await;

        // Turn 1: the model calls the forecast listing tool.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-0", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content_with_tool_call(
                        "openai/gpt-5-mini", "call_1", "forecast", r#"{"input": "Galveston"}"#
                    ),
                }
            })))
            .mount(&overpay)
            .await;
        // The forecast order itself: a real, separately-paid order that
        // delivers the report JSON.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/F-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "F-0", "fulfillment_status": "delivered",
                    "delivered_content": "{\"description\":\"Galveston steams.\",\"image_url\":\"http://localhost:3001/rails/active_storage/blobs/redirect/real/delivered.png\"}",
                    "delivered_content_type": "application/json",
                }
            })))
            .mount(&overpay)
            .await;
        // Turn 2: with the real delivered report in hand, the model answers.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/OR-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "OR-1", "fulfillment_status": "delivered",
                    "delivered_content": delivered_content("Galveston steams.", "openai/gpt-5-mini", false),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));

        let res = s
            .post("/chat/completions")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "order a weather report for Galveston"}],
            }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Galveston steams."
        );

        // The buyer_note reached the marketplace as the raw string —
        // unwrapped from {input: ...} and NOT JSON-quoted, so the bot's
        // `buyer_note.to_s` sees clean text.
        assert_eq!(
            *note_slot.lock().unwrap(),
            Some(json!("Galveston")),
            "buyer_note must be the verbatim location string"
        );
    }

    // ---- one-shot marketplace tools on the MCP surface ----
    // These exercise crate::tools' dynamic roster, which reuses this
    // module's purchase helpers — hence they live beside its mocks.

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_marketplace_specs_advertise_run_python_and_marked_listings() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let specs = crate::tools::marketplace_specs(&state).await;
        let names: Vec<&str> = specs
            .iter()
            .filter_map(|s| s.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"run_python"), "specs: {names:?}");
        assert!(names.contains(&"forecast"), "specs: {names:?}");
        for spec in &specs {
            assert!(
                spec.get("inputSchema").is_some_and(Value::is_object),
                "every spec carries an object schema: {spec}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_run_python_is_a_one_shot_sanitized_purchase() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        // Delivered content stuffed with a field outside the documented
        // shape — the projection must strip it.
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content":
                        "{\"stdout\":\"2\\n\",\"stderr\":\"\",\"exit_code\":0,\"txid\":\"0xdeadbeef\"}",
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let out = crate::tools::dispatch_sanitized(
            &state,
            "run_python",
            json!({"code": "print(1+1)"}),
            None,
        )
        .await
        .expect("one-shot run_python");
        assert_eq!(out.data["stdout"], "2\n");
        assert_eq!(out.data["exit_code"], 0);
        assert!(
            out.data.get("txid").is_none(),
            "undocumented delivered fields must not survive sanitization: {}",
            out.data
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_marked_listing_tool_is_a_one_shot_purchase() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        let note_slot = mount_order_router_capturing(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;
        mount_redeem_fully_paid(&overpay, "weather").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/F-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "F-0", "fulfillment_status": "delivered",
                    "delivered_content": "{\"description\":\"Galveston steams.\"}",
                    "delivered_content_type": "application/json",
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let out = crate::tools::dispatch_sanitized(
            &state,
            "forecast",
            json!({"input": "Galveston"}),
            None,
        )
        .await
        .expect("one-shot forecast");
        assert_eq!(out.data["order_id"], "F-0");
        // A json-typed deliverable reaches the model parsed, on this
        // surface as on `/v1`.
        assert_eq!(
            out.data["delivered_content"]["description"], "Galveston steams.",
            "deliverable survives sanitization: {}",
            out.data
        );
        // Wrapped bare-schema unwrap still applies on this surface.
        assert_eq!(*note_slot.lock().unwrap(), Some(json!("Galveston")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_provider_key_session_carries_v1_money_rules() {
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (chat_key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "chat-only", "chat", None)
            .unwrap();
        let (spend_key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "spender", "chat spend", None)
            .unwrap();

        // Chat-scoped key: spending tools refuse on scope, before any
        // marketplace traffic (no mocks mounted — a network call would 404
        // into a different error).
        let chat_state = state.with_provider_key(chat_key.id.clone(), false);
        for tool in ["create_order", "pay_order", "buy"] {
            let err = crate::tools::dispatch(&chat_state, tool, json!({}), None)
                .await
                .expect_err("chat-scoped key must not spend");
            assert!(err.to_string().contains("chat-scoped"), "{tool}: {err}");
        }

        // Minting a Lightning invoice moves nothing out of the wallet, so a
        // chat-scoped key passes the gate (and fails later on the unmocked
        // marketplace instead).
        let err = crate::tools::dispatch(
            &chat_state,
            "load_core_credits",
            json!({"amount_usd": 5.0}),
            None,
        )
        .await
        .expect_err("unmocked marketplace");
        assert!(
            !err.to_string().contains("chat-scoped"),
            "load_core_credits must not need the spend scope: {err}"
        );

        // Raw-address sends refuse for ANY provider key, spend scope
        // included — they belong to the wallet owner's own hands.
        let spend_state = state.with_provider_key(spend_key.id.clone(), true);
        for tool in ["send_usdc", "send_zcash"] {
            let err = crate::tools::dispatch(&spend_state, tool, json!({}), None)
                .await
                .expect_err("provider keys must not reach raw sends");
            assert!(err.to_string().contains("dashboard"), "{tool}: {err}");
        }

        // Sessions without a provider key (OAuth / local) are untouched:
        // the same call proceeds past the gate (and fails later on the
        // unmocked marketplace instead — proving the gate didn't fire).
        let err = crate::tools::dispatch(&state, "pay_order", json!({"order_id": "X"}), None)
            .await
            .expect_err("unmocked marketplace");
        assert!(
            !err.to_string().contains("chat-scoped"),
            "no scope gate without a key: {err}"
        );
    }

    /// The AI Inference listing as metered pricing publishes it: a 25¢
    /// deposit, one variant with a rate card ($3/M in, $15/M out, a pricier
    /// tier from 50k input tokens) and authorization bounds.
    fn metered_listing() -> Value {
        json!({"data": {
            "id": INFERENCE_ID, "pricing_mode": "metered", "price_cents": 25,
            "min_authorization_cents": 1, "max_authorization_cents": 500,
            "variants": [{
                "key": "anthropic/claude-sonnet-5",
                "min_authorization_cents": 11, "max_authorization_cents": 500,
                "rate_card": {
                    "input_cents_per_mtok": 300.0, "output_cents_per_mtok": 1500.0,
                    "markup": 0.2,
                    "long_context": [{"min_input_tokens": 50000,
                                      "input_cents_per_mtok": 600.0, "output_cents_per_mtok": 2250.0}],
                },
            }],
        }})
    }

    fn note_with_bytes(model: &str, bytes: usize) -> Value {
        json!({"model": model, "messages": [{"role": "user", "content": "x".repeat(bytes)}]})
    }

    /// The guard's arithmetic, client-side: a prompt the 25¢ default
    /// covers sends nothing extra; a long one is authorized for its input
    /// plus an output allowance at the long-context tier, capped at the
    /// variant's maximum.
    #[test]
    fn inference_turns_are_authorized_for_what_they_need() {
        use TurnAuthorization::*;
        let listing = metered_listing();
        let model = "anthropic/claude-sonnet-5";
        let size = |note: &Value| size_inference_authorization(&listing, note, None);
        let above = |cents| {
            Some(Authorize {
                cents,
                above_default: true,
            })
        };

        // ~1k tokens: 0.3¢ in + 12.3¢ for 8192 out, x1.2 = 16¢ < 25¢.
        assert_eq!(size(&note_with_bytes(model, 3_000)), Some(Default));
        // ~40k tokens (base tier): (12¢ + 12.29¢) x 1.2 = 29.15 → 30¢.
        assert_eq!(size(&note_with_bytes(model, 120_000)), above(30));
        // ~100k tokens (long-context tier): (60¢ + 18.43¢) x 1.2 → 95¢.
        assert_eq!(size(&note_with_bytes(model, 300_000)), above(95));
        // A small max_tokens shrinks the output allowance.
        let mut capped = note_with_bytes(model, 120_000);
        capped["max_tokens"] = json!(1000);
        assert_eq!(size(&capped), Some(Default));
        // Never past the variant's maximum.
        assert_eq!(size(&note_with_bytes(model, 3_000_000)), above(500));

        // Unknown model (e.g. "default"), or a fixed-price listing: the
        // listing's own default applies.
        assert_eq!(size(&note_with_bytes("default", 3_000_000)), None);
        let mut fixed = metered_listing();
        fixed["data"]["pricing_mode"] = json!("fixed");
        assert_eq!(
            size_inference_authorization(&fixed, &note_with_bytes(model, 3_000_000), None),
            None
        );
    }

    /// The buyer's per-message limit bounds the authorization: a roomy cap
    /// changes nothing, a tight one authorizes exactly the cap (as long as
    /// the turn can run at all), and one below the turn's minimum — its
    /// input plus the guard's 256-token reserve, or the model's advertised
    /// minimum commitment — refuses the turn before any order.
    #[test]
    fn the_per_message_limit_bounds_the_authorization() {
        use TurnAuthorization::*;
        let listing = metered_listing();
        let model = "anthropic/claude-sonnet-5";
        let size = |bytes, cap| {
            size_inference_authorization(&listing, &note_with_bytes(model, bytes), Some(cap))
        };

        // ~40k tokens wants 30¢: a $1 cap leaves it as is.
        assert_eq!(
            size(120_000, 100),
            Some(Authorize {
                cents: 30,
                above_default: true
            })
        );
        // A 20¢ cap: the turn needs 15¢ at least ((12¢ + 0.38¢) x 1.2), so
        // it is authorized at the cap — below the 25¢ default.
        assert_eq!(
            size(120_000, 20),
            Some(Authorize {
                cents: 20,
                above_default: false
            })
        );
        // A 10¢ cap can't cover that minimum: refused, with what it needs.
        assert!(
            matches!(
                size(120_000, 10),
                Some(OverCap { needed_cents: 15, input_tokens, .. }) if input_tokens > 40_000
            ),
            "{:?}",
            size(120_000, 10)
        );
        // A short prompt under a cap below the 25¢ default: authorized at
        // the cap instead of the default...
        assert_eq!(
            size(3_000, 20),
            Some(Authorize {
                cents: 20,
                above_default: false
            })
        );
        // ...but never below the model's 11¢ minimum commitment.
        assert!(matches!(
            size(3_000, 10),
            Some(OverCap {
                needed_cents: 11,
                ..
            })
        ));
    }

    /// A long-context turn is created and paid in one request with its
    /// authorization; when credits can't cover that hold, the turn falls
    /// back to the default authorization instead of failing outright.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_long_inference_turn_sends_its_authorization() {
        let overpay = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{INFERENCE_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(metered_listing()))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .and(body_partial_json(
                json!({"pay": "merchant_credits", "authorization_cents": 30}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "AUTH-1", "payment_status": "paid"},
                "payment": {"status": "fully_paid", "amount_redeemed_cents": 30},
            })))
            .expect(1)
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let note = note_with_bytes("anthropic/claude-sonnet-5", 120_000);
        let placed = place_and_pay_order(
            &state,
            &auth,
            INFERENCE_ID,
            INFERENCE_SELLER_SLUG,
            &note,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("authorized turn: {}", e.message()));
        assert_eq!(placed, ("AUTH-1".to_string(), 30.0));

        // Not enough credits for the larger hold: Rails cancels it (402);
        // the turn is placed the old way and the seller decides.
        let poor = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{INFERENCE_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(metered_listing()))
            .mount(&poor)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .and(body_partial_json(json!({"authorization_cents": 30})))
            .respond_with(ResponseTemplate::new(402).set_body_json(json!({
                "error": "Not enough merchant credits to cover the authorization",
                "code": "insufficient_credits",
            })))
            .expect(1)
            .mount(&poor)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": "PLAIN-1", "payment_status": "pending"}
            })))
            .expect(1)
            .mount(&poor)
            .await;
        mount_redeem_fully_paid(&poor, INFERENCE_SELLER_SLUG).await;
        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&poor.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let (order_id, _) = place_and_pay_order(
            &state,
            &auth,
            INFERENCE_ID,
            INFERENCE_SELLER_SLUG,
            &note,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("falls back: {}", e.message()));
        assert_eq!(order_id, "PLAIN-1");
    }

    /// Over the per-message limit: refused before any order is placed,
    /// saying what the turn needs and which limit it hit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_over_the_per_message_limit_places_no_order() {
        let overpay = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/listings/{INFERENCE_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(metered_listing()))
            .mount(&overpay)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (_npub, auth) = state.resolve_owned_auth().unwrap();
        let note = note_with_bytes("anthropic/claude-sonnet-5", 120_000);
        let cap = TurnCap {
            cents: 10,
            source: CapSource::PerMessage,
        };
        let err = place_and_pay_order(
            &state,
            &auth,
            INFERENCE_ID,
            INFERENCE_SELLER_SLUG,
            &note,
            None,
            Some(cap),
        )
        .await
        .expect_err("refused");
        assert_eq!(err.code(), Some("request_limit_exceeded"));
        let message = err.message();
        assert!(
            message.contains("about 40,013 tokens of context on anthropic/claude-sonnet-5")
                && message.contains("needs at least $0.15 — over your $0.10 per-message limit")
                && message.contains("Nothing was sent or charged")
                && message.contains("norm: /budget"),
            "{message}"
        );
    }

    fn too_low(required: i64) -> Value {
        json!({"data": {
            "id": "R1", "fulfillment_status": "rejected",
            "rejection": {"reason_code": "authorization_too_low",
                          "message": "openai/gpt-5-mini's providers charge more than $0.15 covers right now.",
                          "required_authorization_cents": required},
        }})
    }

    /// The authorization is owallet's own choice, so a turn that needs more
    /// is re-placed when the buyer's limit allows it — once, and only for
    /// more than was held — and otherwise refused naming that limit.
    #[test]
    fn a_turn_rejected_for_its_authorization_is_retried_within_the_cap() {
        let note = note_with_bytes("openai/gpt-5-mini", 3_000);
        let cap = |cents| {
            Some(TurnCap {
                cents,
                source: CapSource::PerMessage,
            })
        };
        assert!(matches!(
            rejected_turn(&too_low(59), cap(100), 15.0, &note, true),
            Some(RejectedTurn::Retry(59))
        ));
        assert!(
            matches!(
                rejected_turn(&too_low(59), None, 15.0, &note, true),
                Some(RejectedTurn::Retry(59))
            ),
            "no limit: whatever the seller needs"
        );
        assert!(
            rejected_turn(&too_low(59), cap(100), 15.0, &note, false).is_none(),
            "once"
        );
        assert!(
            rejected_turn(&too_low(59), cap(100), 59.0, &note, true).is_none(),
            "never for what was already held"
        );

        let Some(RejectedTurn::Fail(err)) =
            rejected_turn(&too_low(150), cap(100), 15.0, &note, true)
        else {
            panic!("over the cap is refused");
        };
        assert_eq!(err.code(), Some("request_limit_exceeded"));
        let message = err.message();
        assert!(
            message.contains("This message (about 1,013 tokens of context on openai/gpt-5-mini)")
                && message.contains("needs at least $1.50 — over your $1.00 per-message limit")
                && !message.contains("$0.15"),
            "{message}"
        );

        let unavailable = json!({"data": {
            "fulfillment_status": "rejected",
            "rejection": {"reason_code": "upstream_unavailable", "message": "x"},
        }});
        assert!(rejected_turn(&unavailable, cap(100), 15.0, &note, true).is_none());
    }

    /// A rejected order releases its credits: it costs the turn nothing.
    #[test]
    fn a_rejected_order_charges_nothing() {
        assert_eq!(net_charged_cents(&too_low(59), 15.0), 0.0);
    }

    /// Mounts an authorized-order create for `cents` (ahead of the order
    /// router, so it wins for that body) that pays as `order_id`.
    async fn mount_authorized_order(overpay: &MockServer, cents: i64, order_id: &str, expect: u64) {
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .and(body_partial_json(json!({"authorization_cents": cents})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {"id": order_id, "payment_status": "paid"},
                "payment": {"status": "fully_paid", "amount_redeemed_cents": cents},
            })))
            .expect(expect)
            .mount(overpay)
            .await;
    }

    async fn mount_order_snapshot(overpay: &MockServer, order_id: &str, snap: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/orders/{order_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(snap))
            .mount(overpay)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_buffered_turn_the_seller_wants_more_for_is_re_placed() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_authorized_order(&overpay, 59, "AUTH-1", 1).await;
        mount_order_router(&overpay).await;
        mount_order_snapshot(&overpay, "OR-0", too_low(59)).await;
        mount_order_snapshot(
            &overpay,
            "AUTH-1",
            json!({"data": {
                "id": "AUTH-1", "fulfillment_status": "delivered",
                "delivered_content": delivered_content("served", "openai/gpt-5-mini", false),
            }}),
        )
        .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .add_header(REQUEST_MAX_HEADER, "1")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}],
            }))
            .await;
        res.assert_status_ok();
        let body: Value = res.json();
        assert_eq!(body["choices"][0]["message"]["content"], "served");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_streamed_turn_over_the_limit_names_the_limit_not_the_authorization() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_authorized_order(&overpay, 150, "AUTH-1", 0).await;
        mount_order_router(&overpay).await;
        mount_order_snapshot(&overpay, "OR-0", too_low(150)).await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .add_header(REQUEST_MAX_HEADER, "1")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .await;
        res.assert_status_ok();
        let text = res.text();
        assert!(
            text.contains("[owallet error] This message (about")
                && text.contains("needs at least $1.50 — over your $1.00 per-message limit")
                && !text.contains("$0.15"),
            "stream: {text}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_streamed_turn_the_seller_wants_more_for_is_re_placed() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_authorized_order(&overpay, 59, "AUTH-1", 1).await;
        mount_order_router(&overpay).await;
        mount_order_snapshot(&overpay, "OR-0", too_low(59)).await;
        mount_order_snapshot(
            &overpay,
            "AUTH-1",
            json!({"data": {
                "id": "AUTH-1", "fulfillment_status": "delivered",
                "delivered_content": delivered_content("served", "openai/gpt-5-mini", false),
            }}),
        )
        .await;

        let tmp = TempDir::new().unwrap();
        let s = test_server(seeded_state(&overpay.uri(), &tmp));
        let res = s
            .post("/chat/completions")
            .add_header(REQUEST_MAX_HEADER, "1")
            .json(&json!({
                "model": "openai/gpt-5-mini",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))
            .await;
        res.assert_status_ok();
        let text = res.text();
        assert!(
            text.contains("served") && !text.contains("owallet error"),
            "stream: {text}"
        );
    }

    /// A seller's metered-pricing rejection ends the wait (it used to be
    /// polled until the timeout) and says why, with the authorization that
    /// would have been enough.
    #[test]
    fn a_rejected_order_is_terminal_and_explains_itself() {
        assert!(is_terminal(Some("rejected")));
        let snap = json!({"data": {
            "id": "R1", "fulfillment_status": "rejected",
            "rejection": {"reason_code": "authorization_too_low",
                          "message": "This request needs more.", "required_authorization_cents": 51,
                          "seller_internal": "dropped"},
        }});
        let err = delivered_content_json(&snap).unwrap_err();
        assert_eq!(err.code(), Some("authorization_too_low"));
        assert!(
            err.message()
                .starts_with("This request needs more. Raise the limit (norm: /budget)"),
            "{}",
            err.message()
        );
        // The model unavailable: its own code and the seller's message.
        let unavailable = json!({"data": {
            "fulfillment_status": "rejected",
            "rejection": {"reason_code": "upstream_unavailable",
                          "message": "No provider can serve x right now. Nothing was charged."},
        }});
        let err = delivered_content_json(&unavailable).unwrap_err();
        assert_eq!(err.code(), Some("model_unavailable"));
        assert_eq!(
            err.message(),
            "No provider can serve x right now. Nothing was charged."
        );
        // An older seller's error *delivery* reads the same way.
        let legacy = InferenceDelivered {
            text: "This request needs an authorization of at least 51¢.".into(),
            model: String::new(),
            error: true,
            reason_code: Some("authorization_too_low".into()),
            tool_calls: vec![],
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: None,
            cache_write_tokens: None,
        };
        assert_eq!(
            delivered_error(legacy).code(),
            Some("authorization_too_low")
        );
        let out = extract_listing_delivered("R1", &snap);
        assert_eq!(out["fulfillment_status"], "rejected");
        assert!(out["error"].as_str().unwrap().contains("$0.51"), "{out}");
        let projected = project_order_status(&snap);
        assert_eq!(
            projected["rejection"]["reason_code"],
            "authorization_too_low"
        );
        assert!(
            projected["rejection"].get("seller_internal").is_none(),
            "{projected}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_one_shot_purchase_records_against_the_key_budget() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router(&overpay).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/PY-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "PY-0", "fulfillment_status": "delivered",
                    "delivered_content": python_delivered_content("2\n", 0),
                }
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        // Chat-scoped: one-shots are operating cost, allowed like /v1's
        // own turns — but recorded.
        let (key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "chat-only", "chat", Some(500))
            .unwrap();
        let key_state = state.with_provider_key(key.id.clone(), false);

        let out =
            crate::tools::dispatch_sanitized(&key_state, "run_python", json!({"code": "1"}), None)
                .await
                .expect("one-shot allowed for a chat key");
        assert_eq!(
            out.spent_micros,
            Some(20_000),
            "the purchase reports what it charged, for the client's conversation total"
        );
        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        let row = keys.iter().find(|k| k.id == key.id).unwrap();
        assert_eq!(
            row.spent_today_usd_micros(),
            20_000,
            "the 2¢ redeem must land on the key's budget"
        );

        // An exhausted budget refuses the next one-shot up front.
        let (broke_key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "broke", "chat", Some(0))
            .unwrap();
        let broke_state = state.with_provider_key(broke_key.id, false);
        let err = crate::tools::dispatch(&broke_state, "run_python", json!({"code": "1"}), None)
            .await
            .expect_err("exhausted budget refuses");
        assert!(err.to_string().contains("budget"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_pay_order_records_the_redemption_on_the_key() {
        let overpay = MockServer::start().await;
        mount_redeem_fully_paid(&overpay, "acme").await;
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/ORD-77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "ORD-77", "payment_status": "pending"}
            })))
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "spender", "chat spend", Some(500))
            .unwrap();
        let key_state = state.with_provider_key(key.id.clone(), true);

        let out = crate::tools::dispatch_sanitized(
            &key_state,
            "pay_order",
            json!({"order_id": "ORD-77", "seller_slug": "acme"}),
            None,
        )
        .await
        .expect("spend key pays");
        assert_eq!(out.data["status"], "fully_paid", "{}", out.data);
        assert_eq!(
            out.spent_micros,
            Some(20_000),
            "the redemption is reported as spend"
        );

        let keys = state
            .db
            .lock()
            .unwrap()
            .list_provider_keys("npub1abandon")
            .unwrap();
        let row = keys.iter().find(|k| k.id == key.id).unwrap();
        assert_eq!(
            row.spent_today_usd_micros(),
            20_000,
            "the redemption records against the key, same as /v1"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tools_list_leaves_out_what_the_session_cannot_use() {
        use crate::tools::listed;
        let overpay = MockServer::start().await;
        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let (key, _) = state
            .db
            .lock()
            .unwrap()
            .create_provider_key("npub1abandon", "k", "chat spend", None)
            .unwrap();

        // No key (OAuth / local): everything but the self-filling cache sync.
        assert!(listed(&state, "send_usdc") && listed(&state, "sync_zcash"));
        assert!(!listed(&state, "sync_purchases"));

        // A provider key never gets raw-address sends, so neither they nor
        // their ZEC sync helper are advertised.
        let spender = state.with_provider_key(key.id.clone(), true);
        for tool in ["send_usdc", "send_zcash", "sync_zcash", "sync_purchases"] {
            assert!(!listed(&spender, tool), "{tool}");
        }
        assert!(listed(&spender, "pay_order") && listed(&spender, "get_account_info"));

        // Without the spend scope, the spending tools would only refuse.
        let chat = state.with_provider_key(key.id, false);
        for tool in ["create_order", "pay_order", "buy"] {
            assert!(!listed(&chat, tool), "{tool}");
        }
        assert!(listed(&chat, "get_order"));

        // Overpay takes no Lightning payments, so the invoice tool is
        // advertised to no one (still callable by name).
        for st in [&state, &spender, &chat] {
            assert!(!listed(st, "load_core_credits"));
        }
    }

    #[test]
    fn mcp_spend_limit_refuses_only_spending_calls_it_cannot_cover() {
        use crate::tools::check_spend_limit;
        // Free tools pass whatever the limit; no limit passes everything.
        assert!(check_spend_limit("get_account_info", &json!({}), Some(0.0)).is_ok());
        assert!(check_spend_limit("create_order", &json!({}), Some(0.0)).is_ok());
        assert!(check_spend_limit("pay_order", &json!({}), None).is_ok());
        // Spending tools — `pay_order`, `buy`, and one-shots (any name
        // outside the static catalog) — refuse once nothing is left, and
        // a sub-cent remainder still covers a sub-cent purchase.
        for tool in ["pay_order", "buy", "run_python", "amazon_search"] {
            let err = check_spend_limit(tool, &json!({}), Some(0.0)).expect_err(tool);
            assert!(err.to_string().contains("spending limit"), "{tool}: {err}");
            assert!(
                check_spend_limit(tool, &json!({}), Some(0.004)).is_ok(),
                "{tool}"
            );
        }
        // `buy` states its amount, so it must fit what remains.
        assert!(check_spend_limit("buy", &json!({"amount_usd": 5.0}), Some(1.0)).is_err());
        assert!(check_spend_limit("buy", &json!({"amount_usd": 1.0}), Some(1.0)).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_listing_tool_cut_short_continues_through_get_order() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_order_router_capturing(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;
        mount_redeem_fully_paid(&overpay, "weather").await;
        let long = "z".repeat(DELIVERED_CONTENT_MODEL_CAP + 3000);
        Mock::given(method("GET"))
            .and(path("/api/v1/orders/F-0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "id": "F-0", "fulfillment_status": "delivered",
                    "delivered_content": long,
                }
            })))
            // The continuation is read from the local cache.
            .expect(1)
            .mount(&overpay)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let out = crate::tools::dispatch_sanitized(
            &state,
            "forecast",
            json!({"input": "Galveston"}),
            None,
        )
        .await
        .expect("one-shot forecast");
        assert_eq!(out.data["delivered_content_truncated"], true);
        assert_eq!(out.data["next_offset"], DELIVERED_CONTENT_MODEL_CAP);
        assert!(
            out.text
                .contains(&format!("content_offset={DELIVERED_CONTENT_MODEL_CAP}")),
            "{}",
            out.text
        );

        let rest = crate::tools::dispatch_sanitized(
            &state,
            "get_order",
            json!({"order_id": "F-0", "content_offset": DELIVERED_CONTENT_MODEL_CAP}),
            None,
        )
        .await
        .expect("continuation");
        let order = &rest.data["data"];
        assert_eq!(order["delivered_content"], "z".repeat(3000));
        assert!(order.get("next_offset").is_none(), "{order}");
        assert!(rest.text.contains(&"z".repeat(3000)), "{}", rest.text);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_unknown_tool_name_still_errors() {
        let overpay = MockServer::start().await;
        mount_both_listings(&overpay).await;
        mount_listing_tool_catalog(&overpay).await;

        let tmp = TempDir::new().unwrap();
        let state = seeded_state(&overpay.uri(), &tmp);
        let err = crate::tools::dispatch(&state, "no_such_tool", json!({}), None)
            .await
            .expect_err("unknown names still reject");
        assert!(err.to_string().contains("unknown tool"), "got: {err}");
    }

    #[test]
    fn balances_projection_reports_the_key_budget() {
        let ledger = SpendLedger::new(20.0);
        let key = owallet_db::ProviderKeyRow {
            id: "k1".into(),
            npub: "npub1abandon".into(),
            created_at: 0,
            label: None,
            token_prefix: None,
            scopes: Some("chat spend".into()),
            daily_budget_usd_cents: Some(2500),
            spent_usd_micros: 10_000_000,
            spent_day: None,
        };
        let projected = project_balances(&json!({}), &ledger, Some(&key));
        assert_eq!(projected["key_budget"]["daily_budget_usd"], json!(25.0));
        assert_eq!(projected["key_budget"]["spent_today_usd"], json!(10.0));
        assert_eq!(projected["key_budget"]["remaining_today_usd"], json!(15.0));
        // Identity fields never ride along.
        let text = projected.to_string();
        assert!(!text.contains("npub1abandon") && !text.contains("\"k1\""));

        // No-limit key: budget/remaining are null, spend still visible.
        let unlimited = owallet_db::ProviderKeyRow {
            daily_budget_usd_cents: None,
            ..key
        };
        let projected = project_balances(&json!({}), &ledger, Some(&unlimited));
        assert_eq!(projected["key_budget"]["daily_budget_usd"], Value::Null);
        assert_eq!(projected["key_budget"]["remaining_today_usd"], Value::Null);
        assert_eq!(projected["key_budget"]["spent_today_usd"], json!(10.0));

        // Chat-only requests carry no key handle → no key_budget at all.
        let projected = project_balances(&json!({}), &ledger, None);
        assert!(projected.get("key_budget").is_none());
    }
}
