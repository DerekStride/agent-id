//! Mountable HTTP routes for the Agent ID presence registry.

use std::{path::Path, sync::Arc};

use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        DefaultBodyLimit, Query, Request, State,
    },
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use super::{
    auth::{Authenticator, Principal},
    protocol::{
        Address, ApiError, Assignment, ClosePresenceRequest, DiscoverRequest, DiscoverResponse,
        ErrorCode, GenerationResponse, Liveness, LookupResponse, LookupSelector,
        OpenPresenceRequest, OpenPresenceResponse, Presence, RegisterRequest, SummaryUpdate,
        UpdatePresenceRequest, API_PREFIX,
    },
    store::{PresenceStore, StoreError},
};

#[cfg(test)]
mod tests;

const BODY_LIMIT: usize = 32 * 1024;
const DB_CONCURRENCY: usize = 32;

#[derive(Clone)]
struct App {
    store: PresenceStore,
    db_slots: Arc<Semaphore>,
}

/// Construct only the Agent ID routes, without altering another service's
/// listener, authentication policy, or fallback.
pub fn routes(sqlite_path: &Path, credentials_file: &Path) -> anyhow::Result<Router> {
    let auth = Authenticator::from_file(credentials_file)?;
    let app = App {
        store: PresenceStore::open(sqlite_path)?,
        db_slots: Arc::new(Semaphore::new(DB_CONCURRENCY)),
    };
    let api = Router::new()
        .route("/assignments", post(register).patch(annotate))
        .route("/lookup", get(lookup))
        .route("/presence/generation", get(generation))
        .route("/presence", post(open).put(update).delete(close))
        .route("/discover", post(discover))
        .fallback(|| async { Failure(ErrorCode::NotFound, "Agent ID route not found") })
        .method_not_allowed_fallback(|| async {
            Failure(ErrorCode::Unsupported, "Agent ID operation not supported")
        })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(auth, authenticate))
        .with_state(app);
    Ok(Router::new().nest(API_PREFIX, api))
}

