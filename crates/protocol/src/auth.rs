//! HS256 JSON Web Tokens. Your backend signs them, the server only verifies.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use ts_rs::TS;

use crate::room::{Role, TrackSource};

type HmacSha256 = Hmac<Sha256>;

/// Seconds of clock difference tolerated between the signer and this server.
const LEEWAY_SECS: u64 = 30;

/// What the holder of a token may do. Unset `can_*` fields fall back to the role's defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(optional_fields)]
pub struct Grants {
    /// Room this token is limited to. Leave unset only for server-to-server tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub room_join: bool,
    /// Create, list and delete rooms.
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub room_create: bool,
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub room_list: bool,
    /// Moderate: mute, remove, change roles, admit from the waiting room.
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub room_admin: bool,
    /// Start and stop recordings.
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub room_record: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_publish: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_publish_sources: Option<Vec<TrackSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_subscribe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_publish_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_update_metadata: Option<bool>,
    /// Join without appearing to others.
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub hidden: bool,
    #[serde(skip_serializing_if = "is_false")]
    #[ts(as = "Option<bool>")]
    pub skip_waiting_room: bool,
}

fn is_false(v: &bool) -> bool {
    !v
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(optional_fields)]
pub struct Claims {
    /// API key that signed the token.
    pub iss: String,
    /// Participant identity. Unique within a room.
    pub sub: String,
    #[ts(type = "number")]
    pub exp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub nbf: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[ts(as = "Option<BTreeMap<String, String>>")]
    pub attributes: BTreeMap<String, String>,
    pub grants: Grants,
    /// Base64 SHA-256 of the body. Only set on webhook signatures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TokenError {
    #[error("token is malformed")]
    Malformed,
    #[error("token must use HS256")]
    Algorithm,
    #[error("unknown API key")]
    UnknownKey,
    #[error("token signature is invalid")]
    Signature,
    #[error("token has expired")]
    Expired,
    #[error("token is not valid yet")]
    NotYetValid,
}

/// Sign `claims` with an API secret. `claims.iss` must be the matching API key.
pub fn sign_token(claims: &Claims, secret: &str) -> String {
    let header = B64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let body = B64.encode(serde_json::to_vec(claims).expect("claims serialise"));
    let signing_input = format!("{header}.{body}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("any key length works");
    mac.update(signing_input.as_bytes());
    let sig = B64.encode(mac.finalize().into_bytes());
    format!("{signing_input}.{sig}")
}

/// Verify a token. `secret_for` looks up the secret for an API key.
pub fn verify_token<'s>(
    token: &str,
    now_secs: u64,
    secret_for: impl Fn(&str) -> Option<&'s str>,
) -> Result<Claims, TokenError> {
    let (signing_input, sig) = token.rsplit_once('.').ok_or(TokenError::Malformed)?;
    let (header, body) = signing_input.split_once('.').ok_or(TokenError::Malformed)?;

    #[derive(Deserialize)]
    struct Header {
        alg: String,
    }
    let header = B64.decode(header).map_err(|_| TokenError::Malformed)?;
    let header: Header = serde_json::from_slice(&header).map_err(|_| TokenError::Malformed)?;
    if header.alg != "HS256" {
        return Err(TokenError::Algorithm);
    }

    let body = B64.decode(body).map_err(|_| TokenError::Malformed)?;
    let claims: Claims = serde_json::from_slice(&body).map_err(|_| TokenError::Malformed)?;
    let secret = secret_for(&claims.iss).ok_or(TokenError::UnknownKey)?;

    let sig = B64.decode(sig).map_err(|_| TokenError::Malformed)?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("any key length works");
    mac.update(signing_input.as_bytes());
    // Constant-time comparison.
    mac.verify_slice(&sig).map_err(|_| TokenError::Signature)?;

    if now_secs > claims.exp.saturating_add(LEEWAY_SECS) {
        return Err(TokenError::Expired);
    }
    if claims.nbf.is_some_and(|nbf| now_secs + LEEWAY_SECS < nbf) {
        return Err(TokenError::NotYetValid);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims() -> Claims {
        Claims {
            iss: "key".into(),
            sub: "alice".into(),
            exp: 1_000,
            grants: Grants { room: Some("r".into()), room_join: true, ..Default::default() },
            ..Default::default()
        }
    }

    fn secret(key: &str) -> Option<&'static str> {
        (key == "key").then_some("secret")
    }

    #[test]
    fn round_trip() {
        let t = sign_token(&claims(), "secret");
        assert_eq!(verify_token(&t, 900, secret).unwrap(), claims());
    }

    #[test]
    fn rejects_wrong_secret_expired_and_future_tokens() {
        let forged = sign_token(&claims(), "other");
        assert_eq!(verify_token(&forged, 900, secret), Err(TokenError::Signature));
        let t = sign_token(&claims(), "secret");
        assert_eq!(verify_token(&t, 1_031, secret), Err(TokenError::Expired));
        let future = sign_token(&Claims { nbf: Some(500), ..claims() }, "secret");
        assert_eq!(verify_token(&future, 400, secret), Err(TokenError::NotYetValid));
        let unknown = sign_token(&Claims { iss: "x".into(), ..claims() }, "secret");
        assert_eq!(verify_token(&unknown, 900, secret), Err(TokenError::UnknownKey));
    }

    #[test]
    fn rejects_unsigned_and_tampered_tokens() {
        let t = sign_token(&claims(), "secret");
        let parts: Vec<_> = t.split('.').collect();
        let none = B64.encode(br#"{"alg":"none"}"#);
        assert_eq!(
            verify_token(&format!("{none}.{}.", parts[1]), 900, secret),
            Err(TokenError::Algorithm)
        );
        let mut admin = claims();
        admin.grants.room_admin = true;
        let body = B64.encode(serde_json::to_vec(&admin).unwrap());
        assert_eq!(
            verify_token(&format!("{}.{body}.{}", parts[0], parts[2]), 900, secret),
            Err(TokenError::Signature)
        );
        for junk in ["", ".", "..", "a.b", "a.b.c"] {
            assert_eq!(verify_token(junk, 900, secret), Err(TokenError::Malformed));
        }
    }
}
