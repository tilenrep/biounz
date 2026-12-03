use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use pilot_proto::boxed;
use pilot_proto::config::{ModuledConfig, ServerConfig};
use pilot_proto::conn::Connection;
use pilot_proto::message::{Envelope, Msg, ProcEntry, SysInfo};
use pilot_proto::transport::BoxStream;
use tokio::process::{Child, Command};

async fn start_server(root: &Path) -> (Child, Connection<BoxStream>) {
    let config = ServerConfig {
        file_roots: vec![root.to_path_buf()],
        audit_log: Some(root.join("audit.log")),
        ..ServerConfig::default()
    };
    start_server_config(root, config, None).await
}

async fn start_server_config(
    root: &Path,
    config: ServerConfig,
    fake_bin: Option<&Path>,
) -> (Child, Connection<BoxStream>) {
    let config_path = root.join("server.json");
    config.save(&config_path).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_pilotd"));
    command
        .arg("--config")
        .arg(&config_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(fake_bin) = fake_bin {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", fake_bin.display()));
    }
    let mut child = command.spawn().expect("spawn pilotd --stdio");
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stream = boxed(tokio::io::join(stdout, stdin));
    let mut conn = Connection::new(stream);
    let welcome = conn.hello("0.1.0-test").await.expect("handshake");
    assert_eq!(welcome.server_version, env!("CARGO_PKG_VERSION"));
    (child, conn)
}

async fn stop(mut child: Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn collect_stream(conn: &mut Connection<BoxStream>, id: u64) -> (String, String, i32) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut code = -1;
    loop {
        let env = conn.next_frame().await.unwrap().expect("frame");
        if env.id != id {
            continue;
        }
        match env.msg {
            Msg::Event { stream, data_b64 } => {
                use base64::Engine;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(data_b64)
                    .unwrap();
                if stream == "stdout" {
                    stdout.extend_from_slice(&data);
                } else {
                    stderr.extend_from_slice(&data);
                }
            }
            Msg::Exit { code: c } => code = c,
            Msg::End => break,
            Msg::Err { code, message } => panic!("stream error {code}: {message}"),
            _ => {}
        }
    }
    (
        String::from_utf8_lossy(&stdout).to_string(),
        String::from_utf8_lossy(&stderr).to_string(),
        code,
    )
}

#[tokio::test]
async fn stdio_ping_sysinfo_exec_files_and_procs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (child, mut conn) = start_server(&root).await;

    let pong: serde_json::Value = conn.call(Msg::Ping).await.unwrap();
    assert_eq!(pong["pong"], true);

    let info: SysInfo = conn.call(Msg::SysInfo).await.unwrap();
    assert!(!info.hostname.is_empty());
    assert!(info.cpu_count >= 1);

    // Exec: stdout and the real exit code.
    let id = conn
        .start_stream(Msg::Exec {
            command: "printf hi; exit 3".into(),
            cwd: None,
        })
        .await
        .unwrap();
    let (stdout, stderr, code) = collect_stream(&mut conn, id).await;
    assert_eq!(stdout, "hi");
    assert_eq!(stderr, "");
    assert_eq!(code, 3);

    // Exec stderr.
    let id = conn
        .start_stream(Msg::Exec {
            command: "printf err >&2; exit 0".into(),
            cwd: None,
        })
        .await
        .unwrap();
    let (_, stderr, code) = collect_stream(&mut conn, id).await;
    assert_eq!(stderr, "err");
    assert_eq!(code, 0);

    // Files roundtrip in a temp root.
    use base64::Engine;
    let payload = base64::engine::general_purpose::STANDARD.encode(b"pilot\n");
    let file = root.join("note.txt").display().to_string();
    conn.call::<serde_json::Value>(Msg::FsWrite {
        path: file.clone(),
        data_b64: payload,
        append: false,
        offset: None,
    })
    .await
    .unwrap();
    let read: pilot_proto::message::FsReadResult = conn
        .call(Msg::FsRead {
            path: file.clone(),
            max_bytes: None,
            offset: None,
        })
        .await
        .unwrap();
    assert_eq!(read.encoding, "text");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(read.data_b64)
            .unwrap(),
        b"pilot\n"
    );

    let listing: pilot_proto::message::FsListing = conn
        .call(Msg::FsList {
            path: root.display().to_string(),
            show_hidden: true,
        })
        .await
        .unwrap();
    assert!(listing.entries.iter().any(|e| e.name == "note.txt"));

    // Path escape is rejected.
    let err = conn
        .request(Msg::FsRead {
            path: "../etc/passwd".into(),
            max_bytes: None,
            offset: None,
        })
        .await
        .unwrap_err();
    let remote = err
        .downcast_ref::<pilot_proto::RemoteError>()
        .expect("remote error");
    assert_eq!(remote.code, "forbidden");

    let err = conn
        .request(Msg::FsRead {
            path: "/etc/passwd".into(),
            max_bytes: None,
            offset: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<pilot_proto::RemoteError>().unwrap().code,
        "forbidden"
    );

    #[cfg(target_os = "linux")]
    {
        let procs: Vec<ProcEntry> = conn.call(Msg::ProcList).await.unwrap();
        assert!(!procs.is_empty());
        assert!(procs.iter().any(|p| p.pid == std::process::id() as i32));
    }

    conn.disconnect().await.unwrap();
    stop(child).await;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.join("audit.log"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let audit = std::fs::read_to_string(root.join("audit.log")).unwrap();
    assert!(
        audit.lines().any(
            |line| line.contains("\"request\":\"ping\"") && line.contains("\"outcome\":\"ok\"")
        ),
        "audit log should contain an ok ping line: {audit}"
    );
    assert!(audit
        .lines()
        .any(|line| line.contains("\"request\":\"fs_read\"")));
}

#[tokio::test]
async fn chunked_transfer_over_eight_mib() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (child, mut conn) = start_server(&root).await;

    let data: Vec<u8> = (0..9 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let path = root.join("large.bin").display().to_string();
    let first = &data[..5 * 1024 * 1024];
    let second = &data[5 * 1024 * 1024..];
    conn.call::<serde_json::Value>(Msg::FsWrite {
        path: path.clone(),
        data_b64: base64::engine::general_purpose::STANDARD.encode(first),
        append: false,
        offset: None,
    })
    .await
    .unwrap();
    conn.call::<serde_json::Value>(Msg::FsWrite {
        path: path.clone(),
        data_b64: base64::engine::general_purpose::STANDARD.encode(second),
        append: true,
        offset: Some(first.len() as u64),
    })
    .await
    .unwrap();

    let mut received = Vec::new();
    let mut offset = 0u64;
    loop {
        let read: pilot_proto::message::FsReadResult = conn
            .call(Msg::FsRead {
                path: path.clone(),
                max_bytes: Some(4 * 1024 * 1024),
                offset: Some(offset),
            })
            .await
            .unwrap();
        let chunk = base64::engine::general_purpose::STANDARD
            .decode(&read.data_b64)
            .unwrap();
        received.extend_from_slice(&chunk);
        offset += chunk.len() as u64;
        assert!(chunk.len() <= 4 * 1024 * 1024);
        if read.eof {
            break;
        }
    }
    assert_eq!(received.len(), data.len());
    assert_eq!(received, data);

    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[tokio::test]
async fn long_log_line_is_split_not_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let long = vec![b'a'; 200_000];
    let mut file = long.clone();
    file.push(b'\n');
    let path = root.join("long.log");
    std::fs::write(&path, &file).unwrap();
    let (child, mut conn) = start_server(&root).await;

    let id = conn
        .start_stream(Msg::LogsOpen {
            source: "file".into(),
            target: Some(path.display().to_string()),
            follow: false,
            lines: Some(10),
        })
        .await
        .unwrap();
    let mut received = String::new();
    loop {
        let env = conn.next_frame().await.unwrap().unwrap();
        if env.id != id {
            continue;
        }
        match env.msg {
            Msg::LogLine { line } => received.push_str(&line),
            Msg::End => break,
            Msg::Err { code, message } => panic!("{code}: {message}"),
            _ => {}
        }
    }
    assert_eq!(received.len(), 200_000);
    assert!(received.bytes().all(|b| b == b'a'));
    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[tokio::test]
async fn stream_cancel_stops_a_sleeping_command() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (child, mut conn) = start_server(&root).await;

    let id = conn
        .start_stream(Msg::Exec {
            command: "echo started; sleep 30; echo done".into(),
            cwd: None,
        })
        .await
        .unwrap();
    // Give the child a moment to start, then cancel.
    tokio::time::sleep(Duration::from_millis(300)).await;
    conn.send_control(Msg::ExecCancel).await.unwrap();

    let (stdout, _stderr, code) =
        tokio::time::timeout(Duration::from_secs(8), collect_stream(&mut conn, id))
            .await
            .expect("cancel should stop the command quickly");
    assert!(stdout.contains("started"));
    assert!(!stdout.contains("done"));
    assert_eq!(code, 130);

    // The connection is still usable.
    let pong: serde_json::Value = conn.call(Msg::Ping).await.unwrap();
    assert_eq!(pong["pong"], true);

    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[test]
fn pilotd_help_is_available() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_pilotd"))
        .arg("--help")
        .output()
        .expect("run pilotd --help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Usage"));
    assert!(help.contains("serve"));
    assert!(help.contains("stdio"));
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn moduled_status_parses_check_and_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let script = root.join("fake-moduled");
    write_script(
        &script,
        "#!/bin/sh\nif [ \"$1\" = \"--check\" ]; then\n  echo 'alpha: next 2026-01-01T00:00:00Z, last 2025-12-31T23:00:00Z ok in 4 ms'\n  echo 'broken: skipped: bad cron'\n  echo '2 modules, 1 with problems'\n  exit 1\nfi\nexit 0\n",
    );
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(state.join("daemon.lock"), b"").unwrap();
    let config = ServerConfig {
        file_roots: vec![root.clone()],
        audit_log: Some(root.join("audit.log")),
        moduled: ModuledConfig {
            enabled: true,
            binary: script.display().to_string(),
            modules: Some(root.join("modules")),
            state: Some(state.clone()),
            service: None,
        },
        ..ServerConfig::default()
    };
    let (child, mut conn) = start_server_config(&root, config, None).await;

    let status: pilot_proto::message::ModuledStatusResult =
        conn.call(Msg::ModuledStatus).await.unwrap();
    assert!(status.running);
    assert_eq!(status.check_exit, 1);
    assert_eq!(status.summary, "2 modules, 1 with problems");
    assert_eq!(status.modules.len(), 2);
    let alpha = status.modules.iter().find(|m| m.name == "alpha").unwrap();
    assert_eq!(alpha.next.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        alpha.last.as_deref(),
        Some("2025-12-31T23:00:00Z ok in 4 ms")
    );
    let broken = status.modules.iter().find(|m| m.name == "broken").unwrap();
    assert_eq!(broken.problem.as_deref(), Some("bad cron"));
    assert!(status.check_output.contains("note: running detected"));
    assert!(status
        .check_output
        .contains("alpha: next 2026-01-01T00:00:00Z"));

    conn.disconnect().await.unwrap();
    stop(child).await;
    let audit = std::fs::read_to_string(root.join("audit.log")).unwrap();
    assert!(audit.contains("\"request\":\"moduled_status\""));
    assert!(audit.contains("\"outcome\":\"ok\""));
}

