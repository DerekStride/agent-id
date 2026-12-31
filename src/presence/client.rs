use anyhow::{bail, ensure, Context, Result};
use reqwest::{blocking::Client, Url};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs,
    io::Read,
    net::IpAddr,
    time::{Duration, Instant},
};

use crate::{
    cli::{self, Commands, PresenceCommand},
    config,
    presence::protocol as p,
};

const RESPONSE_LIMIT: usize = 1024 * 1024;
const REQUEST_BUDGET: Duration = Duration::from_secs(10);

struct Remote {
    client: Client,
    base: Url,
    machine: String,
    token: String,
}

impl Remote {
    fn new(config: &config::Resolved) -> Result<Self> {
        let raw = config
            .http_url
            .as_deref()
            .context("HTTP backend requires http.url or AGENT_ID_HTTP_URL")?;
        let mut base = Url::parse(raw).context("invalid HTTP registry URL")?;
        ensure!(
            base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "HTTP registry URL cannot contain credentials, a query, or a fragment"
        );
        let plaintext = base.scheme() == "http";
        ensure!(
            base.scheme() == "https" || (plaintext && base.host_str().is_some_and(is_loopback)),
            "HTTP registry requires HTTPS except for loopback"
        );
        if plaintext && base.host_str() == Some("localhost") {
            // Do not let DNS or a proxy turn a plaintext credential into a remote request.
            base.set_host(Some("127.0.0.1"))
                .map_err(|_| anyhow::anyhow!("invalid HTTP registry host"))?;
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let machine = config
            .http_machine
            .clone()
            .context("HTTP backend requires http.machine or AGENT_ID_MACHINE")?;
        ensure!(
            !machine.trim().is_empty(),
            "HTTP machine name must not be empty"
        );
        let credential_file = config.http_credential_file.as_ref().context(
            "HTTP backend requires http.credential_file or AGENT_ID_HTTP_CREDENTIAL_FILE",
        )?;
        let token = fs::read_to_string(credential_file)
            .with_context(|| format!("read HTTP credential file {}", credential_file.display()))?;
        let token = token.trim_end_matches(['\r', '\n']);
        ensure!(
            !token.is_empty() && !token.chars().any(char::is_whitespace),
            "HTTP credential file must contain one bearer token"
        );
        let mut client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(REQUEST_BUDGET)
            .redirect(reqwest::redirect::Policy::none());
        if plaintext {
            client = client.no_proxy();
        }
        let client = client.build().context("build HTTP client")?;
        // Keep token only in reqwest's sensitive header; never include it in errors or arguments.
        Ok(Self {
            client,
            base,
            machine,
            token: token.to_owned(),
        })
    }
    fn url(&self, path: &str) -> Result<Url> {
        self.base
            .join(&format!("v1/agent-id/{path}"))
            .context("build registry URL")
    }
    fn request<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let url = self.url(path)?;
        let deadline = Instant::now() + REQUEST_BUDGET;
        // Mutations are retried by callers that can preserve their intent and fencing.
        let retryable = method == reqwest::Method::GET || path == "discover";
        for attempt in 0..=1 {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("HTTP registry request deadline expired")?;
            let mut request = self
                .client
                .request(method.clone(), url.clone())
                .timeout(remaining)
                .bearer_auth(&self.token);
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = request
                .send()
                .map_err(reqwest::Error::without_url)
                .context("HTTP registry request failed")?;
            let status = response.status();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let mut bytes = Vec::new();
            response
                .take((RESPONSE_LIMIT + 1) as u64)
                .read_to_end(&mut bytes)
                .context("read HTTP registry response")?;
            ensure!(
                bytes.len() <= RESPONSE_LIMIT,
                "HTTP registry response exceeded size limit"
            );
            if status.is_success() {
                return serde_json::from_slice(&bytes).context("decode HTTP registry response");
            }
            let error = serde_json::from_slice::<p::ApiError>(&bytes).ok();
            let retry_after =
                retry_after.or(error.as_ref().and_then(|error| error.retry_after_seconds));
            if retryable
                && attempt == 0
                && matches!(
                    status,
                    reqwest::StatusCode::SERVICE_UNAVAILABLE
                        | reqwest::StatusCode::INTERNAL_SERVER_ERROR
                )
            {
                let delay = retry_after.map(Duration::from_secs).unwrap_or_else(|| {
                    let jitter = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.subsec_millis() as u64 % 100)
                        .unwrap_or(0);
                    Duration::from_millis(100 + jitter)
                });
                if delay <= Duration::from_secs(1)
                    && delay < deadline.saturating_duration_since(Instant::now())
                {
                    std::thread::sleep(delay);
                    continue;
                }
            }
            return Err(response_error(status, error, retry_after));
        }
        unreachable!()
    }
    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(reqwest::Method::GET, path, None)
    }
    fn delete<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let response = self
            .client
            .delete(self.url(path)?)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .map_err(reqwest::Error::without_url)
            .context("HTTP registry request failed")?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let mut bytes = Vec::new();
        response
            .take((RESPONSE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .context("read HTTP registry response")?;
        ensure!(
            bytes.len() <= RESPONSE_LIMIT,
            "HTTP registry response exceeded size limit"
        );
        let error = serde_json::from_slice::<p::ApiError>(&bytes).ok();
        let retry_after = error.as_ref().and_then(|error| error.retry_after_seconds);
        Err(response_error(status, error, retry_after))
    }
    fn send<B: Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.request(method, path, Some(serde_json::to_value(body)?))
    }
    fn address(&self, session_file: String) -> p::Address {
        p::Address {
            machine: self.machine.clone(),
            session_file,
        }
    }
}
fn response_error(
    status: reqwest::StatusCode,
    error: Option<p::ApiError>,
    retry_after: Option<u64>,
) -> anyhow::Error {
    let suffix = retry_after
        .map(|seconds| format!(" [retry_after_seconds={seconds}]"))
        .unwrap_or_default();
    if let Some(error) = error {
        let code = serde_json::to_value(error.error).unwrap_or_default();
        anyhow::anyhow!(
            "HTTP registry {}: {}{suffix}",
            code.as_str().unwrap_or("internal"),
            error.message
        )
    } else {
        anyhow::anyhow!("HTTP registry returned status {status}{suffix}")
    }
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}
fn output<T: Serialize>(value: &T, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}
fn current_file() -> Result<String> {
    std::env::var("AGENT_ID_SESSION_FILE").context("remote current requires AGENT_ID_SESSION_FILE")
}
fn output_assignment(assignment: &p::Assignment, json: bool) -> Result<()> {
    if json {
        output(assignment, true)
    } else {
        println!(
            "{} ({})  {}:{}",
            assignment.name,
            assignment.slug,
            assignment.address.machine,
            assignment.address.session_file
        );
        Ok(())
    }
}
fn output_lookup(result: &p::LookupResponse, json: bool) -> Result<()> {
    if json {
        output(result, true)
    } else {
        output_assignment(&result.assignment, false)?;
        if let Some(presence) = &result.presence {
            println!(
                "liveness={} activity={}",
                serde_json::to_value(presence.liveness)?
                    .as_str()
                    .unwrap_or("unknown"),
                presence.activity
            );
        } else {
            println!("liveness=offline activity=unknown");
        }
        Ok(())
    }
}
fn output_discover(result: &p::DiscoverResponse, json: bool) -> Result<()> {
    if json {
        return output(result, true);
    }
    for agent in &result.agents {
        let address = &agent.assignment.address;
        let activity = agent
            .activity
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let last_seen = agent
            .last_seen_at
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "never".to_owned());
        println!(
            "{} ({})  {}:{}  liveness={} activity={} last_seen={}",
            agent.assignment.name,
            agent.assignment.slug,
            address.machine,
            address.session_file,
            serde_json::to_value(agent.liveness)?
                .as_str()
                .unwrap_or("unknown"),
            activity,
            last_seen
        );
        if let Some(summary) = &agent.assignment.summary {
            println!("  summary: {}", summary.text);
        }
    }
    Ok(())
}

