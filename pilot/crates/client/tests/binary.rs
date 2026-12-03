use std::process::Command;

use pilot_proto::config::{ClientConfig, Profile, Transport};
use pilot_proto::Identity;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

fn pilot() -> &'static str {
    env!("CARGO_BIN_EXE_pilot")
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(pilot())
        .args(args)
        .output()
        .expect("run pilot binary")
}

fn run_with_env(args: &[&str], key: &str, value: &str) -> std::process::Output {
    Command::new(pilot())
        .args(args)
        .env(key, value)
        .output()
        .expect("run pilot binary")
}

#[test]
fn binary_help_keygen_fingerprint_and_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("client.json");
    let identity = dir.path().join("identity.key");

    let help = run(&["--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("Usage"));
    assert!(help.contains("probe"));
    assert!(help.contains("moduled"));

    let moduled_help = run(&["moduled", "--help"]);
    assert!(moduled_help.status.success());
    let moduled_help = String::from_utf8_lossy(&moduled_help.stdout);
    assert!(moduled_help.contains("status"));
    assert!(moduled_help.contains("start"));
    assert!(moduled_help.contains("restart"));
    let status_help = run(&["moduled", "status", "--help"]);
    assert!(status_help.status.success());
    assert!(String::from_utf8_lossy(&status_help.stdout).contains("--json"));

    let keygen = run(&["keygen", "--out", identity.to_str().unwrap()]);
    assert!(keygen.status.success(), "{keygen:?}");
    assert!(identity.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&identity).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let fingerprint = run(&["fingerprint", "--key", identity.to_str().unwrap()]);
    assert!(fingerprint.status.success());
    let fp = String::from_utf8_lossy(&fingerprint.stdout);
    assert!(fp.contains(':'));
    assert!(fp.contains("public key:"));

    // The global --identity is the default for fingerprint and keygen.
    let global_fp = run(&["--identity", identity.to_str().unwrap(), "fingerprint"]);
    assert!(global_fp.status.success());
    assert_eq!(
        String::from_utf8_lossy(&global_fp.stdout),
        String::from_utf8_lossy(&fingerprint.stdout)
    );
    let second_identity = dir.path().join("second.key");
    let global_keygen = run(&["--identity", second_identity.to_str().unwrap(), "keygen"]);
    assert!(global_keygen.status.success(), "{global_keygen:?}");
    assert!(second_identity.exists());

    let key = Identity::load(&identity).unwrap().public_b64();
    let add = run(&[
        "--config",
        config.to_str().unwrap(),
        "profiles",
        "add",
        "--name",
        "box",
        "--direct-host",
        "127.0.0.1",
        "--server-key",
        &key,
    ]);
    assert!(add.status.success(), "{add:?}");

    let pin = run(&[
        "--config",
        config.to_str().unwrap(),
        "profiles",
        "pin",
        "box",
        &key,
    ]);
    assert!(pin.status.success(), "{pin:?}");

    let list = run(&["--config", config.to_str().unwrap(), "profiles", "list"]);
    assert!(list.status.success());
    let list = String::from_utf8_lossy(&list.stdout);
    assert!(list.contains("box"));
    assert!(list.contains("direct"));

    let remove = run(&[
        "--config",
        config.to_str().unwrap(),
        "profiles",
        "remove",
        "box",
    ]);
    assert!(remove.status.success());

    // Headless TUI render path used by CI.
    let headless = run_with_env(
        &[
            "--config",
            config.to_str().unwrap(),
            "--identity",
            identity.to_str().unwrap(),
        ],
        "PILOT_TUI_TEST",
        "1",
    );
    assert!(headless.status.success(), "{headless:?}");
    assert!(String::from_utf8_lossy(&headless.stdout).contains("headless ok"));
}

#[tokio::test]
async fn cli_run_streams_output_and_exit_code_over_noise() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let client_identity = Identity::generate().unwrap();
    let server_identity = Identity::generate().unwrap();
    let client_key = client_identity.public_key().to_vec();

    let identity_path = root.join("identity.key");
    client_identity.save(&identity_path, true).unwrap();
    let config_path = root.join("client.json");
    let config = ClientConfig {
        profiles: vec![Profile::new(
            "box",
            Transport::Direct {
                host: "127.0.0.1".into(),
                port: 7777,
                server_public_key: Some(server_identity.public_b64()),
            },
        )],
        ..ClientConfig::default()
    };
    config.save(&config_path).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Point the profile at the ephemeral port.
    let mut config = ClientConfig::load(&config_path).unwrap();
    if let Some(profile) = config.find_mut("box") {
        if let Transport::Direct { port, .. } = &mut profile.transport {
            *port = addr.port();
        }
    }
    config.save(&config_path).unwrap();

    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let handshake =
            pilot_proto::handshake_responder(socket, &server_identity, |key| key == client_key)
                .await
                .unwrap();
        let (mut read, mut write) = tokio::io::split(handshake.stream);
        let mut reader = pilot_proto::framing::FrameReader::new(&mut read);
        let hello = reader.next().await.unwrap().unwrap();
        assert!(matches!(hello.msg, pilot_proto::message::Msg::Hello { .. }));
        let mut writer = pilot_proto::framing::FrameWriter::new(&mut write);
        writer
            .send(&pilot_proto::message::Envelope::new(
                hello.id,
                pilot_proto::message::Msg::Welcome {
                    server_version: "test".into(),
                    hostname: "fake".into(),
                    os: "linux".into(),
                    capabilities: vec!["exec".into()],
                    server_public_key: None,
                },
            ))
            .await
            .unwrap();
        let exec = reader.next().await.unwrap().unwrap();
        let id = exec.id;
        let pilot_proto::message::Msg::Exec { command, .. } = exec.msg else {
            panic!("expected exec");
        };
        assert!(command.contains("printf hi"));
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(b"hi");
        for msg in [
            pilot_proto::message::Msg::Event {
                stream: "stdout".into(),
                data_b64: data,
            },
            pilot_proto::message::Msg::Exit { code: 3 },
            pilot_proto::message::Msg::End,
        ] {
            writer
                .send(&pilot_proto::message::Envelope::new(id, msg))
                .await
                .unwrap();
        }
        // Wait for the client to close so the process can exit.
        let mut buf = [0u8; 1];
        let _ = read.read(&mut buf).await;
    });

    let output = tokio::process::Command::new(pilot())
        .arg("--config")
        .arg(&config_path)
        .arg("--identity")
        .arg(&identity_path)
        .arg("run")
        .arg("box")
        .arg("--")
        .arg("printf hi; exit 3")
        .output()
        .await
        .expect("run pilot run");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout, b"hi");
    server.await.unwrap();
    let _ = root;
}

