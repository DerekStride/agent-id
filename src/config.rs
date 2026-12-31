use crate::cli::Backend;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{env, fs, path::PathBuf};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    backend: Option<Backend>,
    #[serde(default)]
    sqlite: Sqlite,
    #[serde(default)]
    http: Http,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sqlite {
    path: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Http {
    url: Option<String>,
    machine: Option<String>,
    credential_file: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub backend: Backend,
    pub sqlite_path: Option<PathBuf>,
    pub http_url: Option<String>,
    pub http_machine: Option<String>,
    pub http_credential_file: Option<PathBuf>,
}

pub(crate) fn absolute_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub(crate) fn directory() -> Option<PathBuf> {
    absolute_env("XDG_CONFIG_HOME")
        .or_else(|| absolute_env("HOME").map(|home| home.join(".config")))
        .map(|p| p.join("agent-id"))
}

// Clap has already resolved flags over environment variables.
pub fn resolve(backend: Option<Backend>, path: Option<PathBuf>) -> Result<Resolved> {
    let mut config = Config::default();
    if let Some(dir) = directory() {
        let file = dir.join("config.toml");
        match fs::read_to_string(&file) {
            Ok(text) => {
                config =
                    toml::from_str(&text).with_context(|| format!("parse {}", file.display()))?;
                if let Some(p) = config.sqlite.path.as_mut() {
                    anyhow::ensure!(
                        !p.as_os_str().is_empty(),
                        "empty sqlite.path in {}",
                        file.display()
                    );
                    *p = dir.join(&*p);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
        }
    }
    let http_url = env::var("AGENT_ID_HTTP_URL").ok().or(config.http.url);
    let http_machine = env::var("AGENT_ID_MACHINE").ok().or(config.http.machine);
    let http_credential_file = if let Some(path) = env::var_os("AGENT_ID_HTTP_CREDENTIAL_FILE") {
        Some(PathBuf::from(path))
    } else {
        config.http.credential_file.map(|p| {
            if p.is_absolute() {
                p
            } else {
                directory().unwrap_or_default().join(p)
            }
        })
    };
    Ok(Resolved {
        backend: backend.or(config.backend).unwrap_or_default(),
        sqlite_path: path.or(config.sqlite.path),
        http_url,
        http_machine,
        http_credential_file,
    })
}
