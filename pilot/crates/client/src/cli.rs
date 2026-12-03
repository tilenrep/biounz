use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use clap::{Parser, Subcommand};
use pilot_proto::config::{client_config_path, config_dir, ClientConfig, Profile, Transport};
use pilot_proto::identity::{decode_public_key, default_client_key_path, normalize_fingerprint};
use pilot_proto::message::{ModuledActionResult, ModuledStatusResult, Msg, SysInfo};
use pilot_proto::Identity;
use pilot_proto::DEFAULT_DIRECT_PORT;

use crate::transport::{self, Connected};

#[derive(Parser, Debug)]
#[command(
    name = "pilot",
    version,
    about = "Encrypted client and TUI for managing a pilot server"
)]
pub struct Cli {
    /// Client configuration file (default: ~/.config/pilot/client.json).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Client identity key (default: ~/.config/pilot/identity.key).
    #[arg(long, global = true, value_name = "PATH")]
    pub identity: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Connect, print Welcome and SysInfo, then exit.
    Probe {
        profile: String,
        /// Trust and pin a previously unseen server key.
        #[arg(long)]
        yes: bool,
    },
    /// Run one command on the server and stream its output.
    Run {
        profile: String,
        /// Trust and pin a previously unseen server key.
        #[arg(long)]
        yes: bool,
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Generate a client identity keypair.
    Keygen {
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// Print the public key fingerprint of an identity.
    Fingerprint {
        #[arg(long, value_name = "PATH")]
        key: Option<PathBuf>,
    },
    /// Connect, print the server fingerprint and Noise SAS, then pin the key.
    Trust {
        profile: String,
        /// Pin without an interactive prompt.
        #[arg(long)]
        yes: bool,
        /// Pin only if the server fingerprint (hex) matches this value.
        #[arg(long, value_name = "HEX")]
        fingerprint: Option<String>,
    },
    /// Minimal non-interactive profile management.
    Profiles {
        #[command(subcommand)]
        command: ProfilesCommand,
    },
    /// Inspect or manage the `moduled` scheduler on a server.
    Moduled {
        #[command(subcommand)]
        command: ModuledCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum ModuledCommand {
    /// Show daemon state and the parsed `moduled --check` output.
    Status {
        profile: String,
        /// Print the raw ModuledStatusResult as JSON.
        #[arg(long)]
        json: bool,
    },
    Start {
        profile: String,
    },
    Stop {
        profile: String,
    },
    Restart {
        profile: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProfilesCommand {
    /// List saved profiles.
    List,
    /// Add a profile.
    Add(AddProfileArgs),
    /// Remove a profile by name.
    Remove { name: String },
    /// Set or replace a profile's pinned server public key (base64).
    Pin { name: String, key: String },
}

#[derive(clap::Args, Debug)]
pub struct AddProfileArgs {
    #[arg(long)]
    pub name: String,
    #[arg(long, value_name = "HOST")]
    pub ssh_host: Option<String>,
    #[arg(long, value_name = "PORT")]
    pub ssh_port: Option<u16>,
    #[arg(long, value_name = "USER")]
    pub ssh_user: Option<String>,
    #[arg(long, value_name = "PATH")]
    pub ssh_identity: Option<PathBuf>,
    #[arg(long, value_name = "COMMAND")]
    pub remote_command: Option<String>,
    /// Extra ssh argv element; repeat for each argument (e.g. `-o` then
    /// `StrictHostKeyChecking=yes`, or `-J` then `jump`).
    #[arg(long = "ssh-option", value_name = "ARG", allow_hyphen_values = true)]
    pub ssh_options: Vec<String>,
    #[arg(long, value_name = "HOST")]
    pub direct_host: Option<String>,
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_DIRECT_PORT)]
    pub direct_port: u16,
    #[arg(long, value_name = "BASE64")]
    pub server_key: Option<String>,
}

pub fn identity_path(cli: &Cli) -> PathBuf {
    cli.identity
        .clone()
        .unwrap_or_else(|| default_client_key_path(&config_dir()))
}

pub fn config_path(cli: &Cli) -> PathBuf {
    cli.config.clone().unwrap_or_else(client_config_path)
}

pub fn load_identity(path: &Path) -> Result<Identity> {
    Identity::load(path).with_context(|| {
        format!(
            "load client identity {} (run `pilot keygen` first, or pass --identity)",
            path.display()
        )
    })
}

pub fn keygen(out: Option<PathBuf>, force: bool) -> Result<()> {
    let out = out.unwrap_or_else(|| default_client_key_path(&config_dir()));
    let identity = Identity::generate()?;
    identity.save(&out, force)?;
    println!(
        "wrote {} (fingerprint {})",
        out.display(),
        identity.fingerprint()
    );
    Ok(())
}

pub fn fingerprint(key: Option<PathBuf>) -> Result<()> {
    let path = key.unwrap_or_else(|| default_client_key_path(&config_dir()));
    let identity =
        Identity::load(&path).with_context(|| format!("load identity {}", path.display()))?;
    println!("{}", identity.fingerprint());
    println!("public key: {}", identity.public_b64());
    Ok(())
}

pub fn profiles(config_path: &Path, command: ProfilesCommand) -> Result<()> {
    let mut config = ClientConfig::load(config_path)?;
    match command {
        ProfilesCommand::List => {
            if config.profiles.is_empty() {
                println!("no profiles (add one with `pilot profiles add --help`)");
            }
            for profile in &config.profiles {
                let pin = match profile.transport.server_public_key() {
                    Some(key) => decode_public_key(key)
                        .map(|k| pilot_proto::identity::fingerprint(&k))
                        .unwrap_or_else(|_| "invalid-key".into()),
                    None => "-".into(),
                };
                println!(
                    "{}\t{}\t{}\t{}",
                    profile.name,
                    profile.transport.kind(),
                    profile.transport.target(),
                    pin
                );
            }
        }
        ProfilesCommand::Add(args) => {
            if config.find(&args.name).is_some() {
                bail!("profile {} already exists", args.name);
            }
            let ssh = args.ssh_host.is_some();
            let direct = args.direct_host.is_some();
            if ssh == direct {
                bail!("provide exactly one of --ssh-host or --direct-host");
            }
            let transport = if let Some(host) = args.ssh_host {
                Transport::Ssh {
                    host,
                    port: args.ssh_port,
                    user: args.ssh_user,
                    identity: args.ssh_identity,
                    remote_command: args.remote_command,
                    ssh_options: args.ssh_options,
                }
            } else {
                if let Some(key) = &args.server_key {
                    decode_public_key(key).context("--server-key must be base64 X25519")?;
                }
                Transport::Direct {
                    host: args.direct_host.unwrap_or_default(),
                    port: args.direct_port,
                    server_public_key: args.server_key,
                }
            };
            config.upsert(Profile::new(args.name.clone(), transport));
            config.save(config_path)?;
            println!("added profile {}", args.name);
        }
        ProfilesCommand::Remove { name } => {
            if !config.remove(&name) {
                bail!("no profile named {name}");
            }
            config.save(config_path)?;
            println!("removed profile {name}");
        }
        ProfilesCommand::Pin { name, key } => {
            let raw = decode_public_key(&key).context("--key must be base64 X25519")?;
            let profile = config
                .find_mut(&name)
                .with_context(|| format!("no profile named {name}"))?;
            if !matches!(profile.transport, Transport::Direct { .. }) {
                bail!("profile {name} uses ssh and has no pinned server key");
            }
            profile.transport.set_server_public_key(Some(key));
            config.save(config_path)?;
            println!(
                "pinned {} for profile {name}",
                pilot_proto::identity::fingerprint(&raw)
            );
        }
    }
    Ok(())
}

/// Inspect or manage the configured moduled daemon over the same connection
/// and TOFU flow as the rest of the CLI.
pub async fn moduled(
    config_path: &Path,
    identity: &Identity,
    command: ModuledCommand,
) -> Result<()> {
    let (profile, action, json) = match command {
        ModuledCommand::Status { profile, json } => (profile, None, json),
        ModuledCommand::Start { profile } => (profile, Some("start"), false),
        ModuledCommand::Stop { profile } => (profile, Some("stop"), false),
        ModuledCommand::Restart { profile } => (profile, Some("restart"), false),
    };
    let connected = connect(config_path, &profile, identity, false, true).await?;
    let mut conn = connected.conn;
    match action {
        None => {
            let status: ModuledStatusResult = conn.call(Msg::ModuledStatus).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print_moduled_status(&status);
            }
        }
        Some(action) => {
            let result: ModuledActionResult = conn
                .call(Msg::ModuledAction {
                    action: action.to_string(),
                })
                .await?;
            println!("action:  {}", result.action);
            println!("running: {}", result.running);
            if !result.output.is_empty() {
                println!("output:");
                println!("{}", result.output);
            }
        }
    }
    conn.disconnect().await.ok();
    Ok(())
}

fn print_moduled_status(status: &ModuledStatusResult) {
    println!(
        "moduled:  {}",
        if status.running { "running" } else { "stopped" }
    );
    println!("binary:   {}", status.binary);
    println!(
        "service:  {}",
        status.service.as_deref().unwrap_or("(none)")
    );
    println!("check:    exit {}", status.check_exit);
    if !status.summary.is_empty() {
        println!("summary:  {}", status.summary);
    }
    if status.modules.is_empty() {
        println!("modules:  none parsed");
    } else {
        println!("modules:  {}", status.modules.len());
        for module in &status.modules {
            let mut line = format!("  {}", module.name);
            if let Some(next) = &module.next {
                line.push_str(&format!("  next {next}"));
            }
            if let Some(last) = &module.last {
                line.push_str(&format!("  last {last}"));
            }
            if let Some(problem) = &module.problem {
                line.push_str(&format!("  PROBLEM {problem}"));
            }
            println!("{line}");
        }
    }
    if !status.check_output.is_empty() {
        println!("check output:");
        println!("{}", status.check_output);
    }
}

/// TOFU trust flow: connect once, show the server fingerprint and the Noise
/// SAS for that handshake, then pin the key after confirmation.
pub async fn trust(
    config_path: &Path,
    profile_name: &str,
    identity: &Identity,
    yes: bool,
    expected_fingerprint: Option<&str>,
) -> Result<()> {
    let mut config = ClientConfig::load(config_path)?;
    let mut profile = config
        .find(profile_name)
        .with_context(|| format!("no profile named {profile_name}"))?
        .clone();
    if !matches!(profile.transport, Transport::Direct { .. }) {
        bail!("trust is only meaningful for direct Noise profiles");
    }
    // Deliberately ignore any existing pin so this command can re-verify or
    // replace it after an out-of-band check.
    profile.transport.set_server_public_key(None);
    let mut connected = transport::open(&profile, identity, None, true).await?;
    let key = connected
        .server_key
        .clone()
        .context("server did not present a static key")?;
    let fingerprint = pilot_proto::identity::fingerprint(&key);
    let sas = connected
        .sas
        .clone()
        .unwrap_or_else(|| "unavailable".into());
    println!("profile:  {profile_name}");
    println!("server:   {}", profile.transport.target());
    println!("fingerprint: {fingerprint}");
    println!("SAS:      {sas}");
    println!("(compare both values with the server operator out of band)");

    let trusted = if let Some(expected) = expected_fingerprint {
        if normalize_fingerprint(expected) != normalize_fingerprint(&fingerprint) {
            bail!("fingerprint mismatch: server presented {fingerprint}");
        }
        true
    } else if yes {
        true
    } else if std::io::stdin().is_terminal() {
        eprint!("pin this server key? [y/N] ");
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        false
    };
    if !trusted {
        let _ = connected.conn.disconnect().await;
        bail!("server key was not pinned");
    }

    let encoded = B64.encode(&key);
    let stored = config
        .find_mut(profile_name)
        .with_context(|| format!("profile {profile_name} disappeared"))?;
    stored.transport.set_server_public_key(Some(encoded));
    config.save(config_path)?;
    connected.conn.disconnect().await.ok();
    println!("pinned profile {profile_name}");
    Ok(())
}

pub async fn probe(
    config_path: &Path,
    profile_name: &str,
    identity: &Identity,
    yes: bool,
) -> Result<()> {
    let connected = connect(config_path, profile_name, identity, yes, true).await?;
    println!(
        "server:    {} {}",
        connected.welcome.server_version, connected.welcome.os
    );
    println!("hostname:  {}", connected.welcome.hostname);
    println!(
        "capabilities: {}",
        connected.welcome.capabilities.join(", ")
    );
    if let Some(key) = connected.welcome.server_public_key.as_deref() {
        if let Ok(raw) = decode_public_key(key) {
            println!("server key: {}", pilot_proto::identity::fingerprint(&raw));
        }
    }
    let mut conn = connected.conn;
    let info: SysInfo = conn.call(Msg::SysInfo).await?;
    print_sysinfo(&info);
    conn.disconnect().await.ok();
    Ok(())
}

fn print_sysinfo(info: &SysInfo) {
    println!("hostname:  {}", info.hostname);
    println!("os:        {} ({})", info.os, info.arch);
    println!("kernel:    {}", info.kernel);
    println!(
        "uptime:    {}s, load {:.2} {:.2} {:.2}",
        info.uptime_secs, info.load_avg[0], info.load_avg[1], info.load_avg[2]
    );
    println!("cpus:      {}", info.cpu_count);
    println!(
        "memory:    {} MiB total, {} MiB available",
        info.memory_total_kb / 1024,
        info.memory_available_kb / 1024
    );
    for disk in &info.disks {
        println!(
            "disk {}: {}% used, {} GiB free",
            disk.path,
            disk.used_percent,
            disk.available_bytes / (1024 * 1024 * 1024)
        );
    }
}

/// Run one command and return its exit code. Ctrl-C cancels the remote process.
pub async fn run(
    config_path: &Path,
    profile_name: &str,
    identity: &Identity,
    yes: bool,
    command: &str,
) -> Result<i32> {
    let connected = connect(config_path, profile_name, identity, yes, true).await?;
    let mut conn = connected.conn;
    let id = conn
        .start_stream(Msg::Exec {
            command: command.to_string(),
            cwd: None,
        })
        .await?;

    let (mut reader, mut writer, mut next_id) = conn.into_parts();
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(env)) = reader.next().await {
            if frame_tx.send(env).is_err() {
                break;
            }
        }
    });

