//! One signed-in account while the service runs: its engine and the loop
//! that keeps it in sync.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::{Notify, watch};
use vinkje_backend::{Backend, ErrorKind};
use vinkje_core::{Db, Engine, Options, PassReport};
use vinkje_store_fileprovider::FileProviderService;
use vinkje_store_folder::FolderStore;

use crate::config::{AccountConfig, Mode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Syncing,
    UpToDate,
    Paused,
    /// The server cannot be reached. Vinkje keeps trying.
    Offline,
    /// The sign-in no longer works. The user has to sign in again.
    NeedsSignIn,
    /// Something is wrong that retrying will not fix, such as a missing
    /// sync folder.
    Error,
}

#[derive(Clone, Debug, Serialize)]
pub struct State {
    pub phase: Phase,
    pub message: String,
    /// Seconds since the Unix epoch of the last pass that finished.
    pub last_sync: i64,
    pub last_report: PassReport,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub struct Account {
    pub cfg: AccountConfig,
    /// Absent when the account could not be started. `state` says why.
    pub engine: Option<Arc<Engine>>,
    pub fp: Option<Arc<FileProviderService>>,
    state: Mutex<State>,
    kick: Notify,
    paused: watch::Sender<bool>,
    stop: watch::Sender<bool>,
    /// Moves whenever something about the account changed.
    pub changed: watch::Sender<u64>,
}

impl Account {
    /// An account that cannot run, with the reason.
    pub fn broken(cfg: AccountConfig, phase: Phase, message: String) -> Arc<Account> {
        Arc::new(Account {
            cfg,
            engine: None,
            fp: None,
            state: Mutex::new(State { phase, message, last_sync: 0, last_report: PassReport::default() }),
            kick: Notify::new(),
            paused: watch::channel(false).0,
            stop: watch::channel(false).0,
            changed: watch::channel(0).0,
        })
    }

    /// Opens the account's database and folder and starts its loop.
    /// `create` is for a new account: it makes the folder. An existing
    /// account whose folder has gone missing does not start, because an
    /// empty folder would read as "the user deleted everything".
    pub fn start(cfg: AccountConfig, backend: Arc<dyn Backend>, db_file: &std::path::Path, fp_staging: std::path::PathBuf, opts: Options, poll: Duration, paused: bool, create: bool) -> Arc<Account> {
        let built: Result<(Arc<Engine>, Option<Arc<FileProviderService>>), String> = (|| {
            if let Some(dir) = db_file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let db = Arc::new(Db::open(db_file).map_err(|e| format!("the state database cannot be opened: {e}"))?);
            match cfg.mode {
                Mode::Folder => {
                    let store =
                        if create { FolderStore::create(&cfg.folder) } else { FolderStore::open(&cfg.folder) }.map_err(|e| format!("The sync folder {} cannot be used: {e}", cfg.folder.display()))?;
                    Ok((Arc::new(Engine::new(db, backend, Arc::new(store), opts)), None))
                }
                Mode::FileProvider => {
                    let fp = Arc::new(FileProviderService::new(db, backend, opts, fp_staging, cfg.folder.clone()));
                    Ok((fp.engine().clone(), Some(fp)))
                }
            }
        })();
        let (engine, fp) = match built {
            Ok(x) => x,
            Err(message) => return Account::broken(cfg, Phase::Error, message),
        };
        let paused = paused || cfg.paused;
        let account = Arc::new(Account {
            cfg,
            engine: Some(engine.clone()),
            fp,
            state: Mutex::new(State { phase: if paused { Phase::Paused } else { Phase::Starting }, message: String::new(), last_sync: 0, last_report: PassReport::default() }),
            kick: Notify::new(),
            paused: watch::channel(paused).0,
            stop: watch::channel(false).0,
            changed: watch::channel(0).0,
        });
        // The engine's own notifications count as changes of the account.
        let (a, mut from_engine, mut stop) = (Arc::downgrade(&account), engine.watch(), account.stop.subscribe());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    r = from_engine.changed() => if r.is_err() { return },
                    _ = stop.changed() => return,
                }
                match a.upgrade() {
                    Some(a) => a.touch(),
                    None => return,
                }
            }
        });
        tokio::spawn(run(account.clone(), poll));
        account
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn touch(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn set(&self, phase: Phase, message: impl Into<String>) {
        {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.phase = phase;
            s.message = message.into();
        }
        self.touch();
    }

    /// Asks for a pass now.
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.send_replace(paused);
        self.kick();
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.borrow()
    }

    /// Ends the loop. A pass that is under way finishes its current step.
    pub fn stop(&self) {
        self.stop.send_replace(true);
        self.kick();
    }

    pub fn engine(&self) -> Result<&Arc<Engine>, String> {
        self.engine.as_ref().ok_or_else(|| {
            let s = self.state();
            if s.message.is_empty() { "the account is not running".to_string() } else { s.message }
        })
    }
}

