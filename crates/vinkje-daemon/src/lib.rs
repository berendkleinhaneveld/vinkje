//! Vinkje's background service. It owns the accounts, keeps them in sync,
//! and answers the command line tool, the app and the file manager
//! adapters over a local socket.

pub mod account;
pub mod config;
pub mod secrets;
pub mod service;
pub mod signin;

use std::path::Path;
use std::sync::Arc;

pub use config::Dirs;
pub use service::Service;
pub use signin::Endpoints;

/// Starts the service and serves clients on `socket` until a client asks
/// it to stop or `until` completes.
pub async fn run(dirs: Dirs, endpoints: Endpoints, socket: &Path, until: impl Future<Output = ()>) -> Result<(), String> {
    let listener = vinkje_ipc::Listener::bind(socket).map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => "Vinkje is already running".to_string(),
        _ => format!("cannot listen on {}: {e}", socket.display()),
    })?;
    let service = Service::start(dirs, endpoints)?;
    let handler = Arc::new(service::ServiceHandler(service.clone()));
    tracing::info!("listening on {}", socket.display());
    let result = tokio::select! {
        r = vinkje_ipc::serve(listener, handler) => r.map_err(|e| e.to_string()),
        _ = service.wait_for_shutdown() => Ok(()),
        _ = until => Ok(()),
    };
    service.stop();
    result
}
