use axum::{
    body::{to_bytes, Body},
    http::Method,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::*;

const HEARTH: &str = "hearth-test-token";
const WORKBENCH: &str = "workbench-test-token";
const SESSION: &str = "/home/dev/sessions/a file.jsonl";

fn fixture() -> (tempfile::TempDir, Router) {
    let dir = tempfile::tempdir().unwrap();
    let credentials = dir.path().join("publishers.toml");
    std::fs::write(
        &credentials,
        format!(
            "[[machines]]\nmachine = \"hearth\"\ntoken_sha256 = \"{:x}\"\n\
         [[machines]]\nmachine = \"workbench\"\ntoken_sha256 = \"{:x}\"\n",
            Sha256::digest(HEARTH),
            Sha256::digest(WORKBENCH),
        ),
    )
    .unwrap();
    let app = routes(&dir.path().join("presence.sqlite3"), &credentials).unwrap();
    (dir, app)
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{API_PREFIX}{path}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED {
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }
    let bytes = to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

#[tokio::test]
async fn authenticates_before_parsing_and_limits_mutations_to_the_owner() {
    let (_dir, app) = fixture();
    let (status, error) = call(&app, Method::POST, "/assignments", None, Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(error["error"], "unauthorized");

    let (status, error) = call(
        &app,
        Method::POST,
        "/assignments",
        Some(HEARTH),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"], "invalid_request");

    let (status, assignment) = call(
        &app,
        Method::POST,
        "/assignments",
        Some(HEARTH),
        json!({"session_file": SESSION}),
    )
    .await;
    assert!(status.is_success());
    let address = &assignment["address"];
    assert_eq!(address["machine"], "hearth");
    assert_eq!(address["session_file"], SESSION);

    let (status, error) = call(
        &app,
        Method::PATCH,
        "/assignments",
        Some(WORKBENCH),
        json!({"address": address, "summary": "not mine"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error["error"], "forbidden");

    let (status, resolved) = call(
        &app,
        Method::GET,
        "/lookup?machine=hearth&session_file=%2Fhome%2Fdev%2Fsessions%2Fa%20file.jsonl",
        Some(WORKBENCH),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resolved["assignment"]["address"], *address);

    let (status, error) = call(
        &app,
        Method::GET,
        "/lookup?machine=hearth&alias=ambiguous",
        Some(WORKBENCH),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"], "invalid_request");
}

#[tokio::test]
async fn only_explicit_null_clears_a_summary() {
    let (_dir, app) = fixture();
    let (_, assignment) = call(
        &app,
        Method::POST,
        "/assignments",
        Some(HEARTH),
        json!({"session_file": SESSION}),
    )
    .await;
    let address = &assignment["address"];
    let (status, updated) = call(
        &app,
        Method::PATCH,
        "/assignments",
        Some(HEARTH),
        json!({"address": address, "summary": "reviewing"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, error) = call(
        &app,
        Method::PATCH,
        "/assignments",
        Some(HEARTH),
        json!({"address": address}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"], "invalid_request");
    let (status, lookup) = call(
        &app,
        Method::GET,
        &format!("/lookup?alias={}", updated["slug"].as_str().unwrap()),
        Some(HEARTH),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lookup["assignment"]["summary"]["text"], "reviewing");
    let (status, cleared) = call(
        &app,
        Method::PATCH,
        "/assignments",
        Some(HEARTH),
        json!({"address": address, "summary": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared["summary"].is_null());
}

#[tokio::test]
async fn lease_fields_in_fleet_reads_do_not_grant_write_permission() {
    let (_dir, app) = fixture();
    let (_, assignment) = call(
        &app,
        Method::POST,
        "/assignments",
        Some(HEARTH),
        json!({"session_file": SESSION}),
    )
    .await;
    let (status, lease) = call(
        &app,
        Method::POST,
        "/presence",
        Some(HEARTH),
        json!({
            "address": assignment["address"],
            "activation_id": "activation-1", "expected_generation": 0,
            "client_attempt_id": "attempt-1", "activity": "idle",
        }),
    )
    .await;
    assert!(status.is_success(), "unexpected lease response: {lease}");
    let close = json!({"lease_id": lease["lease_id"], "activation_id": lease["activation_id"], "generation": lease["generation"]});
    let (status, error) = call(
        &app,
        Method::DELETE,
        "/presence",
        Some(WORKBENCH),
        close.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error["error"], "forbidden");

    let (status, discovery) =
        call(&app, Method::POST, "/discover", Some(WORKBENCH), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(discovery["agents"][0]["liveness"], "live");

    let (status, body) = call(&app, Method::DELETE, "/presence", Some(HEARTH), close).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_null());
    let (_, discovery) = call(
        &app,
        Method::POST,
        "/discover",
        Some(WORKBENCH),
        json!({"include_offline": true}),
    )
    .await;
    assert_eq!(discovery["agents"][0]["liveness"], "offline");
}
