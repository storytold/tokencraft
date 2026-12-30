//! Server-side billing client for the account-owned Craft Wallet.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, header},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Method, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use utoipa::{IntoParams, ToSchema};

use super::{access::ScopeQuery, consumer_funding, requests::valid_idempotency_key};
use crate::{
    error::{ApiError, ApiResult},
    middleware::AuthContext,
    state::AppState,
};

const PATH: &str = "/v1/billing/craft-wallet";
const PRIVATE_BINDING_ORIGIN: &str = "http://tokencraft-wallet.invalid";

pub(super) const UNITS_PER_NANO_USD: u128 = 10u128.pow(15);
const UNITS_PER_USD: u128 = 10u128.pow(24);

pub(super) fn parse_usd_units(value: &str) -> Option<u128> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty() || whole.len() > 14 || fraction.len() > 24
        || (fraction.is_empty() && value.ends_with('.'))
        || !whole.bytes().chain(fraction.bytes()).all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    let fractional_units = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().ok()? * 10u128.pow(24 - fraction.len() as u32)
    };
    Some(whole.parse::<u128>().ok()? * UNITS_PER_USD + fractional_units)
}

pub(super) struct Settings {
    origin: Url,
    console: Url,
    key: String,
    http: Client,
    read_only: bool,
}

impl Settings {
    pub(super) fn load(console: &str, development: bool) -> anyhow::Result<Option<Arc<Self>>> {
        let origin = std::env::var("TOKENCRAFT_CRAFT_WALLET_ORIGIN").ok();
        let key = std::env::var("TOKENCRAFT_CRAFT_WALLET_KEY").ok();
        let read_only = match std::env::var("TOKENCRAFT_CRAFT_WALLET_READ_ONLY").as_deref() {
            Ok("true") => true,
            Ok("false") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("set TOKENCRAFT_CRAFT_WALLET_READ_ONLY to true or false"),
        };
        let (origin, key) = match (origin, key, read_only) {
            (None, None, false) => return Ok(None),
            (Some(origin), Some(key), _) => (origin, key),
            _ => anyhow::bail!("configure both Craft Wallet connection settings"),
        };
        ensure!(
            development || read_only,
            "the Craft Wallet sandbox requires the development profile"
        );
        ensure!(
            URL_SAFE_NO_PAD
                .decode(&key)
                .is_ok_and(|bytes| bytes.len() == 32),
            "Craft Wallet requires a 32-byte base64url credential"
        );
        let parse = |raw: &str, allow_loopback: bool| -> anyhow::Result<Url> {
            let url = Url::parse(raw).context("invalid Craft Wallet origin")?;
            ensure!(
                url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && (url.scheme() == "https"
                        || (allow_loopback && url.scheme() == "http"
                            && matches!(
                                url.host_str(),
                                Some("localhost" | "127.0.0.1" | "[::1]")
                            ))),
                "Craft Wallet requires an exact HTTPS or loopback origin"
            );
            Ok(url)
        };
        let origin = if read_only && origin == PRIVATE_BINDING_ORIGIN {
            Url::parse(PRIVATE_BINDING_ORIGIN)?
        } else {
            parse(&origin, development)?
        };
        Ok(Some(Arc::new(Self {
            origin,
            console: parse(console, development)?,
            key,
            http: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            read_only,
        })))
    }

    pub(super) fn sandbox(&self) -> bool {
        !self.read_only
    }

    fn prepare_receipt(&self, receipt: &mut TopupReceipt) -> ApiResult<()> {
        if self.read_only {
            receipt.checkout_url = None;
        }
        verify_checkout(receipt)
    }

    async fn billing_response<T: DeserializeOwned>(&self, request: reqwest::RequestBuilder) -> ApiResult<T> {
        wallet_response_for(request, self.read_only).await
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let mut url = self.origin.clone();
        url.set_path(path);
        self.http
            .request(method, url)
            .bearer_auth(&self.key)
            .header("X-Craft-Client", "tokencraft")
    }

