use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::names;

use super::protocol::{
    Address, Assignment, ClosePresenceRequest, DiscoverRequest, DiscoverResponse, DiscoveredAgent,
    ErrorCode, GenerationResponse, Liveness, LookupResponse, LookupSelector, OpenPresenceRequest,
    OpenPresenceResponse, Presence, RuntimeLocation, SummaryUpdate, TimestampedSummary,
    UpdatePresenceRequest,
};

const APPLICATION_ID: i32 = 0x4149_4450; // AIDP
const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ALIAS_BYTES: usize = 512;
const MAX_LEASE_NUMBER: u64 = i64::MAX as u64;

fn sqlite_flags(create: bool) -> rusqlite::OpenFlags {
    let mut flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= rusqlite::OpenFlags::SQLITE_OPEN_CREATE;
    }
    flags
}
static LEASE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Typed failures returned by the presence repository and suitable for HTTP mapping.
#[derive(Debug)]
pub enum StoreError {
    Conflict,
    InvalidRequest,
    Forbidden,
    StaleLease,
    ExpiredLease,
    NotFound,
    Unavailable,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for StoreError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<Self>() {
            Ok(store_error) => store_error,
            Err(error) if error.chain().any(|cause| cause.downcast_ref::<rusqlite::Error>().is_some_and(|sqlite| {
                matches!(sqlite, rusqlite::Error::SqliteFailure(code, _) if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
            })) => Self::Unavailable,
            Err(error) => Self::Internal(error),
        }
    }
}

impl StoreError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Conflict => ErrorCode::Conflict,
            Self::InvalidRequest => ErrorCode::InvalidRequest,
            Self::Forbidden => ErrorCode::Forbidden,
            Self::StaleLease => ErrorCode::StaleLease,
            Self::ExpiredLease => ErrorCode::ExpiredLease,
            Self::NotFound => ErrorCode::NotFound,
            Self::Unavailable => ErrorCode::Unavailable,
            Self::Internal(_) => ErrorCode::Internal,
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Conflict => "presence generation conflict",
            Self::InvalidRequest => "invalid presence request",
            Self::Forbidden => "publisher does not own this machine",
            Self::StaleLease => "presence lease is no longer current",
            Self::ExpiredLease => "presence lease has expired",
            Self::NotFound => "assignment not found",
            Self::Unavailable => "presence storage is unavailable",
            Self::Internal(_) => "presence storage failure",
        })
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Internal(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

type Result<T> = std::result::Result<T, StoreError>;
type Clock = dyn Fn() -> DateTime<Utc> + Send + Sync;

/// Server-local, independently versioned SQLite persistence for durable identities and leases.
#[derive(Clone)]
pub struct PresenceStore {
    path: PathBuf,
    clock: Arc<Clock>,
}

impl std::fmt::Debug for PresenceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresenceStore")
            .field("path", &self.path)
            .finish()
    }
}

