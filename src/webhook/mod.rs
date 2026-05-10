pub mod github;
pub mod plain;

use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub enum SigCheck {
    Ok,
    MissingHeader,
    BadHeader,
    Mismatch,
}

pub fn verify_signature(
    headers: &HeaderMap,
    header_name: &str,
    secret: &str,
    body: &[u8],
) -> SigCheck {
    let Some(raw) = headers.get(header_name) else {
        return SigCheck::MissingHeader;
    };
    let Ok(sig_str) = raw.to_str() else {
        return SigCheck::BadHeader;
    };
    let sig_hex = sig_str.strip_prefix("sha256=").unwrap_or(sig_str);
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return SigCheck::BadHeader;
    };
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(body);
    if mac.verify_slice(&sig_bytes).is_err() {
        SigCheck::Mismatch
    } else {
        SigCheck::Ok
    }
}
