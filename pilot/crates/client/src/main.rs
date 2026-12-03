#![forbid(unsafe_code)]

mod cli;
mod transport;
mod tui;

use anyhow::{Context, Result};
use clap::Parser;
use pilot_proto::config::ClientConfig;

use crate::cli::{Cli, Command};

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli::config_path(&cli);
    let identity_path = cli::identity_path(&cli);

    match cli.command {
        None => {
            let config = ClientConfig::load(&config_path)?;
            let identity = cli::load_identity(&identity_path)?;
            let fingerprint = identity.fingerprint();
            let runtime = runtime()?;
            runtime.block_on(tui::run(config_path, config, identity, fingerprint))
        }
        Some(Command::Keygen { out, force }) => {
            let out = out.unwrap_or(identity_path);
            cli::keygen(Some(out), force)
        }
        Some(Command::Fingerprint { key }) => {
            let key = key.unwrap_or(identity_path);
            cli::fingerprint(Some(key))
        }
        Some(Command::Profiles { command }) => cli::profiles(&config_path, command),
        Some(Command::Trust {
            profile,
            yes,
            fingerprint,
        }) => {
            let identity = cli::load_identity(&identity_path)?;
            let runtime = runtime()?;
            runtime.block_on(cli::trust(
                &config_path,
                &profile,
                &identity,
                yes,
                fingerprint.as_deref(),
            ))
        }
        Some(Command::Moduled { command }) => {
            let identity = cli::load_identity(&identity_path)?;
            let runtime = runtime()?;
            runtime.block_on(cli::moduled(&config_path, &identity, command))
        }
        Some(Command::Probe { profile, yes }) => {
            let identity = cli::load_identity(&identity_path)?;
            let runtime = runtime()?;
            runtime.block_on(cli::probe(&config_path, &profile, &identity, yes))
        }
        Some(Command::Run {
            profile,
            yes,
            command,
        }) => {
            if command.is_empty() {
                anyhow::bail!("no command provided (use: pilot run PROFILE -- COMMAND)");
            }
            let identity = cli::load_identity(&identity_path)?;
            let runtime = runtime()?;
            let code = runtime.block_on(cli::run(
                &config_path,
                &profile,
                &identity,
                yes,
                &command.join(" "),
            ))?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start async runtime")
}
