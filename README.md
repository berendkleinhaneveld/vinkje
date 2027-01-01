# Vinkje

Vinkje keeps folders on your computer in sync with **Nextcloud**, **Dropbox**
and **Google Drive**. It is written in Rust, without `unsafe` code, and is
free software under the MIT or Apache-2.0 license, at your choice.

"Vinkje" is Dutch for the little tick that says a file is synced. It also
means little finch.

## What it does

- Two-way sync of a folder per account, with as many accounts as you like.
- **Selective sync** for every service: choose which folders come to this
  device. Unticking a folder removes it here and keeps it on the server.
- Files changed in two places are never merged or dropped: both versions
  are kept side by side and listed for you.
- Deleted files go to the trash, and a sync that would delete a large part
  of a folder stops and asks first.
- Share links from the file manager's right-click menu.
- Upload and download limits, ignore patterns, pause and resume.
- A tray icon and settings window, a command line tool, and plugins for
  Finder, Folio (Omarchy), GNOME Files and Dolphin.
- No telemetry, and no server of Vinkje's own: your computer talks to the
  service directly.

## Status

This is a first version. Read this table before you trust it with files
you have no other copy of.

| Part | State |
| --- | --- |
| Sync engine | Tested by automated tests, including runs with random changes and injected failures. |
| Nextcloud, Dropbox, Google Drive | Tested against mock servers that imitate each service. CI also runs against a real Nextcloud server, and against real Dropbox and Google accounts once test accounts are set up. |
| Linux, plain folder | Tested in CI on x86_64 and ARM64. |
| Folio and GNOME Files plugins | Their commands and socket client are tested in CI. Not yet tried inside Folio or GNOME Files. |
| Dolphin plugin | Compiled in CI. Not yet tried inside Dolphin. |
| Tray icon and settings window | Compiled in CI on every platform. The window's interface was tried in a browser with a stand-in service. |
| macOS with Finder (files on demand) | The Swift extension is compiled in CI. It has not yet run on a Mac: that needs a signed build. |
| Windows | Builds and passes the tests in CI. **Never tried on a real Windows machine.** Syncs a plain folder; there are no online-only files or Explorer icons on Windows yet. |

Known gaps: on Google Drive, "Shared with me" is not synced (My Drive and
shared drives are). On Nextcloud, changes are found by asking the server
every 30 seconds, not by push.

## Install

### Arch Linux and Omarchy (x86_64 and ARM64)

```sh
git clone https://github.com/berendkleinhaneveld/vinkje
cd vinkje/platform/linux/arch
makepkg -si
systemctl --user enable --now vinkjed
vinkje folio install        # on Omarchy: adds Vinkje to Folio
```

### From source, anywhere

You need [Rust](https://rustup.rs). The app also needs WebKitGTK on Linux
(`libwebkit2gtk-4.1-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`).

```sh
cargo build --release                 # vinkjed and vinkje
cargo build --release -p vinkje-app   # the tray icon and window
```

Installers for Linux, macOS and Windows are built by the release workflow
when a version is tagged.

## Use

```sh
vinkje account add nextcloud --server cloud.example.org
vinkje status
vinkje tree nextcloud                 # what is selected for this device
vinkje deselect ~/Vinkje/Nextcloud/Photos
vinkje share-link ~/Vinkje/Nextcloud/report.pdf
vinkje pause
vinkje --help
```

`vinkje` starts the background service when it is not running. The tray
app does the same things in a window.

### Google Drive and Dropbox

Vinkje does not come with an app registration for Google or Dropbox, so
you use your own. Create an OAuth client of type "Desktop app" in the
Google Cloud console with the Drive API enabled, or an app with "Full
Dropbox" access in the Dropbox App Console with the redirect address
`http://127.0.0.1:47650/callback`. Then:

```sh
vinkje config set google_client_id     <id>
vinkje config set google_client_secret <secret>
vinkje account add google

vinkje config set dropbox_app_key <key>
vinkje account add dropbox
```

### Where things are

| | Linux | macOS |
| --- | --- | --- |
| Synced folders | `~/Vinkje/<service>` | in Finder's sidebar |
| Settings | `~/.config/vinkje/config.toml` | the app group container |
| State | `~/.local/share/vinkje/` | the app group container |
| Sign-ins | the system keyring, or `secrets.json` (readable only by you) when there is none | the keychain |

## How it is built

```
crates/
  vinkje-backend            what a service must be able to do, HTTP and OAuth helpers
  vinkje-nextcloud          WebDAV, chunked upload, login flow
  vinkje-dropbox            Dropbox API v2
  vinkje-gdrive             Google Drive API v3
  vinkje-core               the sync engine: state database, reconciler, executor
  vinkje-store-folder       a plain folder as the local side, with file watching
  vinkje-store-fileprovider the service side of the macOS extension
  vinkje-ipc                the socket protocol (docs/protocol.md)
  vinkje-daemon             vinkjed, the background service
  vinkje-cli                vinkje, the command line tool and the Folio plugin
  vinkje-app                the tray icon and settings window (Tauri)
  vinkje-testkit            mock servers and the tests against real services
platform/
  macos                     the File Provider extension (Swift) and its build script
  linux                     plugins for GNOME Files and Dolphin, systemd unit, Arch package
```

The engine compares three trees per account: the local files, the remote
files, and both as they were after the last sync. A reconciler turns the
differences into a plan without touching anything, and an executor carries
the plan out one step at a time, recording each step in SQLite, so a crash
or a lost connection continues where it stopped.

## Develop

```sh
cargo test                                   # everything but the app
cargo run -p vinkje-testkit --bin vinkje-mock   # a stand-in Nextcloud, Dropbox and Google
sh scripts/test-linux-plugins.sh             # the Folio and Nautilus plugins against a live service
```

To try Vinkje without an account, start `vinkje-mock`, start `vinkjed` with
`VINKJE_DEV_SERVER` set to the address it prints, and add a Nextcloud
account with server `<address>/nc`, user `beer` and app password `app-pass`.

## License

MIT or Apache-2.0, at your choice. See `LICENSE-MIT` and `LICENSE-APACHE`.
