use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;

#[derive(Serialize)]
struct Claims {
    iat: i64,
    exp: i64,
    iss: i64,
}

pub fn sign(app_id: i64, private_key_pem: &[u8]) -> anyhow::Result<String> {
    let now = chrono::Utc::now().timestamp();
    let claims = Claims {
        iat: now - 60,
        exp: now + 9 * 60,
        iss: app_id,
    };
    let key = EncodingKey::from_rsa_pem(private_key_pem)
        .map_err(|e| anyhow::anyhow!("invalid RSA private key: {e}"))?;
    let token = encode(&Header::new(Algorithm::RS256), &claims, &key)?;
    Ok(token)
}
