mod artcraft;
mod craft_identity;
mod login_handler;
mod logout_handler;
mod me_handler;
mod oauth_callback_handler;
mod signup_handler;

pub use artcraft::*;
pub use craft_identity::*;
pub use login_handler::*;
pub use logout_handler::*;
pub use me_handler::*;
pub use oauth_callback_handler::*;
pub use signup_handler::*;

fn require_legacy_sign_in(state: &crate::state::AppState) -> crate::error::ApiResult<()> {
  if state.requires_craft_sign_in() {
    return Err(crate::error::ApiError::Forbidden("Continue with Craft to sign in.".into()));
  }
  Ok(())
}
