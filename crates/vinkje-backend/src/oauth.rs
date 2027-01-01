//! OAuth 2 for a desktop app: authorization code with PKCE, received on a
//! loopback address, plus refresh-token handling.
//!
//! The browser is sent to the service, and the service sends it back to a
//! port this process listens on at `127.0.0.1`. No custom URL scheme and no
//! copy-and-paste code are involved.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::{BackendError, ErrorKind, Result};

#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub auth_url: String,
    pub token_url: String,
    pub client_id: String,
    /// Desktop clients cannot keep a secret. Google still issues one and
    /// wants it sent; Dropbox with PKCE needs none.
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
    /// Extra query parameters for the authorization request, such as
    /// `access_type=offline`.
    pub extra_auth_params: Vec<(String, String)>,
    /// A fixed port for services that need the redirect URI registered
    /// exactly. `None` takes any free port.
    pub redirect_port: Option<u16>,
    /// `127.0.0.1` or `localhost`, whichever the service has registered.
    pub redirect_host: String,
    pub redirect_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Seconds since the Unix epoch. Zero when the service gave no lifetime.
    pub expires_at: i64,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn random_token(bytes: usize) -> String {
    let raw: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// The S256 challenge for a PKCE verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
}

/// A sign-in that has been started and waits for the browser to come back.
pub struct LoopbackFlow {
    config: OAuthConfig,
    listener: TcpListener,
    verifier: String,
    state: String,
    redirect_uri: String,
    /// The address to open in the user's browser.
    pub url: String,
}

impl LoopbackFlow {
    pub async fn begin(config: OAuthConfig) -> Result<Self> {
        let port = config.redirect_port.unwrap_or(0);
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| BackendError::other(format!("cannot listen on 127.0.0.1:{port} for the sign-in: {e}")))?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://{}:{}{}", config.redirect_host, port, config.redirect_path);
        let verifier = random_token(48);
        let state = random_token(16);
        let mut url = url::Url::parse(&config.auth_url).map_err(|e| BackendError::other(format!("bad authorization URL: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &config.client_id)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("state", &state)
                .append_pair("code_challenge", &pkce_challenge(&verifier))
                .append_pair("code_challenge_method", "S256");
            if !config.scopes.is_empty() {
                q.append_pair("scope", &config.scopes.join(" "));
            }
            for (k, v) in &config.extra_auth_params {
                q.append_pair(k, v);
            }
        }
        Ok(LoopbackFlow { url: url.to_string(), config, listener, verifier, state, redirect_uri })
    }

    /// Waits for the redirect, then trades the code for tokens.
    pub async fn finish(self, http: &reqwest::Client, timeout: Duration) -> Result<TokenSet> {
        let code = tokio::time::timeout(timeout, self.wait_for_code())
            .await
            .map_err(|_| BackendError::new(ErrorKind::Auth, "the sign-in was not completed in time"))??;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code),
            ("redirect_uri", self.redirect_uri.clone()),
            ("client_id", self.config.client_id.clone()),
            ("code_verifier", self.verifier.clone()),
        ];
        if let Some(secret) = &self.config.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        request_token(http, &self.config.token_url, &form, None).await
    }

    async fn wait_for_code(&self) -> Result<String> {
        loop {
            let (mut sock, _) = self.listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let mut len = 0;
            // Read until the end of the request line; that is all we need.
            while len < buf.len() {
                let n = sock.read(&mut buf[len..]).await?;
                if n == 0 {
                    break;
                }
                len += n;
                if buf[..len].contains(&b'\n') {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buf[..len]);
            let target = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
            let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).ok();
            let outcome = match &parsed {
                Some(u) if u.path() == self.config.redirect_path => {
                    let get = |k: &str| u.query_pairs().find(|(q, _)| q == k).map(|(_, v)| v.into_owned());
                    if let Some(err) = get("error") {
                        Some(Err(BackendError::new(ErrorKind::Auth, format!("the service refused the sign-in: {err}"))))
                    } else if get("state").as_deref() != Some(self.state.as_str()) {
                        Some(Err(BackendError::new(ErrorKind::Auth, "the sign-in answer did not match this request")))
                    } else {
                        get("code").map(Ok)
                    }
                }
                _ => None,
            };
            let (status, text) = match &outcome {
                Some(Ok(_)) => ("200 OK", "Vinkje is signed in. You can close this tab."),
                Some(Err(_)) => ("400 Bad Request", "The sign-in did not work. Go back to Vinkje and try again."),
                None => ("404 Not Found", "Nothing here."),
            };
            let body = format!(
                "<!doctype html><meta charset=utf-8><title>Vinkje</title>\
                 <body style=\"font:16px system-ui;margin:4em auto;max-width:30em\"><h1>Vinkje</h1><p>{text}</p>"
            );
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
            if let Some(result) = outcome {
                return result;
            }
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

async fn request_token(http: &reqwest::Client, token_url: &str, form: &[(&str, String)], keep_refresh: Option<&str>) -> Result<TokenSet> {
    let resp = http.post(token_url).form(form).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        // A refused grant means the user has to sign in again. Anything else
        // from the token endpoint may pass.
        let kind = if status.is_client_error() { ErrorKind::Auth } else { ErrorKind::Transient };
        let snippet: String = body.chars().take(300).collect();
        return Err(BackendError::new(kind, format!("token request failed with HTTP {status}: {snippet}")));
    }
    let t: TokenResponse = resp.json().await?;
    Ok(TokenSet {
        access_token: t.access_token,
        refresh_token: t.refresh_token.or_else(|| keep_refresh.map(str::to_string)),
        expires_at: t.expires_in.map(|s| now() + s).unwrap_or(0),
    })
}

pub async fn refresh(http: &reqwest::Client, config: &OAuthConfig, refresh_token: &str) -> Result<TokenSet> {
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
        ("client_id", config.client_id.clone()),
    ];
    if let Some(secret) = &config.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    request_token(http, &config.token_url, &form, Some(refresh_token)).await
}

