//! Google SSO via Google Identity Services (accounts.md §3B).
//!
//! The frontend renders the official GIS button (`accounts.google.com/gsi/client`, the
//! current FedCM-based library) and receives a **credential**: an ID token (JWT). We verify
//! it here per Google's checklist (developers.google.com/identity/gsi/web/guides/verify-google-id-token):
//!
//!   - RS256 signature against Google's JWKS (`https://www.googleapis.com/oauth2/v3/certs`),
//!     cached per the endpoint's `Cache-Control: max-age` and refetched on unknown `kid`
//!     (Google rotates these keys);
//!   - `aud` equals OUR client id (a public identifier, not a secret — this flow needs no
//!     client secret at all);
//!   - `iss` is `accounts.google.com` or `https://accounts.google.com`;
//!   - `exp` in the future.
//!
//! Identity is anchored on the token's `sub` (stable, per Google's guidance) — never the
//! email, which users can change. The caller additionally requires `email_verified`.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use reqwest::Url;
use serde::{de::DeserializeOwned, Deserialize};
use tokio::sync::RwLock;

const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];
/// Fallback cache lifetime when the JWKS response carries no usable `max-age`.
const DEFAULT_JWKS_TTL: Duration = Duration::from_secs(3600);

/// The verified identity the rest of the auth flow consumes.
#[derive(Debug, Clone)]
pub struct GoogleIdentity {
  /// Google's stable subject id — the identity anchor (`user_sso_connections.provider_user_id`).
  pub sub: String,
  pub email: String,
  pub email_verified: bool,
  pub display_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Jwk {
  kid: String,
  n: String,
  e: String,
}

#[derive(Debug, Deserialize)]
struct JwkSet {
  keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct Claims {
  sub: String,
  email: Option<String>,
  #[serde(default)]
  email_verified: bool,
  name: Option<String>,
}

enum KeySource {
  /// Production: fetch + cache Google's rotating keys.
  Remote { http: reqwest::Client, url: String, cache: RwLock<Option<CachedKeys>> },
  /// Tests: a fixed key set — no network, no secrets.
  Static(Vec<Jwk>),
}

struct CachedKeys {
  fetched_at: Instant,
  ttl: Duration,
  keys: Vec<Jwk>,
}

const GOOGLE_TOKENINFO_URL: &str = "https://oauth2.googleapis.com/tokeninfo";
const GOOGLE_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

/// Verifies GIS credentials (ID tokens) AND token-client access tokens for one OAuth client id.
pub struct GoogleAuth {
  client_id: String,
  source: KeySource,
  http: reqwest::Client,
  tokeninfo_url: String,
  userinfo_url: String,
}

impl GoogleAuth {
  /// Production verifier against Google's live endpoints.
  pub fn new(client_id: String) -> Self {
    Self {
      client_id,
      source: KeySource::Remote {
        http: reqwest::Client::new(),
        url: GOOGLE_JWKS_URL.to_string(),
        cache: RwLock::new(None),
      },
      http: reqwest::Client::new(),
      tokeninfo_url: GOOGLE_TOKENINFO_URL.to_string(),
      userinfo_url: GOOGLE_USERINFO_URL.to_string(),
    }
  }

  /// Test verifier with an injected JWKS document (`{"keys":[…]}`). Panics on malformed
  /// input — it's a fixture.
  pub fn with_static_jwks(client_id: String, jwks_json: &str) -> Self {
    let set: JwkSet = serde_json::from_str(jwks_json).expect("valid JWKS fixture");
    Self {
      client_id,
      source: KeySource::Static(set.keys),
      http: reqwest::Client::new(),
      tokeninfo_url: GOOGLE_TOKENINFO_URL.to_string(),
      userinfo_url: GOOGLE_USERINFO_URL.to_string(),
    }
  }

  /// Point tokeninfo/userinfo at a mock server (tests).
  pub fn with_token_endpoints(mut self, tokeninfo_url: String, userinfo_url: String) -> Self {
    self.tokeninfo_url = tokeninfo_url;
    self.userinfo_url = userinfo_url;
    self
  }