async fn pass(account: &Account) -> Result<PassReport, vinkje_core::Error> {
    let engine = account.engine.as_ref().expect("a running account has an engine");
    match &account.fp {
        Some(fp) => {
            fp.refresh().await.map_err(|e| match e {
                vinkje_store_fileprovider::FpError::NotSignedIn => vinkje_backend::BackendError::new(ErrorKind::Auth, e.to_string()).into(),
                vinkje_store_fileprovider::FpError::Unreachable(m) => vinkje_core::Error::Backend(vinkje_backend::BackendError::new(ErrorKind::Transient, m)),
                other => vinkje_core::Error::Refused(other.to_string()),
            })?;
            fp.clean_staging().await;
            let _ = engine.db().trim_log(50_000);
            Ok(PassReport::default())
        }
        None => engine.sync_once().await,
    }
}

async fn run(account: Arc<Account>, poll: Duration) {
    let engine = account.engine.clone().expect("a running account has an engine");
    let mut stop = account.stop.subscribe();
    let mut paused = account.paused.subscribe();
    let mut watcher = match (&account.fp, account.cfg.mode) {
        (None, Mode::Folder) => FolderStore::open(&account.cfg.folder)
            .and_then(|s| s.watch(engine.options().ignore.clone()))
            .map_err(|e| tracing::warn!("{}: changes in the folder are only noticed by the periodic check: {e}", account.cfg.id))
            .ok(),
        _ => None,
    };
    let mut failures = 0u32;
    let mut busy_passes = 0u32;
    loop {
        if *stop.borrow() {
            return;
        }
        if *paused.borrow() {
            account.set(Phase::Paused, "");
            tokio::select! {
                _ = paused.changed() => {}
                _ = stop.changed() => {}
            }
            continue;
        }
        account.set(Phase::Syncing, "");
        let result = tokio::select! {
            r = pass(&account) => r,
            _ = stop.changed() => return,
        };
        let mut again_soon = false;
        let mut wait_for_kick_only = false;
        match result {
            Ok(report) => {
                failures = 0;
                again_soon = report.changes() > 0 && report.problems == 0 && report.deletes_waiting == 0 && account.fp.is_none();
                let message = if report.deletes_waiting > 0 {
                    format!("{} items would be deleted. Confirm to go ahead.", report.deletes_waiting)
                } else if report.problems > 0 {
                    format!("{} items could not be synced", report.problems)
                } else {
                    String::new()
                };
                {
                    let mut s = account.state.lock().unwrap_or_else(|p| p.into_inner());
                    s.last_sync = now();
                    s.last_report = report;
                }
                account.set(Phase::UpToDate, message);
            }
            Err(vinkje_core::Error::Backend(e)) if e.kind == ErrorKind::Auth => {
                tracing::warn!("{}: {e}", account.cfg.id);
                account.set(Phase::NeedsSignIn, "The sign-in no longer works. Sign in again.");
                wait_for_kick_only = true;
            }
            Err(vinkje_core::Error::Backend(e)) if matches!(e.kind, ErrorKind::Transient | ErrorKind::RateLimited) => {
                failures += 1;
                tracing::info!("{}: {e}", account.cfg.id);
                account.set(Phase::Offline, e.to_string());
            }
            Err(e) => {
                failures += 1;
                tracing::warn!("{}: {e}", account.cfg.id);
                account.set(Phase::Error, e.to_string());
            }
        }
        busy_passes = if again_soon { busy_passes + 1 } else { 0 };
        if again_soon && busy_passes < 4 {
            // A pass that changed things is followed by one that confirms
            // there is nothing left.
            continue;
        }
        if wait_for_kick_only {
            tokio::select! {
                _ = account.kick.notified() => {}
                _ = stop.changed() => {}
            }
            continue;
        }
        if failures > 0 {
            let wait = Duration::from_secs((5u64 << failures.min(6)).min(300));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = account.kick.notified() => {}
                _ = stop.changed() => {}
                _ = paused.changed() => {}
            }
            continue;
        }
        let cursor = engine.db().cursor().ok().flatten().unwrap_or_default();
        let backend = engine.backend().clone();
        let remote = async {
            match backend.wait_for_change(&cursor, poll).await {
                Ok(_) => {}
                // The next pass reports what is wrong.
                Err(_) => tokio::time::sleep(poll.min(Duration::from_secs(5))).await,
            }
        };
        let local = async {
            match watcher.as_mut() {
                Some(w) => w.changed(Duration::from_millis(800)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = remote => {}
            _ = local => {}
            _ = account.kick.notified() => {}
            _ = stop.changed() => {}
            _ = paused.changed() => {}
        }
    }
}