impl PresenceStore {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::with_clock(path, Utc::now)
    }

    fn with_clock(
        path: impl AsRef<Path>,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let absolute = std::path::absolute(path.as_ref())?;
        let parent = absolute
            .parent()
            .ok_or_else(|| anyhow::anyhow!("expected a SQLite filename"))?;
        std::fs::create_dir_all(parent)?;
        let path = parent.canonicalize()?.join(
            absolute
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("expected a SQLite filename"))?,
        );
        anyhow::ensure!(
            !path.is_symlink(),
            "presence SQLite filename cannot be a symlink: {}",
            path.display()
        );
        let store = Self {
            path,
            clock: Arc::new(clock),
        };
        store.initialize()?;
        Ok(store)
    }

    pub fn register(
        &self,
        request: &super::protocol::RegisterRequest,
        machine: &str,
    ) -> Result<Assignment> {
        validate_register(request, machine)?;
        let address = Address {
            machine: machine.to_owned(),
            session_file: request.session_file.clone(),
        };
        self.write(|tx| {
            let now = (self.clock)();
            if let Some(assignment) = assignment_by_address(tx, &address)? {
                return Ok(assignment);
            }

            let (first_names, family_names) = (names::first_names(), names::family_names());
            anyhow::ensure!(!first_names.is_empty() && !family_names.is_empty(), "name catalog is empty");
            for attempt in 0..first_names.len().saturating_mul(family_names.len()) {
                let digest = Sha256::digest(format!("{}:{}", address.machine, address.session_file));
                let first_seed = u64::from_be_bytes(digest[0..8].try_into().unwrap()) as usize;
                let family_seed = u64::from_be_bytes(digest[8..16].try_into().unwrap()) as usize;
                let first = first_names[first_seed.wrapping_add(attempt) % first_names.len()];
                let family = request.family.as_deref().unwrap_or_else(|| {
                    family_names[family_seed.wrapping_add(attempt / first_names.len()) % family_names.len()]
                });
                let realm = request.realm.as_deref().unwrap_or("earth");
                let name = format!("{first} {family} of {realm}");
                let slug = make_slug(first, family, realm);
                if name.len() > MAX_ALIAS_BYTES || slug.len() > MAX_ALIAS_BYTES {
                    return Err(StoreError::InvalidRequest.into());
                }
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO presence_assignments
                     (machine, session_file, name, slug, realm, harness_id, created_at, updated_at, summary, summary_updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, NULL, NULL)",
                    params![address.machine, address.session_file, name, slug, realm, request.harness_id, stamp(now)],
                )?;
                if inserted == 0 {
                    continue;
                }
                tx.execute(
                    "INSERT INTO presence_aliases(alias, machine, session_file) VALUES (?1, ?2, ?3), (?4, ?2, ?3)",
                    params![name, address.machine, address.session_file, slug],
                )?;
                return assignment_by_address(tx, &address)?.ok_or_else(|| anyhow::anyhow!("inserted assignment disappeared"));
            }
            Err(StoreError::Conflict.into())
        }).map_err(StoreError::from)
    }

    pub fn lookup(&self, selector: &LookupSelector) -> Result<LookupResponse> {
        if matches!(selector, LookupSelector::Alias { alias } if alias.is_empty() || alias.len() > MAX_ALIAS_BYTES)
        {
            return Err(StoreError::InvalidRequest);
        }
        self.read(|tx| {
            let now = (self.clock)();
            let assignment = match selector {
                LookupSelector::Address(address) => assignment_by_address(tx, address)?,
                LookupSelector::Alias { alias } => {
                    let address = tx
                        .query_row(
                            "SELECT machine, session_file FROM presence_aliases WHERE alias=?1",
                            [alias],
                            |row| {
                                Ok(Address {
                                    machine: row.get(0)?,
                                    session_file: row.get(1)?,
                                })
                            },
                        )
                        .optional()?;
                    address
                        .map(|address| assignment_by_address(tx, &address))
                        .transpose()?
                        .flatten()
                }
            }
            .ok_or(StoreError::NotFound)?;
            Ok(LookupResponse {
                presence: presence_for(tx, &assignment.address, now)?,
                assignment,
            })
        })
        .map_err(StoreError::from)
    }

    pub fn update_summary(&self, machine: &str, update: &SummaryUpdate) -> Result<Assignment> {
        if update.summary.as_ref().is_some_and(|summary| {
            summary.chars().count() > 240 || summary.chars().any(char::is_control)
        }) {
            return Err(StoreError::InvalidRequest);
        }
        self.write(|tx| {
            if update.address.machine != machine {
                return Err(StoreError::Forbidden.into());
            }
            let now = (self.clock)();
            let mut assignment =
                assignment_by_address(tx, &update.address)?.ok_or(StoreError::NotFound)?;
            assignment.updated_at = now;
            assignment.summary = update.summary.as_ref().map(|text| TimestampedSummary {
                text: text.clone(),
                updated_at: now,
            });
            tx.execute(
                "UPDATE presence_assignments SET summary=?3, summary_updated_at=?4, updated_at=?5
                 WHERE machine=?1 AND session_file=?2",
                params![
                    update.address.machine,
                    update.address.session_file,
                    update.summary,
                    update.summary.as_ref().map(|_| stamp(now)),
                    stamp(now)
                ],
            )?;
            Ok(assignment)
        })
        .map_err(StoreError::from)
    }

    pub fn generation(&self, address: &Address) -> Result<GenerationResponse> {
        self.read(|tx| {
            let now = (self.clock)();
            if assignment_by_address(tx, address)?.is_none() {
                return Err(StoreError::NotFound.into());
            }
            let (generation, lease): (u64, Option<String>) = tx.query_row(
                "SELECT generation, lease_id FROM presence_generations WHERE machine=?1 AND session_file=?2",
                params![address.machine, address.session_file],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?.unwrap_or((0, None));
            let presence = lease
                .map(|_| presence_for(tx, address, now))
                .transpose()?
                .flatten()
                .filter(|presence| presence.liveness == Liveness::Live);
            Ok(GenerationResponse { generation, presence })
        }).map_err(StoreError::from)
    }

    pub fn open_presence(&self, request: &OpenPresenceRequest) -> Result<OpenPresenceResponse> {
        validate_identifier(&request.activation_id)?;
        validate_identifier(&request.client_attempt_id)?;
        validate_location(request.location.as_ref())?;
        if request.expected_generation > MAX_LEASE_NUMBER {
            return Err(StoreError::InvalidRequest);
        }
        self.write(|tx| {
            let now = (self.clock)();
            if assignment_by_address(tx, &request.address)?.is_none() {
                return Err(StoreError::NotFound.into());
            }
            if let Some((lease_id, generation, activation_id)) = tx.query_row(
                "SELECT lease_id, generation, activation_id FROM presence_attempts
                 WHERE machine=?1 AND session_file=?2 AND attempt_id=?3",
                params![request.address.machine, request.address.session_file, request.client_attempt_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, String>(2)?)),
            ).optional()? {
                if activation_id != request.activation_id || generation.checked_sub(1) != Some(request.expected_generation) {
                    return Err(StoreError::InvalidRequest.into());
                }
                let current: Option<(String, String, String, Option<String>)> = tx.query_row(
                    "SELECT lease_id, activation_id, expires_at, closed_at FROM presence_generations WHERE machine=?1 AND session_file=?2 AND generation=?3",
                    params![request.address.machine, request.address.session_file, generation], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                ).optional()?;
                let Some((current_lease_id, current_activation, current_expiry, closed_at)) = current else { return Err(StoreError::StaleLease.into()); };
                if current_lease_id != lease_id || current_activation != activation_id || closed_at.is_some() { return Err(StoreError::StaleLease.into()); }
                let expires_at = parse_stamp(&current_expiry)?;
                if expires_at <= now { return Err(StoreError::ExpiredLease.into()); }
                return Ok(OpenPresenceResponse { lease_id, generation, activation_id, expires_at });
            }

            let current_generation: u64 = tx.query_row(
                "SELECT generation FROM presence_generations WHERE machine=?1 AND session_file=?2",
                params![request.address.machine, request.address.session_file], |row| row.get(0),
            ).optional()?.unwrap_or(0);
            if current_generation != request.expected_generation { return Err(StoreError::StaleLease.into()); }
            let generation = current_generation.checked_add(1)
                .filter(|generation| *generation <= MAX_LEASE_NUMBER)
                .ok_or(StoreError::Conflict)?;
            let lease_id = new_lease_id(&request.address, generation, now);
            let expires_at = now + TimeDelta::seconds(super::protocol::DEFAULT_LEASE_SECONDS as i64);
            let activity = serde_json::to_string(&request.activity)?;
            let location = request.location.as_ref().map(serde_json::to_string).transpose()?;
            tx.execute(
                "INSERT INTO presence_generations(machine, session_file, generation, lease_id, activation_id, expires_at, activity, activity_updated_at, location, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?8)
                 ON CONFLICT(machine, session_file) DO UPDATE SET generation=excluded.generation, lease_id=excluded.lease_id,
                   activation_id=excluded.activation_id, expires_at=excluded.expires_at, activity=excluded.activity,
                   activity_updated_at=excluded.activity_updated_at, location=excluded.location, last_seen_at=excluded.last_seen_at, last_sequence=0, closed_at=NULL",
                params![request.address.machine, request.address.session_file, generation, lease_id, request.activation_id, stamp(expires_at), activity, stamp(now), location],
            )?;
            tx.execute(
                "INSERT INTO presence_attempts(machine, session_file, attempt_id, lease_id, generation, activation_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![request.address.machine, request.address.session_file, request.client_attempt_id, lease_id, generation, request.activation_id],
            )?;
            Ok(OpenPresenceResponse { lease_id, activation_id: request.activation_id.clone(), generation, expires_at })
        }).map_err(StoreError::from)
    }

    pub fn update_presence(
        &self,
        machine: &str,
        request: &UpdatePresenceRequest,
    ) -> Result<Presence> {
        validate_identifier(&request.lease_id)?;
        validate_identifier(&request.activation_id)?;
        validate_location(request.location.as_ref())?;
        if !(1..=MAX_LEASE_NUMBER).contains(&request.sequence)
            || !(1..=MAX_LEASE_NUMBER).contains(&request.generation)
        {
            return Err(StoreError::InvalidRequest);
        }
        self.write(|tx| {
            let now = (self.clock)();
            let row = current_lease(tx, &request.lease_id, request.generation)?.ok_or(StoreError::StaleLease)?;
            if row.address.machine != machine { return Err(StoreError::Forbidden.into()); }
            if row.activation_id != request.activation_id { return Err(StoreError::StaleLease.into()); }
            if row.closed_at.is_some() { return Err(StoreError::StaleLease.into()); }
            if parse_stamp(&row.expires_at)? <= now { return Err(StoreError::ExpiredLease.into()); }
            let last_sequence: u64 = tx.query_row("SELECT last_sequence FROM presence_generations WHERE machine=?1 AND session_file=?2 AND generation=?3",
                params![row.address.machine, row.address.session_file, request.generation], |row| row.get(0))?;
            if request.sequence <= last_sequence {
                return presence_for(tx, &row.address, now)?.ok_or(StoreError::StaleLease.into());
            }
            let expires_at = now + TimeDelta::seconds(super::protocol::DEFAULT_LEASE_SECONDS as i64);
            tx.execute(
                "UPDATE presence_generations SET expires_at=?4, activity=?5, activity_updated_at=?6, location=?7, last_seen_at=?6, last_sequence=?8
                 WHERE machine=?1 AND session_file=?2 AND generation=?3",
                params![row.address.machine, row.address.session_file, request.generation, stamp(expires_at), serde_json::to_string(&request.activity)?, stamp(now), request.location.as_ref().map(serde_json::to_string).transpose()?, request.sequence],
            )?;
            Ok(Presence { lease_id: request.lease_id.clone(), generation: request.generation, activation_id: row.activation_id,
                liveness: Liveness::Live, activity: request.activity, activity_updated_at: now, expires_at, location: request.location.clone() })
        }).map_err(StoreError::from)
    }

    pub fn close_presence(&self, machine: &str, request: &ClosePresenceRequest) -> Result<()> {
        validate_identifier(&request.lease_id)?;
        validate_identifier(&request.activation_id)?;
        if !(1..=MAX_LEASE_NUMBER).contains(&request.generation) {
            return Err(StoreError::InvalidRequest);
        }
        self.write(|tx| {
            let now = (self.clock)();
            let row = current_lease(tx, &request.lease_id, request.generation)?.ok_or(StoreError::StaleLease)?;
            if row.address.machine != machine { return Err(StoreError::Forbidden.into()); }
            if row.activation_id != request.activation_id { return Err(StoreError::StaleLease.into()); }
            if row.closed_at.is_some() { return Err(StoreError::StaleLease.into()); }
            if parse_stamp(&row.expires_at)? <= now { return Err(StoreError::ExpiredLease.into()); }
            tx.execute("UPDATE presence_generations SET expires_at=?4, closed_at=?4 WHERE machine=?1 AND session_file=?2 AND generation=?3",
                params![row.address.machine, row.address.session_file, request.generation, stamp(now)])?;
            Ok(())
        }).map_err(StoreError::from)
    }

    pub fn discover(&self, request: &DiscoverRequest) -> Result<DiscoverResponse> {
        if request.recent_hours.is_some_and(|hours| hours < 0)
            || request.limit.is_some_and(|limit| limit > 10_000)
            || request
                .realm
                .as_ref()
                .is_some_and(|realm| realm.is_empty() || realm.len() > 128)
        {
            return Err(StoreError::InvalidRequest);
        }
        self.read(|tx| {
            let now = (self.clock)();
            let mut stmt = tx.prepare("SELECT machine, session_file FROM presence_assignments
                WHERE (?1 IS NULL OR realm=?1) ORDER BY updated_at DESC, machine ASC, session_file ASC")?;
            let rows = stmt.query_map([request.realm.as_deref()], |row| Ok(Address { machine: row.get(0)?, session_file: row.get(1)? }))?;
            let mut agents = Vec::new();
            if request.limit == Some(0) { return Ok(DiscoverResponse { agents: Vec::new() }); }
            let cutoff = request
                .recent_hours
                .map(|hours| {
                    let delta = TimeDelta::try_hours(hours).ok_or(StoreError::InvalidRequest)?;
                    now.checked_sub_signed(delta).ok_or(StoreError::InvalidRequest)
                })
                .transpose()?;
            for address in rows {
                let address = address?;
                let assignment = assignment_by_address(tx, &address)?.expect("selected assignment exists");
                if cutoff.is_some_and(|cutoff| assignment.updated_at < cutoff) { continue; }
                let presence = presence_for(tx, &address, now)?;
                let is_live = presence.as_ref().is_some_and(|p| p.liveness == Liveness::Live);
                if !request.include_offline && !is_live { continue; }
                agents.push(DiscoveredAgent {
                    assignment,
                    liveness: if is_live { Liveness::Live } else { Liveness::Offline },
                    last_seen_at: presence.as_ref().map(|p| p.activity_updated_at),
                    activity: if is_live { presence.as_ref().map(|p| p.activity) } else { None },
                    activity_updated_at: if is_live { presence.as_ref().map(|p| p.activity_updated_at) } else { None },
                    location: if is_live { presence.as_ref().and_then(|p| p.location.clone()) } else { None },
                });
                if request.limit.is_some_and(|limit| agents.len() >= limit) { break; }
            }
            Ok(DiscoverResponse { agents })
        }).map_err(StoreError::from)
    }

    fn initialize(&self) -> anyhow::Result<()> {
        let db = Connection::open_with_flags(&self.path, sqlite_flags(true))?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        let mut db = db;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let app_id: i32 = tx.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        let user_version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if app_id == APPLICATION_ID && user_version == 0 {
            let version: Option<i64> = tx
                .query_row("SELECT version FROM presence_schema_version", [], |row| {
                    row.get(0)
                })
                .optional()?;
            anyhow::ensure!(
                version == Some(SCHEMA_VERSION),
                "unsupported presence schema version"
            );
            tx.commit()?;
            return Ok(());
        }
        let schema_empty: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)",
            [],
            |row| row.get(0),
        )?;
        let is_empty_file = std::fs::metadata(&self.path)?.len() == 0;
        anyhow::ensure!(
            app_id == 0 && user_version == 0 && schema_empty && is_empty_file,
            "not a fresh Agent ID presence database"
        );
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.execute_batch("CREATE TABLE presence_schema_version(version INTEGER NOT NULL CHECK(version >= 1));
            INSERT INTO presence_schema_version(version) VALUES (1);
            CREATE TABLE presence_assignments(
                machine TEXT NOT NULL, session_file TEXT NOT NULL, name TEXT NOT NULL, slug TEXT NOT NULL UNIQUE,
                realm TEXT NOT NULL, harness_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                summary TEXT, summary_updated_at TEXT, PRIMARY KEY(machine, session_file));
            CREATE TABLE presence_aliases(alias TEXT PRIMARY KEY, machine TEXT NOT NULL, session_file TEXT NOT NULL,
                FOREIGN KEY(machine, session_file) REFERENCES presence_assignments(machine, session_file) ON DELETE CASCADE);
            CREATE TABLE presence_generations(
                machine TEXT NOT NULL, session_file TEXT NOT NULL, generation INTEGER NOT NULL CHECK(generation > 0),
                lease_id TEXT NOT NULL UNIQUE, activation_id TEXT NOT NULL, expires_at TEXT NOT NULL,
                activity TEXT NOT NULL, activity_updated_at TEXT NOT NULL, location TEXT, last_seen_at TEXT NOT NULL,
                last_sequence INTEGER NOT NULL DEFAULT 0 CHECK(last_sequence >= 0), closed_at TEXT,
                PRIMARY KEY(machine, session_file), FOREIGN KEY(machine, session_file)
                REFERENCES presence_assignments(machine, session_file) ON DELETE CASCADE);
            CREATE TABLE presence_attempts(
                machine TEXT NOT NULL, session_file TEXT NOT NULL, attempt_id TEXT NOT NULL, lease_id TEXT NOT NULL,
                generation INTEGER NOT NULL, activation_id TEXT NOT NULL,
                PRIMARY KEY(machine, session_file, attempt_id));
            CREATE INDEX presence_assignments_updated ON presence_assignments(updated_at DESC, machine, session_file);
            CREATE INDEX presence_attempts_lease ON presence_attempts(lease_id, generation);")?;
        tx.commit()?;
        Ok(())
    }

    fn read<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut db = Connection::open_with_flags(&self.path, sqlite_flags(false))?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
        schema_ready(&tx)?;
        let value = operation(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    fn write<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut db = Connection::open_with_flags(&self.path, sqlite_flags(false))?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        schema_ready(&tx)?;
        let value = operation(&tx)?;
        tx.commit()?;
        Ok(value)
    }
}

