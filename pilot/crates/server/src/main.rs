#![forbid(unsafe_code)]

mod cancel;
mod context;
mod errors;
mod exec;
mod files;
mod logging;
mod logs;
mod procs;
mod protocol;
mod services;
mod sysinfo;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use pilot_proto::config::{config_dir, server_config_path};
use pilot_proto::transport::boxed;
use pilot_proto::{handshake_responder, Identity};
use tokio::net::TcpListener;

use crate::context::{ServerContext, TransportKind};

#[derive(Parser, Debug)]
#[command(
    name = "pilotd",
    version,
    about = "Managed-server daemon for pilot: SSH stdio and direct Noise transports"
)]
struct Cli {
    /// Configuration file (default: ~/.config/pilot/server.json).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Serve one connection over stdin/stdout (used by `ssh host pilotd --stdio`).
    #[arg(long)]
    stdio: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Listen on TCP and secure each connection with Noise XX.
    Serve {
        /// Override the configured listen address.
        #[arg(long, value_name = "ADDR:PORT")]
        listen: Option<String>,
        /// Accept exactly one connection, then exit (useful for tests).
        #[arg(long)]
        once: bool,
    },
    /// Generate a server identity keypair.
    Keygen {
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.clone().unwrap_or_else(server_config_path);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start async runtime")?;

    match cli.command {
        Some(Command::Keygen { out, force }) => {
            let out = out.unwrap_or_else(|| config_dir().join("server.key"));
            let identity = Identity::generate()?;
            identity.save(&out, force)?;
            println!(
                "wrote {} (fingerprint {})",
                out.display(),
                identity.fingerprint()
            );
            Ok(())
        }
        Some(Command::Serve { listen, once }) => {
            runtime.block_on(run_serve(config_path, listen, once))
        }
        None if cli.stdio => runtime.block_on(run_stdio(config_path)),
        None => {
            let mut command = Cli::command();
            command.print_help()?;
            println!();
            Ok(())
        }
    }
}

fn load_context(config_path: &std::path::Path) -> Result<std::sync::Arc<ServerContext>> {
    let (config, identity) = ServerContext::load(config_path)?;
    if config.authorized_clients.is_empty() {
        log_warn!(
            "no authorized_clients in {}; direct connections will be rejected",
            config_path.display()
        );
    }
    Ok(ServerContext::new(config, identity))
}

async fn run_stdio(config_path: PathBuf) -> Result<()> {
    let ctx = load_context(&config_path)?;
    log_info!(
        "pilotd {} serving one stdio connection (ssh transport)",
        env!("CARGO_PKG_VERSION")
    );
    let stream = boxed(tokio::io::join(tokio::io::stdin(), tokio::io::stdout()));
    if let Err(err) = protocol::run(stream, ctx).await {
        log_warn!("stdio connection ended: {err:#}");
        return Err(err);
    }
    Ok(())
}

async fn run_serve(config_path: PathBuf, listen: Option<String>, once: bool) -> Result<()> {
    let base = load_context(&config_path)?;
    let listen = listen.unwrap_or_else(|| base.config.listen.clone());
    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("bind {listen}"))?;
    let actual = listener.local_addr().context("local address")?;
    log_info!(
        "pilotd {} listening on {actual} (direct/Noise XX, server key {})",
        env!("CARGO_PKG_VERSION"),
        base.fingerprint()
    );

    let ctx = base.with_transport(TransportKind::Direct);
    if once {
        let (socket, peer) = listener.accept().await.context("accept connection")?;
        log_info!("accepted {peer}");
        handle_direct(socket, ctx).await;
        return Ok(());
    }

    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                log_warn!("accept failed: {err}");
                continue;
            }
        };
        log_info!("accepted {peer}");
        let ctx = ctx.clone();
        tokio::spawn(async move {
            handle_direct(socket, ctx).await;
        });
    }
}

async fn handle_direct(socket: tokio::net::TcpStream, ctx: std::sync::Arc<ServerContext>) {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".into());
    let handshake =
        handshake_responder(socket, &ctx.identity, |key| ctx.config.is_authorized(key)).await;
    match handshake {
        Ok(result) => {
            log_info!(
                "Noise handshake complete with {peer} (client key {})",
                pilot_proto::identity::fingerprint(&result.remote_static)
            );
            if let Err(err) = protocol::run(boxed(result.stream), ctx).await {
                log_warn!("connection from {peer} ended: {err:#}");
            } else {
                log_info!("connection from {peer} closed");
            }
        }
        Err(err) => {
            log_warn!("Noise handshake from {peer} rejected: {err:#}");
        }
    }
}