  /// Verify a GIS credential and extract the identity. Errors are deliberately generic
  /// strings — callers map them to a 401 without leaking verifier internals.
  pub async fn verify(&self, credential: &str) -> Result<GoogleIdentity, String> {
    let claims: Claims = self.decode_credential(credential, Validation::new(Algorithm::RS256)).await?;
    let email = claims.email.ok_or("credential carries no email")?;
    Ok(GoogleIdentity {
      sub: claims.sub,
      email,
      email_verified: claims.email_verified,
      display_name: claims.name,
    })
  }

  async fn decode_credential<T: DeserializeOwned>(&self, credential: &str, mut validation: Validation) -> Result<T, String> {
    let header = decode_header(credential).map_err(|e| format!("malformed credential: {e}"))?;
    if header.alg != Algorithm::RS256 {
      return Err(format!("unexpected algorithm: {:?}", header.alg));
    }
    let kid = header.kid.ok_or("credential has no key id")?;
    let key = self.key_for(&kid).await?;
    let decoding_key =
      DecodingKey::from_rsa_components(&key.n, &key.e).map_err(|e| format!("bad JWK components: {e}"))?;

    validation.set_audience(&[&self.client_id]);
    validation.set_issuer(&GOOGLE_ISSUERS);
    decode::<T>(credential, &decoding_key, &validation)
      .map(|data| data.claims)
      .map_err(|e| format!("credential rejected: {e}"))
  }

  /// Verify a token-client ACCESS token (the custom-button "connect" flow): `tokeninfo`
  /// proves the token was issued to OUR client id (blocking token substitution — an access
  /// token minted for some other app must never authenticate here) and is unexpired; then
  /// `userinfo` supplies the identity. No client secret involved.
  pub async fn verify_access_token(&self, access_token: &str) -> Result<GoogleIdentity, String> {
    #[derive(Deserialize)]
    struct TokenInfo {
      aud: Option<String>,
      expires_in: Option<serde_json::Value>, // Google returns a string; tolerate numbers
    }
    let resp = self
      .http
      .get(&self.tokeninfo_url)
      .query(&[("access_token", access_token)])
      .send()
      .await
      .map_err(|e| format!("tokeninfo failed: {e}"))?;
    if !resp.status().is_success() {
      return Err(format!("tokeninfo rejected the token: status {}", resp.status()));
    }
    let info: TokenInfo = resp.json().await.map_err(|e| format!("tokeninfo unreadable: {e}"))?;
    if info.aud.as_deref() != Some(self.client_id.as_str()) {
      return Err("access token was issued for a different client".into());
    }
    let expires_in = info
      .expires_in
      .and_then(|v| v.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| v.as_i64()))
      .unwrap_or(0);
    if expires_in <= 0 {
      return Err("access token is expired".into());
    }

    #[derive(Deserialize)]
    struct UserInfo {
      sub: String,
      email: Option<String>,
      #[serde(default)]
      email_verified: bool,
      name: Option<String>,
    }
    let user: UserInfo = self
      .http
      .get(&self.userinfo_url)
      .bearer_auth(access_token)
      .send()
      .await
      .map_err(|e| format!("userinfo failed: {e}"))?
      .json()
      .await
      .map_err(|e| format!("userinfo unreadable: {e}"))?;
    let email = user.email.ok_or("userinfo carries no email")?;
    Ok(GoogleIdentity { sub: user.sub, email, email_verified: user.email_verified, display_name: user.name })
  }