    fn owner_request(&self, method: Method, path: &str, owner: &Owner) -> reqwest::RequestBuilder {
        self.request(method, path)
            .header("X-Craft-Linked-Subject", &owner.linked_subject)
            .header("X-Craft-Local-User", &owner.user_id)
    }
}

fn unavailable() -> ApiError {
    ApiError::ServiceUnavailable("Craft Wallet is temporarily unavailable.".into())
}

async fn wallet_response<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> ApiResult<T> {
    wallet_response_for(request, false).await
}

async fn wallet_response_for<T: DeserializeOwned>(request: reqwest::RequestBuilder, production: bool) -> ApiResult<T> {
    let response = request.send().await.map_err(|_| unavailable())?;
    if response.status().is_success() {
        if production && response.headers().get("X-Craft-Wallet-Environment").and_then(|value| value.to_str().ok())
            != Some("production")
        {
            return Err(unavailable());
        }
        return response.json().await.map_err(|_| unavailable());
    }
    Err(match response.status().as_u16() {
        401 => ApiError::Forbidden(
            "This TokenCraft profile needs a matching active Craft account link.".into(),
        ),
        403 => ApiError::Forbidden("This TokenCraft deployment is missing a required Craft Wallet permission.".into()),
        404 => ApiError::NotFound("Craft Wallet top-up not found.".into()),
        409 => {
            let reason = response.json::<Rejection>().await.ok();
            let message = match reason.as_ref().map(|reason| reason.error.as_str()) {
                Some("wallet_funding_limit") => {
                    "This amount exceeds your 24-hour top-up limit. Choose a smaller amount or try again later."
                }
                Some("wallet_balance_limit") => {
                    "This top-up would exceed your wallet balance limit. Choose a smaller amount or check pending payments."
                }
                Some("wallet_checkout_limit") => {
                    "Finish an open checkout or wait for it to expire before starting another."
                }
                Some("wallet_account_closed") => "This Craft Wallet is closed.",
                _ => "Craft Wallet could not accept this action. Refresh and try again.",
            };
            ApiError::Conflict(message.into())
        }
        _ => unavailable(),
    })
}

#[derive(Clone, Debug)]
struct Owner {
    linked_subject: String,
    user_id: String,
    account: String,
}

