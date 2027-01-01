//! The service: the accounts, and the methods clients call over the socket.
//! `docs/protocol.md` describes every method.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast};
use vinkje_backend::http::Limits;
use vinkje_backend::oauth::{TokenSaver, TokenSet};
use vinkje_core::{IgnoreRules, Options};
use vinkje_ipc::{Event, Handler, PROTOCOL_VERSION, RpcError};
use vinkje_store_fileprovider::FpError;

use crate::account::{Account, Phase};
use crate::config::{AccountConfig, Config, Dirs, Kind, Mode};
use crate::secrets::SecretStore;
use crate::signin::{Credential, Endpoints, Pending, SignedIn, build_backend};

type Rpc<T> = Result<T, RpcError>;

struct Inner {
    config: Config,
    accounts: BTreeMap<String, Arc<Account>>,
}

/// What the user chose when adding an account.
#[derive(Clone, Default)]
struct AddOptions {
    name: String,
    folder: Option<PathBuf>,
    remote_root: String,
    drive_id: Option<String>,
    mode: Option<Mode>,
    /// Set when an existing account signs in again.
    reauth: Option<String>,
}

struct PendingAdd {
    kind: Kind,
    pending: Pending,
    options: AddOptions,
}

pub struct Service {
    dirs: Dirs,
    endpoints: Endpoints,
    limits: Limits,
    secrets: SecretStore,
    inner: Mutex<Inner>,
    pending: Mutex<HashMap<String, PendingAdd>>,
    events: broadcast::Sender<Event>,
    shutdown: Notify,
}

fn s<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str).filter(|v| !v.is_empty())
}

fn need<'a>(params: &'a Value, key: &str) -> Rpc<&'a str> {
    s(params, key).ok_or_else(|| RpcError::bad_request(format!("`{key}` is missing")))
}

fn engine_err(e: vinkje_core::Error) -> RpcError {
    match e {
        vinkje_core::Error::Refused(m) => RpcError::refused(m),
        vinkje_core::Error::Backend(b) => match b.kind {
            vinkje_backend::ErrorKind::Auth => RpcError::new("auth", b.to_string()),
            vinkje_backend::ErrorKind::NotFound => RpcError::not_found(b.to_string()),
            vinkje_backend::ErrorKind::Transient | vinkje_backend::ErrorKind::RateLimited => RpcError::new("unavailable", b.to_string()),
            _ => RpcError::internal(b.to_string()),
        },
        other => RpcError::internal(other.to_string()),
    }
}

fn fp_err(e: FpError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    RpcError::internal(e.to_string())
}

impl Service {
    /// Loads the configuration and starts every account.
    pub fn start(dirs: Dirs, endpoints: Endpoints) -> Result<Arc<Service>, String> {
        let config = Config::load(&dirs.config_file())?;
        let secrets = SecretStore::open(&config.settings.token_store, dirs.data.join("secrets.json"));
        let limits = Limits::default();
        let service = Arc::new(Service {
            dirs,
            endpoints,
            limits,
            secrets,
            inner: Mutex::new(Inner { config: config.clone(), accounts: BTreeMap::new() }),
            pending: Mutex::new(HashMap::new()),
            events: broadcast::channel(256).0,
            shutdown: Notify::new(),
        });
        service.apply_limits(&config);
        for cfg in config.accounts {
            let account = service.launch(cfg, false);
            service.inner().accounts.insert(account.cfg.id.clone(), account);
        }
        Ok(service)
    }

    /// Returns when a client asked the service to stop.
    pub async fn wait_for_shutdown(&self) {
        self.shutdown.notified().await;
    }

