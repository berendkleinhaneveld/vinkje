//! Where sign-in secrets are kept: the system's keychain when there is
//! one, and otherwise a file only the user can read.

use std::collections::BTreeMap;
use std::path::PathBuf;

const SERVICE: &str = "vinkje";

#[derive(Clone, Debug)]
pub enum SecretStore {
    Keyring,
    File(PathBuf),
}

/// Keychain calls can block, and on Linux they start their own event loop,
/// so each one runs on a thread of its own.
fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::spawn(f).join().map_err(|_| "the keychain call failed".to_string())
}

impl SecretStore {
    /// `choice` is the `token_store` setting.
    pub fn open(choice: &str, file: PathBuf) -> SecretStore {
        match choice {
            "file" => SecretStore::File(file),
            "keyring" => SecretStore::Keyring,
            _ => {
                // Try the keychain once. A machine without one (a server,
                // a bare window manager without a secret service) uses the
                // file, and the log says so.
                let probe = off_thread(|| match keyring::Entry::new(SERVICE, "probe") {
                    Ok(e) => match e.get_password() {
                        Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
                        Err(e) => Err(e.to_string()),
                    },
                    Err(e) => Err(e.to_string()),
                });
                match probe {
                    Ok(Ok(())) => SecretStore::Keyring,
                    Ok(Err(e)) | Err(e) => {
                        tracing::info!("no system keychain ({e}), so sign-ins are kept in {}", file.display());
                        SecretStore::File(file)
                    }
                }
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            SecretStore::Keyring => "the system keychain".into(),
            SecretStore::File(p) => p.display().to_string(),
        }
    }

    fn read_file(path: &PathBuf) -> Result<BTreeMap<String, String>, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{} is damaged: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn write_file(path: &PathBuf, map: &BTreeMap<String, String>) -> Result<(), String> {
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        let tmp = path.with_extension("new");
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp).map_err(err)?;
            use std::io::Write;
            f.write_all(&serde_json::to_vec_pretty(map).unwrap_or_default()).map_err(err)?;
            f.sync_all().map_err(err)?;
        }
        std::fs::rename(&tmp, path).map_err(err)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, String> {
        match self {
            SecretStore::File(path) => Ok(Self::read_file(path)?.remove(key)),
            SecretStore::Keyring => {
                let key = key.to_string();
                off_thread(move || match keyring::Entry::new(SERVICE, &key).and_then(|e| e.get_password()) {
                    Ok(v) => Ok(Some(v)),
                    Err(keyring::Error::NoEntry) => Ok(None),
                    Err(e) => Err(format!("the keychain refused: {e}")),
                })?
            }
        }
    }

    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        match self {
            SecretStore::File(path) => {
                let mut map = Self::read_file(path)?;
                map.insert(key.to_string(), value.to_string());
                Self::write_file(path, &map)
            }
            SecretStore::Keyring => {
                let (key, value) = (key.to_string(), value.to_string());
                off_thread(move || keyring::Entry::new(SERVICE, &key).and_then(|e| e.set_password(&value)).map_err(|e| format!("the keychain refused: {e}")))?
            }
        }
    }

    pub fn delete(&self, key: &str) -> Result<(), String> {
        match self {
            SecretStore::File(path) => {
                let mut map = Self::read_file(path)?;
                if map.remove(key).is_some() {
                    Self::write_file(path, &map)?;
                }
                Ok(())
            }
            SecretStore::Keyring => {
                let key = key.to_string();
                off_thread(move || match keyring::Entry::new(SERVICE, &key).and_then(|e| e.delete_credential()) {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(e) => Err(format!("the keychain refused: {e}")),
                })?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_store_keeps_secrets_private() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secrets.json");
        let s = SecretStore::open("file", file.clone());
        assert_eq!(s.get("a").unwrap(), None);
        s.set("a", "one").unwrap();
        s.set("b", "two").unwrap();
        s.set("a", "three").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("three"));
        s.delete("a").unwrap();
        s.delete("a").unwrap();
        assert_eq!(s.get("a").unwrap(), None);
        assert_eq!(s.get("b").unwrap().as_deref(), Some("two"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