    let mut code = 1;
    let mut cancel_sent = false;
    let mut cancelled = false;
    loop {
        tokio::select! {
            frame = frame_rx.recv() => {
                let Some(env) = frame else { break };
                if env.id != id {
                    continue;
                }
                match env.msg {
                    Msg::Event { stream, data_b64 } => {
                        let data = B64.decode(data_b64).unwrap_or_default();
                        if stream == "stdout" {
                            use std::io::Write;
                            let _ = std::io::stdout().write_all(&data);
                            let _ = std::io::stdout().flush();
                        } else {
                            use std::io::Write;
                            let _ = std::io::stderr().write_all(&data);
                            let _ = std::io::stderr().flush();
                        }
                    }
                    Msg::Exit { code: exit } => code = exit,
                    Msg::End => break,
                    Msg::Err { code: c, message } => {
                        eprintln!("pilot: {c}: {message}");
                        code = 1;
                        break;
                    }
                    _ => {}
                }
            }
            _ = tokio::signal::ctrl_c(), if !cancelled => {
                cancelled = true;
                if !cancel_sent {
                    cancel_sent = true;
                    let cancel_id = next_id;
                    next_id += 1;
                    let _ = writer
                        .send(&pilot_proto::message::Envelope::new(cancel_id, Msg::ExecCancel))
                        .await;
                    eprintln!("\npilot: cancelling remote command");
                }
            }
        }
    }
    let _ = writer.shutdown().await;
    Ok(code)
}

