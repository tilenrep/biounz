use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use pilot_proto::config::{AuthorizedClient, ServerConfig};
use pilot_proto::conn::Connection;
use pilot_proto::message::Msg;
use pilot_proto::Welcome;
use pilot_proto::{handshake_initiator, Identity, NoiseStream};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

async fn spawn_direct(
    root: &Path,
    server_identity: &Identity,
    authorized: &[&Identity],
) -> (Child, SocketAddr) {
    let key_path = root.join("server.key");
    server_identity.save(&key_path, true).unwrap();
    let config = ServerConfig {
        identity_path: Some(key_path),
        authorized_clients: authorized
            .iter()
            .map(|id| AuthorizedClient {
                public_key: id.public_b64(),
                label: "test".into(),
            })
            .collect(),
        file_roots: vec![root.to_path_buf()],
        ..ServerConfig::default()
    };
    let config_path = root.join("server.json");
    config.save(&config_path).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_pilotd"))
        .arg("--config")
        .arg(&config_path)
        .arg("serve")
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--once")
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn pilotd serve");

    let stderr = child.stderr.take().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = tx.send(line);
        }
    });
    let addr = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = rx.recv().await.expect("server exited before listening");
            if let Some(rest) = line.split("listening on ").nth(1) {
                let addr = rest.split_whitespace().next().unwrap();
                return addr.parse::<SocketAddr>().expect("parse listen address");
            }
        }
    })
    .await
    .expect("server should print its listen address");
    (child, addr)
}

async fn connect(
    addr: SocketAddr,
    client: &Identity,
    expected: Option<&[u8]>,
) -> anyhow::Result<(Connection<NoiseStream<TcpStream>>, Welcome)> {
    let socket = TcpStream::connect(addr).await?;
    let handshake = handshake_initiator(socket, client, expected).await?;
    let mut conn = Connection::new(handshake.stream);
    let welcome = conn.hello("0.1.0-test").await?;
    Ok((conn, welcome))
}

async fn stop(mut child: Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[tokio::test]
async fn direct_noise_exec_with_pinned_server_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let server = Identity::generate().unwrap();
    let client = Identity::generate().unwrap();
    let (child, addr) = spawn_direct(&root, &server, &[&client]).await;

    let (mut conn, welcome) = connect(addr, &client, Some(server.public_key()))
        .await
        .expect("pinned connect");
    assert_eq!(
        welcome.server_public_key.as_deref(),
        Some(server.public_b64().as_str())
    );
    assert!(welcome
        .capabilities
        .contains(&"direct-noise-xx".to_string()));

    let id = conn
        .start_stream(Msg::Exec {
            command: "printf direct; exit 0".into(),
            cwd: None,
        })
        .await
        .unwrap();
    let mut stdout = Vec::new();
    loop {
        let env = conn.next_frame().await.unwrap().unwrap();
        if env.id != id {
            continue;
        }
        match env.msg {
            Msg::Event { data_b64, .. } => {
                use base64::Engine;
                stdout.extend_from_slice(
                    &base64::engine::general_purpose::STANDARD
                        .decode(data_b64)
                        .unwrap(),
                );
            }
            Msg::End => break,
            Msg::Err { code, message } => panic!("{code}: {message}"),
            _ => {}
        }
    }
    assert_eq!(stdout, b"direct");
    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[tokio::test]
async fn direct_rejects_unauthorized_client_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let server = Identity::generate().unwrap();
    let allowed = Identity::generate().unwrap();
    let rogue = Identity::generate().unwrap();
    let (child, addr) = spawn_direct(&root, &server, &[&allowed]).await;

    // The handshake may complete on the client side, but the server refuses to
    // serve: the first request fails.
    if let Ok((mut conn, _)) = connect(addr, &rogue, Some(server.public_key())).await {
        let ping = conn.request(Msg::Ping).await;
        assert!(ping.is_err(), "unauthorized client must not get responses");
    }
    stop(child).await;
}

#[tokio::test]
async fn direct_rejects_wrong_server_pin() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let server = Identity::generate().unwrap();
    let client = Identity::generate().unwrap();
    let wrong = Identity::generate().unwrap();
    let (child, addr) = spawn_direct(&root, &server, &[&client]).await;

    let err = match connect(addr, &client, Some(wrong.public_key())).await {
        Ok(_) => panic!("wrong pinned key must fail"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("mismatch"));
    stop(child).await;
}
