//! The plugin for Folio, the file manager of Omarchy.
//!
//! Folio runs commands and reads the JSON they print (see Folio's
//! `docs/plugins.md`). The plugin is a folder with a manifest whose
//! commands are this program: `vinkje folio poll` and so on. The manifest
//! names the synced folders, so `vinkje folio install` writes it again
//! whenever the accounts change.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde_json::{Value, json};
use vinkje_ipc::Client;

use crate::{absolute, connect};

#[derive(Subcommand)]
pub enum FolioCommand {
    /// Install or update the plugin in ~/.local/share/folio/plugins/vinkje.
    Install,
    /// Remove the plugin.
    Uninstall,
    /// Print the status of the synced folders, for Folio's sidebar.
    Poll,
    /// Print the detail rows for one file.
    Details { path: PathBuf },
    /// Copy a share link for one file or folder.
    Link { path: PathBuf },
    /// Stop syncing a folder to this device.
    Deselect { path: PathBuf },
    /// Free the space of files. They stay visible where the system supports it.
    Free { paths: Vec<PathBuf> },
}

const ICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">
  <path d="M6.5 18.5a4.5 4.5 0 0 1-.6-8.96 6 6 0 0 1 11.7 1.2 3.9 3.9 0 0 1-.6 7.76z"/>
  <path d="M9 13.2l2.2 2.2L15.2 11"/>
</svg>
"##;

fn plugin_dir() -> Result<PathBuf, String> {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))).ok_or("cannot find your home folder")?;
    Ok(data.join("folio/plugins/vinkje"))
}

/// The manifest for the given synced folders.
pub fn manifest(roots: &[String]) -> Value {
    let under: Vec<String> = roots.iter().map(|r| format!("{}/", r.trim_end_matches('/'))).collect();
    json!({
        "folio": 1,
        "requires": ["vinkje"],
        "poll": {"command": ["vinkje", "folio", "poll"], "every": 10},
        "actions": [
            {"id": "link", "label": "Vinkje Link", "menu": "share", "command": ["vinkje", "folio", "link"], "under": under, "single": true, "busy": "Getting a link for %1…"},
            {"id": "deselect", "label": "Stop Syncing to This Device", "command": ["vinkje", "folio", "deselect"], "under": under, "single": true, "types": ["inode/directory"]},
        ],
        "details": {"command": ["vinkje", "folio", "details"], "under": under},
    })
}

fn write_private(path: &Path, content: &[u8]) -> Result<(), String> {
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Folio skips a plugin that anyone else may write to.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

async fn roots(client: &Client) -> Result<Vec<String>, String> {
    let status = client.call("status", json!({})).await.map_err(|e| e.message)?;
    Ok(status["accounts"].as_array().cloned().unwrap_or_default().iter().filter(|a| a["mode"] == "folder").filter_map(|a| a["folder"].as_str().map(str::to_string)).collect())
}

async fn install(client: &Client) -> Result<PathBuf, String> {
    let dir = plugin_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
    }
    let text = serde_json::to_vec_pretty(&manifest(&roots(client).await?)).unwrap_or_default();
    write_private(&dir.join("manifest.json"), &text)?;
    write_private(&dir.join("vinkje.svg"), ICON.as_bytes())?;
    Ok(dir)
}

/// Rewrites the manifest after the accounts changed, where the plugin is
/// installed.
pub async fn refresh_if_installed(client: &Client) {
    if plugin_dir().map(|d| d.join("manifest.json").is_file()).unwrap_or(false) {
        if let Err(e) = install(client).await {
            eprintln!("vinkje: the Folio plugin could not be updated: {e}");
        }
    }
}

/// What the poll prints for the service's status.
pub fn poll_output(status: &Value) -> Value {
    let mut places = Vec::new();
    for a in status["accounts"].as_array().cloned().unwrap_or_default() {
        if a["mode"] != "folder" {
            continue;
        }
        let mut place = json!({"path": a["folder"], "icon": "vinkje.svg"});
        let problems = a["problems"].as_u64().unwrap_or(0);
        let (status, tone): (Value, &str) = match a["phase"].as_str().unwrap_or("") {
            "syncing" | "starting" => (json!("syncing"), "quiet"),
            "paused" => (json!("paused"), "quiet"),
            "offline" => (json!("offline"), "warning"),
            "needs_sign_in" => (json!("sign in again"), "error"),
            "error" => (json!("stopped"), "error"),
            _ if a["deletes_waiting"].as_u64().unwrap_or(0) > 0 => (json!("confirm deletions"), "warning"),
            _ if problems > 0 => (json!(["%1 not synced", problems.to_string()]), "warning"),
            // Up to date is the normal state and says nothing.
            _ => (Value::Null, "quiet"),
        };
        if !status.is_null() {
            place["status"] = status;
            place["tone"] = json!(tone);
        }
        places.push(place);
    }
    json!({"places": places, "actions": ["link", "deselect"]})
}

