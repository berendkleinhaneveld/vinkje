//! `vinkje`, the command line tool. It talks to the background service
//! over the local socket, and starts the service when it is not running.

mod folio;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use vinkje_ipc::{Client, RpcError};

#[derive(Parser)]
#[command(name = "vinkje", version, about = "Keeps folders in sync with Nextcloud, Dropbox and Google Drive")]
struct Cli {
    /// Print the service's answer as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct Target {
    /// A file or folder in a synced folder. With --account, a path inside
    /// the account.
    path: PathBuf,
    /// Read the path as one inside this account.
    #[arg(long)]
    account: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Show what Vinkje is doing, or the state of one file or folder.
    Status { path: Option<PathBuf> },
    /// Add, list and remove accounts.
    #[command(subcommand)]
    Account(AccountCommand),
    /// List a folder of the account with what is selected for this device.
    Tree {
        account: String,
        #[arg(default_value = "")]
        path: String,
    },
    /// Sync a folder to this device again.
    Select(Target),
    /// Stop syncing a folder to this device. Nothing is deleted on the server.
    Deselect(Target),
    /// Answer whether a new large folder should sync: yes or no.
    Answer {
        #[command(flatten)]
        target: Target,
        #[arg(value_parser = ["yes", "no"])]
        answer: String,
    },
    /// Pause syncing, for one account or all.
    Pause { account: Option<String> },
    /// Resume syncing.
    Resume { account: Option<String> },
    /// Sync now.
    Sync { account: Option<String> },
    /// Print a link that shares a file or folder.
    ShareLink {
        #[command(flatten)]
        target: Target,
        /// Put the link on the clipboard and show a notification.
        #[arg(long)]
        copy: bool,
    },
    /// Always keep a file or folder on this device.
    Pin(Target),
    /// Free the space of a file or folder. It stays visible and downloads when opened.
    Free(Target),
    /// Show what was synced recently.
    Activity {
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: u32,
    },
    /// Show files that were changed in two places, and where both versions are.
    Conflicts,
    /// Show items that could not be synced, and why.
    Problems,
    /// Let a large number of deletions go ahead.
    ConfirmDeletes { account: String },
    /// Show or change settings.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Print events from the service as they happen.
    Watch,
    /// Sign in to Google or Dropbox and print the long-lived token. For
    /// setting up test accounts and headless machines.
    Token {
        #[arg(value_parser = ["google", "dropbox"])]
        service: String,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        client_secret: Option<String>,
    },
    /// Start or stop the background service.
    #[command(subcommand)]
    Service(ServiceCommand),
    /// The Folio file manager plugin.
    #[command(subcommand)]
    Folio(folio::FolioCommand),
}

#[derive(Subcommand)]
enum AccountCommand {
    /// Sign in to a service and start syncing it.
    Add {
        /// nextcloud, dropbox or google
        kind: String,
        /// Nextcloud: the server address.
        #[arg(long)]
        server: Option<String>,
        /// What to call the account.
        #[arg(long)]
        name: Option<String>,
        /// The local folder. The default is ~/Vinkje/<service>.
        #[arg(long)]
        folder: Option<PathBuf>,
        /// Nextcloud: sync only this folder of the account.
        #[arg(long)]
        remote_root: Option<String>,
        /// Google: the id of a shared drive to sync instead of My Drive.
        #[arg(long)]
        drive_id: Option<String>,
        /// Nextcloud: sign in with a login name and app password, without a browser.
        #[arg(long, requires = "app_password")]
        user: Option<String>,
        #[arg(long, requires = "user")]
        app_password: Option<String>,
        /// Google and Dropbox: use a token from `vinkje token`, without a browser.
        #[arg(long)]
        refresh_token: Option<String>,
        /// folder (a plain folder) or file_provider (macOS, files on demand).
        #[arg(long)]
        mode: Option<String>,
    },
    /// List the accounts.
    List,
    /// Stop syncing an account. The files on this device stay.
    Remove { account: String },
    /// Sign in again to an account whose sign-in stopped working.
    Signin { account: String },
    /// Show who is signed in and how much space is used.
    Info { account: String },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show all settings.
    Show,
    /// Change one setting, for example: upload_limit_kbps 500
    Set { key: String, value: String },
    /// Add a pattern to the ignore list.
    Ignore { pattern: String },
    /// Remove a pattern from the ignore list.
    Unignore { pattern: String },
}

