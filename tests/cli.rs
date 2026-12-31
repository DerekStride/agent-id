use serde_json::Value;
use std::process::Command;
use tempfile::TempDir;

mod specs {
    mod filesystem;
    mod sqlite;
}

fn default_command(root: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-id"));
    command
        .env("AGENT_ID_HOME", root.path())
        .env_remove("AGENT_ID_SQLITE_PATH")
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env_remove("AGENT_ID_BACKEND")
        .env("AGENT_REALM", "Darkwood")
        .env_remove("AGENT_ID_SESSION_ID")
        .env_remove("AGENT_SESSION_ID")
        .env_remove("OMP_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("REX_BLOCK")
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_BIN_PATH");
    command
}

fn registry_command(root: &TempDir, backend: &str) -> Command {
    let mut cmd = default_command(root);
    cmd.env("AGENT_ID_BACKEND", backend)
        .env("AGENT_ID_SESSION_ID", "durable")
        .env_remove("REX_BLOCK");
    cmd
}

fn json_run(mut cmd: Command, args: &[&str]) -> Value {
    let result = cmd.args(args).arg("--json").output().unwrap();
    assert!(result.status.success(), "{args:?} {result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn presence_probe_reports_effective_backend_without_network() {
    let root = TempDir::new().unwrap();
    let local = default_command(&root)
        .args(["presence", "probe", "--json"])
        .output()
        .unwrap();
    assert!(local.status.success(), "{local:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&local.stdout).unwrap(),
        serde_json::json!({"http": false})
    );

    let http = default_command(&root)
        .args(["--backend", "http", "presence", "probe", "--json"])
        .output()
        .unwrap();
    assert!(http.status.success(), "{http:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&http.stdout).unwrap(),
        serde_json::json!({"http": true})
    );
}

#[test]
fn http_register_uses_configured_token_and_structured_response() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        let headers = String::from_utf8_lossy(&request).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.strip_prefix("content-length: ")
                    .and_then(|n| n.parse::<usize>().ok())
            })
            .unwrap();
        let mut body_bytes = vec![0; content_length];
        stream.read_exact(&mut body_bytes).unwrap();
        assert!(headers.starts_with("post /v1/agent-id/assignments "));
        assert!(headers.contains("authorization: bearer mock-secret"));
        let body = r#"{"address":{"machine":"laptop-a","session_file":"/tmp/session.json"},"name":"calm-fox","slug":"calm-fox","realm":"earth","harness_id":"harness-id","created_at":"2026-12-31T01:00:00Z","updated_at":"2026-12-31T01:00:00Z","summary":null}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let root = TempDir::new().unwrap();
    let token = root.path().join("credential");
    std::fs::write(&token, "mock-secret\n").unwrap();
    let output = default_command(&root)
        .env("AGENT_ID_HTTP_URL", format!("http://{address}"))
        .env("AGENT_ID_MACHINE", "laptop-a")
        .env("AGENT_ID_HTTP_CREDENTIAL_FILE", &token)
        .args([
            "--backend",
            "http",
            "register",
            "--session-file",
            "/tmp/session.json",
            "--harness-id",
            "harness-id",
            "--json",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["address"]["machine"], "laptop-a");
    assert_eq!(value["address"]["session_file"], "/tmp/session.json");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("mock-secret"));
}

#[test]
fn http_retry_after_cannot_extend_the_cli_deadline() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut headers = Vec::new();
        let mut byte = [0; 1];
        while !headers.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let body = r#"{"error":"unavailable","message":"busy"}"#;
        write!(stream, "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 86400\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let root = TempDir::new().unwrap();
    let token = root.path().join("credential");
    std::fs::write(&token, "mock-secret\n").unwrap();
    assert_cmd::Command::from_std(default_command(&root))
        .env("AGENT_ID_HTTP_URL", format!("http://{address}"))
        .env("AGENT_ID_MACHINE", "laptop-a")
        .env("AGENT_ID_HTTP_CREDENTIAL_FILE", &token)
        .args(["--backend", "http", "lookup", "alias"])
        .timeout(Duration::from_secs(3))
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "HTTP registry unavailable: busy [retry_after_seconds=86400]",
        ));
    server.join().unwrap();
}