    /// Stops every account's loop.
    pub fn stop(&self) {
        for a in self.inner().accounts.values() {
            a.stop();
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn emit(&self, event: &str, params: Value) {
        let _ = self.events.send(Event { event: event.to_string(), params });
    }

    fn apply_limits(&self, config: &Config) {
        self.limits.up.set(config.settings.upload_limit_kbps * 1000);
        self.limits.down.set(config.settings.download_limit_kbps * 1000);
    }

    fn options(&self, config: &Config) -> Options {
        let host = std::env::var("VINKJE_HOST_NAME").ok().or_else(host_name).unwrap_or_else(|| "this device".into());
        Options {
            // The patterns were checked when they were saved.
            ignore: IgnoreRules::new(&config.settings.ignore).unwrap_or_default(),
            transfers: config.settings.transfers.clamp(1, 16),
            host,
            big_folder_bytes: if config.settings.big_folder_mb == 0 { None } else { Some(config.settings.big_folder_mb * 1_000_000) },
            ..Options::default()
        }
    }

    fn secret_key(id: &str) -> String {
        format!("account:{id}")
    }

    fn saver(self: &Arc<Self>, id: &str) -> TokenSaver {
        let (secrets, key) = (self.secrets.clone(), Self::secret_key(id));
        Arc::new(move |tokens: &TokenSet| {
            let text = serde_json::to_string(&Credential::Oauth { tokens: tokens.clone() }).unwrap_or_default();
            if let Err(e) = secrets.set(&key, &text) {
                tracing::warn!("the renewed sign-in could not be stored: {e}");
            }
        })
    }

    fn credential(&self, id: &str) -> Result<Option<Credential>, String> {
        match self.secrets.get(&Self::secret_key(id))? {
            None => Ok(None),
            Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| format!("the stored sign-in is damaged: {e}")),
        }
    }

    /// Starts an account's loop, or returns it in the state that says why
    /// it cannot run.
    fn launch(self: &Arc<Self>, cfg: AccountConfig, create: bool) -> Arc<Account> {
        let config = self.inner().config.clone();
        let account = match self.credential(&cfg.id) {
            Ok(None) => Account::broken(cfg, Phase::NeedsSignIn, "Not signed in. Sign in again.".into()),
            Err(e) => Account::broken(cfg, Phase::Error, e),
            Ok(Some(credential)) => match build_backend(&cfg, &credential, &config.apps, &self.endpoints, &self.limits, self.saver(&cfg.id)) {
                Err(e) => Account::broken(cfg, Phase::Error, e),
                Ok(backend) => {
                    let db = self.dirs.db_file(&cfg.id);
                    let staging = self.dirs.fp_staging(&cfg.id);
                    let poll = Duration::from_secs(config.settings.poll_seconds.clamp(5, 3600));
                    Account::start(cfg, backend, &db, staging, self.options(&config), poll, config.settings.paused, create)
                }
            },
        };
        // Tell subscribed clients, at most a few times a second.
        let (service, weak, mut changed) = (Arc::downgrade(self), Arc::downgrade(&account), account.changed.subscribe());
        let (id, is_fp) = (account.cfg.id.clone(), account.fp.is_some());
        tokio::spawn(async move {
            let mut head = -1;
            while changed.changed().await.is_ok() {
                let (Some(service), Some(account)) = (service.upgrade(), weak.upgrade()) else { return };
                service.emit("changed", json!({"account": id}));
                if is_fp {
                    // The system has to be told to ask for changes.
                    let now = account.engine.as_ref().and_then(|e| e.db().log_head().ok()).unwrap_or(0);
                    if now != head {
                        head = now;
                        fpctl(&["signal", &id]);
                    }
                }
                drop((service, account));
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        account
    }

    fn account(&self, id: &str) -> Rpc<Arc<Account>> {
        self.inner().accounts.get(id).cloned().ok_or_else(|| RpcError::not_found(format!("there is no account `{id}`")))
    }

    /// Finds the account and the path inside it that a request is about:
    /// `account` with a relative `path`, or an absolute local `path`.
    fn locate(&self, params: &Value) -> Rpc<(Arc<Account>, String)> {
        let path = s(params, "path").unwrap_or("");
        if let Some(id) = s(params, "account") {
            return Ok((self.account(id)?, path.trim_matches('/').to_string()));
        }
        self.locate_path(Path::new(path)).ok_or_else(|| RpcError::not_found(format!("{path} is not in a folder that Vinkje syncs")))
    }

    fn locate_path(&self, path: &Path) -> Option<(Arc<Account>, String)> {
        let accounts: Vec<Arc<Account>> = self.inner().accounts.values().cloned().collect();
        let find = |p: &Path| {
            accounts.iter().find_map(|a| {
                let rel = p.strip_prefix(&a.cfg.folder).ok()?;
                let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                Some((a.clone(), parts.join("/")))
            })
        };
        if let Some(hit) = find(path) {
            return Some(hit);
        }
        // The path may reach the folder through a link.
        let name = path.file_name()?;
        let real = path.parent()?.canonicalize().ok()?.join(name);
        find(&real).or_else(|| find(&path.canonicalize().ok()?))
    }

    fn summary(&self, a: &Account) -> Value {
        let st = a.state();
        let (mut problems, mut conflicts, mut waiting, mut deletes, mut up, mut down, mut running) = (0, 0, 0, 0, 0, 0, false);
        if let Some(e) = &a.engine {
            problems = e.db().problems().map(|p| p.len()).unwrap_or(0);
            conflicts = e.db().conflicts().map(|c| c.len()).unwrap_or(0);
            waiting = e.db().pending().map(|p| p.len()).unwrap_or(0);
            deletes = e.deletes_waiting();
            (down, up) = e.transferred();
            running = e.is_running();
        }
        json!({
            "id": a.cfg.id, "kind": a.cfg.kind.word(), "service": a.cfg.kind.label(), "name": a.cfg.name, "user": a.cfg.user,
            "folder": a.cfg.folder, "mode": a.cfg.mode, "server": a.cfg.server,
            "phase": st.phase, "message": st.message, "last_sync": st.last_sync, "last_report": st.last_report,
            "paused": a.is_paused(), "running": running,
            "problems": problems, "conflicts": conflicts, "waiting_folders": waiting, "deletes_waiting": deletes,
            "bytes_up": up, "bytes_down": down,
        })
    }

    fn status(&self, params: &Value) -> Rpc<Value> {
        let one = |p: &str| match self.locate_path(Path::new(p)) {
            Some((a, rel)) => {
                let state = match &a.engine {
                    Some(e) if rel.is_empty() => match a.state().phase {
                        Phase::Syncing | Phase::Starting => json!("syncing"),
                        Phase::UpToDate if e.db().problems().map(|p| p.is_empty()).unwrap_or(true) => json!("synced"),
                        Phase::Paused => json!("paused"),
                        _ => json!("error"),
                    },
                    Some(e) => json!(e.status(&rel)),
                    None => json!("error"),
                };
                json!({"state": state, "account": a.cfg.id, "path": rel})
            }
            None => json!({"state": "unknown"}),
        };
        if let Some(paths) = params.get("paths").and_then(Value::as_array) {
            return Ok(json!({"states": paths.iter().map(|p| one(p.as_str().unwrap_or(""))).collect::<Vec<_>>()}));
        }
        if let Some(p) = s(params, "path") {
            return Ok(one(p));
        }
        let inner = self.inner();
        let accounts: Vec<Value> = inner.accounts.values().map(|a| self.summary(a)).collect();
        Ok(json!({"paused": inner.config.settings.paused, "accounts": accounts, "version": env!("CARGO_PKG_VERSION")}))
    }

    // ---- accounts -------------------------------------------------------

    async fn account_add(self: &Arc<Self>, params: &Value, reauth: Option<String>) -> Rpc<Value> {
        let (kind, server) = match &reauth {
            Some(id) => {
                let a = self.account(id)?;
                (a.cfg.kind, a.cfg.server.clone())
            }
            None => {
                let kind = Kind::parse(need(params, "kind")?).ok_or_else(|| RpcError::bad_request("`kind` is nextcloud, dropbox or google"))?;
                (kind, s(params, "server").map(normal_server).unwrap_or_default())
            }
        };
        let mode = match s(params, "mode") {
            None => None,
            Some("folder") => Some(Mode::Folder),
            Some("file_provider") => Some(Mode::FileProvider),
            Some(_) => return Err(RpcError::bad_request("`mode` is folder or file_provider")),
        };
        let options = AddOptions {
            name: s(params, "name").unwrap_or("").to_string(),
            folder: s(params, "folder").map(PathBuf::from),
            remote_root: s(params, "remote_root").unwrap_or("").trim_matches('/').to_string(),
            drive_id: s(params, "drive_id").map(str::to_string),
            mode,
            reauth,
        };
        // Credentials given directly: for headless machines and tests.
        if kind == Kind::Nextcloud {
            if let Some(password) = s(params, "app_password") {
                let login = need(params, "user")?.to_string();
                if server.is_empty() {
                    return Err(RpcError::bad_request("`server` is missing"));
                }
                let signed = SignedIn { credential: Credential::Nextcloud { app_password: password.to_string() }, server, login };
                return self.complete_add(kind, options, signed).await;
            }
        } else if let Some(refresh) = s(params, "refresh_token") {
            let tokens = TokenSet { access_token: String::new(), refresh_token: Some(refresh.to_string()), expires_at: 0 };
            let signed = SignedIn { credential: Credential::Oauth { tokens }, server: String::new(), login: String::new() };
            return self.complete_add(kind, options, signed).await;
        }
        let apps = self.inner().config.apps.clone();
        let (url, pending) = Pending::begin(kind, &server, &apps, &self.endpoints).await.map_err(RpcError::refused)?;
        let token = format!("{:016x}", rand_u64());
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(token.clone(), PendingAdd { kind, pending, options });
        Ok(json!({"pending": token, "url": url}))
    }

    async fn account_add_wait(self: &Arc<Self>, params: &Value) -> Rpc<Value> {
        let token = need(params, "pending")?;
        let add = self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(token).ok_or_else(|| RpcError::not_found("this sign-in is no longer waiting"))?;
        let timeout = Duration::from_secs(params.get("timeout_secs").and_then(Value::as_u64).unwrap_or(600).clamp(1, 3600));
        let signed = add.pending.finish(timeout).await.map_err(|e| RpcError::new("auth", e))?;
        self.complete_add(add.kind, add.options, signed).await
    }

    async fn complete_add(self: &Arc<Self>, kind: Kind, options: AddOptions, signed: SignedIn) -> Rpc<Value> {
        let text = serde_json::to_string(&signed.credential).map_err(internal)?;
        if let Some(id) = &options.reauth {
            let old = self.account(id)?;
            let mut cfg = old.cfg.clone();
            if kind == Kind::Nextcloud && !signed.login.is_empty() {
                cfg.login = signed.login.clone();
            }
            // Make sure the new sign-in works before it replaces the old one.
            let probe = build_backend(&cfg, &signed.credential, &self.inner().config.apps, &self.endpoints, &self.limits, Arc::new(|_| {})).map_err(RpcError::refused)?;
            probe.account().await.map_err(|e| RpcError::new("auth", format!("The sign-in did not work: {e}")))?;
            self.secrets.set(&Self::secret_key(id), &text).map_err(internal)?;
            old.stop();
            let account = self.launch(cfg, false);
            let summary = self.summary(&account);
            self.inner().accounts.insert(id.clone(), account);
            self.emit("accounts", Value::Null);
            return Ok(json!({"account": summary}));
        }

        let (id, folder, mode) = {
            let inner = self.inner();
            // Files on demand need the extension, which comes with the
            // packaged app. Without it an account syncs a plain folder.
            let mode = options.mode.unwrap_or(if fpctl_path().is_some() { Mode::FileProvider } else { Mode::Folder });
            if mode == Mode::FileProvider && fpctl_path().is_none() && !cfg!(debug_assertions) {
                return Err(RpcError::refused("Files on demand need the Vinkje app for macOS with its Finder extension."));
            }
            let folder = match (&options.folder, mode) {
                (Some(f), _) => f.clone(),
                (None, Mode::Folder) => inner.config.free_folder(&self.dirs.home, kind),
                // Where macOS shows File Provider folders.
                (None, Mode::FileProvider) => self.dirs.home.join("Library/CloudStorage").join(format!("Vinkje-{}", inner.config.free_id(kind))),
            };
            if !folder.is_absolute() {
                return Err(RpcError::bad_request("the folder must be a full path"));
            }
            if mode == Mode::Folder {
                for other in inner.config.accounts.iter().filter(|a| a.mode == Mode::Folder) {
                    if folder.starts_with(&other.folder) || other.folder.starts_with(&folder) {
                        return Err(RpcError::refused(format!("{} overlaps the folder of {}", folder.display(), other.name)));
                    }
                }
            }
            (inner.config.free_id(kind), folder, mode)
        };
        let mut cfg = AccountConfig {
            id: id.clone(),
            kind,
            name: if options.name.is_empty() { kind.label().to_string() } else { options.name.clone() },
            mode,
            folder,
            user: String::new(),
            server: signed.server.clone(),
            login: signed.login.clone(),
            remote_root: options.remote_root.clone(),
            drive_id: options.drive_id.clone(),
            paused: false,
        };
        // Ask the service who is signed in. This also proves the sign-in.
        let apps = self.inner().config.apps.clone();
        let probe = build_backend(&cfg, &signed.credential, &apps, &self.endpoints, &self.limits, Arc::new(|_| {})).map_err(RpcError::refused)?;
        let who = probe.account().await.map_err(|e| RpcError::new("auth", format!("The sign-in did not work: {e}")))?;
        cfg.user = if who.email.is_empty() { who.name } else { who.email };
        drop(probe);
        if mode == Mode::Folder {
            // Make the folder now, so that a folder that cannot be made
            // fails the request and not the first sync.
            let store = vinkje_store_folder::FolderStore::create(&cfg.folder).map_err(|e| RpcError::refused(format!("{} cannot be used as the sync folder: {e}", cfg.folder.display())))?;
            cfg.folder = vinkje_core::LocalStore::root(&store);
        }
        self.secrets.set(&Self::secret_key(&id), &text).map_err(internal)?;
        {
            let mut inner = self.inner();
            inner.config.accounts.push(cfg.clone());
            inner.config.save(&self.dirs.config_file()).map_err(internal)?;
        }
        if mode == Mode::FileProvider {
            fpctl(&["add", &id, &cfg.name]);
        }
        let account = self.launch(cfg, true);
        let summary = self.summary(&account);
        self.inner().accounts.insert(id, account);
        self.emit("accounts", Value::Null);
        Ok(json!({"account": summary}))
    }

    async fn account_remove(&self, params: &Value) -> Rpc<Value> {
        let id = need(params, "account")?;
        let account = self.account(id)?;
        account.stop();
        {
            let mut inner = self.inner();
            inner.accounts.remove(id);
            inner.config.accounts.retain(|a| a.id != id);
            inner.config.save(&self.dirs.config_file()).map_err(internal)?;
        }
        if let Err(e) = self.secrets.delete(&Self::secret_key(id)) {
            tracing::warn!("the sign-in of {id} could not be removed: {e}");
        }
        let (folder, mode) = (account.cfg.folder.clone(), account.cfg.mode);
        // The state database can only be removed once the account's loop
        // has let go of it, which on Windows is a hard rule. Wait for
        // that, so that a new account of the same id starts clean.
        drop(account);
        let db = self.dirs.db_file(id);
        let files: Vec<PathBuf> = ["", "-wal", "-shm"]
            .iter()
            .map(|suffix| {
                let mut name = db.clone().into_os_string();
                name.push(suffix);
                PathBuf::from(name)
            })
            .collect();
        for attempt in 0..60 {
            for f in &files {
                let _ = std::fs::remove_file(f);
            }
            if !files.iter().any(|f| f.exists()) {
                break;
            }
            if attempt == 59 {
                tracing::warn!("the state of {id} could not be removed: {}", db.display());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_dir_all(self.dirs.fp_staging(id));
        if mode == Mode::FileProvider {
            fpctl(&["remove", id]);
        }
        self.emit("accounts", Value::Null);
        // The files stay where they are.
        Ok(json!({"removed": id, "folder": folder, "files_kept": mode == Mode::Folder}))
    }

    fn set_paused(&self, params: &Value, paused: bool) -> Rpc<Value> {
        let mut inner = self.inner();
        match s(params, "account") {
            Some(id) => {
                let a = inner.accounts.get(id).cloned().ok_or_else(|| RpcError::not_found(format!("there is no account `{id}`")))?;
                a.set_paused(paused || inner.config.settings.paused);
                if let Some(c) = inner.config.accounts.iter_mut().find(|c| c.id == id) {
                    c.paused = paused;
                }
            }
            None => {
                inner.config.settings.paused = paused;
                let per_account: HashMap<String, bool> = inner.config.accounts.iter().map(|c| (c.id.clone(), c.paused)).collect();
                for a in inner.accounts.values() {
                    a.set_paused(paused || per_account.get(&a.cfg.id).copied().unwrap_or(false));
                }
            }
        }
        inner.config.save(&self.dirs.config_file()).map_err(internal)?;
        drop(inner);
        self.emit("settings", Value::Null);
        Ok(json!({"paused": paused}))
    }

    // ---- settings -------------------------------------------------------

    fn settings_get(&self) -> Value {
        let inner = self.inner();
        let resolved = inner.config.apps.resolved();
        json!({
            "settings": inner.config.settings,
            "apps": inner.config.apps,
            "apps_available": {"google": !resolved.google_client_id.is_empty(), "dropbox": !resolved.dropbox_app_key.is_empty()},
            "secret_store": self.secrets.describe(),
            "config_file": self.dirs.config_file(),
            "default_ignore": vinkje_core::ignore::DEFAULT_PATTERNS,
        })
    }

    fn settings_set(self: &Arc<Self>, params: &Value) -> Rpc<Value> {
        fn overlay<T: serde::Serialize + serde::de::DeserializeOwned>(current: &T, patch: Option<&Value>) -> Rpc<T> {
            let mut v = serde_json::to_value(current).map_err(internal)?;
            if let (Some(obj), Some(Value::Object(p))) = (v.as_object_mut(), patch) {
                for (k, val) in p {
                    if !obj.contains_key(k) {
                        return Err(RpcError::bad_request(format!("there is no setting `{k}`")));
                    }
                    obj.insert(k.clone(), val.clone());
                }
            }
            serde_json::from_value(v).map_err(|e| RpcError::bad_request(format!("that value does not fit: {e}")))
        }
        let restart = {
            let mut inner = self.inner();
            let settings = overlay(&inner.config.settings, params.get("settings"))?;
            let apps = overlay(&inner.config.apps, params.get("apps"))?;
            IgnoreRules::new(&settings.ignore).map_err(|e| RpcError::bad_request(format!("an ignore pattern is not valid: {e}")))?;
            if !["auto", "keyring", "file"].contains(&settings.token_store.as_str()) {
                return Err(RpcError::bad_request("`token_store` is auto, keyring or file"));
            }
            let old = inner.config.clone();
            inner.config.settings = settings;
            inner.config.apps = apps;
            inner.config.save(&self.dirs.config_file()).map_err(internal)?;
            self.apply_limits(&inner.config);
            let (a, b) = (&old.settings, &inner.config.settings);
            a.ignore != b.ignore || a.transfers != b.transfers || a.big_folder_mb != b.big_folder_mb || a.poll_seconds != b.poll_seconds || a.paused != b.paused || old.apps != inner.config.apps
        };
        if restart {
            let configs = self.inner().config.accounts.clone();
            for cfg in configs {
                let id = cfg.id.clone();
                if let Some(old) = self.inner().accounts.get(&id) {
                    old.stop();
                }
                let account = self.launch(cfg, false);
                self.inner().accounts.insert(id, account);
            }
        }
        self.emit("settings", Value::Null);
        Ok(self.settings_get())
    }

    // ---- lists ----------------------------------------------------------

    /// Gathers rows from one account, or from all of them, newest first.
    fn gather(&self, params: &Value, rows: impl Fn(&Account) -> Vec<Value>) -> Rpc<Value> {
        let accounts: Vec<Arc<Account>> = match s(params, "account") {
            Some(id) => vec![self.account(id)?],
            None => self.inner().accounts.values().cloned().collect(),
        };
        let mut all: Vec<Value> = Vec::new();
        for a in accounts {
            for mut row in rows(&a) {
                row["account"] = json!(a.cfg.id);
                row["account_name"] = json!(a.cfg.name);
                if let Some(p) = row.get("path").and_then(Value::as_str) {
                    row["local_path"] = json!(a.cfg.folder.join(p));
                }
                all.push(row);
            }
        }
        all.sort_by_key(|r| std::cmp::Reverse(r.get("time").and_then(Value::as_i64).unwrap_or(0)));
        if let Some(limit) = params.get("limit").and_then(Value::as_u64) {
            all.truncate(limit as usize);
        }
        Ok(json!({"items": all}))
    }

    // ---- file provider --------------------------------------------------

    async fn fp(&self, method: &str, params: &Value) -> Rpc<Value> {
        let account = self.account(need(params, "account")?)?;
        let fp = account.fp.clone().ok_or_else(|| RpcError::refused("this account syncs a plain folder"))?;
        let path = |key: &str| s(params, key).map(PathBuf::from);
        let mtime = params.get("mtime").and_then(Value::as_i64).unwrap_or(0);
        let out = match method {
            "fp.item" => json!(fp.item(need(params, "id")?).map_err(fp_err)?),
            "fp.enumerate" => json!(fp.enumerate(need(params, "container")?, params.get("page").and_then(Value::as_u64)).map_err(fp_err)?),
            "fp.anchor" => json!({"anchor": fp.anchor().map_err(fp_err)?}),
            "fp.changes" => json!(fp.changes(params.get("anchor").and_then(Value::as_i64).unwrap_or(0)).map_err(fp_err)?),
            "fp.fetch" => json!(fp.fetch(need(params, "id")?).await.map_err(fp_err)?),
            "fp.create" => {
                let is_folder = params.get("is_folder").and_then(Value::as_bool).unwrap_or(false);
                json!(fp.create(need(params, "parent")?, need(params, "name")?, is_folder, path("content").as_deref(), mtime).await.map_err(fp_err)?)
            }
            "fp.modify" => json!(fp.modify(need(params, "id")?, s(params, "base_version"), s(params, "parent"), s(params, "name"), path("content").as_deref(), mtime).await.map_err(fp_err)?),
            "fp.share_link" => {
                let id = vinkje_backend::RemoteId::new(need(params, "id")?);
                let engine = account.engine().map_err(RpcError::refused)?;
                let rel = vinkje_backend::RemoteIndex::path_of(engine.db().as_ref(), &id).ok_or_else(|| fp_err(FpError::NoSuchItem))?;
                json!({"url": engine.share_link(&rel).await.map_err(engine_err)?})
            }
            "fp.delete" => {
                fp.delete(need(params, "id")?, s(params, "base_version")).await.map_err(fp_err)?;
                json!({})
            }
            _ => return Err(RpcError::not_found(format!("there is no method `{method}`"))),
        };
        if matches!(method, "fp.create" | "fp.modify" | "fp.delete") {
            account.kick();
        }
        Ok(out)
    }

    async fn dispatch(self: &Arc<Self>, method: &str, params: Value) -> Rpc<Value> {
        let p = &params;
        match method {
            "version" => Ok(json!({"version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL_VERSION})),
            "status" => self.status(p),
            "shutdown" => {
                self.shutdown.notify_waiters();
                self.shutdown.notify_one();
                Ok(json!({}))
            }
            "account.add" => self.account_add(p, None).await,
            "account.add_wait" => self.account_add_wait(p).await,
            "account.reauth" => self.account_add(p, Some(need(p, "account")?.to_string())).await,
            "account.remove" => self.account_remove(p).await,
            "account.info" => {
                let a = self.account(need(p, "account")?)?;
                let e = a.engine().map_err(RpcError::refused)?;
                let info = e.backend().account().await.map_err(|e| engine_err(e.into()))?;
                Ok(json!({"name": info.name, "email": info.email, "used": info.used, "total": info.total}))
            }
            "pause" => self.set_paused(p, true),
            "resume" => self.set_paused(p, false),
            "sync" => {
                let accounts: Vec<Arc<Account>> = match s(p, "account") {
                    Some(id) => vec![self.account(id)?],
                    None => self.inner().accounts.values().cloned().collect(),
                };
                accounts.iter().for_each(|a| a.kick());
                Ok(json!({}))
            }
            "settings.get" => Ok(self.settings_get()),
            "settings.set" => self.settings_set(p),
            "activity" => self.gather(p, |a| {
                a.engine.as_ref().and_then(|e| e.db().activity(p.get("limit").and_then(Value::as_u64).unwrap_or(100) as u32).ok()).unwrap_or_default().iter().map(|r| json!(r)).collect()
            }),
            "problems" => self.gather(p, |a| a.engine.as_ref().and_then(|e| e.db().problems().ok()).unwrap_or_default().iter().map(|r| json!(r)).collect()),
            "conflicts" => self.gather(p, |a| a.engine.as_ref().and_then(|e| e.db().conflicts().ok()).unwrap_or_default().iter().map(|r| json!(r)).collect()),
            "conflicts.dismiss" => {
                let a = self.account(need(p, "account")?)?;
                let id = p.get("id").and_then(Value::as_i64).ok_or_else(|| RpcError::bad_request("`id` is missing"))?;
                let done = a.engine().map_err(RpcError::refused)?.db().dismiss_conflict(id).map_err(internal)?;
                a.changed.send_modify(|n| *n += 1);
                Ok(json!({"dismissed": done}))
            }
            "confirm_deletes" => {
                let a = self.account(need(p, "account")?)?;
                a.engine().map_err(RpcError::refused)?.confirm_deletes();
                a.kick();
                Ok(json!({}))
            }
            "selection.tree" | "selection.set" | "selection.answer" | "pin" | "free" | "share_link" => {
                let (a, rel) = self.locate(p)?;
                let e = a.engine().map_err(RpcError::refused)?;
                let flag = |key: &str| p.get(key).and_then(Value::as_bool).ok_or_else(|| RpcError::bad_request(format!("`{key}` is missing")));
                let out = match method {
                    "selection.tree" => json!({"items": e.tree(&rel).await.map_err(engine_err)?}),
                    "selection.set" => {
                        e.set_selected(&rel, flag("selected")?).await.map_err(engine_err)?;
                        json!({})
                    }
                    "selection.answer" => {
                        e.answer_waiting(&rel, flag("sync")?).await.map_err(engine_err)?;
                        json!({})
                    }
                    "pin" => {
                        e.pin(&rel).await.map_err(engine_err)?;
                        json!({})
                    }
                    "free" => json!({"freed": e.free(&rel).await.map_err(engine_err)?}),
                    _ => json!({"url": e.share_link(&rel).await.map_err(engine_err)?}),
                };
                if method != "selection.tree" && method != "share_link" {
                    a.kick();
                }
                Ok(out)
            }
            m if m.starts_with("fp.") => self.fp(m, p).await,
            _ => Err(RpcError::not_found(format!("there is no method `{method}`"))),
        }
    }
}

/// The handle the socket server holds.
pub struct ServiceHandler(pub Arc<Service>);

#[async_trait]
impl Handler for ServiceHandler {
    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.0.dispatch(method, params).await
    }
    fn events(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }
}

fn normal_server(server: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    if server.contains("://") { server.to_string() } else { format!("https://{server}") }
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    // Enough for a token that only names a waiting sign-in on a socket
    // that is private to the user.
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

fn host_name() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname").output().ok().and_then(|o| String::from_utf8(o.stdout).ok()).map(|h| h.trim().trim_end_matches(".local").to_string()).filter(|h| !h.is_empty())
        })
}

/// Runs the macOS helper that registers File Provider domains and tells
/// the system to look for changes. It sits beside the service's binary.
/// Where it does not exist (every other platform) nothing happens.
fn fpctl_path() -> Option<PathBuf> {
    std::env::var_os("VINKJE_FPCTL").map(PathBuf::from).or_else(|| std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("vinkje-fpctl")))).filter(|h| h.is_file())
}

fn fpctl(args: &[&str]) {
    let Some(helper) = fpctl_path() else { return };
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::spawn(async move {
        match tokio::process::Command::new(&helper).args(&args).output().await {
            Ok(out) if out.status.success() => {}
            Ok(out) => tracing::warn!("vinkje-fpctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()),
            Err(e) => tracing::warn!("vinkje-fpctl could not run: {e}"),
        }
    });
}