#[tokio::test]
async fn trust_pins_key_after_fingerprint_check() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let client_identity = Identity::generate().unwrap();
    let server_identity = Identity::generate().unwrap();
    let client_key = client_identity.public_key().to_vec();
    let expected_fingerprint = server_identity.fingerprint_compact();
    let expected_public_key = server_identity.public_b64();
    let identity_path = root.join("identity.key");
    client_identity.save(&identity_path, true).unwrap();
    let config_path = root.join("client.json");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ClientConfig {
        profiles: vec![Profile::new(
            "box",
            Transport::Direct {
                host: "127.0.0.1".into(),
                port: addr.port(),
                server_public_key: None,
            },
        )],
        ..ClientConfig::default()
    };
    config.save(&config_path).unwrap();

    let welcome_key = expected_public_key.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let handshake =
            pilot_proto::handshake_responder(socket, &server_identity, |key| key == client_key)
                .await
                .unwrap();
        let (mut read, mut write) = tokio::io::split(handshake.stream);
        let mut reader = pilot_proto::framing::FrameReader::new(&mut read);
        let hello = reader.next().await.unwrap().unwrap();
        let mut writer = pilot_proto::framing::FrameWriter::new(&mut write);
        writer
            .send(&pilot_proto::message::Envelope::new(
                hello.id,
                pilot_proto::message::Msg::Welcome {
                    server_version: "test".into(),
                    hostname: "fake".into(),
                    os: "linux".into(),
                    capabilities: vec!["sysinfo".into()],
                    server_public_key: Some(welcome_key),
                },
            ))
            .await
            .unwrap();
    });

    let output = tokio::process::Command::new(pilot())
        .arg("--config")
        .arg(&config_path)
        .arg("--identity")
        .arg(&identity_path)
        .arg("trust")
        .arg("box")
        .arg("--fingerprint")
        .arg(&expected_fingerprint)
        .output()
        .await
        .expect("run pilot trust");
    assert!(
        output.status.success(),
        "trust failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("fingerprint:"));
    assert!(stdout.contains("SAS:"));
    assert!(stdout.contains("pinned"));
    server.await.unwrap();

    let config = ClientConfig::load(&config_path).unwrap();
    assert_eq!(
        config.profiles[0].transport.server_public_key(),
        Some(expected_public_key.as_str())
    );
}