fn state_row(state: &str) -> &str {
    match state {
        "synced" => "up to date",
        "online_only" => "online only",
        "syncing" => "syncing",
        "excluded" => "not synced to this device",
        "ignored" => "ignored, stays on this device",
        "error" => "could not be synced",
        "paused" => "paused",
        _ => "",
    }
}

fn print(v: &Value) {
    println!("{}", serde_json::to_string(v).unwrap_or_default());
}

pub async fn run(cmd: FolioCommand) -> Result<(), String> {
    match cmd {
        FolioCommand::Install => {
            let client = connect(true).await?;
            let dir = install(&client).await?;
            println!("Installed in {}. Press F5 in Folio.", dir.display());
        }
        FolioCommand::Uninstall => {
            let dir = plugin_dir()?;
            for f in ["manifest.json", "vinkje.svg"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            let _ = std::fs::remove_dir(&dir);
            println!("Removed.");
        }
        // The poll never starts the service and never fails: without the
        // service there is nothing to show.
        FolioCommand::Poll => match connect(false).await {
            Ok(client) => match client.call("status", json!({})).await {
                Ok(status) => print(&poll_output(&status)),
                Err(_) => print(&json!({"places": [], "actions": []})),
            },
            Err(_) => print(&json!({"places": [], "actions": []})),
        },
        FolioCommand::Details { path } => {
            let rows = match connect(false).await {
                Ok(client) => match client.call("status", json!({"path": absolute(&path)})).await {
                    Ok(v) => {
                        let mut rows = Vec::new();
                        let word = state_row(v["state"].as_str().unwrap_or(""));
                        if !word.is_empty() {
                            rows.push(json!(["Vinkje", word]));
                        }
                        if v["state"] == "error" {
                            if let Ok(p) = client.call("problems", json!({"account": v["account"]})).await {
                                if let Some(hit) = p["items"].as_array().and_then(|items| items.iter().find(|i| i["path"] == v["path"])) {
                                    rows.push(json!(["Problem", hit["message"]]));
                                }
                            }
                        }
                        rows
                    }
                    Err(_) => Vec::new(),
                },
                Err(_) => Vec::new(),
            };
            print(&json!(rows));
        }
        FolioCommand::Link { path } => {
            let out = match connect(true).await {
                Ok(client) => match client.call("share_link", json!({"path": absolute(&path)})).await {
                    Ok(v) => json!({"copy": v["url"], "notice": "Link copied."}),
                    Err(e) => json!({"error": e.message}),
                },
                Err(e) => json!({"error": e}),
            };
            print(&out);
        }
        FolioCommand::Deselect { path } => {
            let out = match connect(true).await {
                Ok(client) => match client.call("selection.set", json!({"path": absolute(&path), "selected": false})).await {
                    Ok(_) => json!({"notice": "No longer synced to this device. It stays on the server."}),
                    Err(e) => json!({"error": e.message}),
                },
                Err(e) => json!({"error": e}),
            };
            print(&out);
        }
        FolioCommand::Free { paths } => {
            let client = connect(true).await?;
            let mut freed = 0;
            for p in paths {
                match client.call("free", json!({"path": absolute(&p)})).await {
                    Ok(v) => freed += v["freed"].as_u64().unwrap_or(0),
                    Err(e) => {
                        print(&json!({"error": e.message}));
                        return Ok(());
                    }
                }
            }
            print(&json!({"notice": ["Freed %1 files.", freed.to_string()]}));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_names_the_synced_folders() {
        let m = manifest(&["/home/b/Vinkje/Nextcloud".into(), "/home/b/Vinkje/Dropbox/".into()]);
        assert_eq!(m["folio"], 1);
        assert_eq!(m["details"]["under"], json!(["/home/b/Vinkje/Nextcloud/", "/home/b/Vinkje/Dropbox/"]));
        assert_eq!(m["actions"][0]["menu"], "share");
        assert!(m["poll"]["every"].as_u64().unwrap() >= 5);
    }

    #[test]
    fn the_poll_says_nothing_when_up_to_date_and_speaks_up_otherwise() {
        let status = json!({"accounts": [
            {"mode": "folder", "folder": "/a", "phase": "up_to_date", "problems": 0},
            {"mode": "folder", "folder": "/b", "phase": "needs_sign_in", "problems": 0},
            {"mode": "folder", "folder": "/c", "phase": "up_to_date", "problems": 2},
            {"mode": "file_provider", "folder": "/d", "phase": "syncing"},
        ]});
        let out = poll_output(&status);
        let places = out["places"].as_array().unwrap();
        assert_eq!(places.len(), 3);
        assert!(places[0].get("status").is_none());
        assert_eq!((places[1]["status"].as_str(), places[1]["tone"].as_str()), (Some("sign in again"), Some("error")));
        assert_eq!(places[2]["status"], json!(["%1 not synced", "2"]));
    }
}