async fn owner(state: &AppState, auth: AuthContext, query: ScopeQuery) -> ApiResult<Owner> {
    let access = consumer_funding::session_access(state, auth.clone(), query).await?;
    let mut connection = state.pool.acquire().await?;
    let scope = access.scope();
    if !consumer_funding::owner_scope(&mut connection, scope, auth.user.id.as_str(), true).await? {
        return Err(ApiError::Forbidden(
            "Use your personal default project to access Craft Wallet.".into(),
        ));
    }
    let linked_subject = db_queries::gateway_craft_wallet::subject(&mut *connection, &auth.user.id)
        .await?
        .ok_or_else(|| {
            ApiError::Forbidden("Connect Craft ID in settings to use Craft Wallet.".into())
        })?;
    Ok(Owner {
        linked_subject,
        user_id: auth.user.id.to_string(),
        account: scope.account.to_string(),
    })
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct WalletBalance {
    currency: String,
    /// Signed integer string in units of 10^-24 USD.
    pub(super) posted_usd_units: String,
    /// Spendable units of 10^-24 USD, as an integer string.
    pub(super) available_usd_units: String,
    /// Held units of 10^-24 USD, as an integer string.
    pub(super) reserved_usd_units: String,
    pub(super) under_review: bool,
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(super) struct WalletPageQuery {
    account_id: Option<String>,
    project_id: Option<String>,
    /// Fetch records older than the prior page's next cursor.
    before: Option<String>,
    /// Page size from 1 to 100. Defaults to 25.
    limit: Option<u8>,
}

impl WalletPageQuery {
    fn scope(&self) -> ScopeQuery {
        ScopeQuery { account_id: self.account_id.clone(), project_id: self.project_id.clone() }
    }

    fn page_request(&self, wallet: &Settings, path: &str, owner: &Owner) -> ApiResult<reqwest::RequestBuilder> {
        let limit = self.limit.unwrap_or(25);
        if !(1..=100).contains(&limit) {
            return Err(ApiError::BadRequest("Supply a page size from 1 to 100.".into()));
        }
        let request = wallet.owner_request(Method::GET, path, owner).query(&[("limit", limit)]);
        Ok(match &self.before {
            Some(before) => request.query(&[("before", before)]),
            None => request,
        })
    }
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
struct WalletEntry {
    id: String,
    kind: String,
    caller: String,
    /// Request ID for TokenCraft job entries.
    reference: Option<String>,
    /// Signed integer string in units of 10^-24 USD.
    delta_usd_units: String,
    posted_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub(super) struct WalletHistory {
    entries: Vec<WalletEntry>,
    next: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
enum PaymentProvider {
    #[default]
    Stripe,
    Paypal,
}

#[derive(Deserialize, Serialize, ToSchema)]
struct PaymentOption {
    id: PaymentProvider,
    label: String,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub(super) struct FundingOptions {
    packs: Vec<u32>,
    providers: Vec<PaymentOption>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TopupRequest {
    amount_cents: u32,
    #[serde(default)]
    provider: PaymentProvider,
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TopupReceipt {
    id: String,
    #[serde(default)]
    provider: PaymentProvider,
    currency: String,
    amount_cents: u32,
    checkout_url: Option<String>,
    closed_at: Option<String>,
    paid_at: Option<String>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    expires_at: String,
    refunded_cents: u32,
    presentment_currency: Option<String>,
    presentment_amount: Option<String>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub(super) struct WalletTopups {
    topups: Vec<TopupReceipt>,
    next: Option<String>,
}

fn verify_checkout(receipt: &TopupReceipt) -> ApiResult<()> {
    if let Some(value) = &receipt.checkout_url {
        let url = Url::parse(value).map_err(|_| unavailable())?;
        let origin = match receipt.provider {
            PaymentProvider::Stripe => "https://checkout.stripe.com",
            PaymentProvider::Paypal => "https://www.sandbox.paypal.com",
        };
        if url.origin().ascii_serialization() != origin
            || !url.username().is_empty()
            || url.password().is_some()
            || (receipt.provider == PaymentProvider::Stripe
                && !url.path().strip_prefix("/c/pay/cs_test_").is_some_and(|id| {
                    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
                }))
            || (receipt.provider == PaymentProvider::Paypal && url.path() != "/checkoutnow")
        {
            return Err(unavailable());
        }
    }
    Ok(())
}

fn safe_receipt_segment(id: &str) -> bool {
    id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id.len() <= 128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn safe_history_cursor(id: &str) -> bool {
    id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id.len() <= 128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[utoipa::path(get, path = "/v1/billing/craft-wallet", tag = "billing", params(ScopeQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "USD balance for the linked Craft account.", body = WalletBalance)))]
pub(super) async fn balance(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<WalletBalance>> {
    let owner = owner(&state, auth, query).await?;
    Ok(Json(
        wallet.billing_response(wallet.owner_request(Method::GET, "/v2/wallet", &owner)).await?,
    ))
}

#[utoipa::path(get, path = "/v1/billing/craft-wallet/history", tag = "billing", params(WalletPageQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Posted activity for the linked Craft account.", body = WalletHistory)))]
pub(super) async fn history(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Query(query): Query<WalletPageQuery>,
) -> ApiResult<Json<WalletHistory>> {
    if query.before.as_ref().is_some_and(|before| {
        !safe_history_cursor(before)
    }) {
        return Err(ApiError::BadRequest("Supply a valid wallet activity cursor.".into()));
    }
    let owner = owner(&state, auth, query.scope()).await?;
    let mut history: WalletHistory = wallet.billing_response(query.page_request(&wallet, "/v2/wallet/history", &owner)?).await?;
    for entry in &mut history.entries {
        if entry.caller != "tokencraft" || !matches!(entry.kind.as_str(), "capture" | "job_refund") {
            entry.reference = None;
        }
    }
    Ok(Json(history))
}

#[utoipa::path(get, path = "/v1/billing/craft-wallet/topups", tag = "billing", params(WalletPageQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "TokenCraft top-up receipts for the linked Craft account.", body = WalletTopups)))]
pub(super) async fn list_topups(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Query(query): Query<WalletPageQuery>,
) -> ApiResult<Json<WalletTopups>> {
    if query.before.as_deref().is_some_and(|before| !safe_receipt_segment(before)) {
        return Err(ApiError::BadRequest("Supply a valid top-up cursor.".into()));
    }
    let owner = owner(&state, auth, query.scope()).await?;
    let mut page: WalletTopups = wallet.billing_response(query.page_request(&wallet, "/v1/topups", &owner)?).await?;
    for receipt in &mut page.topups {
        wallet.prepare_receipt(receipt)?;
    }
    Ok(Json(page))
}

#[utoipa::path(get, path = "/v1/billing/craft-wallet/options", tag = "billing", params(ScopeQuery),
    security(("session_cookie" = [])),
    responses((status = 200, description = "Available payment providers and USD top-ups.", body = FundingOptions)))]
pub(super) async fn funding_options(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<FundingOptions>> {
    let owner = owner(&state, auth, query).await?;
    if wallet.read_only {
        return Ok(Json(FundingOptions { packs: vec![], providers: vec![] }));
    }
    Ok(Json(wallet_response(wallet.owner_request(Method::GET, "/v1/topups/options", &owner)).await?))
}

#[utoipa::path(post, path = "/v1/billing/craft-wallet/topups", tag = "billing", params(ScopeQuery,
    ("Idempotency-Key" = String, Header, description = "Stable key for the top-up intent.")),
    request_body = TopupRequest, security(("session_cookie" = [])),
    responses((status = 200, description = "Sandbox checkout for a USD top-up.", body = TopupReceipt)))]
pub(super) async fn start(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Query(query): Query<ScopeQuery>,
    headers: HeaderMap,
    Json(input): Json<TopupRequest>,
) -> ApiResult<Json<TopupReceipt>> {
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(wallet.console.origin().ascii_serialization().as_str())
    {
        return Err(ApiError::Forbidden(
            "Start the top-up from the TokenCraft console.".into(),
        ));
    }
    let mut keys = headers.get_all("idempotency-key").iter();
    let key = keys
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| keys.next().is_none() && valid_idempotency_key(value))
        .ok_or_else(|| ApiError::BadRequest("Supply one valid Idempotency-Key.".into()))?;
    if !matches!(input.amount_cents, 1000 | 2500 | 5000) {
        return Err(ApiError::BadRequest("Choose a listed USD top-up.".into()));
    }
    let owner = owner(&state, auth, query).await?;
    let receipt: TopupReceipt = wallet_response(wallet.owner_request(Method::POST, "/v1/topups", &owner)
        .header("Idempotency-Key", key)
        .json(&serde_json::json!({
            "amountCents": input.amount_cents, "provider": input.provider,
            "returnPath": format!("/dashboard/{}/billing", owner.account),
        }))).await?;
    if receipt.provider != input.provider || receipt.amount_cents != input.amount_cents || receipt.currency != "USD" {
        return Err(unavailable());
    }
    verify_checkout(&receipt)?;
    Ok(Json(receipt))
}

#[utoipa::path(get, path = "/v1/billing/craft-wallet/topups/{id}", tag = "billing", params(ScopeQuery,
    ("id" = String, Path, description = "Craft Wallet top-up ID.")), security(("session_cookie" = [])),
    responses((status = 200, description = "The linked account's top-up receipt.", body = TopupReceipt)))]
pub(super) async fn status(
    State(state): State<AppState>,
    Extension(wallet): Extension<Arc<Settings>>,
    auth: AuthContext,
    Path(id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<Json<TopupReceipt>> {
    if !safe_receipt_segment(&id) {
        return Err(ApiError::NotFound("Craft Wallet top-up not found.".into()));
    }
    let owner = owner(&state, auth, query).await?;
    let mut receipt: TopupReceipt =
        wallet.billing_response(wallet.owner_request(Method::GET, &format!("/v1/topups/{id}"), &owner))
            .await?;
    if receipt.id != id {
        return Err(unavailable());
    }
    wallet.prepare_receipt(&mut receipt)?;
    Ok(Json(receipt))
}

pub(super) fn routes(wallet: Arc<Settings>) -> Router<AppState> {
    let topups = get(list_topups);
    let topups = if wallet.sandbox() {
        topups.post(start).layer(DefaultBodyLimit::max(2048))
    } else {
        topups
    };
    Router::new()
        .route(PATH, get(balance))
        .route("/v1/billing/craft-wallet/history", get(history))
        .route("/v1/billing/craft-wallet/options", get(funding_options))
        .route("/v1/billing/craft-wallet/topups", topups)
        .route("/v1/billing/craft-wallet/topups/:id", get(status))
        .layer(Extension(wallet))
        .layer(axum::middleware::map_response(
            |mut response: axum::response::Response| async move {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("no-store"),
                );
                response
            },
        ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hold {
    operation_id: String,
    amount_usd_units: Option<String>,
    status: String,
}

#[derive(Deserialize)]
struct Rejection {
    error: String,
}

pub(super) async fn payer(
    conn: &mut sqlx::PgConnection,
    access: &super::access::Access,
) -> ApiResult<db_queries::gateway_projects::PersonalProject> {
    let denied = || ApiError::Forbidden("Check your linked personal project and Wallet grant.".into());
    let expected = access.wallet_payer().ok_or_else(denied)?;
    let scope = access.scope();
    let owner = db_queries::gateway_projects::personal_project(&mut *conn, None, Some(scope.project)).await?
        .filter(|p| &p.user == expected && &p.account == scope.account).ok_or_else(denied)?;
    if let Some(key) = access.project_credential() {
        if !db_queries::gateway_projects::wallet_key_current(conn, key, &owner).await? {
            return Err(denied());
        }
    }
    Ok(owner)
}

pub(super) async fn queue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    access: &super::access::Access,
    request: &ids::GatewayRequestId,
) -> ApiResult<()> {
    if !access.can_fund_shared_wallet() && access.wallet_payer().is_none() {
        return Err(ApiError::Forbidden(
            "Use your own browser session for shared-wallet spending.".into(),
        ));
    }
    if db_queries::gateway_credits::balance(&mut **tx, access.scope().account)
        .await?
        .paused
    {
        return Err(ApiError::ManagedCreditsPaused);
    }
    if access.wallet_payer().is_some() {
        let owner = payer(tx, access).await?;
        db_queries::gateway_craft_wallet::enqueue(
            tx, request.as_str(), owner.user.as_str(), &owner.subject,
        ).await?;
        return Ok(());
    }
    let user: ids::UserId = super::access::parse_id(&access.actor_id, "user")?;
    let linked = db_queries::gateway_craft_wallet::subject(&mut **tx, &user)
        .await?
        .ok_or_else(|| {
            ApiError::Forbidden("Connect Craft ID in settings to use Craft Wallet.".into())
        })?;
    db_queries::gateway_craft_wallet::enqueue(
        &mut **tx,
        request.as_str(),
        user.as_str(),
        &linked,
    )
    .await?;
    Ok(())
}

pub(super) async fn linked_balance(
    wallet: &Settings,
    user: &str,
    subject: String,
) -> ApiResult<WalletBalance> {
    let owner = Owner {
        account: String::new(),
        user_id: user.to_owned(),
        linked_subject: subject,
    };
    wallet_response(wallet.owner_request(Method::GET, "/v2/wallet", &owner)).await
}

pub(super) fn spawn(
    pool: db::PgPool,
    wallet: Arc<Settings>,
    readiness: Arc<super::readiness::Readiness>,
) {
    readiness.tasks().spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while readiness.work_tick(&mut tick).await {
            if let Err(error) = advance(&pool, &wallet).await {
                tracing::warn!(failure = ?error.downcast_ref::<sqlx::Error>().and_then(sqlx::Error::as_database_error)
                    .and_then(|error| error.code()), "Craft Wallet job needs reconciliation");
            }
        }
    });
}

async fn advance(pool: &db::PgPool, wallet: &Settings) -> anyhow::Result<()> {
    let Some(job) = db_queries::gateway_craft_wallet::claim(pool).await? else {
        return Ok(());
    };
    let state = match job.action.as_str() {
        "reserve" if reserve(wallet, &job).await? => "held",
        "reserve" | "decline" => {
            settle(wallet, &job, "release", "released").await?;
            "declined"
        }
        "capture" => {
            settle(wallet, &job, "capture", "captured").await?;
            "captured"
        }
        "release" => {
            settle(wallet, &job, "release", "released").await?;
            "released"
        }
        _ => anyhow::bail!("invalid Craft Wallet action"),
    };
    let mut tx = pool.begin().await?;
    db_queries::gateway_craft_wallet::finish(&mut tx, &job, state).await?;
    tx.commit().await?;
    Ok(())
}

async fn reserve(
    wallet: &Settings,
    job: &db_queries::gateway_craft_wallet::Job,
) -> anyhow::Result<bool> {
    let owner = Owner {
        account: String::new(),
        linked_subject: job.linked_subject.clone(),
        user_id: job.local_user_id.clone(),
    };
    let amount = job.amount_usd_units.as_str();
    let response = wallet
        .owner_request(Method::POST, "/v2/holds", &owner)
        .json(&serde_json::json!({ "operationId": job.request_id, "amountUsdUnits": amount }))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Craft Wallet reservation unavailable"))?;
    if response.status().is_success() {
        let receipt: Hold = response.json().await?;
        ensure!(
            receipt.operation_id == job.request_id
                && receipt.amount_usd_units.as_deref() == Some(amount)
                && receipt.status == "held",
            "unexpected Craft Wallet reservation receipt"
        );
        return Ok(true);
    }
    let status = response.status().as_u16();
    let reason: Rejection = response.json().await?;
    if status == 401 && reason.error == "invalid_account_session"
        || status == 409
            && matches!(
                reason.error.as_str(),
                "insufficient_balance"
                    | "wallet_under_review"
                    | "hold_canceled"
                    | "wallet_spending_paused"
                    | "wallet_account_closed"
            )
    {
        return Ok(false);
    }
    anyhow::bail!("ambiguous Craft Wallet reservation");
}

async fn settle(
    wallet: &Settings,
    job: &db_queries::gateway_craft_wallet::Job,
    action: &str,
    expected: &str,
) -> anyhow::Result<()> {
    let response = wallet
        .request(
            Method::POST,
            &format!("/v2/holds/{}/{action}", job.request_id),
        )
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Craft Wallet settlement unavailable"))?
        .error_for_status()
        .map_err(|_| anyhow::anyhow!("Craft Wallet settlement refused"))?;
    let receipt: Hold = response.json().await?;
    ensure!(
        receipt.operation_id == job.request_id
            && receipt.status == expected
            && match receipt.amount_usd_units.as_deref() {
                Some(amount) => amount == job.amount_usd_units.as_str(),
                None => action == "release",
            },
        "unexpected Craft Wallet settlement receipt"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::StatusCode, routing::post};
    use db_queries::gateway_requests::{DispatchAuthorization, SubmitBindings, begin_provider_submission, claim_provider_run};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn craft_wallet_receipt_segments_preserve_legacy_and_opaque_ids() {
        for id in ["ae8c13ad-8e6d-4d8a-8e5a-66d92d2ea361", "topup_01jgfjjz3ywwy04eheht8396xm", "FutureId_2ygPqz"] {
            assert!(safe_receipt_segment(id));
        }
        for id in ["", "../topups", "a/b", "a%2Fb", "a?x=y"] {
            assert!(!safe_receipt_segment(id));
        }
    }

    #[tokio::test]
    async fn craft_wallet_admission_reports_limits_and_declines_paused_reservations() {
        let app = Router::new()
            .route("/v2/holds", post(|Json(body): Json<serde_json::Value>| async move {
                let error = if body["operationId"] == "closed-fixture" {
                    "wallet_account_closed"
                } else {
                    "wallet_spending_paused"
                };
                (StatusCode::CONFLICT, Json(serde_json::json!({ "error": error })))
            }))
            .route("/topups", post(|| async {
                (StatusCode::CONFLICT, Json(serde_json::json!({ "error": "wallet_checkout_limit" })))
            }))
            .route("/limit", post(|| async {
                (StatusCode::CONFLICT, Json(serde_json::json!({ "error": "wallet_balance_limit" })))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let wallet = Settings {
            console: origin.clone(),
            origin,
            key: "fixture".into(),
            http: Client::new(),
            read_only: false,
        };
        let mut job = db_queries::gateway_craft_wallet::Job {
            request_id: "job-fixture".into(),
            local_user_id: "user-fixture".into(),
            linked_subject: "sandbox-subject".into(),
            amount_usd_units: "1200000000000000".into(),
            lease: 1,
            action: "reserve".into(),
        };
        assert!(!reserve(&wallet, &job).await.unwrap());
        job.request_id = "closed-fixture".into();
        assert!(!reserve(&wallet, &job).await.unwrap());
        assert!(matches!(
            wallet_response::<TopupReceipt>(wallet.request(Method::POST, "/topups")).await,
            Err(ApiError::Conflict(message)) if message == "Finish an open checkout or wait for it to expire before starting another."
        ));
        assert!(matches!(
            wallet_response::<TopupReceipt>(wallet.request(Method::POST, "/limit")).await,
            Err(ApiError::Conflict(message)) if message == "This top-up would exceed your wallet balance limit. Choose a smaller amount or check pending payments."
        ));
        server.abort();
    }

    #[tokio::test]
    async fn craft_wallet_recovers_a_lost_reservation_and_captures_once() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = ids::AccountId::generate();
        let user = ids::UserId::generate();
        let project = ids::GatewayProjectId::generate();
        let request = ids::GatewayRequestId::generate();
        let linked = format!("https://example.test/realms/artcraft#{}", user.as_str());
        let email = format!("{user}@example.test");
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'wallet fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO users (id, email, email_clean, email_original) VALUES ($1, $2, $2, $2)",
        )
        .bind(user.as_str())
        .bind(&email)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO user_sso_connections (user_id, provider, provider_user_id, provider_email, last_used_at)
                     VALUES ($1, 'artcraft', $2, $3, statement_timestamp())")
            .bind(user.as_str()).bind(&linked).bind(&email).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'wallet fixture')",
        )
        .bind(project.as_str())
        .bind(account.as_str())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest, intent_digest,
                     model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                     VALUES ($1, $2, $3, $4, repeat('b',64), repeat('c',64), 'fixture', 'fixture', 'fal',
                     '{\"currency\":\"USD\",\"funding\":{\"mode\":\"managed_credits\",\"managed_wallet_amount_usd_units\":\"1200000000000000\"}}', 'connector_queue', 100)")
            .bind(request.as_str()).bind(account.as_str()).bind(project.as_str()).bind(user.as_str())
            .execute(&pool).await.unwrap();
        let binding = crate::auth::service::sha256_hex(request.as_str());
        sqlx::query("INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload)
                     VALUES ($1, $2, 'fixture', $3)")
            .bind(request.as_str())
            .bind(&binding)
            .bind(b"fixture".as_slice())
            .execute(&pool)
            .await
            .unwrap();
        let mut connection = pool.acquire().await.unwrap();
        db_queries::gateway_craft_wallet::enqueue(
            &mut connection,
            request.as_str(),
            user.as_str(),
            &linked,
        )
        .await
        .unwrap();
        drop(connection);

        let dispatch = "UPDATE gateway_requests SET dispatched_at = statement_timestamp(), guarded_dispatch_at = statement_timestamp()
                        WHERE id = $1";
        assert!(
            sqlx::query(dispatch)
                .bind(request.as_str())
                .execute(&pool)
                .await
                .is_err()
        );

        // The first reply goes missing after the simulated wallet receives the
        // reservation. The next claimant must use the same operation ID.
        let reservations = Arc::new(AtomicUsize::new(0));
        let captures = Arc::new(AtomicUsize::new(0));
        let request_id = request.to_string();
        let app = Router::new()
            .route("/v2/holds", post({
                let request_id = request_id.clone();
                move |State((reservations, _)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
                    Json(body): Json<serde_json::Value>| {
                    let request_id = request_id.clone();
                    async move {
                        assert_eq!(body["operationId"], request_id);
                        assert_eq!(body["amountUsdUnits"], "1200000000000000");
                        let status = if reservations.fetch_add(1, Ordering::SeqCst) == 0 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::OK
                        };
                        (status, Json(serde_json::json!({
                            "operationId": request_id, "amountUsdUnits": "1200000000000000", "status": "held",
                        })))
                    }
                }
            }))
            .route("/v2/holds/:id/capture", post(
                |State((_, captures)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
                    Path(id): Path<String>| async move {
                    captures.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "operationId": id, "amountUsdUnits": "1200000000000000", "status": "captured" }))
                }
            ))
            .with_state((Arc::clone(&reservations), Arc::clone(&captures)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let wallet = Settings {
            console: origin.clone(),
            origin,
            key: "fixture".into(),
            http: Client::new(),
            read_only: false,
        };

        assert!(advance(&pool, &wallet).await.is_err());
        assert!(
            sqlx::query(dispatch)
                .bind(request.as_str())
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("UPDATE gateway_craft_wallet_jobs SET retry_after = statement_timestamp() WHERE request_id = $1")
            .bind(request.as_str()).execute(&pool).await.unwrap();
        advance(&pool, &wallet).await.unwrap();
        assert_eq!(reservations.load(Ordering::SeqCst), 2);
        let run = claim_provider_run(&pool, SubmitBindings {
            local_chat: &[], connectors: &[binding], connector_recovery: &[],
        }, || true).await.unwrap().unwrap();
        assert_eq!(run.request_id, request.as_str());
        let authorized = begin_provider_submission(&pool, &run, DispatchAuthorization {
            organization: 0, project: 0, alternate_estimated_usd_nanos: None, credential_model: None,
        }).await.unwrap();
        assert!(authorized, "the shared-wallet hold authorizes the provider send");
        sqlx::query(
            "UPDATE gateway_requests SET succeeded_at = statement_timestamp() WHERE id = $1",
        )
        .bind(request.as_str())
        .execute(&pool)
        .await
        .unwrap();

        advance(&pool, &wallet).await.unwrap();
        advance(&pool, &wallet).await.unwrap();
        assert_eq!(captures.load(Ordering::SeqCst), 1);
        let state: String =
            sqlx::query_scalar("SELECT state FROM gateway_craft_wallet_jobs WHERE request_id = $1")
                .bind(request.as_str())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "captured");
        server.abort();
    }
}
