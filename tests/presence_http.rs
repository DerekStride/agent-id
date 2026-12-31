use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};
use tempfile::TempDir;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn server(root: &TempDir, binary: &str) -> (Server, String) {
    let credentials = root.path().join("server-credentials.toml");
    let sqlite = root.path().join("presence.sqlite3");
    fs::write(
        &credentials,
        format!(
            "[[machines]]\nmachine=\"hearth\"\ntoken_sha256=\"{}\"\n\n[[machines]]\nmachine=\"ridge\"\ntoken_sha256=\"{}\"\n",
            digest("hearth-test-token"),
            digest("ridge-test-token")
        ),
    )
    .unwrap();
    let mut child = Command::new(binary)
        .args(["--bind", "127.0.0.1:0", "--sqlite-path"])
        .arg(sqlite)
        .arg("--credentials-file")
        .arg(credentials)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start agent-id-server");
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(url) = line.strip_prefix("Agent ID listening on ") {
                let _ = tx.send(url.to_owned());
                return;
            }
        }
    });
    let url = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(url) => url,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not announce its loopback URL within 10 seconds: {error}");
        }
    };
    (Server(child), url)
}

fn cli(root: &TempDir, url: &str, machine: &str, token: &str) -> Command {
    let credential = root.path().join(format!("{machine}.token"));
    fs::write(&credential, token).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-id"));
    command
        .env("AGENT_ID_BACKEND", "http")
        .env("AGENT_ID_HTTP_URL", url)
        .env("AGENT_ID_MACHINE", machine)
        .env("AGENT_ID_HTTP_CREDENTIAL_FILE", credential)
        .env("XDG_CONFIG_HOME", root.path().join("config").join(machine))
        .env("AGENT_ID_HOME", root.path().join("local").join(machine))
        .env_remove("XDG_DATA_HOME")
        .env_remove("AGENT_ID_SQLITE_PATH")
        .env_remove("AGENT_ID_SESSION_ID")
        .env_remove("AGENT_SESSION_ID")
        .env_remove("OMP_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("AGENT_ID_SESSION_FILE")
        .env_remove("AGENT_REALM")
        .env_remove("REX_BLOCK")
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_BIN_PATH");
    command
}

fn run(root: &TempDir, url: &str, machine: &str, token: &str, args: &[&str]) -> Value {
    let output = cli(root, url, machine, token)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{machine} {args:?}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON CLI output")
}

#[test]
fn two_publishers_share_fleet_presence_without_local_fallback() {
    let root = TempDir::new().unwrap();
    let (_server, url) = server(&root, env!("CARGO_BIN_EXE_agent-id-server"));
    let probe = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["presence", "probe"],
    );
    assert_eq!(probe, json!({"http": true}));

    let path = "/sessions/shared.json";
    let a = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["register", "--session-file", path, "--realm", "earth"],
    );
    let b = run(
        &root,
        &url,
        "ridge",
        "ridge-test-token",
        &["register", "--session-file", path, "--realm", "earth"],
    );
    assert_eq!(
        a["address"],
        json!({"machine":"hearth", "session_file":path})
    );
    assert_eq!(
        b["address"],
        json!({"machine":"ridge", "session_file":path})
    );
    assert_ne!(a["slug"], b["slug"]);

    let mut first_hearth_lease = String::new();
    let mut ridge_lease = String::new();
    for (machine, token, activity) in [
        ("hearth", "hearth-test-token", "working"),
        ("ridge", "ridge-test-token", "idle"),
    ] {
        let generation = run(
            &root,
            &url,
            machine,
            token,
            &["presence", "generation", "--session-file", path],
        );
        assert_eq!(generation["generation"], 0);
        let opened = run(
            &root,
            &url,
            machine,
            token,
            &[
                "presence",
                "open",
                "--session-file",
                path,
                "--generation",
                "0",
                "--activation-id",
                &format!("activation-{machine}"),
                "--attempt-id",
                &format!("attempt-{machine}"),
                "--activity",
                activity,
            ],
        );
        assert_eq!(opened["generation"], 1);
        let lease = opened["lease_id"].as_str().unwrap().to_owned();
        assert!(!lease.is_empty());
        if machine == "hearth" {
            first_hearth_lease = lease;
        } else {
            ridge_lease = lease;
        }
    }

    let updated = run(
        &root,
        &url,
        "ridge",
        "ridge-test-token",
        &[
            "presence",
            "update",
            "--lease-id",
            &ridge_lease,
            "--activation-id",
            "activation-ridge",
            "--generation",
            "1",
            "--sequence",
            "1",
            "--activity",
            "working",
        ],
    );
    assert_eq!(updated["activity"], "working");

    let default = run(&root, &url, "hearth", "hearth-test-token", &["discover"]);
    assert_eq!(default["agents"].as_array().unwrap().len(), 2);
    let all = run(
        &root,
        &url,
        "ridge",
        "ridge-test-token",
        &["discover", "--all"],
    );
    assert_eq!(all["agents"].as_array().unwrap().len(), 2);
    let unlimited = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["discover", "--limit", "0"],
    );
    assert_eq!(unlimited["agents"].as_array().unwrap().len(), 2);
    for agent in all["agents"].as_array().unwrap() {
        assert_eq!(agent["assignment"]["address"]["session_file"], path);
        assert_eq!(agent["liveness"], "live");
    }

    let lookup = run(
        &root,
        &url,
        "ridge",
        "ridge-test-token",
        &["lookup", "--machine", "hearth", "--session-file", path],
    );
    assert_eq!(lookup["assignment"]["address"]["machine"], "hearth");

    // A publisher cannot mutate another machine's address, even with its valid token.
    let forbidden = cli(&root, &url, "ridge", "hearth-test-token")
        .args([
            "presence",
            "open",
            "--session-file",
            path,
            "--generation",
            "1",
            "--activation-id",
            "forged-ridge-activation",
            "--attempt-id",
            "forged-ridge-attempt",
            "--activity",
            "working",
        ])
        .output()
        .unwrap();
    assert!(!forbidden.status.success());
    assert!(String::from_utf8_lossy(&forbidden.stderr).contains("forbidden"));
    let wrong_target = cli(&root, &url, "hearth", "hearth-test-token")
        .env("AGENT_ID_SESSION_FILE", path)
        .args([
            "annotate",
            "another-session-id",
            "--summary",
            "wrong target",
        ])
        .output()
        .unwrap();
    assert!(!wrong_target.status.success());

    // HTTP discovery ignores inherited mux context instead of invoking its local resolver.
    let poison = root.path().join("poison-bin");
    fs::create_dir(&poison).unwrap();
    let fake = poison.join("herdr");
    fs::write(&fake, "#!/bin/sh\nexit 97\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mux = cli(&root, &url, "hearth", "hearth-test-token")
        .env("REX_BLOCK", "block:poison")
        .env("HERDR_ENV", "1")
        .env("HERDR_SOCKET_PATH", "/missing/socket")
        .env("HERDR_BIN_PATH", &fake)
        .args(["discover", "--all"])
        .output()
        .unwrap();
    assert!(
        mux.status.success(),
        "{}",
        String::from_utf8_lossy(&mux.stderr)
    );

    // A stale close is fenced after a newer activation replaces the lease.
    let old = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["presence", "generation", "--session-file", path],
    );
    assert_eq!(old["generation"], 1);
    let replacement = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &[
            "presence",
            "open",
            "--session-file",
            path,
            "--generation",
            "1",
            "--activation-id",
            "activation-hearth-next",
            "--attempt-id",
            "attempt-hearth-next",
            "--activity",
            "working",
        ],
    );
    assert_eq!(replacement["generation"], 2);
    let stale_close = cli(&root, &url, "hearth", "hearth-test-token")
        .args([
            "presence",
            "close",
            "--lease-id",
            &first_hearth_lease,
            "--activation-id",
            "activation-hearth",
            "--generation",
            "1",
        ])
        .output()
        .unwrap();
    assert!(!stale_close.status.success());
    assert!(String::from_utf8_lossy(&stale_close.stderr).contains("stale_lease"));
    let still_live = run(
        &root,
        &url,
        "ridge",
        "ridge-test-token",
        &["lookup", "--machine", "hearth", "--session-file", path],
    );
    assert_eq!(
        still_live["presence"]["activation_id"],
        "activation-hearth-next"
    );

    let closed = cli(&root, &url, "ridge", "ridge-test-token")
        .args([
            "presence",
            "close",
            "--lease-id",
            &ridge_lease,
            "--activation-id",
            "activation-ridge",
            "--generation",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        closed.status.success(),
        "{}",
        String::from_utf8_lossy(&closed.stderr)
    );
    let offline = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["lookup", b["slug"].as_str().unwrap()],
    );
    assert!(offline["presence"].is_null());
    let only_live = run(&root, &url, "hearth", "hearth-test-token", &["discover"]);
    assert_eq!(only_live["agents"].as_array().unwrap().len(), 1);
    let all_after_close = run(
        &root,
        &url,
        "hearth",
        "hearth-test-token",
        &["discover", "--all"],
    );
    assert_eq!(all_after_close["agents"].as_array().unwrap().len(), 2);
    assert_eq!(
        all_after_close["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["assignment"]["address"]["machine"] == "ridge")
            .unwrap()["liveness"],
        "offline"
    );

    // No local fallback on outage.
    let outage = cli(&root, "http://127.0.0.1:1", "hearth", "hearth-test-token")
        .args(["discover", "--all"])
        .output()
        .unwrap();
    assert!(!outage.status.success());
    assert!(String::from_utf8_lossy(&outage.stderr).contains("HTTP registry"));
    assert!(
        !root.path().join("local").exists(),
        "HTTP failures must not create a local registry"
    );
}
