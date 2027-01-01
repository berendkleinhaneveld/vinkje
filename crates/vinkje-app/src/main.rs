//! Vinkje's tray icon and settings window.
//!
//! The app holds no sync logic. It shows what the background service
//! reports and passes on what the user asks for, over the same socket the
//! command line tool uses. The window's interface is the plain HTML,
//! CSS and JavaScript in `ui/`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Mutex;
use vinkje_ipc::Client;

/// The connection to the service, made when first needed and again when
/// the service restarted.
#[derive(Default)]
struct Link {
    client: Mutex<Option<Arc<Client>>>,
}

fn daemon_binary() -> PathBuf {
    let name = if cfg!(windows) { "vinkjed.exe" } else { "vinkjed" };
    std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join(name))).filter(|p| p.is_file()).unwrap_or_else(|| PathBuf::from(name))
}

async fn connect() -> Result<Client, String> {
    let socket = vinkje_ipc::default_socket();
    if let Ok(c) = Client::connect(&socket).await {
        return Ok(c);
    }
    let mut cmd = std::process::Command::new(daemon_binary());
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window.
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn().map_err(|e| format!("The Vinkje service could not be started: {e}"))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(c) = Client::connect(&socket).await {
            return Ok(c);
        }
    }
    Err("The Vinkje service was started but does not answer.".into())
}

impl Link {
    async fn get(&self) -> Result<Arc<Client>, String> {
        let mut slot = self.client.lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let c = Arc::new(connect().await?);
        *slot = Some(c.clone());
        Ok(c)
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Value> {
        for attempt in 0..2 {
            let client = self.get().await.map_err(|e| json!({"code": "unavailable", "message": e}))?;
            match client.call(method, params.clone()).await {
                Err(e) if e.code == "unavailable" && attempt == 0 => {
                    // The service went away. Connect afresh, once.
                    *self.client.lock().await = None;
                }
                Err(e) => return Err(json!({"code": e.code, "message": e.message})),
                Ok(v) => return Ok(v),
            }
        }
        Err(json!({"code": "unavailable", "message": "The Vinkje service does not answer."}))
    }
}

/// Passes a request from the window to the service.
#[tauri::command]
async fn rpc(link: tauri::State<'_, Link>, method: String, params: Option<Value>) -> Result<Value, Value> {
    link.call(&method, params.unwrap_or(Value::Null)).await
}

fn open_with_system(target: &str) -> Result<(), String> {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![target])
    } else if cfg!(windows) {
        ("explorer", vec![target])
    } else {
        ("xdg-open", vec![target])
    };
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Opens a folder in the file manager, or a web page in the browser. Only
/// existing local paths and http(s) addresses are passed on.
#[tauri::command]
fn open(target: String) -> Result<(), String> {
    let is_web = target.starts_with("https://") || target.starts_with("http://");
    if !is_web && !std::path::Path::new(&target).exists() {
        return Err(format!("{target} does not exist"));
    }
    if cfg!(windows) && is_web {
        return std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", &target]).spawn().map(|_| ()).map_err(|e| e.to_string());
    }
    open_with_system(&target)
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().set_title("Choose a folder for Vinkje").pick_folder(move |picked| {
        let _ = tx.send(picked.and_then(|p| p.into_path().ok()));
    });
    rx.await.ok().flatten().map(|p| p.display().to_string())
}

