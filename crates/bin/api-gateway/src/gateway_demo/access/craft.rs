// The private CraftAccess Worker issues a short-lived, operation-bound proof.
// No Craft Auth token, Wallet credential or user API key is accepted here.
use axum::http::HeaderMap;
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::hmac;

use super::{Access, AccountId, Authority, GatewayCaller, GatewayProjectId, Permission,
            gateway_projects, key_network};
use crate::{error::{ApiError, ApiResult}, state::AppState};

const HEADER: &str = "x-tokencraft-delegation";
const ISSUER: &str = "https://auth.craft.ing/realms/artcraft";

fn denied() -> ApiError {
    ApiError::Unauthorized("invalid Craft delegation".into())
}

pub(super) fn authenticate(headers: &HeaderMap) -> ApiResult<Option<GatewayCaller>> {
    let Some(value) = headers.get(HEADER) else { return Ok(None) };
    if headers.get_all(HEADER).iter().count() != 1 || headers.contains_key("authorization")
        || headers.contains_key("cookie") {
        return Err(denied());
    }
    let secret = std::env::var("TOKENCRAFT_PRIVATE_CRAFT_KEY").map_err(|_| denied())?;
    parse(&secret, value.to_str().map_err(|_| denied())?, chrono::Utc::now().timestamp()).map(Some)
}

fn parse(secret: &str, value: &str, now: i64) -> ApiResult<GatewayCaller> {
    if secret.len() != 64 || value.len() > 256 { return Err(denied()); }
    let (claim, tag) = value.rsplit_once('.').ok_or_else(denied)?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    hmac::verify(&key, claim.as_bytes(), &STANDARD.decode(tag).map_err(|_| denied())?)
        .map_err(|_| denied())?;
    let fields = claim.split('.').collect::<Vec<_>>();
    let [id, project, operation, time] = fields.as_slice() else { return Err(denied()) };
    let issued = time.parse::<i64>().map_err(|_| denied())?;
    if issued < now - 90 || issued > now + 5 || id_core::encode_uuid("usr", id).is_none() {
        return Err(denied());
    }
    let permission = match *operation {
        "usage" => Permission::ReadUsage,
        "read" if !project.is_empty() => Permission::ReadRequests,
        "submit" if !project.is_empty() => Permission::SubmitRequests,
        _ => return Err(denied()),
    };
    let project = if project.is_empty() { None } else { Some(project.parse().map_err(|_| denied())?) };
    Ok(GatewayCaller::Craft { subject: format!("{ISSUER}#{id}"), project, permission })
}

pub(super) async fn resolve(
    state: &AppState,
    subject: String,
    pinned: Option<GatewayProjectId>,
    account: Option<AccountId>,
    project: Option<GatewayProjectId>,
    permission: Permission,
) -> ApiResult<Access> {
    let link = super::scope_read(&state.pool, async |conn| {
        let link = gateway_projects::personal_project(&mut *conn, Some(&subject), pinned.as_ref()).await?
            .ok_or_else(|| ApiError::Forbidden("Connect your personal TokenCraft project with Craft ID.".into()))?;
        if account.is_some_and(|a| a != link.account) || project.is_some_and(|p| p != link.project) {
            return Err(denied());
        }
        key_network::require(conn, &link.account).await?;
        Ok(link)
    }).await?;
    Ok(Access {
        account: link.account, project: link.project,
        actor_id: format!("craft-mcp:{}", link.user),
        authority: Authority::Craft { user: link.user, subject, permission },
        can_read_requests: permission == Permission::ReadRequests,
        can_restore_content: false, client_ref: None, admitting_key_id: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn operation_and_expiry_are_bound_to_the_private_transport() {
        let secret = "b".repeat(64);
        let claim = "550e8400-e29b-41d4-a716-446655440000..usage.1000";
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let signed = format!("{claim}.{}", STANDARD.encode(hmac::sign(&key, claim.as_bytes())));
        assert!(matches!(parse(&secret, &signed, 1000), Ok(GatewayCaller::Craft { permission: Permission::ReadUsage, .. })));
        assert!(parse(&secret, &signed.replace("usage","submit"), 1000).is_err());
        assert!(parse(&secret, &signed, 1091).is_err());
        assert!(parse(&secret, &signed, 994).is_err());
    }
}
