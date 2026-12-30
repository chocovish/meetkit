//! Tokens, roles and wire messages shared by the MeetKit server and SDKs.
//!
//! The TypeScript definitions in `sdk/client/src/protocol.gen.ts` are generated from this crate:
//! run `cargo test -p meetkit-protocol` after changing a type.

pub mod auth;
pub mod messages;
pub mod recording;
pub mod room;
pub mod status;
pub mod webhook;

pub use auth::{Claims, Grants, TokenError, sign_token, verify_token};
pub use messages::*;
pub use recording::*;
pub use room::*;
pub use status::*;
pub use webhook::*;

/// Bumped when a change would break an older SDK.
pub const PROTOCOL_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
