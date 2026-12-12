//! Signing in to Google Vertex AI. A Vertex provider keeps a service account
//! (its e-mail address and private key, as JSON) where other providers keep
//! an API key. The account signs a short statement, Google trades it for an
//! access token good for an hour, and requests carry that token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::RsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::{Digest, Sha256};
use rsa::signature::{SignatureEncoding, Signer};
use serde_json::{Value, json};

use crate::net;

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
type Token = (String, Instant);
type Slot = Arc<Mutex<Option<Token>>>;
static TOKENS: Mutex<Option<HashMap<[u8; 32], Slot>>> = Mutex::new(None);

/// Credentials never cross the manifest boundary. Concurrent callers for the
/// same scoped connection share one token exchange while others proceed.
pub fn token(
    namespace: &str,
    provider: &str,
    account: &str,
    base_url: &str,
) -> Result<String, String> {
    myuri_core::plugins::google_endpoint(base_url)?;
    let mut digest = Sha256::new();
    for field in [
        namespace,
        provider,
        base_url,
        TOKEN_URL,
        "https://www.googleapis.com/auth/cloud-platform",
        account,
    ] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    let key: [u8; 32] = digest.finalize().into();
    let slot = {
        let mut map = TOKENS.lock().unwrap_or_else(|p| p.into_inner());
        let cache = map.get_or_insert_with(HashMap::new);
        cache.retain(|_, value| {
            Arc::strong_count(value) > 1
                || value.try_lock().is_ok_and(|token| {
                    token
                        .as_ref()
                        .is_some_and(|(_, expiry)| *expiry > Instant::now())
                })
        });
        cache.entry(key).or_default().clone()
    };
    let mut existing = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((token, expiry)) = &*existing
        && *expiry > Instant::now()
    {
        return Ok(token.clone());
    }
    let fresh = sign_in(account)?;
    let token = fresh.0.clone();
    *existing = Some(fresh);
    Ok(token)
}

fn sign_in(account: &str) -> Result<Token, String> {
    let account: Value = serde_json::from_str(account)
        .map_err(|_| "Vertex 渠道的密钥要填服务账号的 JSON".to_string())?;
    let (Some(email), Some(key)) = (
        account["client_email"].as_str(),
        account["private_key"].as_str(),
    ) else {
        return Err("服务账号 JSON 里缺 client_email 或 private_key".into());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_secs())
        .unwrap_or(0);
    let encode = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let statement = format!(
        "{}.{}",
        encode(json!({ "alg": "RS256", "typ": "JWT" })),
        encode(json!({
            "iss": email,
            "scope": "https://www.googleapis.com/auth/cloud-platform",
            "aud": TOKEN_URL,
            "iat": now,
            "exp": now + 3600,
        }))
    );
    let key =
        RsaPrivateKey::from_pkcs8_pem(key).map_err(|_| "服务账号的私钥读不出来".to_string())?;
    let signature = SigningKey::<Sha256>::new(key).sign(statement.as_bytes());
    let assertion = format!(
        "{statement}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    );
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"
    );
    let headers = [(
        "content-type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    )];
    let (status, body) = net::post(TOKEN_URL, &headers, form.as_bytes())?;
    let reply: Value = serde_json::from_slice(&body).unwrap_or_default();
    match reply["access_token"].as_str() {
        Some(token) if (200..300).contains(&status) && !token.is_empty() => {
            let seconds = reply["expires_in"]
                .as_u64()
                .unwrap_or(0)
                .min(3600)
                .saturating_sub(90);
            Ok((
                token.to_string(),
                Instant::now() + Duration::from_secs(seconds),
            ))
        }
        _ => {
            let reason = reply["error_description"]
                .as_str()
                .or(reply["error"].as_str())
                .unwrap_or("没有说明原因");
            Err(format!(
                "Google 不接受这个服务账号（HTTP {status}）：{reason}"
            ))
        }
    }
}

/// Replace the API key header of a Gemini request with the access token.
pub fn authorize(headers: &mut Vec<(String, String)>, token: &str) {
    headers.retain(|(name, _)| {
        !name.eq_ignore_ascii_case("x-goog-api-key") && !name.eq_ignore_ascii_case("authorization")
    });
    headers.push(("authorization".into(), format!("Bearer {token}")));
}
