//! `POST /v1/auth/logout` — revoke the current session + clear the cookie (auth.md §3).

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::auth::cookie;
use crate::auth::craft_identity as craft;
use crate::auth::service;
use crate::error::ApiResult;
use crate::handlers::api_types::OkResponse;
use crate::handlers::support::set_cookie_header;
use crate::middleware::AuthContext;
use crate::state::AppState;

#[utoipa::path(
  post, path = "/v1/auth/logout",
  tag = "auth",
  security(("session_cookie" = [])),
  responses(
    (status = 200, description = "Session revoked; cookie cleared", body = OkResponse),
    (status = 401, description = "Not logged in")
  )
)]
pub async fn logout_handler(State(state): State<AppState>, auth: AuthContext, headers: HeaderMap) -> ApiResult<Response> {
  if auth.shared {
    let client = state.craft_identity.as_ref().ok_or_else(craft::unavailable)?;
    client.require_origin(&headers)?;
    let cookie::SessionCookie::Token(token) = craft::opaque_cookie(&headers, craft::SESSION_COOKIE) else {
      return Err(craft::invalid_session());
    };
    client.revoke(token).await?;
  }
  service::logout(&state.pool, &auth.session_id).await?;
  let clear = cookie::clear_cookie(&state.cookie_domain, state.cookie_secure);
  let mut resp = (StatusCode::OK, Json(OkResponse::ok())).into_response();
  set_cookie_header(&mut resp, &clear);
  if auth.shared {
    set_cookie_header(&mut resp, &craft::cookie(craft::SESSION_COOKIE, "", 0));
  }
  Ok(resp)
}