#[derive(Subcommand)]
enum ServiceCommand {
    Start,
    Stop,
    /// Run the service in this terminal.
    Run,
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("vinkje: {e}");
    ExitCode::FAILURE
}

fn daemon_binary() -> PathBuf {
    let name = if cfg!(windows) { "vinkjed.exe" } else { "vinkjed" };
    std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join(name))).filter(|p| p.is_file()).unwrap_or_else(|| PathBuf::from(name))
}

/// Connects to the service, starting it first when `start` is set.
pub(crate) async fn connect(start: bool) -> Result<Client, String> {
    let socket = vinkje_ipc::default_socket();
    if let Ok(c) = Client::connect(&socket).await {
        return Ok(c);
    }
    if !start {
        return Err("the Vinkje service is not running".into());
    }
    let mut cmd = std::process::Command::new(daemon_binary());
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so closing the terminal does not end it.
        cmd.process_group(0);
    }
    cmd.spawn().map_err(|e| format!("the Vinkje service is not running and could not be started: {e}"))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(c) = Client::connect(&socket).await {
            return Ok(c);
        }
    }
    Err("the Vinkje service was started but does not answer".into())
}

fn target_params(t: &Target) -> Value {
    match &t.account {
        Some(a) => json!({"account": a, "path": t.path}),
        None => json!({"path": absolute(&t.path)}),
    }
}

pub(crate) fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

