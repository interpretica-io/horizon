pub mod github;
pub mod plain;

use std::collections::HashMap;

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

/// Check `Authorization: Bearer <token>` against `expected` in constant time.
pub fn bearer_token_ok(headers: &HeaderMap, expected: &str) -> bool {
    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    match provided {
        Some(p) => constant_time_eq(p.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Look up a dotted path (e.g. `pull_request.number`) inside a JSON value.
fn json_path<'a>(v: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// Render a scalar JSON value as an env-var string. Objects/arrays/null are skipped.
fn json_scalar(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Append configured static and body-derived env vars to `env`, in that order.
/// `body_json` is the already-parsed request body (if any); when `env_from_body`
/// is non-empty but the body isn't valid JSON, extraction is skipped with a warning.
/// Built-in `HORIZON_*` vars are expected to be pushed by the caller *after* this,
/// so they always take precedence.
pub fn apply_config_env(
    env: &mut Vec<(String, String)>,
    hook_name: &str,
    static_env: &HashMap<String, String>,
    env_from_body: &HashMap<String, String>,
    body_json: Option<&serde_json::Value>,
) {
    for (k, v) in static_env {
        env.push((k.clone(), v.clone()));
    }
    if env_from_body.is_empty() {
        return;
    }
    let Some(payload) = body_json else {
        tracing::warn!(
            hook = %hook_name,
            "env_from_body configured but request body is not valid JSON; skipping"
        );
        return;
    };
    for (var, path) in env_from_body {
        match json_path(payload, path).and_then(json_scalar) {
            Some(val) => env.push((var.clone(), val)),
            None => tracing::warn!(
                hook = %hook_name,
                var = %var,
                path = %path,
                "env_from_body: path missing or non-scalar; skipping"
            ),
        }
    }
}