async fn connect(
    config_path: &Path,
    profile_name: &str,
    identity: &Identity,
    yes: bool,
    allow_prompt: bool,
) -> Result<Connected> {
    let mut config = ClientConfig::load(config_path)?;
    let profile = config
        .find(profile_name)
        .with_context(|| format!("no profile named {profile_name}"))?
        .clone();
    transport::validate_profile(&profile)?;

    let needs_tofu = matches!(
        &profile.transport,
        Transport::Direct {
            server_public_key: None,
            ..
        }
    );
    if !needs_tofu {
        return transport::open(&profile, identity, None, true).await;
    }

    let connected = transport::open(&profile, identity, None, true).await?;
    let key = connected
        .server_key
        .clone()
        .context("direct server did not present a static key")?;
    let fingerprint = pilot_proto::identity::fingerprint(&key);
    eprintln!(
        "first connection to {} ({})",
        profile.name,
        profile.transport.target()
    );
    eprintln!("server fingerprint: {fingerprint}");

    let trust = if yes {
        true
    } else if allow_prompt && std::io::stdin().is_terminal() {
        eprint!("trust this server key and pin it? [y/N] ");
        use std::io::Write;
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        false
    };

    if !trust {
        bail!("refusing to connect without a pinned server key (pass --yes to trust)");
    }
    let encoded = B64.encode(&key);
    if let Some(stored) = config.find_mut(profile_name) {
        stored.transport.set_server_public_key(Some(encoded));
        config.save(config_path)?;
        eprintln!("pinned server key for profile {profile_name}");
    }
    Ok(connected)
}