/// Called whenever the tokens change, so they can be stored.
pub type TokenSaver = Arc<dyn Fn(&TokenSet) + Send + Sync>;

/// Hands out a valid access token, refreshing it when it is about to expire.
pub struct TokenSource {
    http: reqwest::Client,
    config: OAuthConfig,
    tokens: Mutex<TokenSet>,
    on_change: Option<TokenSaver>,
}

impl TokenSource {
    pub fn new(http: reqwest::Client, config: OAuthConfig, tokens: TokenSet, on_change: Option<TokenSaver>) -> Self {
        TokenSource { http, config, tokens: Mutex::new(tokens), on_change }
    }

    pub async fn access_token(&self) -> Result<String> {
        let mut t = self.tokens.lock().await;
        let stale = t.access_token.is_empty() || (t.expires_at != 0 && t.expires_at - now() < 60);
        if stale {
            self.refresh_locked(&mut t).await?;
        }
        Ok(t.access_token.clone())
    }

    /// Forces a refresh, for when the service answers 401 to a token that
    /// looked valid.
    pub async fn invalidate(&self) -> Result<()> {
        let mut t = self.tokens.lock().await;
        self.refresh_locked(&mut t).await
    }

    async fn refresh_locked(&self, t: &mut TokenSet) -> Result<()> {
        let Some(rt) = t.refresh_token.clone() else {
            return Err(BackendError::new(ErrorKind::Auth, "the sign-in has expired and cannot be renewed"));
        };
        *t = refresh(&self.http, &self.config, &rt).await?;
        if let Some(save) = &self.on_change {
            save(t);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc_7636_appendix_b() {
        assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[tokio::test]
    async fn loopback_flow_rejects_a_wrong_state_and_accepts_the_right_one() {
        let config = OAuthConfig {
            auth_url: "https://example.com/auth".into(),
            token_url: "http://127.0.0.1:9/never".into(),
            client_id: "abc".into(),
            client_secret: None,
            scopes: vec!["a".into(), "b".into()],
            extra_auth_params: vec![("access_type".into(), "offline".into())],
            redirect_port: None,
            redirect_host: "127.0.0.1".into(),
            redirect_path: "/callback".into(),
        };
        let flow = LoopbackFlow::begin(config).await.unwrap();
        let url = url::Url::parse(&flow.url).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["scope"], "a b");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["code_challenge_method"], "S256");
        let redirect = q["redirect_uri"].clone();
        let state = q["state"].clone();

        let waiter = tokio::spawn(async move { flow.wait_for_code().await });
        let http = reqwest::Client::new();
        // A stray request is answered and ignored.
        assert_eq!(http.get(redirect.replace("/callback", "/favicon.ico")).send().await.unwrap().status(), 404);
        let ok = http.get(format!("{redirect}?code=c0de&state={state}")).send().await.unwrap();
        assert_eq!(ok.status(), 200);
        assert_eq!(waiter.await.unwrap().unwrap(), "c0de");

        let flow = LoopbackFlow::begin(OAuthConfig {
            auth_url: "https://example.com/auth".into(),
            token_url: String::new(),
            client_id: "abc".into(),
            client_secret: None,
            scopes: vec![],
            extra_auth_params: vec![],
            redirect_port: None,
            redirect_host: "127.0.0.1".into(),
            redirect_path: "/callback".into(),
        })
        .await
        .unwrap();
        let redirect = url::Url::parse(&flow.url).unwrap().query_pairs().find(|(k, _)| k == "redirect_uri").unwrap().1.into_owned();
        let waiter = tokio::spawn(async move { flow.wait_for_code().await });
        let bad = http.get(format!("{redirect}?code=c0de&state=forged")).send().await.unwrap();
        assert_eq!(bad.status(), 400);
        assert_eq!(waiter.await.unwrap().unwrap_err().kind, ErrorKind::Auth);
    }
}