  async fn key_for(&self, kid: &str) -> Result<Jwk, String> {
    match &self.source {
      KeySource::Static(keys) => {
        keys.iter().find(|k| k.kid == kid).cloned().ok_or_else(|| format!("unknown key id: {kid}"))
      }
      KeySource::Remote { http, url, cache } => {
        // Fresh cache hit?
        if let Some(cached) = cache.read().await.as_ref() {
          if cached.fetched_at.elapsed() < cached.ttl {
            if let Some(k) = cached.keys.iter().find(|k| k.kid == kid) {
              return Ok(k.clone());
            }
            // Known-fresh set without this kid usually means rotation — fall through to refetch.
          }
        }
        let resp = http.get(url).timeout(Duration::from_secs(5)).send().await
          .and_then(reqwest::Response::error_for_status).map_err(|e| format!("JWKS fetch failed: {e}"))?;
        let ttl = parse_max_age(resp.headers()).unwrap_or(DEFAULT_JWKS_TTL);
        let set: JwkSet = resp.json().await.map_err(|e| format!("JWKS parse failed: {e}"))?;
        let found = set.keys.iter().find(|k| k.kid == kid).cloned();
        *cache.write().await = Some(CachedKeys { fetched_at: Instant::now(), ttl, keys: set.keys });
        found.ok_or_else(|| format!("unknown key id: {kid}"))
      }
    }
  }
}

const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_CODE_URL: &str = "https://oauth2.googleapis.com/token";
const PROOF_LIFETIME: i64 = 300;
const PROOF_CLOCK_SKEW: i64 = 5;

pub struct GoogleProofAuth {
  verifier: GoogleAuth,
  client_secret: String,
  token_url: String,
  http: reqwest::Client,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoogleProofError {
  Invalid,
  RecentSigninRequired,
}

impl GoogleProofAuth {
  pub(crate) fn new(client_id: String, client_secret: String) -> anyhow::Result<Self> {
    Self::with_token_endpoint(GoogleAuth::new(client_id), client_secret, GOOGLE_CODE_URL.into())
  }

  /// Keep the production verifier and exchange policies when a test substitutes an endpoint.
  pub fn with_token_endpoint(verifier: GoogleAuth, client_secret: String, token_url: String) -> anyhow::Result<Self> {
    let client = verifier.client_id.strip_suffix(".apps.googleusercontent.com").unwrap_or_default();
    anyhow::ensure!(!client.is_empty() && client.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
      && !client_secret.trim().is_empty(), "invalid TokenCraft legacy Google OAuth credentials");
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
      .timeout(Duration::from_secs(5)).build()?;
    Ok(Self { verifier, client_secret, token_url, http })
  }