fn schema_ready(tx: &Transaction<'_>) -> anyhow::Result<()> {
    let app_id: i32 = tx.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    let user_version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let version: Option<i64> = tx
        .query_row("SELECT version FROM presence_schema_version", [], |row| {
            row.get(0)
        })
        .optional()?;
    anyhow::ensure!(
        app_id == APPLICATION_ID && user_version == 0 && version == Some(SCHEMA_VERSION),
        "incompatible Agent ID presence database"
    );
    Ok(())
}

struct LeaseRow {
    address: Address,
    activation_id: String,
    expires_at: String,
    closed_at: Option<String>,
}

fn current_lease(
    tx: &Transaction<'_>,
    lease_id: &str,
    generation: u64,
) -> anyhow::Result<Option<LeaseRow>> {
    Ok(tx
        .query_row(
            "SELECT machine, session_file, activation_id, expires_at, closed_at FROM presence_generations
        WHERE lease_id=?1 AND generation=?2",
            params![lease_id, generation],
            |row| {
                Ok(LeaseRow {
                    address: Address {
                        machine: row.get(0)?,
                        session_file: row.get(1)?,
                    },
                    activation_id: row.get(2)?,
                    expires_at: row.get(3)?,
                    closed_at: row.get(4)?,
                })
            },
        )
        .optional()?)
}

