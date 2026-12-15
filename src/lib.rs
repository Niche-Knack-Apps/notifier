//! Notifier: a small Webmention server for a Markdown site. It tells other sites when your pages link
//! theirs, and emails you when theirs link yours, so you can choose which comments appear with your
//! posts. See SPEC.md for the conventions it follows.

pub mod app;
pub mod db;
pub mod fetch;
pub mod log;
pub mod mail;
pub mod page;
pub mod send;
pub mod service;
pub mod util;
pub mod web;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

use crate::app::App;

/// Makes TLS use the `ring` crypto library. Call once, before anything connects.
///
/// rustls marks `ring` as lacking post-quantum key exchange. The other choice, `aws-lc-rs`, needs
/// CMake and more to build the static binaries; classic key exchange is fine for public notices.
#[allow(deprecated)]
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Starts the background work: checking notices that came in, sending this site's notices, and
/// forgetting what has expired.
pub fn spawn_workers(app: &Arc<App>) {
    tokio::spawn(app.clone().run_checks());
    tokio::spawn(send::run(app.clone()));
    let sweeper = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = sweeper.store.sweep() {
                log::warn(&format!("Tidying the database failed: {e}"));
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

/// Serves the web side until `shutdown` finishes.
pub async fn serve(
    app: Arc<App>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let router = web::router(app).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}
