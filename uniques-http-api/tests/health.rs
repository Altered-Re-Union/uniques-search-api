use std::path::Path;

use axum::body::Body;
use http_body_util::BodyExt;
use tower::ServiceExt;
use uniques_http_api::{app, load_index, ServerState};

const FIXTURE_INDEX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/minimal_index");

fn test_server() -> ServerState {
    ServerState::for_test(
        load_index(Path::new(FIXTURE_INDEX)).expect("load minimal test index"),
    )
}

#[tokio::test]
async fn health_returns_hello_world_json() {
    let response = app(test_server())
        .oneshot(
            axum::http::Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), 200);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        body,
        br#"{"message":"Hello World"}"#.as_ref()
    );
}

#[tokio::test]
async fn cors_allows_any_origin() {
    let response = app(test_server())
        .oneshot(
            axum::http::Request::builder()
                .uri("/healthz")
                .header(axum::http::header::ORIGIN, "https://example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
}

#[tokio::test]
async fn cors_allowlist_permits_listed_origins_and_rejects_others() {
    let mut server = test_server();
    let mut settings = (*server.settings).clone();
    settings.http.cors_allowed_origins = vec![
        "https://alteredcore.com".to_string(),
        "http://localhost:5173".to_string(),
    ];
    server.settings = std::sync::Arc::new(settings);
    let router = app(server);

    let allowed = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/healthz")
                .header(axum::http::header::ORIGIN, "https://alteredcore.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    assert_eq!(
        allowed
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://alteredcore.com")
    );

    let rejected_get = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/healthz")
                .header(axum::http::header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected_get.status(), 200);
    assert!(rejected_get
        .headers()
        .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    let rejected_preflight = router
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::OPTIONS)
                .uri("/api/v2/collection/test")
                .header(axum::http::header::ORIGIN, "https://evil.example")
                .header(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(rejected_preflight
        .headers()
        .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}