#[test]
fn selection_is_explicit_and_isolated() {
    let root = TempDir::new().unwrap();
    let failed = default_command(&root)
        .args(["--backend", "http", "register"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("HTTP backend requires http.url"));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    let a = json_run(default_command(&root), &["register", "only-files"]);
    assert!(!root.path().join("registry.sqlite3").exists());
    assert_eq!(
        json_run(registry_command(&root, "sqlite"), &["discover", "--all"]),
        serde_json::json!([])
    );
    assert!(root.path().join("registry.sqlite3").is_file());
    json_run(registry_command(&root, "sqlite"), &["register", "only-db"]);
    assert_eq!(
        json_run(
            registry_command(&root, "sqlite"),
            &["discover", "--backend", "filesystem", "--all"]
        ),
        serde_json::json!([a])
    );
}

#[test]
fn sqlite_rejects_foreign_databases_without_changing_them() {
    for sql in [
        "CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('keep me');",
        "PRAGMA application_id=12345;",
        "PRAGMA application_id=0x41474944; PRAGMA user_version=1;",
        "CREATE TABLE old(id INTEGER); DROP TABLE old;",
    ] {
        let root = TempDir::new().unwrap();
        let path = root.path().join("registry.sqlite3");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        for args in [
            vec!["lookup", "missing"],
            vec!["discover"],
            vec!["register", "new"],
        ] {
            let result = registry_command(&root, "sqlite")
                .args(args)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("not an agent-tools database"),
                "{result:?}"
            );
            assert!(std::fs::read(&path).unwrap() == before);
        }
    }
}

