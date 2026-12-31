use std::{net::SocketAddr, path::PathBuf};

use agent_id_cli::presence::server;
use anyhow::{ensure, Context, Result};
use clap::Parser;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(about = "Serve an Agent ID registry and live presence over HTTP")]
struct Args {
    /// Local listener. Use an HTTPS reverse proxy for remote access.
    #[arg(long, env = "AGENT_ID_SERVER_BIND", default_value = "127.0.0.1:7348")]
    bind: SocketAddr,

    /// SQLite database on the server's local disk.
    #[arg(long, env = "AGENT_ID_SERVER_SQLITE_PATH")]
    sqlite_path: PathBuf,

    /// File containing machine-scoped publisher credentials.
    #[arg(long, env = "AGENT_ID_SERVER_CREDENTIALS_FILE")]
    credentials_file: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.bind.ip().is_loopback(),
        "the plaintext HTTP listener must bind to loopback; use an HTTPS reverse proxy for remote access"
    );
    let router = server::routes(&args.sqlite_path, &args.credentials_file)?;
    let listener = TcpListener::bind(args.bind)
        .await
        .with_context(|| format!("bind Agent ID server to {}", args.bind))?;
    eprintln!("Agent ID listening on http://{}", listener.local_addr()?);
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve Agent ID HTTP")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