#[tokio::test]
async fn moduled_disabled_returns_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (child, mut conn) = start_server(&root).await;
    let err = conn.request(Msg::ModuledStatus).await.unwrap_err();
    let remote = err.downcast_ref::<pilot_proto::RemoteError>().unwrap();
    assert_eq!(remote.code, "unsupported");
    assert!(remote.message.contains("disabled"));
    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[cfg(unix)]
#[tokio::test]
async fn moduled_action_without_service_returns_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let script = root.join("fake-moduled");
    write_script(&script, "#!/bin/sh\nexit 0\n");
    let config = ServerConfig {
        file_roots: vec![root.clone()],
        moduled: ModuledConfig {
            enabled: true,
            binary: script.display().to_string(),
            service: None,
            ..ModuledConfig::default()
        },
        ..ServerConfig::default()
    };
    let (child, mut conn) = start_server_config(&root, config, None).await;
    let err = conn
        .request(Msg::ModuledAction {
            action: "restart".into(),
        })
        .await
        .unwrap_err();
    let remote = err.downcast_ref::<pilot_proto::RemoteError>().unwrap();
    assert_eq!(remote.code, "unsupported");
    assert!(remote.message.contains("service"));
    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[cfg(unix)]
#[tokio::test]
async fn moduled_action_uses_fake_systemctl() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let script = root.join("fake-moduled");
    write_script(&script, "#!/bin/sh\nexit 0\n");
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    write_script(
        &bin.join("systemctl"),
        "#!/bin/sh\nif [ \"$1\" = \"is-active\" ]; then echo active; exit 0; fi\necho \"called $@\"\nexit 0\n",
    );
    let config = ServerConfig {
        file_roots: vec![root.clone()],
        moduled: ModuledConfig {
            enabled: true,
            binary: script.display().to_string(),
            service: Some("moduled.service".into()),
            ..ModuledConfig::default()
        },
        ..ServerConfig::default()
    };
    let (child, mut conn) = start_server_config(&root, config, Some(&bin)).await;

    let status: pilot_proto::message::ModuledStatusResult =
        conn.call(Msg::ModuledStatus).await.unwrap();
    assert!(status.running);
    assert_eq!(status.service.as_deref(), Some("moduled.service"));

    let result: pilot_proto::message::ModuledActionResult = conn
        .call(Msg::ModuledAction {
            action: "restart".into(),
        })
        .await
        .unwrap();
    assert_eq!(result.action, "restart");
    assert!(result.running);
    assert!(result.output.contains("called restart moduled.service"));
    assert!(result.output.contains("is-active: true"));

    conn.disconnect().await.unwrap();
    stop(child).await;
}

#[tokio::test]
async fn rejects_wrong_protocol_version() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let config = ServerConfig {
        file_roots: vec![root.clone()],
        ..ServerConfig::default()
    };
    let config_path = root.join("server.json");
    config.save(&config_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pilotd"))
        .arg("--config")
        .arg(&config_path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut conn = Connection::new(boxed(tokio::io::join(stdout, stdin)));
    conn.send_control(Msg::Hello {
        protocol_version: 999,
        client_name: "test".into(),
        client_version: "0".into(),
    })
    .await
    .unwrap();
    let env: Envelope = conn.next_frame().await.unwrap().unwrap();
    match env.msg {
        Msg::Err { code, .. } => assert_eq!(code, "version_mismatch"),
        other => panic!("expected version error, got {other:?}"),
    }
    stop(child).await;
}
