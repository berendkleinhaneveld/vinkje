//! Runs the mock Nextcloud, Dropbox and Google Drive server on its own,
//! for trying Vinkje without an account and for the plugin tests.
//!
//! It prints its address. Start the service with `VINKJE_DEV_SERVER` set
//! to that address; the Nextcloud server address is `<address>/nc`, the
//! login name `beer` and the app password `app-pass`.

use vinkje_testkit::MockServer;

#[tokio::main]
async fn main() {
    let server = MockServer::start().await;
    server.cloud.put("Welcome.txt", b"This file lives on the mock server.\n");
    server.cloud.put("Documents/notes.txt", b"Some notes.\n");
    server.cloud.put("Photos/2026/holiday.jpg", &[0xff, 0xd8, 0xff, 0xe0]);
    println!("{}", server.base);
    let _ = tokio::signal::ctrl_c().await;
}