async fn authenticate(
    State(auth): State<Authenticator>,
    mut request: Request,
    next: Next,
) -> Response {
    let values = request.headers().get_all(header::AUTHORIZATION);
    let mut values = values.iter();
    let authorization = values.next().and_then(|value| value.to_str().ok());
    let mut response = match auth.authenticate(authorization.unwrap_or_default()) {
        Ok(principal) if values.next().is_none() => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        _ => Failure(ErrorCode::Unauthorized, "valid bearer credential required").into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn register(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    payload: Result<Json<RegisterRequest>, JsonRejection>,
) -> Reply<Assignment> {
    let payload = json_body(payload)?;
    app.json(move |store| store.register(&payload, principal.machine()))
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectorQuery {
    machine: Option<String>,
    session_file: Option<String>,
    alias: Option<String>,
}

async fn lookup(
    State(app): State<App>,
    query: Result<Query<SelectorQuery>, QueryRejection>,
) -> Reply<LookupResponse> {
    let request = query_body(query)?;
    let selector = match (request.machine, request.session_file, request.alias) {
        (Some(machine), Some(session_file), None) => LookupSelector::Address(Address {
            machine,
            session_file,
        }),
        (None, None, Some(alias)) => LookupSelector::Alias { alias },
        _ => {
            return Err(Failure(
                ErrorCode::InvalidRequest,
                "specify an alias or both machine and session_file",
            ))
        }
    };
    app.json(move |store| {
        let result = store.lookup(&selector)?;
        Ok(LookupResponse {
            assignment: result.assignment,
            presence: result
                .presence
                .filter(|presence| presence.liveness == Liveness::Live),
        })
    })
    .await
}

async fn annotate(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    payload: Result<Json<SummaryUpdate>, JsonRejection>,
) -> Reply<Assignment> {
    let payload = json_body(payload)?;
    own(&principal, &payload.address)?;
    app.json(move |store| store.update_summary(principal.machine(), &payload))
        .await
}

async fn generation(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    query: Result<Query<Address>, QueryRejection>,
) -> Reply<GenerationResponse> {
    let address = query_body(query)?;
    own(&principal, &address)?;
    app.json(move |store| store.generation(&address)).await
}

async fn open(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    payload: Result<Json<OpenPresenceRequest>, JsonRejection>,
) -> Reply<OpenPresenceResponse> {
    let payload = json_body(payload)?;
    own(&principal, &payload.address)?;
    app.json(move |store| store.open_presence(&payload)).await
}

async fn update(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    payload: Result<Json<UpdatePresenceRequest>, JsonRejection>,
) -> Reply<Presence> {
    let payload = json_body(payload)?;
    app.json(move |store| store.update_presence(principal.machine(), &payload))
        .await
}

async fn close(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    payload: Result<Json<ClosePresenceRequest>, JsonRejection>,
) -> Result<StatusCode, Failure> {
    let payload = json_body(payload)?;
    app.operation(move |store| store.close_presence(principal.machine(), &payload))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn discover(
    State(app): State<App>,
    payload: Result<Json<DiscoverRequest>, JsonRejection>,
) -> Reply<DiscoverResponse> {
    let payload = json_body(payload)?;
    app.json(move |store| store.discover(&payload)).await
}

fn own(principal: &Principal, address: &Address) -> Result<(), Failure> {
    if address.machine == principal.machine() {
        Ok(())
    } else {
        Err(Failure(
            ErrorCode::Forbidden,
            "credential cannot modify that machine",
        ))
    }
}

impl App {
    async fn operation<T: Send + 'static>(
        self,
        operation: impl FnOnce(&PresenceStore) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, Failure> {
        let slot = self
            .db_slots
            .try_acquire_owned()
            .map_err(|_| Failure(ErrorCode::Unavailable, "registry is busy"))?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            operation(&self.store)
        })
        .await
        .map_err(|_| Failure(ErrorCode::Internal, "registry operation failed"))?
        .map_err(Failure::from)
    }

    async fn json<T: Serialize + Send + 'static>(
        self,
        operation: impl FnOnce(&PresenceStore) -> Result<T, StoreError> + Send + 'static,
    ) -> Reply<T> {
        self.operation(operation).await.map(Json)
    }
}

fn json_body<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    value.map(|Json(value)| value).map_err(|_| {
        Failure(
            ErrorCode::InvalidRequest,
            "invalid or oversized JSON request",
        )
    })
}

fn query_body<T>(value: Result<Query<T>, QueryRejection>) -> Result<T, Failure> {
    value
        .map(|Query(value)| value)
        .map_err(|_| Failure(ErrorCode::InvalidRequest, "invalid query parameters"))
}

type Reply<T> = Result<Json<T>, Failure>;

struct Failure(ErrorCode, &'static str);

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        let code = error.code();
        let message = match code {
            ErrorCode::InvalidRequest => "invalid assignment or presence data",
            ErrorCode::Forbidden => "credential cannot modify that machine",
            ErrorCode::NotFound => "assignment not found",
            ErrorCode::Conflict => "assignment conflicts with another record",
            ErrorCode::StaleLease => "activation has been superseded",
            ErrorCode::ExpiredLease => "presence lease has expired",
            ErrorCode::Unavailable => "registry is temporarily unavailable",
            _ => "registry operation failed",
        };
        Self(code, message)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let Self(code, message) = self;
        let status = match code {
            ErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Conflict | ErrorCode::StaleLease | ErrorCode::ExpiredLease => {
                StatusCode::CONFLICT
            }
            ErrorCode::Unsupported => StatusCode::NOT_IMPLEMENTED,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let retry_after_seconds = (code == ErrorCode::Unavailable).then_some(1);
        let mut response = (
            status,
            Json(ApiError {
                error: code,
                message: message.to_owned(),
                retry_after_seconds,
            }),
        )
            .into_response();
        if code == ErrorCode::Unauthorized {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if retry_after_seconds.is_some() {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}