#[test]
fn sqlite_rejects_unsupported_registry_version() {
    let root = TempDir::new().unwrap();
    json_run(registry_command(&root, "sqlite"), &["register", "saved"]);
    let path = root.path().join("registry.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
            .unwrap(),
        0
    );
    db.execute_batch("UPDATE agent_tools_schema_versions SET version=999 WHERE tool='agent-id'")
        .unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    let result = registry_command(&root, "sqlite")
        .args(["lookup", "saved"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("unsupported Agent ID schema version 999")
    );
    assert!(std::fs::read(&path).unwrap() == before);
}

#[test]
fn prime_json_contains_the_agent_workflow_and_command_contract() {
    let root = TempDir::new().unwrap();
    let output = default_command(&root)
        .args(["prime", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let documentation = value["documentation"].as_str().unwrap();
    assert!(documentation.contains("agent-id register"));
    assert!(documentation.contains("agent-id lookup"));
    assert!(documentation.contains("agent-id annotate"));
    assert!(documentation.contains("agent-id current --json"));
    assert!(documentation.contains("agent-id discover"));
    assert!(documentation.contains("--all"));
    assert!(documentation.contains("--herdr-session NAME"));
    assert!(documentation.contains("two-second deadline"));
    assert!(documentation.contains("--state VALUE"));
    assert!(documentation.contains("--extension OWNER=JSON"));
    assert!(documentation.contains("Inside Herdr"));
    assert!(documentation.contains("stopped"));
    assert!(documentation.contains("appropriate neighbor"));
    assert!(documentation.contains("Do not contact arbitrary agents"));
}

#[test]
fn discover_help_contains_neighbor_guardrails() {
    let root = TempDir::new().unwrap();
    let output = default_command(&root)
        .args(["discover", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Do not contact arbitrary agents"), "{help}");
    assert!(help.contains("explicit recipient"), "{help}");
    assert!(help.contains("--herdr-session <NAME>"), "{help}");
    assert!(help.contains("2s timeout"), "{help}");
}

fn write_config(root: &TempDir, text: &str) {
    let dir = root.path().join("config/agent-id");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

#[test]
fn backend_and_filename_precedence() {
    let root = TempDir::new().unwrap();
    write_config(&root, "backend='sqlite'\n[sqlite]\npath='shared.db'");
    let cmd = || {
        let mut c = default_command(&root);
        c.current_dir(root.path());
        c
    };
    let configured = root.path().join("config/agent-id/shared.db");
    let mut http = cmd();
    let out = http
        .env("AGENT_ID_BACKEND", "http")
        .args(["register", "ignored"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("HTTP backend requires http.url"));
    assert!(!configured.exists());
    assert!(!root.path().join("by-session").exists());
    let mut files = cmd();
    files
        .env("AGENT_ID_BACKEND", "sqlite")
        .args(["--backend", "filesystem"]);
    json_run(files, &["register", "file"]);
    assert!(root.path().join("by-session/file.json").exists());
    assert!(!configured.exists());
    json_run(cmd(), &["register", "configured"]);
    assert!(configured.is_file());
    let mut via_env = cmd();
    via_env.env("AGENT_ID_SQLITE_PATH", "env.db");
    assert_eq!(json_run(via_env, &["discover"]), serde_json::json!([]));
    assert!(root.path().join("env.db").is_file());
    let mut via_flag = cmd();
    via_flag
        .env("AGENT_ID_BACKEND", "filesystem")
        .env("AGENT_ID_SQLITE_PATH", "env.db");
    json_run(
        via_flag,
        &[
            "register",
            "flag",
            "--backend",
            "sqlite",
            "--sqlite-path",
            "flag.db",
        ],
    );
    assert!(root.path().join("flag.db").is_file());
    assert_eq!(
        json_run(cmd(), &["discover"])[0]["session_id"],
        "configured"
    );
    assert!(!root.path().join("registry.sqlite3").exists());
}

#[test]
fn malformed_config_is_reported_before_storage() {
    let root = TempDir::new().unwrap();
    for bad in ["[sqlite", "backend='other'", "[sqlite]\npath=42"] {
        write_config(&root, bad);
        let out = default_command(&root)
            .args(["register", "bad"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("config.toml"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

fn install_peer(path: &std::path::Path) {
    let mut db = rusqlite::Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(15)).unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let app: i32 = tx
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .unwrap();
    if app == 0 {
        tx.execute_batch("PRAGMA application_id=0x4147544C")
            .unwrap();
    } else {
        assert_eq!(app, 0x4147544C);
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_tools_schema_versions (
        tool TEXT PRIMARY KEY NOT NULL, version INTEGER NOT NULL CHECK (version >= 1));
        CREATE TABLE sq_fixture(body TEXT);
        INSERT INTO sq_fixture VALUES ('preserved');
        INSERT INTO agent_tools_schema_versions VALUES ('sq',999);",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[test]
fn shared_database_bootstrap_and_peer_isolation() {
    for order in ["peer-first", "id-first", "race"] {
        let root = TempDir::new().unwrap();
        let path = root.path().join("agent-tools.sqlite3");
        let cmd = || {
            let mut c = default_command(&root);
            c.args(["--backend", "sqlite", "--sqlite-path"]).arg(&path);
            c
        };
        let register = || json_run(cmd(), &["register", "shared"]);
        match order {
            "peer-first" => {
                install_peer(&path);
                register();
            }
            "id-first" => {
                register();
                install_peer(&path);
            }
            _ => std::thread::scope(|s| {
                s.spawn(|| install_peer(&path));
                register();
            }),
        }
        json_run(cmd(), &["annotate", "shared", "--summary", "updated"]);
        let db = rusqlite::Connection::open(&path).unwrap();
        let number = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let string = |sql| db.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(number("PRAGMA application_id"), 0x4147544C);
        assert_eq!(number("PRAGMA user_version"), 0);
        assert_eq!(string("PRAGMA journal_mode"), "wal");
        assert_eq!(
            number("SELECT version FROM agent_tools_schema_versions WHERE tool='agent-id'"),
            1
        );
        assert_eq!(
            number("SELECT version FROM agent_tools_schema_versions WHERE tool='sq'"),
            999
        );
        assert_eq!(string("SELECT body FROM sq_fixture"), "preserved");
        assert_eq!(number("SELECT count(*) FROM agent_id_assignments"), 1);
        assert!(!root.path().join("registry.sqlite3").exists());
    }
}

#[test]
fn shared_bootstrap_rolls_back_on_schema_collision() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("registry.sqlite3");
    install_peer(&path);
    rusqlite::Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE agent_id_assignments(sentinel TEXT); INSERT INTO agent_id_assignments VALUES ('old');"
    ).unwrap();
    let before = std::fs::read(&path).unwrap();
    let result = registry_command(&root, "sqlite")
        .args(["register", "test"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("already exists"));
    assert!(std::fs::read(&path).unwrap() == before);
}

#[test]
fn home_config_uses_absolute_filename_and_path_alone_does_not_opt_in() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("shared.sqlite");
    let mut files = default_command(&root);
    files.arg("--sqlite-path").arg(&path);
    json_run(files, &["register", "file"]);
    assert!(!path.exists());
    std::fs::create_dir_all(root.path().join(".config/agent-id")).unwrap();
    std::fs::write(
        root.path().join(".config/agent-id/config.toml"),
        format!("backend='sqlite'\n[sqlite]\npath='{}'", path.display()),
    )
    .unwrap();
    let mut sql = default_command(&root);
    sql.env_remove("XDG_CONFIG_HOME").env("HOME", root.path());
    json_run(sql, &["register", "shared"]);
    assert!(path.is_file());
}

#[test]
fn initialized_registry_can_read_during_peer_write() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("registry.sqlite3");
    install_peer(&path);
    json_run(registry_command(&root, "sqlite"), &["register", "saved"]);
    let mut db = rusqlite::Connection::open(path).unwrap();
    let writer = db.transaction().unwrap();
    writer
        .execute("UPDATE sq_fixture SET body='pending'", [])
        .unwrap();
    let record = json_run(registry_command(&root, "sqlite"), &["lookup", "saved"]);
    assert_eq!(record["session_id"], "saved");
    writer.rollback().unwrap();
}

#[test]
fn xdg_registry_and_config_defaults() {
    for base in ["", "relative", "absolute"] {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let xdg = if base == "absolute" {
            root.path().join("xdg")
        } else {
            base.into()
        };
        let (config, data) = if xdg.is_absolute() {
            (xdg.clone(), xdg.clone())
        } else {
            (home.join(".config"), home.join(".local/share"))
        };
        std::fs::create_dir_all(config.join("agent-id")).unwrap();
        std::fs::write(config.join("agent-id/config.toml"), "backend='sqlite'").unwrap();
        let cmd = || {
            let mut cmd = default_command(&root);
            cmd.current_dir(root.path())
                .env_remove("AGENT_ID_HOME")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &xdg)
                .env("XDG_DATA_HOME", &xdg);
            cmd
        };
        json_run(cmd(), &["register", "default"]);
        assert!(data.join("agent-id/registry.sqlite3").is_file());
        json_run(cmd(), &["register", "files", "--backend", "filesystem"]);
        assert!(data.join("agent-id/by-session/files.json").is_file());
        let mut custom = cmd();
        custom.env("AGENT_ID_HOME", root.path().join("override"));
        json_run(custom, &["register", "override"]);
        assert!(root.path().join("override/registry.sqlite3").is_file());
        assert!(!root.path().join("relative").exists());
    }
}

#[cfg(unix)]
#[test]
fn sqlite_symlink_parent_allowed_but_filename_refused() {
    use std::os::unix::fs::symlink;
    let root = TempDir::new().unwrap();
    let parent = root.path().join("alias");
    symlink(root.path(), &parent).unwrap();
    let cmd = |name: &str| {
        let mut cmd = registry_command(&root, "sqlite");
        cmd.arg("--sqlite-path").arg(parent.join(name));
        cmd
    };
    json_run(cmd("actual.db"), &["register", "initial"]);
    let target = root.path().join("actual.db");
    let original = std::fs::read(&target).unwrap();
    for name in ["actual.db", "missing.db"] {
        let alias = format!("{name}.link");
        symlink(name, parent.join(&alias)).unwrap();
        let out = cmd(&alias).args(["register", "blocked"]).output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("symlink"),
            "{out:?}"
        );
    }
    assert!(original == std::fs::read(target).unwrap());
    assert!(!parent.join("missing.db").exists());
}

#[test]
fn blocked_writer_refuses_upgraded_component_or_changed_owner() {
    for change in [
        "UPDATE agent_tools_schema_versions SET version=2 WHERE tool='agent-id'",
        "PRAGMA application_id=12345",
    ] {
        let root = TempDir::new().unwrap();
        json_run(registry_command(&root, "sqlite"), &["register", "original"]);
        let mut db = rusqlite::Connection::open(root.path().join("registry.sqlite3")).unwrap();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        tx.execute_batch(change).unwrap();
        let mut child = registry_command(&root, "sqlite")
            .args(["register", "blocked"])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(child.try_wait().unwrap().is_none());
        tx.commit().unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(
            db.query_row("SELECT count(*) FROM agent_id_assignments", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