fn assignment_by_address(
    tx: &Transaction<'_>,
    address: &Address,
) -> anyhow::Result<Option<Assignment>> {
    Ok(tx.query_row("SELECT name, slug, realm, harness_id, created_at, updated_at, summary, summary_updated_at
        FROM presence_assignments WHERE machine=?1 AND session_file=?2", params![address.machine, address.session_file], |row| {
        let summary: Option<String> = row.get(6)?;
        let summary_updated_at: Option<String> = row.get(7)?;
        Ok(Assignment {
            address: address.clone(), name: row.get(0)?, slug: row.get(1)?, realm: row.get(2)?, harness_id: row.get(3)?,
            created_at: parse_stamp(&row.get::<_, String>(4)?).map_err(to_sql_error)?,
            updated_at: parse_stamp(&row.get::<_, String>(5)?).map_err(to_sql_error)?,
            summary: match summary {
                Some(text) => Some(TimestampedSummary {
                    text,
                    updated_at: parse_stamp(summary_updated_at.as_deref().ok_or(rusqlite::Error::InvalidQuery)?).map_err(to_sql_error)?,
                }),
                None => None,
            },
        })
    }).optional()?)
}

fn presence_for(
    tx: &Transaction<'_>,
    address: &Address,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Presence>> {
    let row = tx.query_row("SELECT lease_id, generation, activation_id, expires_at, activity, activity_updated_at, location, closed_at
        FROM presence_generations WHERE machine=?1 AND session_file=?2", params![address.machine, address.session_file], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?,
                row.get::<_, String>(4)?, row.get::<_, String>(5)?, row.get::<_, Option<String>>(6)?, row.get::<_, Option<String>>(7)?))
        }).optional()?;
    row.map(
        |(
            lease_id,
            generation,
            activation_id,
            expiry,
            activity,
            activity_updated_at,
            location,
            closed_at,
        )| {
            let expires_at = parse_stamp(&expiry)?;
            Ok(Presence {
                lease_id,
                generation,
                activation_id,
                liveness: if closed_at.is_none() && expires_at > now {
                    Liveness::Live
                } else {
                    Liveness::Offline
                },
                activity: serde_json::from_str(&activity)?,
                activity_updated_at: parse_stamp(&activity_updated_at)?,
                expires_at,
                location: location
                    .map(|value| serde_json::from_str::<RuntimeLocation>(&value))
                    .transpose()?,
            })
        },
    )
    .transpose()
}