#[tauri::command]
fn autostart_get(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn autostart_set(app: AppHandle, enabled: bool) -> Result<(), String> {
    let auto = app.autolaunch();
    if enabled { auto.enable() } else { auto.disable() }.map_err(|e| e.to_string())
}

/// Looks at the project's releases for a version newer than this one.
/// Answers nothing when there is none, or when the answer cannot be had.
#[tauri::command]
async fn newer_version() -> Option<Value> {
    let resp = vinkje_backend::http::client()
        .get("https://api.github.com/repos/berendkleinhaneveld/vinkje/releases/latest")
        .header("accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    let release: Value = resp.error_for_status().ok()?.json().await.ok()?;
    let tag = release["tag_name"].as_str()?.trim_start_matches('v').to_string();
    let parse = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    if parse(&tag) > parse(env!("CARGO_PKG_VERSION")) { Some(json!({"version": tag, "url": release["html_url"]})) } else { None }
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn phase_words(a: &Value) -> &'static str {
    match a["phase"].as_str().unwrap_or("") {
        "starting" | "syncing" => "syncing",
        "up_to_date" if a["deletes_waiting"].as_u64().unwrap_or(0) > 0 => "waits for you to confirm deletions",
        "up_to_date" if a["problems"].as_u64().unwrap_or(0) > 0 => "some items could not be synced",
        "up_to_date" => "up to date",
        "paused" => "paused",
        "offline" => "cannot reach the server",
        "needs_sign_in" => "sign in again",
        _ => "stopped",
    }
}

/// Builds the tray menu from the service's status.
fn tray_menu(app: &AppHandle, status: Option<&Value>) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    let accounts = status.and_then(|s| s["accounts"].as_array()).cloned().unwrap_or_default();
    if status.is_none() {
        menu.append(&MenuItem::with_id(app, "none", "The Vinkje service is not running", false, None::<&str>)?)?;
    } else if accounts.is_empty() {
        menu.append(&MenuItem::with_id(app, "none", "No accounts yet", false, None::<&str>)?)?;
    }
    for a in &accounts {
        let label = format!("{}: {}", a["name"].as_str().unwrap_or(""), phase_words(a));
        let can_open = a["mode"] == "folder" || cfg!(target_os = "macos");
        menu.append(&MenuItem::with_id(app, format!("open:{}", a["folder"].as_str().unwrap_or("")), label, can_open, None::<&str>)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "window", "Open Vinkje", true, None::<&str>)?)?;
    let paused = status.map(|s| s["paused"] == true).unwrap_or(false);
    menu.append(&MenuItem::with_id(app, if paused { "resume" } else { "pause" }, if paused { "Resume Syncing" } else { "Pause Syncing" }, status.is_some(), None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit Vinkje", true, None::<&str>)?)?;
    Ok(menu)
}

fn tooltip(status: Option<&Value>) -> String {
    let Some(status) = status else { return "Vinkje: the service is not running".into() };
    let accounts = status["accounts"].as_array().cloned().unwrap_or_default();
    if accounts.is_empty() {
        return "Vinkje".into();
    }
    accounts.iter().map(|a| format!("{}: {}", a["name"].as_str().unwrap_or(""), phase_words(a))).collect::<Vec<_>>().join("\n")
}

async fn refresh_tray(app: &AppHandle) {
    let status = app.state::<Link>().call("status", json!({})).await.ok();
    if let Some(tray) = app.tray_by_id("main") {
        if let Ok(menu) = tray_menu(app, status.as_ref()) {
            let _ = tray.set_menu(Some(menu));
        }
        let _ = tray.set_tooltip(Some(tooltip(status.as_ref())));
    }
}

/// Forwards the service's events to the window and keeps the tray current.
async fn follow_events(app: AppHandle) {
    loop {
        refresh_tray(&app).await;
        let link = app.state::<Link>();
        let events = match link.get().await {
            Ok(client) => client.subscribe().await.ok(),
            Err(_) => None,
        };
        let _ = app.emit("vinkje", json!({"event": "connected", "ok": events.is_some()}));
        if let Some(mut events) = events {
            loop {
                match events.recv().await {
                    Ok(e) => {
                        let _ = app.emit("vinkje", json!({"event": e.event, "params": e.params}));
                        // Many changes in a row become one tray update.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        while events.try_recv().is_ok() {}
                        refresh_tray(&app).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            *link.client.lock().await = None;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

fn main() {
    let hidden = std::env::args().any(|a| a == "--hidden");
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .plugin(tauri_plugin_dialog::init())
        .manage(Link::default())
        .invoke_handler(tauri::generate_handler![rpc, open, pick_folder, autostart_get, autostart_set, newer_version])
        .on_window_event(|window, event| {
            // Closing the window leaves Vinkje in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            let mut tray = TrayIconBuilder::with_id("main").tooltip("Vinkje").menu(&tray_menu(&handle, None)?).show_menu_on_left_click(true).on_menu_event(|app, event| {
                let id = event.id.as_ref().to_string();
                match id.as_str() {
                    "window" => show_window(app),
                    "quit" => app.exit(0),
                    "pause" | "resume" => {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = app.state::<Link>().call(&id, json!({})).await;
                            refresh_tray(&app).await;
                        });
                    }
                    other => {
                        if let Some(folder) = other.strip_prefix("open:") {
                            let _ = open_with_system(folder);
                        }
                    }
                }
            });
            if cfg!(target_os = "macos") {
                // A black shape that the menu bar colors itself.
                tray = tray.icon_templated(tauri::image::Image::from_bytes(include_bytes!("../icons/tray-template.png"))?);
            } else if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            if !hidden {
                show_window(&handle);
            }
            tauri::async_runtime::spawn(follow_events(handle));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Vinkje could not start");
}
