//! The configuration file and where Vinkje keeps its things.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The folders Vinkje uses. `VINKJE_HOME` puts everything in one folder,
/// which the tests and portable setups use.
#[derive(Clone, Debug)]
pub struct Dirs {
    pub config: PathBuf,
    pub data: PathBuf,
    pub home: PathBuf,
}

impl Dirs {
    pub fn discover() -> Self {
        let base = directories::BaseDirs::new();
        let home = base.as_ref().map(|b| b.home_dir().to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        if let Some(one) = std::env::var_os("VINKJE_HOME") {
            let one = PathBuf::from(one);
            return Dirs { config: one.clone(), data: one, home };
        }
        // On macOS everything lives in the app group container, so that
        // the sandboxed File Provider extension can reach what it needs.
        if cfg!(target_os = "macos") {
            let group = home.join("Library/Group Containers").join(vinkje_ipc::APP_GROUP);
            return Dirs { config: group.clone(), data: group, home };
        }
        match base {
            Some(b) => Dirs { config: b.config_dir().join("vinkje"), data: b.data_local_dir().join("vinkje"), home },
            None => Dirs { config: PathBuf::from(".vinkje"), data: PathBuf::from(".vinkje"), home },
        }
    }

    pub fn at(one: &Path) -> Self {
        Dirs { config: one.to_path_buf(), data: one.to_path_buf(), home: one.to_path_buf() }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    pub fn db_file(&self, account: &str) -> PathBuf {
        self.data.join("accounts").join(format!("{account}.db"))
    }

    pub fn fp_staging(&self, account: &str) -> PathBuf {
        self.data.join("fp-staging").join(account)
    }

    pub fn log_file(&self) -> PathBuf {
        self.data.join("vinkjed.log")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// How often to ask a service that cannot announce changes itself.
    pub poll_seconds: u64,
    /// In kB per second. Zero is unlimited.
    pub upload_limit_kbps: u64,
    pub download_limit_kbps: u64,
    /// Patterns added to the built-in ignore list.
    pub ignore: Vec<String>,
    /// `auto`, `keyring` or `file`.
    pub token_store: String,
    /// A new top-level folder larger than this waits for a yes. Zero turns
    /// the question off.
    pub big_folder_mb: u64,
    /// File transfers that run at the same time.
    pub transfers: usize,
    pub paused: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { poll_seconds: 30, upload_limit_kbps: 0, download_limit_kbps: 0, ignore: Vec::new(), token_store: "auto".into(), big_folder_mb: 0, transfers: 4, paused: false }
    }
}

/// The app registrations used to sign in to Google and Dropbox. Empty
/// values fall back to what the build was given, if anything.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Apps {
    pub google_client_id: String,
    pub google_client_secret: String,
    pub dropbox_app_key: String,
    pub dropbox_app_secret: String,
}

fn or_built_in(value: &str, env: &str, built_in: Option<&'static str>) -> String {
    if !value.is_empty() {
        return value.to_string();
    }
    std::env::var(env).ok().filter(|v| !v.is_empty()).or(built_in.map(str::to_string)).unwrap_or_default()
}

impl Apps {
    /// The values in force: the configuration file, then the environment,
    /// then what the build was given.
    pub fn resolved(&self) -> Apps {
        Apps {
            google_client_id: or_built_in(&self.google_client_id, "VINKJE_GOOGLE_CLIENT_ID", option_env!("VINKJE_GOOGLE_CLIENT_ID")),
            google_client_secret: or_built_in(&self.google_client_secret, "VINKJE_GOOGLE_CLIENT_SECRET", option_env!("VINKJE_GOOGLE_CLIENT_SECRET")),
            dropbox_app_key: or_built_in(&self.dropbox_app_key, "VINKJE_DROPBOX_APP_KEY", option_env!("VINKJE_DROPBOX_APP_KEY")),
            dropbox_app_secret: or_built_in(&self.dropbox_app_secret, "VINKJE_DROPBOX_APP_SECRET", option_env!("VINKJE_DROPBOX_APP_SECRET")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Nextcloud,
    Dropbox,
    Google,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "nextcloud" => Some(Kind::Nextcloud),
            "dropbox" => Some(Kind::Dropbox),
            "google" | "gdrive" | "google-drive" | "googledrive" => Some(Kind::Google),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Nextcloud => "Nextcloud",
            Kind::Dropbox => "Dropbox",
            Kind::Google => "Google Drive",
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Kind::Nextcloud => "nextcloud",
            Kind::Dropbox => "dropbox",
            Kind::Google => "google",
        }
    }
}

/// How an account's files exist on this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// A plain folder that Vinkje keeps in sync.
    Folder,
    /// The system owns the files and asks for them as needed (macOS).
    FileProvider,
}

impl Mode {
    pub fn default_for_platform() -> Mode {
        if cfg!(target_os = "macos") { Mode::FileProvider } else { Mode::Folder }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountConfig {
    pub id: String,
    pub kind: Kind,
    /// What the user sees: "Nextcloud", "Dropbox (work)".
    pub name: String,
    pub mode: Mode,
    /// The local folder. In file provider mode, where the system shows it.
    pub folder: PathBuf,
    /// Who is signed in, for display.
    #[serde(default)]
    pub user: String,
    /// Nextcloud: the server address.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// Nextcloud: the login name, which can differ from the display name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub login: String,
    /// Nextcloud: sync only this folder of the account.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_root: String,
    /// Google: a shared drive instead of "My Drive".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_id: Option<String>,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
    pub apps: Apps,
    #[serde(rename = "account")]
    pub accounts: Vec<AccountConfig>,
}

impl Config {
    pub fn load(file: &Path) -> Result<Config, String> {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{} cannot be read: {e}", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{} cannot be read: {e}", file.display())),
        }
    }

