//! Meta Model API OAuth flow (RFC 8628 device authorization + Muse Code API key minting).
//!
//! Meta splits identity from API access: the device authorization grant against
//! `https://auth.meta.com` returns an identity token, which is exchanged for a
//! ~24h Model API key via `https://api.meta.ai/muse-code/key`. The identity
//! token is stored as `refresh` and the minted API key as `access`.
use reqwest::{Client, Url};
use serde::Deserialize;
use std::time::Duration;

const CLIENT_ID: &str = "1031625952748946";
const DEFAULT_AUTH_HOST: &str = "https://auth.meta.com";
const DEFAULT_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
const API_KEY_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct Credential {
    pub access: String,
    pub refresh: String,
    pub expires: u64,
}

#[derive(Debug, Clone)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
    auth_host: String,
    mint_url: String,
}

#[derive(Deserialize)]
struct RawDeviceAuthorization {
    device_code: Option<String>,
    user_code: Option<String>,
    verification_uri: Option<String>,
    verification_uri_complete: Option<String>,
    interval: Option<f64>,
    expires_in: Option<f64>,
}

fn auth_host() -> Result<String, String> {
    let value = std::env::var("META_OAUTH_HOST").unwrap_or_else(|_| DEFAULT_AUTH_HOST.into());
    let validated = trusted_url(&value).ok_or_else(|| "untrusted Meta OAuth URL".to_string())?;
    Ok(validated.trim_end_matches('/').to_string())
}

fn mint_url() -> Result<String, String> {
    let value = std::env::var("META_API_KEY_MINT_URL").unwrap_or_else(|_| DEFAULT_MINT_URL.into());
    trusted_url(&value).ok_or_else(|| "untrusted Meta API key mint URL".to_string())
}

fn trusted_url(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(url.to_string())
}

fn client() -> Client {
    pi_provider::ensure_default_tls_provider();
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("TLS HTTP client")
}

fn positive_seconds(value: Option<f64>) -> Option<u64> {
    value
        .filter(|number| number.is_finite() && *number > 0.0)
        .map(|number| (number.ceil() as u64).max(1))
}

fn error_detail(json: Option<&serde_json::Value>) -> String {
    let Some(object) = json.and_then(serde_json::Value::as_object) else {
        return String::new();
    };
    for key in ["error_description", "detail", "message", "error"] {
        if let Some(text) = object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return format!(": {text}");
        }
    }
    String::new()
}

pub async fn start() -> Result<DeviceAuthorization, String> {
    let auth_host = auth_host()?;
    let mint_url = mint_url()?;
    start_at(&auth_host, &mint_url).await
}

async fn start_at(auth_host: &str, mint_url: &str) -> Result<DeviceAuthorization, String> {
    let response = client()
        .post(format!("{auth_host}/oidc/device/authorization/"))
        .header("accept", "application/json")
        .form(&[("client_id", CLIENT_ID)])
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let json: Option<serde_json::Value> = response.json().await.ok();
    if !status.is_success() {
        return Err(format!(
            "Meta device authorization failed with status {}{}",
            status.as_u16(),
            error_detail(json.as_ref())
        ));
    }
    let raw: RawDeviceAuthorization = json
        .clone()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(|| "Invalid Meta device authorization response".to_string())?;
    let device_code = raw.device_code.filter(|value| !value.is_empty());
    let user_code = raw.user_code.filter(|value| !value.is_empty());
    let verification_uri = raw
        .verification_uri_complete
        .as_deref()
        .and_then(trusted_url)
        .or_else(|| raw.verification_uri.as_deref().and_then(trusted_url));
    let (Some(device_code), Some(user_code), Some(verification_uri)) =
        (device_code, user_code, verification_uri)
    else {
        return Err("Invalid Meta device authorization response".to_string());
    };
    Ok(DeviceAuthorization {
        device_code,
        user_code,
        verification_uri,
        interval: positive_seconds(raw.interval).unwrap_or(5),
        expires_in: positive_seconds(raw.expires_in).unwrap_or(900),
        auth_host: auth_host.to_owned(),
        mint_url: mint_url.to_owned(),
    })
}

pub async fn poll(device: &DeviceAuthorization) -> Result<Credential, String> {
    let identity_token = poll_identity_token(device).await?;
    mint_api_key_at(&device.mint_url, &identity_token).await
}

async fn poll_identity_token(device: &DeviceAuthorization) -> Result<String, String> {
    let mut interval = device.interval.max(1);
    tokio::time::timeout(Duration::from_secs(device.expires_in.max(1)), async {
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            let response = client()
                .post(format!("{}/oidc/device/token/", device.auth_host))
                .header("accept", "application/json")
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", device.device_code.as_str()),
                    ("client_id", CLIENT_ID),
                ])
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            let json: Option<serde_json::Value> = response.json().await.ok();
            if status.is_success()
                && let Some(token) = json
                    .as_ref()
                    .and_then(|value| value.get("access_token"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|token| !token.is_empty())
            {
                return Ok(token.to_owned());
            }
            match json
                .as_ref()
                .and_then(|value| value.get("error"))
                .and_then(serde_json::Value::as_str)
            {
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    let next = json
                        .as_ref()
                        .and_then(|value| value.get("interval"))
                        .and_then(serde_json::Value::as_f64)
                        .and_then(|number| positive_seconds(Some(number)));
                    interval = next.unwrap_or(interval + 5).max(interval + 5);
                }
                Some("access_denied") => return Err("Meta login was denied.".into()),
                Some("expired_token") => {
                    return Err("Meta device authorization expired. Please restart login.".into());
                }
                _ => {
                    return Err(format!(
                        "Meta device token request failed with status {}{}",
                        status.as_u16(),
                        error_detail(json.as_ref())
                    ));
                }
            }
        }
    })
    .await
    .map_err(|_| "Meta device authorization expired. Please restart login.".to_owned())?
}

