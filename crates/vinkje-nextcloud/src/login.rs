//! Nextcloud's Login flow v2: the user signs in on the server's own page in
//! the browser, and the server hands back an app password for this device.

use std::time::Duration;

use serde::Deserialize;
use vinkje_backend::{BackendError, ErrorKind, Result, http};

#[derive(Deserialize)]
struct Begin {
    poll: PollInfo,
    login: String,
}

#[derive(Deserialize)]
struct PollInfo {
    token: String,
    endpoint: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Credentials {
    pub server: String,
    #[serde(rename = "loginName")]
    pub login_name: String,
    #[serde(rename = "appPassword")]
    pub app_password: String,
}

/// A sign-in that waits for the user to finish in the browser.
pub struct LoginFlow {
    http: reqwest::Client,
    poll: PollInfo,
    /// The address to open in the user's browser.
    pub url: String,
}

impl LoginFlow {
    pub async fn begin(server: &str) -> Result<Self> {
        let http = http::client();
        let url = format!("{}/index.php/login/v2", server.trim_end_matches('/'));
        let resp = http::check(http.post(&url).send().await?).await?;
        let begin: Begin = resp.json().await.map_err(|e| BackendError::other(format!("{server} does not look like a Nextcloud server: {e}")))?;
        Ok(LoginFlow { http, poll: begin.poll, url: begin.login })
    }

    /// Asks the server every two seconds until the user has signed in.
    pub async fn finish(self, timeout: Duration) -> Result<Credentials> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let resp = self.http.post(&self.poll.endpoint).form(&[("token", self.poll.token.as_str())]).send().await;
            match resp {
                Ok(r) if r.status().is_success() => return Ok(r.json().await?),
                // 404 means "not yet".
                Ok(r) if r.status().as_u16() == 404 => {}
                Ok(r) => return Err(BackendError::new(ErrorKind::Auth, format!("the server refused the sign-in: HTTP {}", r.status()))),
                Err(e) => tracing::debug!("sign-in poll failed, trying again: {e}"),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(BackendError::new(ErrorKind::Auth, "the sign-in was not completed in time"));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}
