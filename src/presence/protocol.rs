//! Shared JSON wire types for the Agent ID Presence HTTP v1 API.
//!
//! These types describe the protocol only; transport and server dependencies stay
//! outside the crate's local registry implementation.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::activity::ActivityStateValue;

pub const API_PREFIX: &str = "/v1/agent-id";
pub const DEFAULT_RENEWAL_SECONDS: u64 = 30;
pub const DEFAULT_LEASE_SECONDS: u64 = 90;

/// Stable machine identity plus the exact absolute harness session-file string.
/// The file path is opaque to the server and is not normalized or resolved there.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Address {
    pub machine: String,
    pub session_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisterRequest {
    pub session_file: String,
    /// Actual harness session ID, not the harness kind (for example, not "pi").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Assignment {
    pub address: Address,
    pub name: String,
    pub slug: String,
    pub realm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<TimestampedSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimestampedSummary {
    pub text: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum LookupSelector {
    Address(Address),
    Alias { alias: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LookupResponse {
    pub assignment: Assignment,
    pub presence: Option<Presence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SummaryUpdate {
    pub address: Address,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenPresenceRequest {
    pub address: Address,
    /// Stable identifier for this running publisher activation.
    pub activation_id: String,
    /// Observed generation for compare-and-swap acquisition.
    pub expected_generation: u64,
    /// Unique request idempotency key. Retries of this request reuse it.
    pub client_attempt_id: String,
    /// Current observed activity; this is a snapshot, not an event to replay.
    pub activity: ActivityStateValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<RuntimeLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeLocation {
    /// Working directory reported by the publisher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Coarse, publisher-verified locator; not a DNS/fleet identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_locator: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenerationResponse {
    /// Latest generation, including expired or closed leases; zero means none acquired.
    pub generation: u64,
    pub presence: Option<Presence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenPresenceResponse {
    pub lease_id: String,
    pub activation_id: String,
    pub generation: u64,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdatePresenceRequest {
    /// Server-issued opaque lease identifier; used to fence stale writes.
    pub lease_id: String,
    /// Publisher instance that acquired this lease.
    pub activation_id: String,
    pub generation: u64,
    /// Monotonically increasing snapshot number within this lease (starts at 1).
    pub sequence: u64,
    /// Full current snapshot; never apply as a historical transition.
    pub activity: ActivityStateValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<RuntimeLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosePresenceRequest {
    pub lease_id: String,
    pub activation_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Presence {
    pub lease_id: String,
    pub generation: u64,
    pub activation_id: String,
    pub liveness: Liveness,
    pub activity: ActivityStateValue,
    pub activity_updated_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<RuntimeLocation>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Liveness {
    Live,
    Offline,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoverRequest {
    #[serde(default)]
    pub include_offline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_hours: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredAgent {
    pub assignment: Assignment,
    pub liveness: Liveness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<ActivityStateValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<RuntimeLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoverResponse {
    pub agents: Vec<DiscoveredAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiError {
    pub error: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    StaleLease,
    ExpiredLease,
    Unsupported,
    Unavailable,
    Internal,
}