  pub(crate) fn proof_url(&self, callback: &str, state: &str, challenge: &str, nonce: &str) -> Url {
    let mut url = Url::parse(GOOGLE_AUTH_URL).expect("static Google authorization URL");
    url.query_pairs_mut().extend_pairs([
      ("client_id", self.verifier.client_id.as_str()), ("redirect_uri", callback), ("response_type", "code"),
      ("scope", "openid"), ("prompt", "select_account"), ("claims", r#"{"id_token":{"auth_time":{"essential":true}}}"#),
      ("state", state), ("nonce", nonce), ("code_challenge", challenge), ("code_challenge_method", "S256"),
    ]);
    url
  }

  pub(crate) async fn prove_subject(
    &self,
    code: &str,
    verifier: &str,
    callback: &str,
    nonce: &str,
  ) -> Result<(String, DateTime<Utc>), GoogleProofError> {
    use GoogleProofError::{Invalid, RecentSigninRequired};
    #[derive(Deserialize)]
    struct ExchangedToken { id_token: String }
    #[derive(Deserialize)]
    struct ProofClaims {
      sub: String,
      aud: String,
      iss: String,
      azp: Option<String>,
      nonce: String,
      iat: i64,
      auth_time: Option<i64>,
    }

    let response = self.http.post(&self.token_url).form(&[
      ("client_id", self.verifier.client_id.as_str()), ("client_secret", self.client_secret.as_str()),
      ("grant_type", "authorization_code"), ("redirect_uri", callback), ("code_verifier", verifier), ("code", code),
    ]).send().await.map_err(|_| Invalid)?;
    if !response.status().is_success() { return Err(Invalid); }
    let token: ExchangedToken = response.json().await.map_err(|_| Invalid)?;
    if token.id_token.is_empty() || token.id_token.len() > 16_384 { return Err(Invalid); }

    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = PROOF_CLOCK_SKEW as u64;
    validation.validate_nbf = true;
    let claims: ProofClaims = self.verifier.decode_credential(&token.id_token, validation).await.map_err(|_| Invalid)?;
    let now = Utc::now().timestamp();
    if !GOOGLE_ISSUERS.contains(&claims.iss.as_str()) || claims.aud != self.verifier.client_id
      || claims.azp.as_ref().is_some_and(|party| party != &self.verifier.client_id)
      || claims.nonce != nonce || claims.sub.is_empty() || claims.sub.len() > 255
      || !claims.sub.bytes().all(|byte| (b'!'..=b'~').contains(&byte))
      || claims.iat <= now - PROOF_LIFETIME || claims.iat > now + PROOF_CLOCK_SKEW {
      return Err(Invalid);
    }
    let auth_time = claims.auth_time.ok_or(RecentSigninRequired)?;
    if auth_time <= now - PROOF_LIFETIME || auth_time > now + PROOF_CLOCK_SKEW || auth_time > claims.iat + PROOF_CLOCK_SKEW {
      return Err(RecentSigninRequired);
    }
    let authenticated = DateTime::from_timestamp(auth_time, 0).ok_or(Invalid)?;
    Ok((claims.sub, authenticated))
  }
}

/// `Cache-Control: …, max-age=NNN, …` → TTL (Google's guidance: honor this for re-fetch).
fn parse_max_age(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
  let value = headers.get(reqwest::header::CACHE_CONTROL)?.to_str().ok()?;
  value
    .split(',')
    .filter_map(|d| d.trim().strip_prefix("max-age="))
    .filter_map(|s| s.parse::<u64>().ok())
    .next()
    .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
  use super::*;
  use jsonwebtoken::{encode, EncodingKey, Header};
  use serde::Serialize;

  // Throwaway keypair generated for tests only — NEVER a real credential.
  const TEST_KEY_PEM: &str = include_str!("../../tests/fixtures/google_test_key.pem");
  const TEST_JWKS: &str = include_str!("../../tests/fixtures/google_test_jwks.json");
  const CLIENT_ID: &str = "test-client-id.apps.googleusercontent.com";

  #[derive(Serialize)]
  struct TestClaims<'a> {
    iss: &'a str,
    aud: &'a str,
    sub: &'a str,
    email: &'a str,
    email_verified: bool,
    name: &'a str,
    exp: i64,
    iat: i64,
  }

  fn sign(claims: &TestClaims<'_>, kid: &str) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    let key = EncodingKey::from_rsa_pem(TEST_KEY_PEM.as_bytes()).unwrap();
    encode(&header, claims, &key).unwrap()
  }

  fn claims<'a>() -> TestClaims<'a> {
    let now = chrono::Utc::now().timestamp();
    TestClaims {
      iss: "https://accounts.google.com",
      aud: CLIENT_ID,
      sub: "108812345678901234567",
      email: "ada@example.com",
      email_verified: true,
      name: "Ada Rivera",
      exp: now + 300,
      iat: now,
    }
  }

  fn verifier() -> GoogleAuth {
    GoogleAuth::with_static_jwks(CLIENT_ID.to_string(), TEST_JWKS)
  }

  #[tokio::test]
  async fn valid_credential_verifies() {
    let token = sign(&claims(), "foundation-test-key");
    let id = verifier().verify(&token).await.unwrap();
    assert_eq!(id.sub, "108812345678901234567");
    assert_eq!(id.email, "ada@example.com");
    assert!(id.email_verified);
    assert_eq!(id.display_name.as_deref(), Some("Ada Rivera"));
  }

  #[tokio::test]
  async fn bare_issuer_form_is_accepted() {
    let mut c = claims();
    c.iss = "accounts.google.com";
    let id = verifier().verify(&sign(&c, "foundation-test-key")).await.unwrap();
    assert_eq!(id.email, "ada@example.com");
  }

  #[tokio::test]
  async fn wrong_audience_is_rejected() {
    let mut c = claims();
    c.aud = "someone-elses-client-id.apps.googleusercontent.com";
    assert!(verifier().verify(&sign(&c, "foundation-test-key")).await.is_err());
  }

  #[tokio::test]
  async fn wrong_issuer_is_rejected() {
    let mut c = claims();
    c.iss = "https://evil.example.com";
    assert!(verifier().verify(&sign(&c, "foundation-test-key")).await.is_err());
  }