pub async fn refresh(identity_token: &str) -> Result<Credential, String> {
    let mint_url = mint_url()?;
    mint_api_key_at(&mint_url, identity_token).await
}

async fn mint_api_key_at(mint_url: &str, identity_token: &str) -> Result<Credential, String> {
    for attempt in 0..=2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
        }
        let response = client()
            .post(mint_url)
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {identity_token}"))
            .header("content-type", "application/json")
            .header("x-api-version", "1.0.0")
            .body("{}")
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(_) if attempt < 2 => continue,
            Err(error) => return Err(error.to_string()),
        };
        let status = response.status();
        if (status.as_u16() == 429 || status.is_server_error()) && attempt < 2 {
            continue;
        }
        let json: Option<serde_json::Value> = response.json().await.ok();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(format!(
                "Meta session expired (status {}). Run `pi auth login meta --oauth` to sign in again.{}",
                status.as_u16(),
                error_detail(json.as_ref())
            ));
        }
        if !status.is_success() {
            return Err(format!(
                "Meta API key mint failed with status {}{}",
                status.as_u16(),
                error_detail(json.as_ref())
            ));
        }
        let api_key = json
            .as_ref()
            .and_then(|value| value.get("api_key"))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty());
        let Some(api_key) = api_key else {
            let action_url = json
                .as_ref()
                .and_then(|value| value.get("action_url"))
                .and_then(serde_json::Value::as_str)
                .and_then(trusted_url);
            return Err(match action_url {
                Some(url) => format!("Meta did not issue an API key. Complete setup at {url}"),
                None => "Meta did not issue an API key.".to_string(),
            });
        };
        let expires = pi_utils::time::unix_timestamp_ms_u64().saturating_add(API_KEY_LIFETIME_MS);
        return Ok(Credential {
            access: api_key.to_owned(),
            refresh: identity_token.to_owned(),
            expires,
        });
    }
    Err("Meta API key mint failed".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0u8; 2048];
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(end) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|value| value.trim().parse().unwrap())
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn device_flow_polls_mints_api_key_and_handles_refresh_and_session_expiry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let mint_url = format!("{origin}/muse-code/key");
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in [
                (
                    "200 OK",
                    serde_json::json!({
                        "device_code": "meta-device",
                        "user_code": "META-1234",
                        "verification_uri": "https://auth.meta.com/device",
                        "verification_uri_complete": "https://auth.meta.com/device?user_code=META-1234",
                        "interval": 1,
                        "expires_in": 30
                    }),
                ),
                (
                    "400 Bad Request",
                    serde_json::json!({ "error": "authorization_pending" }),
                ),
                (
                    "200 OK",
                    serde_json::json!({ "access_token": "identity-token-1" }),
                ),
                ("200 OK", serde_json::json!({ "api_key": "minted-key-1" })),
                (
                    "503 Service Unavailable",
                    serde_json::json!({ "detail": "temporary outage" }),
                ),
                ("200 OK", serde_json::json!({ "api_key": "minted-key-2" })),
                (
                    "401 Unauthorized",
                    serde_json::json!({ "message": "invalid identity token" }),
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                requests.push(read_http_request(&mut socket).await);
                let body = body.to_string();
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            requests
        });

        let device = start_at(&origin, &mint_url).await.unwrap();
        assert_eq!(
            device.verification_uri,
            "https://auth.meta.com/device?user_code=META-1234"
        );
        let initial = poll(&device).await.unwrap();
        assert_eq!(initial.access, "minted-key-1");
        assert_eq!(initial.refresh, "identity-token-1");

        let refreshed = mint_api_key_at(&mint_url, &initial.refresh).await.unwrap();
        assert_eq!(refreshed.access, "minted-key-2");
        assert_eq!(refreshed.refresh, "identity-token-1");

        let expired = mint_api_key_at(&mint_url, &initial.refresh)
            .await
            .unwrap_err();
        assert!(expired.contains("Meta session expired (status 401)"));
        assert!(expired.contains("invalid identity token"));

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 7);
        assert!(requests[0].starts_with("POST /oidc/device/authorization/ "));
        assert!(requests[0].contains("client_id=1031625952748946"));
        assert!(requests[1].starts_with("POST /oidc/device/token/ "));
        assert!(requests[3].starts_with("POST /muse-code/key "));
        assert!(
            requests[3]
                .to_ascii_lowercase()
                .contains("authorization: bearer identity-token-1")
        );
        assert!(
            requests[3]
                .to_ascii_lowercase()
                .contains("x-api-version: 1.0.0")
        );
    }
}