pub(crate) fn run(command: Commands, config: &config::Resolved) -> Result<()> {
    if let Commands::Presence(args) = command {
        if let PresenceCommand::Probe { json } = args.command {
            let is_http = config.backend == cli::Backend::Http;
            if json {
                println!("{{\"http\":{is_http}}}");
            } else {
                println!("{}", if is_http { "http" } else { "local" });
            }
            return Ok(());
        }
        ensure!(
            config.backend == cli::Backend::Http,
            "presence operation requires the HTTP backend"
        );
        let remote = Remote::new(config)?;
        return run_presence(args.command, &remote);
    }
    ensure!(
        config.backend == cli::Backend::Http,
        "HTTP backend required"
    );
    if let Commands::Prime(args) = command {
        return crate::prime::execute(&args);
    }
    if matches!(command, Commands::Prune(_)) {
        bail!("prune is not supported by the HTTP backend");
    }
    let remote = Remote::new(config)?;
    match command {
        Commands::Register(args) => {
            let harness_id = args
                .harness_id
                .clone()
                .or(args.explicit_session().map(str::to_owned))
                .or_else(|| std::env::var("AGENT_ID_SESSION_ID").ok());
            let session_file = args
                .session_file
                .context("HTTP register requires --session-file")?;
            ensure!(
                std::path::Path::new(&session_file).is_absolute(),
                "session file must be absolute"
            );
            let body = p::RegisterRequest {
                session_file,
                harness_id,
                realm: args.realm,
                family: args.family,
            };
            let result: p::Assignment = remote.send(reqwest::Method::POST, "assignments", &body)?;
            output_assignment(&result, args.json)
        }
        Commands::Lookup(args) => {
            ensure!(
                args.session_file.is_some() || args.machine.is_none(),
                "--machine requires --session-file"
            );
            let selector = if let Some(path) = args.session_file {
                ensure!(
                    std::path::Path::new(&path).is_absolute(),
                    "session file must be absolute"
                );
                let machine = args.machine.unwrap_or_else(|| remote.machine.clone());
                format!(
                    "machine={}&session_file={}",
                    urlencoding(&machine),
                    urlencoding(&path)
                )
            } else {
                let alias = args
                    .explicit_input()
                    .context("HTTP lookup requires an alias or --session-file")?;
                ensure!(
                    args.session_id.is_none(),
                    "bare session IDs are not supported by the HTTP backend"
                );
                format!("alias={}", urlencoding(alias))
            };
            let result: p::LookupResponse = remote.get(&format!("lookup?{selector}"))?;
            output_lookup(&result, args.json)
        }
        Commands::Current(args) => {
            let session_file = current_file()?;
            ensure!(
                std::path::Path::new(&session_file).is_absolute(),
                "session file must be absolute"
            );
            let address = remote.address(session_file);
            let selector = format!(
                "machine={}&session_file={}",
                urlencoding(&address.machine),
                urlencoding(&address.session_file)
            );
            let result: p::LookupResponse = remote.get(&format!("lookup?{selector}"))?;
            output_lookup(&result, args.json)
        }
        Commands::Annotate(args) => {
            ensure!(
                args.explicit_session().is_none(),
                "HTTP annotate does not accept session IDs; use --session-file"
            );
            ensure!(
                args.state.is_none()
                    && !args.clear_state
                    && args.cwd.is_none()
                    && !args.clear_cwd
                    && args.extensions.is_empty()
                    && args.clear_extensions.is_empty(),
                "HTTP annotate supports summary only"
            );
            ensure!(
                args.summary.is_some() || args.clear_summary,
                "HTTP annotate requires --summary or --clear-summary"
            );
            let session_file = args
                .session_file
                .or_else(|| current_file().ok())
                .context("HTTP annotate requires --session-file or AGENT_ID_SESSION_FILE")?;
            ensure!(
                std::path::Path::new(&session_file).is_absolute(),
                "session file must be absolute"
            );
            let address = remote.address(session_file);
            let summary = if args.clear_summary {
                None
            } else {
                args.summary
            };
            let body = p::SummaryUpdate { address, summary };
            let result: p::Assignment =
                remote.send(reqwest::Method::PATCH, "assignments", &body)?;
            output_assignment(&result, args.json)
        }
        Commands::Discover(args) => {
            let body = p::DiscoverRequest {
                include_offline: args.all,
                recent_hours: args.recent,
                realm: args.realm,
                limit: (args.limit != 0).then_some(args.limit),
            };
            let result: p::DiscoverResponse =
                remote.send(reqwest::Method::POST, "discover", &body)?;
            output_discover(&result, args.json)
        }
        Commands::Prune(_) | Commands::Prime(_) | Commands::Presence(_) => unreachable!(),
    }
}
fn urlencoding(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
fn run_presence(command: PresenceCommand, remote: &Remote) -> Result<()> {
    match command {
        PresenceCommand::Probe { json } => {
            if json {
                println!("{{\"http\":true}}");
            } else {
                println!("http");
            }
            Ok(())
        }
        PresenceCommand::Generation { session_file, json } => {
            ensure!(
                std::path::Path::new(&session_file).is_absolute(),
                "session file must be absolute"
            );
            let address = remote.address(session_file);
            let path = format!(
                "presence/generation?machine={}&session_file={}",
                urlencoding(&address.machine),
                urlencoding(&address.session_file)
            );
            let response: p::GenerationResponse = remote.get(&path)?;
            output(&response, json)
        }
        PresenceCommand::Open {
            session_file,
            generation,
            activation_id,
            attempt_id,
            activity,
            cwd,
            locator,
            json,
        } => {
            ensure!(
                std::path::Path::new(&session_file).is_absolute(),
                "session file must be absolute"
            );
            let body = p::OpenPresenceRequest {
                address: remote.address(session_file),
                activation_id,
                expected_generation: generation,
                client_attempt_id: attempt_id,
                activity,
                observed_at: None,
                location: (cwd.is_some() || locator.is_some()).then_some(p::RuntimeLocation {
                    cwd,
                    verified_locator: locator,
                }),
            };
            let response: p::OpenPresenceResponse =
                remote.send(reqwest::Method::POST, "presence", &body)?;
            output(&response, json)
        }
        PresenceCommand::Update {
            lease_id,
            activation_id,
            generation,
            sequence,
            activity,
            cwd,
            locator,
            json,
        } => {
            ensure!(sequence > 0, "presence sequence must be positive");
            let location = (cwd.is_some() || locator.is_some()).then_some(p::RuntimeLocation {
                cwd,
                verified_locator: locator,
            });
            let body = p::UpdatePresenceRequest {
                lease_id,
                activation_id,
                generation,
                sequence,
                activity,
                observed_at: None,
                location,
            };
            let response: p::Presence = remote.send(reqwest::Method::PUT, "presence", &body)?;
            output(&response, json)
        }
        PresenceCommand::Renew {
            lease_id,
            activation_id,
            generation,
            sequence,
            activity,
            json,
        } => {
            ensure!(sequence > 0, "presence sequence must be positive");
            let body = p::UpdatePresenceRequest {
                lease_id,
                activation_id,
                generation,
                sequence,
                activity,
                observed_at: None,
                location: None,
            };
            let response: p::Presence = remote.send(reqwest::Method::PUT, "presence", &body)?;
            output(&response, json)
        }
        PresenceCommand::Close {
            lease_id,
            activation_id,
            generation,
            json,
        } => {
            let body = p::ClosePresenceRequest {
                lease_id,
                activation_id,
                generation,
            };
            remote.delete("presence", &body)?;
            if json {
                println!("{{\"closed\":true}}");
            } else {
                println!("closed");
            }
            Ok(())
        }
    }
}