pub(crate) fn open_in_browser(url: &str) {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

/// Puts text on the clipboard with whichever helper the desktop has.
fn to_clipboard(text: &str) -> bool {
    use std::io::Write;
    let helpers: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]
    };
    for (program, args) in helpers {
        let child = std::process::Command::new(program).args(*args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
        if let Ok(mut child) = child {
            let wrote = child.stdin.take().map(|mut stdin| stdin.write_all(text.as_bytes()).is_ok()).unwrap_or(false);
            if wrote && child.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

/// Shows a desktop notification where there is a way to, for commands
/// started from a file manager's menu, which have no terminal.
fn notify(text: &str) {
    if cfg!(all(unix, not(target_os = "macos"))) {
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=Vinkje", "Vinkje", text])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn ago(time: i64) -> String {
    if time == 0 {
        return "never".into();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    match now - time {
        s if s < 5 => "just now".into(),
        s if s < 120 => format!("{s} seconds ago"),
        s if s < 7200 => format!("{} minutes ago", s / 60),
        s if s < 172_800 => format!("{} hours ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

fn phase_words(a: &Value) -> String {
    let message = a["message"].as_str().unwrap_or("");
    let base = match a["phase"].as_str().unwrap_or("") {
        "starting" => "starting",
        "syncing" => "syncing",
        "up_to_date" => "up to date",
        "paused" => "paused",
        "offline" => "cannot reach the server",
        "needs_sign_in" => "needs you to sign in again",
        "error" => "stopped",
        other => other,
    };
    if message.is_empty() { base.to_string() } else { format!("{base}: {message}") }
}

fn print_accounts(status: &Value) {
    let accounts = status["accounts"].as_array().cloned().unwrap_or_default();
    if accounts.is_empty() {
        println!("No accounts yet. Add one with: vinkje account add nextcloud --server https://your.server");
        return;
    }
    if status["paused"] == true {
        println!("Syncing is paused.");
    }
    for a in accounts {
        println!("{} ({})  {}", a["name"].as_str().unwrap_or(""), a["id"].as_str().unwrap_or(""), phase_words(&a));
        println!("    {}  as {}", a["folder"].as_str().unwrap_or(""), a["user"].as_str().unwrap_or("?"));
        println!("    last synced {}", ago(a["last_sync"].as_i64().unwrap_or(0)));
        for (key, text) in [
            ("problems", "could not be synced (vinkje problems)"),
            ("conflicts", "changed in two places (vinkje conflicts)"),
            ("waiting_folders", "new large folders wait for an answer (vinkje tree)"),
        ] {
            if let Some(n) = a[key].as_u64().filter(|n| *n > 0) {
                println!("    {n} {text}");
            }
        }
    }
}

fn state_words(state: &str) -> &str {
    match state {
        "synced" => "up to date",
        "online_only" => "online only",
        "syncing" => "syncing",
        "excluded" => "not synced to this device",
        "ignored" => "ignored",
        "error" => "could not be synced",
        "paused" => "paused",
        _ => "not in a synced folder",
    }
}

async fn sign_in(client: &Client, method: &str, params: Value) -> Result<Value, RpcError> {
    let started = client.call(method, params).await?;
    let Some(pending) = started.get("pending") else { return Ok(started) };
    let url = started["url"].as_str().unwrap_or("");
    eprintln!("Finish signing in in your browser. If it did not open, go to:\n\n  {url}\n");
    open_in_browser(url);
    client.call("account.add_wait", json!({"pending": pending})).await
}

async fn token(service: &str, client_id: Option<String>, client_secret: Option<String>) -> Result<(), String> {
    use vinkje_daemon::config::{Config, Dirs, Kind};
    let mut apps = Config::load(&Dirs::discover().config_file()).map(|c| c.apps).unwrap_or_default();
    let kind = Kind::parse(service).ok_or("the service is google or dropbox")?;
    match kind {
        Kind::Google => {
            apps.google_client_id = client_id.unwrap_or(apps.google_client_id);
            apps.google_client_secret = client_secret.unwrap_or(apps.google_client_secret);
        }
        _ => {
            apps.dropbox_app_key = client_id.unwrap_or(apps.dropbox_app_key);
            apps.dropbox_app_secret = client_secret.unwrap_or(apps.dropbox_app_secret);
        }
    }
    let endpoints = vinkje_daemon::Endpoints::from_env();
    let (url, pending) = vinkje_daemon::signin::Pending::begin(kind, "", &apps, &endpoints).await?;
    eprintln!("Finish signing in in your browser. If it did not open, go to:\n\n  {url}\n");
    open_in_browser(&url);
    let signed = pending.finish(Duration::from_secs(600)).await?;
    match signed.credential {
        vinkje_daemon::signin::Credential::Oauth { tokens } => {
            // Only the token goes to standard output, so it can be piped.
            println!("{}", tokens.refresh_token.unwrap_or_default());
            Ok(())
        }
        _ => Err("unexpected kind of sign-in".into()),
    }
}

fn parse_setting(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()))
}

async fn run(cli: Cli) -> Result<(), String> {
    let as_json = cli.json;
    let show = |v: &Value| println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    let rpc = |e: RpcError| e.message;
    match cli.command {
        Command::Token { service, client_id, client_secret } => return token(&service, client_id, client_secret).await,
        Command::Folio(cmd) => return folio::run(cmd).await,
        Command::Service(ServiceCommand::Run) => {
            let status = std::process::Command::new(daemon_binary()).status().map_err(|e| format!("vinkjed could not be started: {e}"))?;
            return if status.success() { Ok(()) } else { Err("the service stopped with an error".into()) };
        }
        Command::Service(ServiceCommand::Stop) => {
            return match connect(false).await {
                Ok(c) => c.call("shutdown", json!({})).await.map(|_| println!("Stopped.")).map_err(rpc),
                Err(_) => {
                    println!("The service was not running.");
                    Ok(())
                }
            };
        }
        _ => {}
    }
    let client = connect(true).await?;
    match cli.command {
        Command::Service(ServiceCommand::Start) => println!("The service is running."),
        Command::Status { path: Some(path) } => {
            let v = client.call("status", json!({"path": absolute(&path)})).await.map_err(rpc)?;
            if as_json { show(&v) } else { println!("{}", state_words(v["state"].as_str().unwrap_or(""))) }
        }
        Command::Status { path: None } | Command::Account(AccountCommand::List) => {
            let v = client.call("status", json!({})).await.map_err(rpc)?;
            if as_json { show(&v) } else { print_accounts(&v) }
        }
        Command::Account(AccountCommand::Add { kind, server, name, folder, remote_root, drive_id, user, app_password, refresh_token, mode }) => {
            let params = json!({"kind": kind, "server": server, "name": name, "folder": folder.map(|f| absolute(&f)), "remote_root": remote_root, "drive_id": drive_id, "user": user, "app_password": app_password, "refresh_token": refresh_token, "mode": mode});
            let v = sign_in(&client, "account.add", params).await.map_err(rpc)?;
            folio::refresh_if_installed(&client).await;
            if as_json {
                show(&v)
            } else {
                let a = &v["account"];
                println!("Signed in as {}. Syncing {} to {}", a["user"].as_str().unwrap_or("?"), a["service"].as_str().unwrap_or(""), a["folder"].as_str().unwrap_or(""));
            }
        }
        Command::Account(AccountCommand::Signin { account }) => {
            let v = sign_in(&client, "account.reauth", json!({"account": account})).await.map_err(rpc)?;
            if as_json { show(&v) } else { println!("Signed in again.") }
        }
        Command::Account(AccountCommand::Remove { account }) => {
            let v = client.call("account.remove", json!({"account": account})).await.map_err(rpc)?;
            folio::refresh_if_installed(&client).await;
            if as_json {
                show(&v)
            } else if v["files_kept"] == true {
                println!("Removed. The files in {} stay on this device.", v["folder"].as_str().unwrap_or(""));
            } else {
                println!("Removed.");
            }
        }
        Command::Account(AccountCommand::Info { account }) => {
            let v = client.call("account.info", json!({"account": account})).await.map_err(rpc)?;
            if as_json {
                show(&v)
            } else {
                println!("{} {}", v["name"].as_str().unwrap_or(""), v["email"].as_str().unwrap_or(""));
                if let Some(used) = v["used"].as_u64() {
                    match v["total"].as_u64() {
                        Some(total) => println!("{} of {} used", human_bytes(used), human_bytes(total)),
                        None => println!("{} used", human_bytes(used)),
                    }
                }
            }
        }
        Command::Tree { account, path } => {
            let v = client.call("selection.tree", json!({"account": account, "path": path})).await.map_err(rpc)?;
            if as_json {
                show(&v)
            } else {
                for n in v["items"].as_array().cloned().unwrap_or_default() {
                    let mark = match n["selection"].as_str().unwrap_or("") {
                        "included" => "[x]",
                        "excluded" => "[ ]",
                        "partial" => "[-]",
                        _ => "[?]",
                    };
                    let slash = if n["is_folder"] == true { "/" } else { "" };
                    println!("{mark} {}{slash}  {}", n["name"].as_str().unwrap_or(""), human_bytes(n["size"].as_u64().unwrap_or(0)));
                }
            }
        }
        Command::Select(t) => {
            let mut p = target_params(&t);
            p["selected"] = json!(true);
            client.call("selection.set", p).await.map_err(rpc)?;
            println!("Syncing to this device again.");
        }
        Command::Deselect(t) => {
            let mut p = target_params(&t);
            p["selected"] = json!(false);
            client.call("selection.set", p).await.map_err(rpc)?;
            println!("No longer synced to this device. It stays on the server.");
        }
        Command::Answer { target, answer } => {
            let mut p = target_params(&target);
            p["sync"] = json!(answer == "yes");
            client.call("selection.answer", p).await.map_err(rpc)?;
        }
        Command::Pause { account } => {
            client.call("pause", json!({"account": account})).await.map_err(rpc)?;
            println!("Paused.");
        }
        Command::Resume { account } => {
            client.call("resume", json!({"account": account})).await.map_err(rpc)?;
            println!("Resumed.");
        }
        Command::Sync { account } => {
            client.call("sync", json!({"account": account})).await.map_err(rpc)?;
        }
        Command::ShareLink { target, copy } => {
            let v = match client.call("share_link", target_params(&target)).await {
                Ok(v) => v,
                Err(e) => {
                    if copy {
                        notify(&e.message);
                    }
                    return Err(e.message);
                }
            };
            let url = v["url"].as_str().unwrap_or("");
            if copy {
                if to_clipboard(url) {
                    notify("Link copied.");
                } else {
                    notify(url);
                }
            }
            if as_json { show(&v) } else { println!("{url}") }
        }
        Command::Pin(t) => {
            client.call("pin", target_params(&t)).await.map_err(rpc)?;
        }
        Command::Free(t) => {
            let v = client.call("free", target_params(&t)).await.map_err(rpc)?;
            if as_json { show(&v) } else { println!("Freed {} files.", v["freed"].as_u64().unwrap_or(0)) }
        }
        Command::Activity { limit } => {
            let v = client.call("activity", json!({"limit": limit})).await.map_err(rpc)?;
            if as_json {
                show(&v)
            } else {
                for a in v["items"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "{:>16}  {:<12} {}  {}",
                        ago(a["time"].as_i64().unwrap_or(0)),
                        a["kind"].as_str().unwrap_or(""),
                        a["local_path"].as_str().unwrap_or(""),
                        a["detail"].as_str().unwrap_or("")
                    );
                }
            }
        }
        Command::Conflicts => {
            let v = client.call("conflicts", json!({})).await.map_err(rpc)?;
            if as_json {
                show(&v)
            } else {
                let items = v["items"].as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    println!("No conflicts.");
                }
                for c in items {
                    println!("{}\n    the other version was kept as {}", c["local_path"].as_str().unwrap_or(""), c["kept_as"].as_str().unwrap_or(""));
                }
            }
        }
        Command::Problems => {
            let v = client.call("problems", json!({})).await.map_err(rpc)?;
            if as_json {
                show(&v)
            } else {
                let items = v["items"].as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    println!("No problems.");
                }
                for p in items {
                    println!("{}\n    {}", p["local_path"].as_str().unwrap_or(""), p["message"].as_str().unwrap_or(""));
                }
            }
        }
        Command::ConfirmDeletes { account } => {
            client.call("confirm_deletes", json!({"account": account})).await.map_err(rpc)?;
        }
        Command::Config(cmd) => {
            let current = client.call("settings.get", json!({})).await.map_err(rpc)?;
            let v = match cmd {
                ConfigCommand::Show => current,
                ConfigCommand::Set { key, value } => {
                    let group = if current["apps"].get(&key).is_some() { "apps" } else { "settings" };
                    let value = if group == "apps" { Value::String(value) } else { parse_setting(&value) };
                    client.call("settings.set", json!({group: {key: value}})).await.map_err(rpc)?
                }
                ConfigCommand::Ignore { pattern } => {
                    let mut list: Vec<Value> = current["settings"]["ignore"].as_array().cloned().unwrap_or_default();
                    if !list.contains(&json!(pattern)) {
                        list.push(json!(pattern));
                    }
                    client.call("settings.set", json!({"settings": {"ignore": list}})).await.map_err(rpc)?
                }
                ConfigCommand::Unignore { pattern } => {
                    let list: Vec<Value> = current["settings"]["ignore"].as_array().cloned().unwrap_or_default().into_iter().filter(|p| p != &json!(pattern)).collect();
                    client.call("settings.set", json!({"settings": {"ignore": list}})).await.map_err(rpc)?
                }
            };
            if as_json {
                show(&v)
            } else {
                for group in ["settings", "apps"] {
                    for (k, val) in v[group].as_object().cloned().unwrap_or_default() {
                        let shown = if k.ends_with("secret") && val.as_str().is_some_and(|s| !s.is_empty()) { json!("(set)") } else { val };
                        println!("{k} = {shown}");
                    }
                }
                println!("# sign-ins are kept in {}", v["secret_store"].as_str().unwrap_or(""));
                println!("# file: {}", v["config_file"].as_str().unwrap_or(""));
            }
        }
        Command::Watch => {
            let mut events = client.subscribe().await.map_err(rpc)?;
            loop {
                match events.recv().await {
                    Ok(e) => println!("{}", serde_json::to_string(&json!({"event": e.event, "params": e.params})).unwrap_or_default()),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return Err("the service went away".into()),
                }
            }
        }
        Command::Token { .. } | Command::Folio(_) | Command::Service(_) => {}
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}