    /// Writes the file beside the old one and swaps it in, so a crash
    /// leaves one of the two whole.
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = file.with_extension("toml.new");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, file)
    }

    /// An id for a new account: `dropbox`, then `dropbox-2`, and so on.
    pub fn free_id(&self, kind: Kind) -> String {
        let taken = |id: &str| self.accounts.iter().any(|a| a.id == id);
        let base = kind.word();
        if !taken(base) {
            return base.to_string();
        }
        (2..).map(|n| format!("{base}-{n}")).find(|id| !taken(id)).unwrap_or_default()
    }

    /// A folder for a new account that no other account uses.
    pub fn free_folder(&self, home: &Path, kind: Kind) -> PathBuf {
        let taken = |p: &Path| self.accounts.iter().any(|a| a.folder == p) || p.exists();
        let first = home.join("Vinkje").join(kind.label());
        if !taken(&first) {
            return first;
        }
        (2..).map(|n| home.join("Vinkje").join(format!("{} {n}", kind.label()))).find(|p| !taken(p)).unwrap_or(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_round_trips_and_a_missing_file_is_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        assert_eq!(Config::load(&file).unwrap(), Config::default());
        let mut c = Config::default();
        c.settings.upload_limit_kbps = 500;
        c.settings.ignore = vec!["*.bak".into()];
        c.accounts.push(AccountConfig {
            id: c.free_id(Kind::Nextcloud),
            kind: Kind::Nextcloud,
            name: "Nextcloud".into(),
            mode: Mode::Folder,
            folder: c.free_folder(dir.path(), Kind::Nextcloud),
            user: "Beer".into(),
            server: "https://cloud.example".into(),
            login: "beer".into(),
            remote_root: String::new(),
            drive_id: None,
            paused: false,
        });
        c.save(&file).unwrap();
        assert_eq!(Config::load(&file).unwrap(), c);
        assert_eq!(c.free_id(Kind::Nextcloud), "nextcloud-2");
        assert_eq!(c.free_folder(dir.path(), Kind::Nextcloud), dir.path().join("Vinkje/Nextcloud 2"));
        std::fs::write(&file, "settings = 3").unwrap();
        assert!(Config::load(&file).is_err());
    }
}
