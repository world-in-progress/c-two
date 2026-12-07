use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    process::{Child, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use assert_cmd::Command;
use predicates::prelude::*;

fn command() -> Command {
    let mut command = assert_cmd::cargo::cargo_bin_cmd!("c4");
    command.env_clear().env("C2_ENV_FILE", "");
    command
}

#[test]
fn bridge_dry_run_resolves_cli_env_and_file_without_creating_state() {
    let dir = tempfile::tempdir().unwrap();
    let env_file = dir.path().join("bridge.env");
    let state = dir.path().join("bridge");
    std::fs::write(&env_file,
        "C2_BRIDGE_BIND=127.0.0.1:9420\nC2_BRIDGE_QUIC_BIND=127.0.0.1:7842\nC2_BRIDGE_TOKEN=file-secret\n"
    ).unwrap();
    command()
        .env("C2_ENV_FILE", &env_file)
        .env("C2_BRIDGE_BIND", "127.0.0.1:9421")
        .env("C2_BRIDGE_TOKEN", "process-secret")
        .args([
            "bridge",
            "--quic-bind",
            "OfF",
            "--token",
            "cli-secret",
            "--dry-run",
            "--state-dir",
        ])
        .arg(&state)
        .assert()
        .success()
        .stdout(predicate::str::contains("bind=127.0.0.1:9421"))
        .stdout(predicate::str::contains("quic_bind=off"))
        .stdout(predicate::str::contains("token=explicit"))
        .stdout(predicate::str::contains("-secret").not());
    assert!(!state.exists());
}

#[test]
fn bridge_dry_run_rejects_invalid_configuration() {
    for (args, diagnostic) in [
        (
            &["--quic-bind", "127.0.0.1:65536"][..],
            "invalid bridge --quic-bind",
        ),
        (&["--tls-key", "key.pem"], "must be set together"),
        (&["--token", ""], "printable ASCII"),
    ] {
        command()
            .args(["bridge", "--dry-run"])
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(diagnostic));
    }
    command()
        .args(["bridge", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("bind=0.0.0.0:8443"))
        .stdout(predicate::str::contains("quic_bind=0.0.0.0:7842"))
        .stdout(predicate::str::contains("state_dir=~/.c4-bridge"))
        .stdout(predicate::str::contains("token=auto"));
}

#[test]
fn relay_dry_run_redacts_mesh_credentials() {
    command()
        .env("C2_RELAY_BRIDGE_TOKEN", "bridge-password")
        .env(
            "C2_RELAY_CLUSTER_SECRET",
            "cluster-password-fixture-0123456789abcdef",
        )
        .args([
            "relay",
            "--bridge",
            "https://bridge.example.org?quic=off",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("bridge_token=set"))
        .stdout(predicate::str::contains("cluster_secret=set"))
        .stdout(predicate::str::contains("-password").not());
}

struct BridgeProcess(Child);

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn bridge_startup_reports_generated_token_file_without_printing_token() {
    assert_bridge_startup(None);
}

#[test]
fn bridge_startup_reports_configured_token_without_printing_token() {
    assert_bridge_startup(Some("configured-bridge-test-token"));
}

fn assert_bridge_startup(configured_token: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("bridge");
    let stderr_path = dir.path().join("stderr");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_c4"));
    for (key, _) in std::env::vars() {
        if key.starts_with("C2_") || key == "RUST_LOG" {
            command.env_remove(key);
        }
    }
    command
        .env("C2_ENV_FILE", "")
        .args([
            "bridge",
            "--bind",
            "127.0.0.1:0",
            "--quic-bind",
            "off",
            "--state-dir",
        ])
        .arg(&state)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::create(&stderr_path).unwrap());
    if let Some(token) = configured_token {
        command.args(["--token", token]);
    }
    let mut bridge = BridgeProcess(command.spawn().unwrap());
    let stdout_pipe = bridge.0.stdout.take().unwrap();
    let (ready, announcement) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut stdout = String::new();
        for line in BufReader::new(stdout_pipe).lines() {
            let line = line.unwrap();
            if line == "Press Ctrl+C to stop." {
                let _ = ready.send(());
            }
            stdout.push_str(&line);
            stdout.push('\n');
        }
        stdout
    });
    let started = announcement.recv_timeout(Duration::from_secs(10));
    drop(bridge);
    let stdout = reader.join().unwrap();
    let stderr = fs::read_to_string(stderr_path).unwrap();
    started.unwrap_or_else(|err| {
        panic!("bridge did not announce startup ({err}): stdout={stdout:?} stderr={stderr:?}")
    });

    let token_path = state.join("bridge-token");
    let token = if let Some(token) = configured_token {
        assert!(stdout.contains("Bridge token: using configured value"));
        assert!(!token_path.exists());
        token.to_owned()
    } else {
        assert!(stdout.contains(&format!(
            "Bridge token stored in {} (owner-only file)",
            token_path.display()
        )));
        let token = fs::read_to_string(token_path).unwrap();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        token
    };
    assert!(!stdout.contains(&token), "bridge token leaked to stdout");
    assert!(!stderr.contains(&token), "bridge token leaked to stderr");
}