#[tokio::test]
async fn unauthorized_client_gets_clear_handshake_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let client_identity = Identity::generate().unwrap();
    let server_identity = Identity::generate().unwrap();
    let identity_path = root.join("identity.key");
    client_identity.save(&identity_path, true).unwrap();
    let config_path = root.join("client.json");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ClientConfig {
        profiles: vec![Profile::new(
            "box",
            Transport::Direct {
                host: "127.0.0.1".into(),
                port: addr.port(),
                server_public_key: Some(server_identity.public_b64()),
            },
        )],
        ..ClientConfig::default()
    };
    config.save(&config_path).unwrap();

    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        // Reject every client key after the XX handshake, then close.
        let _ = pilot_proto::handshake_responder(socket, &server_identity, |_| false).await;
    });

    let output = tokio::process::Command::new(pilot())
        .arg("--config")
        .arg(&config_path)
        .arg("--identity")
        .arg(&identity_path)
        .arg("probe")
        .arg("box")
        .output()
        .await
        .expect("run pilot probe");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("server rejected the direct connection"),
        "stderr was: {stderr}"
    );
    assert!(
        stderr.contains("authorized_clients"),
        "stderr was: {stderr}"
    );
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
}

#[tokio::test]
async fn cli_moduled_status_json_over_noise() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let client_identity = Identity::generate().unwrap();
    let server_identity = Identity::generate().unwrap();
    let client_key = client_identity.public_key().to_vec();
    let server_public = server_identity.public_b64();
    let identity_path = root.join("identity.key");
    client_identity.save(&identity_path, true).unwrap();
    let config_path = root.join("client.json");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ClientConfig {
        profiles: vec![Profile::new(
            "box",
            Transport::Direct {
                host: "127.0.0.1".into(),
                port: addr.port(),
                server_public_key: Some(server_public.clone()),
            },
        )],
        ..ClientConfig::default()
    };
    config.save(&config_path).unwrap();

    let status = pilot_proto::message::ModuledStatusResult {
        running: true,
        service: Some("moduled.service".into()),
        binary: "moduled".into(),
        check_exit: 0,
        check_output: "alpha: next soon".into(),
        modules: vec![pilot_proto::message::ModuledModule {
            name: "alpha".into(),
            next: Some("soon".into()),
            last: None,
            problem: None,
        }],
        summary: "1 modules, 0 with problems".into(),
    };
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let handshake =
            pilot_proto::handshake_responder(socket, &server_identity, |key| key == client_key)
                .await
                .unwrap();
        let (mut read, mut write) = tokio::io::split(handshake.stream);
        let mut reader = pilot_proto::framing::FrameReader::new(&mut read);
        let hello = reader.next().await.unwrap().unwrap();
        let mut writer = pilot_proto::framing::FrameWriter::new(&mut write);
        writer
            .send(&pilot_proto::message::Envelope::new(
                hello.id,
                pilot_proto::message::Msg::Welcome {
                    server_version: "test".into(),
                    hostname: "fake".into(),
                    os: "linux".into(),
                    capabilities: vec!["moduled".into()],
                    server_public_key: Some(server_public),
                },
            ))
            .await
            .unwrap();
        let request = reader.next().await.unwrap().unwrap();
        assert!(matches!(
            request.msg,
            pilot_proto::message::Msg::ModuledStatus
        ));
        writer
            .send(&pilot_proto::message::Envelope::new(
                request.id,
                pilot_proto::message::Msg::ok(status),
            ))
            .await
            .unwrap();
    });

    let output = tokio::process::Command::new(pilot())
        .arg("--config")
        .arg(&config_path)
        .arg("--identity")
        .arg(&identity_path)
        .arg("moduled")
        .arg("status")
        .arg("box")
        .arg("--json")
        .output()
        .await
        .expect("run pilot moduled status");
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["running"], true);
    assert_eq!(json["service"], "moduled.service");
    assert_eq!(json["modules"][0]["name"], "alpha");
    assert_eq!(json["summary"], "1 modules, 0 with problems");
    server.await.unwrap();
}