  #[tokio::test]
  async fn expired_credential_is_rejected() {
    let mut c = claims();
    c.exp = chrono::Utc::now().timestamp() - 600;
    assert!(verifier().verify(&sign(&c, "foundation-test-key")).await.is_err());
  }

  #[tokio::test]
  async fn unknown_key_id_is_rejected() {
    let token = sign(&claims(), "some-rotated-away-kid");
    assert!(verifier().verify(&token).await.is_err());
  }

  #[tokio::test]
  async fn garbage_and_alg_confusion_are_rejected() {
    assert!(verifier().verify("not-a-jwt").await.is_err());
    // HS256 token signed with the client id as the hmac key — must not pass RS256 validation.
    let hs = encode(
      &Header::new(Algorithm::HS256),
      &claims(),
      &EncodingKey::from_secret(CLIENT_ID.as_bytes()),
    )
    .unwrap();
    assert!(verifier().verify(&hs).await.is_err());
  }

  /// A local stand-in for Google's tokeninfo + userinfo endpoints.
  async fn mock_token_endpoints(aud: &'static str, expires_in: &'static str) -> String {
    use axum::extract::Query;
    use axum::routing::get;
    use axum::{Json as AxJson, Router};
    use std::collections::HashMap;

    let tokeninfo = get(move |Query(q): Query<HashMap<String, String>>| async move {
      if q.get("access_token").map(String::as_str) != Some("ya29.valid") {
        return (axum::http::StatusCode::BAD_REQUEST, AxJson(serde_json::json!({ "error": "invalid_token" })));
      }
      (
        axum::http::StatusCode::OK,
        AxJson(serde_json::json!({ "aud": aud, "expires_in": expires_in, "scope": "openid email profile" })),
      )
    });
    let userinfo = get(|| async {
      axum::Json(serde_json::json!({
        "sub": "108898765432101234567",
        "email": "ada@example.com",
        "email_verified": true,
        "name": "Ada Rivera"
      }))
    });
    let app = Router::new().route("/tokeninfo", tokeninfo).route("/userinfo", userinfo);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
  }

  fn token_verifier(base: &str) -> GoogleAuth {
    GoogleAuth::with_static_jwks(CLIENT_ID.to_string(), TEST_JWKS)
      .with_token_endpoints(format!("{base}/tokeninfo"), format!("{base}/userinfo"))
  }

  #[tokio::test]
  async fn access_token_for_our_client_verifies() {
    let base = mock_token_endpoints(CLIENT_ID, "3599").await;
    let id = token_verifier(&base).verify_access_token("ya29.valid").await.unwrap();
    assert_eq!(id.sub, "108898765432101234567");
    assert_eq!(id.email, "ada@example.com");
    assert!(id.email_verified);
  }

  #[tokio::test]
  async fn access_token_for_another_client_is_rejected() {
    // Token substitution: a perfectly valid Google token minted for someone ELSE'S app.
    let base = mock_token_endpoints("other-app.apps.googleusercontent.com", "3599").await;
    let err = token_verifier(&base).verify_access_token("ya29.valid").await.unwrap_err();
    assert!(err.contains("different client"), "{err}");
  }

  #[tokio::test]
  async fn expired_or_unknown_access_tokens_are_rejected() {
    let base = mock_token_endpoints(CLIENT_ID, "0").await;
    let err = token_verifier(&base).verify_access_token("ya29.valid").await.unwrap_err();
    assert!(err.contains("expired"), "{err}");
    let err = token_verifier(&base).verify_access_token("ya29.garbage").await.unwrap_err();
    assert!(err.contains("rejected"), "{err}");
  }

  #[test]
  fn max_age_parses() {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(reqwest::header::CACHE_CONTROL, "public, max-age=22062, must-revalidate".parse().unwrap());
    assert_eq!(parse_max_age(&h), Some(Duration::from_secs(22062)));
    h.insert(reqwest::header::CACHE_CONTROL, "no-store".parse().unwrap());
    assert_eq!(parse_max_age(&h), None);
  }
}