fn validate_register(request: &super::protocol::RegisterRequest, machine: &str) -> Result<()> {
    if machine.trim().is_empty()
        || machine.len() > 128
        || request.session_file.len() > 4096
        || request.session_file.chars().any(char::is_control)
        || !is_absolute_session_file(&request.session_file)
    {
        return Err(StoreError::InvalidRequest);
    }
    for value in [request.realm.as_deref(), request.family.as_deref()]
        .into_iter()
        .flatten()
    {
        if value.is_empty()
            || value.len() > 128
            || !value
                .chars()
                .all(|ch| ch.is_ascii_alphabetic() || matches!(ch, '-' | '\''))
            || !value
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            || !value
                .chars()
                .last()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
        {
            return Err(StoreError::InvalidRequest);
        }
    }
    if request
        .harness_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 512 || id.chars().any(char::is_control))
    {
        return Err(StoreError::InvalidRequest);
    }
    Ok(())
}

fn is_absolute_session_file(value: &str) -> bool {
    value.starts_with('/')
        || value.strip_prefix("\\\\").is_some_and(|unc| {
            let mut components = unc.split(['\\', '/']);
            (0..3).all(|_| components.next().is_some_and(|part| !part.is_empty()))
        })
        || (value.as_bytes().get(1) == Some(&b':')
            && value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
            && value
                .as_bytes()
                .get(2)
                .is_some_and(|byte| matches!(byte, b'/' | b'\\')))
}

