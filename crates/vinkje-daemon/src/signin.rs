//! Signing in to a service, and building the connection afterwards.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vinkje_backend::Backend;
use vinkje_backend::http::Limits;
use vinkje_backend::oauth::{LoopbackFlow, OAuthConfig, TokenSaver, TokenSet, TokenSource};
use vinkje_nextcloud::login::LoginFlow;

use crate::config::{AccountConfig, Apps, Kind};

/// Where the services live. Tests point these at the mock servers.
#[derive(Clone, Debug, Default)]
pub struct Endpoints {
    pub dropbox: vinkje_dropbox::Endpoints,
    pub google: vinkje_gdrive::Endpoints,
}

impl Endpoints {
    /// The real services, unless `VINKJE_DEV_SERVER` names a mock server
    /// as started by `vinkje-testkit`.
    pub fn from_env() -> Self {
        match std::env::var("VINKJE_DEV_SERVER") {
            Ok(base) if !base.is_empty() => Self::mock(base.trim_end_matches('/')),
            _ => Self::default(),
        }
    }

    pub fn mock(base: &str) -> Self {
        Endpoints {
            dropbox: vinkje_dropbox::Endpoints {
                api: format!("{base}/dbx/api"),
                content: format!("{base}/dbx/content"),
                notify: format!("{base}/dbx/notify"),
                authorize: format!("{base}/authorize"),
                token: format!("{base}/token"),
            },
            google: vinkje_gdrive::Endpoints { api: format!("{base}/gd/api"), upload: format!("{base}/gd/upload"), authorize: format!("{base}/authorize"), token: format!("{base}/token") },
        }
    }
}

/// What is kept in the secret store for one account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    Nextcloud { app_password: String },
    Oauth { tokens: TokenSet },
}

/// The sign-in settings for Google or Dropbox, or a sentence that says
/// what is missing.
pub fn oauth_config(kind: Kind, apps: &Apps, endpoints: &Endpoints) -> Result<OAuthConfig, String> {
    let apps = apps.resolved();
    let opt = |s: &str| if s.is_empty() { None } else { Some(s.to_string()) };
    match kind {
        Kind::Google => {
            if apps.google_client_id.is_empty() {
                return Err("No Google app registration is set. Put the client id and secret of your Google OAuth client in the settings (google_client_id, google_client_secret).".into());
            }
            Ok(vinkje_gdrive::oauth_config(&apps.google_client_id, opt(&apps.google_client_secret).as_deref(), &endpoints.google))
        }
        Kind::Dropbox => {
            if apps.dropbox_app_key.is_empty() {
                return Err("No Dropbox app registration is set. Put the app key of your Dropbox app in the settings (dropbox_app_key).".into());
            }
            Ok(vinkje_dropbox::oauth_config(&apps.dropbox_app_key, opt(&apps.dropbox_app_secret).as_deref(), &endpoints.dropbox))
        }
        Kind::Nextcloud => Err("Nextcloud does not sign in this way".into()),
    }
}

/// A sign-in that waits for the user to finish in the browser.
pub enum Pending {
    Nextcloud(LoginFlow),
    Oauth(LoopbackFlow),
}

/// What a finished sign-in yields.
pub struct SignedIn {
    pub credential: Credential,
    /// Nextcloud: the server address and login name as the server gave them.
    pub server: String,
    pub login: String,
}

impl Pending {
    /// Starts a sign-in. Returns the page the user has to open.
    pub async fn begin(kind: Kind, server: &str, apps: &Apps, endpoints: &Endpoints) -> Result<(String, Pending), String> {
        match kind {
            Kind::Nextcloud => {
                if server.is_empty() {
                    return Err("Give the address of the Nextcloud server".into());
                }
                let flow = LoginFlow::begin(server).await.map_err(|e| e.to_string())?;
                Ok((flow.url.clone(), Pending::Nextcloud(flow)))
            }
            _ => {
                let flow = LoopbackFlow::begin(oauth_config(kind, apps, endpoints)?).await.map_err(|e| e.to_string())?;
                Ok((flow.url.clone(), Pending::Oauth(flow)))
            }
        }
    }

    pub async fn finish(self, timeout: Duration) -> Result<SignedIn, String> {
        match self {
            Pending::Nextcloud(flow) => {
                let c = flow.finish(timeout).await.map_err(|e| e.to_string())?;
                Ok(SignedIn { credential: Credential::Nextcloud { app_password: c.app_password }, server: c.server, login: c.login_name })
            }
            Pending::Oauth(flow) => {
                let tokens = flow.finish(&vinkje_backend::http::client(), timeout).await.map_err(|e| e.to_string())?;
                if tokens.refresh_token.is_none() {
                    return Err("The service gave no long-lived sign-in. Remove Vinkje's access in the service's account settings and sign in again.".into());
                }
                Ok(SignedIn { credential: Credential::Oauth { tokens }, server: String::new(), login: String::new() })
            }
        }
    }
}

/// Builds the connection for an account.
pub fn build_backend(cfg: &AccountConfig, credential: &Credential, apps: &Apps, endpoints: &Endpoints, limits: &Limits, saver: TokenSaver) -> Result<Arc<dyn Backend>, String> {
    match (cfg.kind, credential) {
        (Kind::Nextcloud, Credential::Nextcloud { app_password }) => {
            let config = vinkje_nextcloud::NextcloudConfig { server: cfg.server.clone(), user: cfg.login.clone(), app_password: app_password.clone(), remote_root: cfg.remote_root.clone() };
            Ok(Arc::new(vinkje_nextcloud::Nextcloud::new(config, limits.clone())))
        }
        (Kind::Dropbox, Credential::Oauth { tokens }) => {
            let source = TokenSource::new(vinkje_backend::http::client(), oauth_config(cfg.kind, apps, endpoints)?, tokens.clone(), Some(saver));
            Ok(Arc::new(vinkje_dropbox::Dropbox::new(Arc::new(source), endpoints.dropbox.clone(), limits.clone())))
        }
        (Kind::Google, Credential::Oauth { tokens }) => {
            let source = TokenSource::new(vinkje_backend::http::client(), oauth_config(cfg.kind, apps, endpoints)?, tokens.clone(), Some(saver));
            Ok(Arc::new(vinkje_gdrive::GoogleDrive::new(Arc::new(source), endpoints.google.clone(), limits.clone(), cfg.drive_id.clone())))
        }
        _ => Err("the stored sign-in does not fit this account".into()),
    }
}
