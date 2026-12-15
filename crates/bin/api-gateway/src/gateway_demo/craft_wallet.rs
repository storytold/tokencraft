//! Server-side client for the account-owned Craft Wallet sandbox.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, header},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Method, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{task::JoinSet, time::MissedTickBehavior};
use utoipa::ToSchema;

use super::{access::ScopeQuery, consumer_funding, requests::valid_idempotency_key};
use crate::{
    error::{ApiError, ApiResult},
    middleware::AuthContext,
    state::AppState,
};

const PATH: &str = "/v1/billing/craft-wallet";
const MAX_IN_FLIGHT: usize = 4;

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
}

impl Settings {
    pub(super) fn load(console: &str, development: bool) -> anyhow::Result<Option<Arc<Self>>> {
        let origin = std::env::var("TOKENCRAFT_CRAFT_WALLET_ORIGIN").ok();
        let key = std::env::var("TOKENCRAFT_CRAFT_WALLET_KEY").ok();
        let (origin, key) = match (origin, key) {
            (None, None) => return Ok(None),
            (Some(origin), Some(key)) => (origin, key),
            _ => anyhow::bail!("configure both Craft Wallet sandbox settings"),
        };
        ensure!(
            development,
            "the Craft Wallet sandbox requires the development profile"
        );
        ensure!(
            URL_SAFE_NO_PAD
                .decode(&key)
                .is_ok_and(|bytes| bytes.len() == 32),
            "Craft Wallet requires a 32-byte base64url credential"
        );
        let parse = |raw: &str| -> anyhow::Result<Url> {
            let url = Url::parse(raw).context("invalid Craft Wallet origin")?;
            ensure!(
                url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && (url.scheme() == "https"
                        || (url.scheme() == "http"
                            && matches!(
                                url.host_str(),
                                Some("localhost" | "127.0.0.1" | "[::1]")
                            ))),
                "Craft Wallet requires an exact HTTPS or loopback origin"
            );
            Ok(url)
        };
        Ok(Some(Arc::new(Self {
            origin: parse(&origin)?,
            console: parse(console)?,
            key,
            http: Client::builder()
                .timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })))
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
    let response = request.send().await.map_err(|_| unavailable())?;
    if response.status().is_success() {
        return response.json().await.map_err(|_| unavailable());
    }
    Err(match response.status().as_u16() {
        401 | 403 => ApiError::Forbidden(
            "This TokenCraft profile needs a matching active Craft account link.".into(),
        ),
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
    let linked_subject = db_queries::sso::artcraft_subject(&mut *connection, &auth.user.id)
        .await?
        .ok_or_else(|| {
            ApiError::Forbidden("Connect ArtCraft ID in settings to use Craft Wallet.".into())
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
    expires_at: String,
    refunded_cents: u32,
    presentment_currency: Option<String>,
    presentment_amount: Option<String>,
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
        wallet_response(wallet.owner_request(Method::GET, "/v2/wallet", &owner)).await?,
    ))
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
    let receipt =
        wallet_response(wallet.owner_request(Method::GET, &format!("/v1/topups/{id}"), &owner))
            .await?;
    verify_checkout(&receipt)?;
    Ok(Json(receipt))
}

pub(super) fn routes(wallet: Arc<Settings>) -> Router<AppState> {
    Router::new()
        .route(PATH, get(balance))
        .route("/v1/billing/craft-wallet/options", get(funding_options))
        .route(
            "/v1/billing/craft-wallet/topups",
            post(start).layer(DefaultBodyLimit::max(2048)),
        )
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

pub(super) async fn queue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    access: &super::access::Access,
    request: &ids::GatewayRequestId,
) -> ApiResult<()> {
    if !access.can_fund_shared_wallet() {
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
    let user: ids::UserId = super::access::parse_id(&access.actor_id, "user")?;
    let linked = db_queries::sso::artcraft_subject(&mut **tx, &user)
        .await?
        .ok_or_else(|| {
            ApiError::Forbidden("Connect ArtCraft ID in settings to use Craft Wallet.".into())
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
        let mut tasks = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        'poll: while readiness.work_tick(&mut tick).await {
            while let Some(result) = tasks.try_join_next() {
                report_advance_result(result);
            }
            while tasks.len() < MAX_IN_FLIGHT && readiness.accepts_work() {
                let Some(result) = readiness
                    .run_until_shutdown(db_queries::gateway_craft_wallet::claim(&pool))
                    .await
                else {
                    break 'poll;
                };
                match result {
                    Ok(Some(job)) => {
                        let pool = pool.clone();
                        let wallet = Arc::clone(&wallet);
                        tasks.spawn(async move { advance(&pool, &wallet, job).await });
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(failure = ?error.as_database_error().and_then(|error| error.code()),
                            "Craft Wallet job claim will be retried");
                        break;
                    }
                }
            }
        }
        while let Some(result) = tasks.join_next().await {
            report_advance_result(result);
        }
    });
}

fn report_advance_result(result: Result<anyhow::Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(())) => (),
        Ok(Err(error)) => tracing::warn!(failure = ?error.downcast_ref::<sqlx::Error>()
            .and_then(sqlx::Error::as_database_error).and_then(|error| error.code()),
            "Craft Wallet job needs reconciliation"),
        Err(_) => tracing::warn!("Craft Wallet task stopped before writing its outcome"),
    }
}

async fn advance(
    pool: &db::PgPool,
    wallet: &Settings,
    job: db_queries::gateway_craft_wallet::Job,
) -> anyhow::Result<()> {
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
    use tokio::sync::Notify;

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
    async fn craft_wallet_replays_a_lost_hold_and_drains_independent_jobs() {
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
        };

        assert!(advance_next(&pool, &wallet).await.is_err());
        assert!(
            sqlx::query(dispatch)
                .bind(request.as_str())
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("UPDATE gateway_craft_wallet_jobs SET retry_after = statement_timestamp() WHERE request_id = $1")
            .bind(request.as_str()).execute(&pool).await.unwrap();
        advance_next(&pool, &wallet).await.unwrap();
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

        advance_next(&pool, &wallet).await.unwrap();
        assert!(db_queries::gateway_craft_wallet::claim(&pool).await.unwrap().is_none());
        assert_eq!(captures.load(Ordering::SeqCst), 1);
        let state: String =
            sqlx::query_scalar("SELECT state FROM gateway_craft_wallet_jobs WHERE request_id = $1")
                .bind(request.as_str())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "captured");
        server.abort();

        let slow = ids::GatewayRequestId::generate();
        let declined = ids::GatewayRequestId::generate();
        let release_slow = Arc::new(Notify::new());
        let slow_started = Arc::new(Notify::new());
        let app = Router::new()
            .route("/v2/holds", post({
                let slow_id = slow.to_string();
                let release_slow = Arc::clone(&release_slow);
                let slow_started = Arc::clone(&slow_started);
                move |Json(body): Json<serde_json::Value>| async move {
                    if body["operationId"] == slow_id {
                        slow_started.notify_one();
                        release_slow.notified().await;
                    }
                    (StatusCode::CONFLICT, Json(serde_json::json!({ "error": "wallet_spending_paused" })))
                }
            }))
            .route("/v2/holds/:id/release", post(|Path(id): Path<String>| async move {
                Json(serde_json::json!({ "operationId": id, "status": "released" }))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let wallet = Arc::new(Settings {
            console: origin.clone(),
            origin,
            key: "fixture".into(),
            http: Client::builder().timeout(Duration::from_secs(8)).build().unwrap(),
        });
        let readiness = Arc::new(super::super::readiness::Readiness::new(
            super::super::process::ProcessRole::Worker, false, "postgresql",
        ));
        Arc::clone(&readiness).observe_database(pool.clone());
        copy_queued_request(&pool, &request, &slow, &user, &linked).await;
        spawn(pool.clone(), wallet, Arc::clone(&readiness));
        tokio::time::timeout(Duration::from_secs(5), slow_started.notified())
            .await.expect("the worker claimed the slow reservation");

        copy_queued_request(&pool, &request, &declined, &user, &linked).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let state: String = sqlx::query_scalar(
                    "SELECT state FROM gateway_craft_wallet_jobs WHERE request_id = $1",
                ).bind(declined.as_str()).fetch_one(&pool).await.unwrap();
                if state == "declined" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("a stalled reservation must not delay another job's decline");
        let failed: bool = sqlx::query_scalar(
            "SELECT r.failed_at IS NOT NULL AND r.dispatched_at IS NULL
                AND p.request_payload IS NULL AND p.error_code = 'craft_wallet_declined'
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = $1",
        ).bind(declined.as_str()).fetch_one(&pool).await.unwrap();
        assert!(failed, "a wallet decline must fail the request before provider dispatch");

        let shutdown = readiness.shutdown();
        shutdown.begin();
        assert!(tokio::time::timeout(Duration::from_millis(100), shutdown.wait()).await.is_err());
        release_slow.notify_one();
        tokio::time::timeout(Duration::from_secs(3), shutdown.wait())
            .await.expect("the worker drained its in-flight wallet request");
        let state: String = sqlx::query_scalar(
            "SELECT state FROM gateway_craft_wallet_jobs WHERE request_id = $1",
        ).bind(slow.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(state, "declined");
        server.abort();
    }

    async fn advance_next(pool: &db::PgPool, wallet: &Settings) -> anyhow::Result<()> {
        let job = db_queries::gateway_craft_wallet::claim(pool).await?.expect("a due wallet job");
        advance(pool, wallet, job).await
    }

    async fn copy_queued_request(
        pool: &db::PgPool,
        original: &ids::GatewayRequestId,
        request: &ids::GatewayRequestId,
        user: &ids::UserId,
        linked: &str,
    ) {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
               intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
             SELECT $2, account_id, project_id, actor_id, $3, intent_digest, model, offer_id,
               provider, quote, adapter, estimated_usd_nanos FROM gateway_requests WHERE id = $1",
        ).bind(original.as_str()).bind(request.as_str()).bind(crate::auth::service::sha256_hex(request.as_str()))
            .execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload)
             SELECT $2, binding_digest, upstream_model, $3 FROM gateway_provider_runs WHERE request_id = $1",
        ).bind(original.as_str()).bind(request.as_str()).bind(b"fixture".as_slice())
            .execute(&mut *tx).await.unwrap();
        db_queries::gateway_craft_wallet::enqueue(&mut tx, request.as_str(), user.as_str(), linked)
            .await.unwrap();
        tx.commit().await.unwrap();
    }
}