fn validate_identifier(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(StoreError::InvalidRequest);
    }
    Ok(())
}

fn validate_location(location: Option<&RuntimeLocation>) -> Result<()> {
    if location.is_some_and(|location| {
        location
            .cwd
            .as_ref()
            .is_some_and(|value| value.len() > 4096 || value.chars().any(char::is_control))
            || location.verified_locator.as_ref().is_some_and(|value| {
                value.is_empty() || value.len() > 512 || value.chars().any(char::is_control)
            })
    }) {
        return Err(StoreError::InvalidRequest);
    }
    Ok(())
}

fn make_slug(first: &str, family: &str, realm: &str) -> String {
    [first, family, realm]
        .iter()
        .map(|part| part.to_ascii_lowercase().replace([' ', '\'', '_'], "-"))
        .collect::<Vec<_>>()
        .join("-")
}

fn new_lease_id(address: &Address, generation: u64, now: DateTime<Utc>) -> String {
    let counter = LEASE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let digest = Sha256::digest(format!(
        "{}:{}:{}:{}:{}",
        address.machine,
        address.session_file,
        generation,
        now.timestamp_nanos_opt().unwrap_or_default(),
        counter
    ));
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn stamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}
fn parse_stamp(value: &str) -> anyhow::Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}
fn to_sql_error(error: anyhow::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other(error.to_string())),
    )
}

#[cfg(test)]
mod tests;
