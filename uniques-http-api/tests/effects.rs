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
async fn effects_returns_memoized_catalog_json() {
    let response = app(test_server())
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(value["triggers"].as_array().unwrap().len(), 1);
    assert_eq!(value["triggers"][0]["idGd"], 1);
    assert_eq!(value["triggers"][0]["text"]["en_US"], "{R}");
    assert_eq!(value["conditions"].as_array().unwrap().len(), 1);
    assert_eq!(value["output"].as_array().unwrap().len(), 1);
    assert_eq!(value["output"][0]["idGd"], 3);

    // Same bytes as startup memoization (stable across requests).
    let server = test_server();
    assert_eq!(body.as_ref(), server.app.index().effects_body().as_ref());
}

#[tokio::test]
async fn effects_emits_etag_cache_control_and_supports_304() {
    let router = app(test_server());

    let res = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=300")
    );
    let etag_all = res
        .headers()
        .get(axum::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("ETag header present")
        .to_string();
    assert!(etag_all.starts_with("\"all-") && etag_all.ends_with('"'));

    // Exact match -> 304 Not Modified with empty body and preserved caching headers.
    let not_modified = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects")
                .header(axum::http::header::IF_NONE_MATCH, etag_all.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_modified.status(), 304);
    assert_eq!(
        not_modified
            .headers()
            .get(axum::http::header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(etag_all.as_str())
    );
    assert_eq!(
        not_modified
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=300")
    );
    assert!(not_modified
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .is_empty());

    // Weak tag inside comma-separated If-None-Match list -> 304.
    let weak_list = format!("\"stale-tag\", W/{etag_all}");
    let weak_res = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects")
                .header(axum::http::header::IF_NONE_MATCH, weak_list)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(weak_res.status(), 304);

    // Non-matching tag -> 200 OK with body.
    let stale_res = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects")
                .header(axum::http::header::IF_NONE_MATCH, "\"other\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_res.status(), 200);
    assert!(!stale_res
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .is_empty());

    // Distinct ?kind= scopes produce distinct ETags so scope switches never falsely 304.
    let unique_res = router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects?kind=unique")
                .header(axum::http::header::IF_NONE_MATCH, etag_all.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unique_res.status(), 200);
    let etag_unique = unique_res
        .headers()
        .get(axum::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert_ne!(etag_all, etag_unique);
    assert!(etag_unique.starts_with("\"unique-"));

    let nu_res = router
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/v2/effects?kind=nonunique")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(nu_res.status(), 200);
    let etag_nu = nu_res
        .headers()
        .get(axum::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert_ne!(etag_nu, etag_all);
    assert!(etag_nu.starts_with("\"nonunique-"));
}
