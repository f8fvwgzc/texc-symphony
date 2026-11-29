//! API token authentication, the Host allow-list, the Origin check and SSE tickets.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{Harness, SseReader, envelope, static_snapshot};
use serde_json::Value;
use symphony_server::testing::StaticControlPlane;
use symphony_server::{
    Action, Auth, Authenticator, Authorizer, Identity, ServerConfig, ServerError, StaticToken,
    TaskRef, serve,
};
use symphony_store::Store;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "test-token-0123456789";

fn secured() -> Harness {
    Harness::with(
        StaticControlPlane::new(Ok(static_snapshot())),
        Store::open_in_memory().unwrap(),
        ServerConfig {
            auth: Auth::token(TOKEN),
            ..ServerConfig::default()
        },
    )
}

fn request(method: Method, uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

async fn status_and_json(
    harness: &Harness,
    request: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let response = harness.request(request).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, headers, json)
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

/// `POST /api/v1/tasks` with a JSON body.
fn post_task(headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/tasks")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

/// An authorizer that denies one action and allows the rest.
struct DenyAction(Action);

#[async_trait]
impl Authorizer for DenyAction {
    async fn authorize(&self, _: &Identity, action: Action, _: Option<&TaskRef>) -> bool {
        action != self.0
    }
}

/// An authorizer that allows everything and counts how often it was consulted.
#[derive(Default)]
struct CountingAuthorizer(AtomicUsize);

#[async_trait]
impl Authorizer for CountingAuthorizer {
    async fn authorize(&self, _: &Identity, _: Action, _: Option<&TaskRef>) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }
}

/// An authenticator that accepts [`TOKEN`] and reports a fixed principal.
struct NamedToken(&'static str);

#[async_trait]
impl Authenticator for NamedToken {
    async fn verify(&self, bearer: &str) -> bool {
        bearer == TOKEN
    }

    async fn authenticate(&self, bearer: &str) -> Option<Identity> {
        (bearer == TOKEN).then(|| Identity {
            principal: self.0.to_owned(),
            claims: Value::Null,
        })
    }
}

fn authz(auth: Auth) -> Harness {
    Harness::with(
        StaticControlPlane::new(Ok(static_snapshot())),
        Store::open_in_memory().unwrap(),
        ServerConfig {
            auth,
            ..ServerConfig::default()
        },
    )
}

#[tokio::test]
async fn an_authorizer_denies_one_action_while_the_rest_work() {
    let harness =
        authz(Auth::token(TOKEN).with_authorizer(Arc::new(DenyAction(Action::CancelTask))));
    // Creating a task is allowed.
    let (status, _, body) = status_and_json(
        &harness,
        post_task(&[("authorization", &bearer())], r#"{"prompt":"work"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = body["id"].as_i64().unwrap();
    // Reading tasks is allowed.
    let (status, _, _) = status_and_json(
        &harness,
        request(
            Method::GET,
            "/api/v1/tasks",
            &[("authorization", &bearer())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Cancelling is denied with the forbidden envelope.
    let (status, _, body) = status_and_json(
        &harness,
        request(
            Method::POST,
            &format!("/api/v1/tasks/{id}/cancel"),
            &[("authorization", &bearer())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, envelope("forbidden", "Not authorized"));
}

#[tokio::test]
async fn an_authorizer_can_deny_sending_a_message() {
    let harness =
        authz(Auth::token(TOKEN).with_authorizer(Arc::new(DenyAction(Action::SendMessage))));
    // Creating a task is still allowed: only SendMessage is denied.
    let (status, _, body) = status_and_json(
        &harness,
        post_task(&[("authorization", &bearer())], r#"{"prompt":"work"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = body["id"].as_i64().unwrap();
    // The message route maps to Action::SendMessage, so it is forbidden.
    let message = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/tasks/{id}/message"))
        .header("content-type", "application/json")
        .header("authorization", bearer())
        .body(Body::from(r#"{"text":"go"}"#))
        .unwrap();
    let (status, _, body) = status_and_json(&harness, message).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, envelope("forbidden", "Not authorized"));
}

#[tokio::test]
async fn the_authenticated_identity_becomes_the_task_owner() {
    let harness = authz(Auth::custom(Arc::new(NamedToken("alice"))));
    let (status, _, body) = status_and_json(
        &harness,
        post_task(&[("authorization", &bearer())], r#"{"prompt":"work"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body["owner"], "alice",
        "the identity's principal reaches the handler"
    );
}

#[tokio::test]
async fn single_user_mode_never_consults_the_authorizer() {
    let authorizer = Arc::new(CountingAuthorizer::default());
    // Authentication is off: any authorizer is ignored and every route stays open.
    let harness = authz(Auth::disabled().with_authorizer(authorizer.clone()));
    let (status, _, _) = status_and_json(&harness, post_task(&[], r#"{"prompt":"work"}"#)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, _) =
        status_and_json(&harness, request(Method::GET, "/api/v1/tasks", &[])).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) =
        status_and_json(&harness, request(Method::POST, "/api/v1/refresh", &[])).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        authorizer.0.load(Ordering::SeqCst),
        0,
        "the authorizer is never consulted in single-user mode"
    );
}

#[tokio::test]
async fn the_default_authenticate_mirrors_verify() {
    let token = StaticToken::new(TOKEN);
    let identity = token.authenticate(TOKEN).await.expect("a good token");
    assert_eq!(identity.principal, "token");
    assert_eq!(identity.claims, Value::Null);
    assert!(token.authenticate("wrong").await.is_none(), "a bad token");
}

#[tokio::test]
async fn api_routes_require_the_token_but_health_contract_and_assets_do_not() {
    let harness = secured();
    for uri in [
        "/api/v1/state",
        "/api/v1/runs",
        "/api/v1/runs/1/events",
        "/api/v1/totals",
        "/api/v1/MT-HTTP",
    ] {
        let (status, headers, body) =
            status_and_json(&harness, request(Method::GET, uri, &[])).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(
            body,
            envelope("unauthorized", "Missing or invalid API token"),
            "{uri}"
        );
        assert_eq!(headers["www-authenticate"], "Bearer realm=\"symphony\"");

        let (status, _, _) = status_and_json(
            &harness,
            request(Method::GET, uri, &[("authorization", "Bearer wrong")]),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let (status, _, _) =
        status_and_json(&harness, request(Method::POST, "/api/v1/refresh", &[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, state) = status_and_json(
        &harness,
        request(
            Method::GET,
            "/api/v1/state",
            &[("authorization", &bearer())],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state["counts"]["running"], 1);

    let (status, _, health) =
        status_and_json(&harness, request(Method::GET, "/api/v1/health", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["auth_required"], true);
    let (status, _, _) =
        status_and_json(&harness, request(Method::GET, "/api/openapi.json", &[])).await;
    assert_eq!(status, StatusCode::OK);
    let response = harness.request(request(Method::GET, "/", &[])).await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// What the Helm chart's probes rely on: a server bound to `0.0.0.0` answers the health check for
/// a loopback `Host` without a token, and refuses the pod IP a kubelet sends by default.
#[tokio::test]
async fn a_wildcard_bind_answers_health_for_localhost_but_not_for_the_pod_ip() {
    let harness = Harness::with(
        StaticControlPlane::new(Ok(static_snapshot())),
        Store::open_in_memory().unwrap(),
        ServerConfig {
            auth: Auth::token(TOKEN),
            ..ServerConfig::new("0.0.0.0", 0)
        },
    );
    for host in ["localhost", "localhost:4000"] {
        let (status, _, _) = status_and_json(
            &harness,
            request(Method::GET, "/api/v1/health", &[("host", host)]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{host}");
    }
    for host in ["10.1.2.3:4000", "0.0.0.0:4000"] {
        let (status, _, body) = status_and_json(
            &harness,
            request(Method::GET, "/api/v1/health", &[("host", host)]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{host}");
        assert_eq!(
            body,
            envelope("host_not_allowed", "Host header is not allowed")
        );
    }
}

#[tokio::test]
async fn foreign_host_headers_are_refused_even_with_a_token() {
    let harness = secured();
    for host in ["evil.example", "evil.example:4000", "192.168.1.9:4000"] {
        let (status, _, body) = status_and_json(
            &harness,
            request(
                Method::GET,
                "/api/v1/state",
                &[("host", host), ("authorization", &bearer())],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{host}");
        assert_eq!(
            body,
            envelope("host_not_allowed", "Host header is not allowed")
        );
    }
    // A rebinding page also cannot fetch the dashboard shell.
    let response = harness
        .request(request(Method::GET, "/", &[("host", "evil.example")]))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    for host in ["127.0.0.1:4000", "localhost:4000", "[::1]:4000"] {
        let (status, _, _) = status_and_json(
            &harness,
            request(
                Method::GET,
                "/api/v1/state",
                &[("host", host), ("authorization", &bearer())],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{host}");
    }

    let named = Harness::with(
        StaticControlPlane::new(Ok(static_snapshot())),
        Store::disabled(),
        ServerConfig {
            allowed_hosts: vec!["symphony.internal".into()],
            ..ServerConfig::default()
        },
    );
    let (status, _, _) = status_and_json(
        &named,
        request(
            Method::GET,
            "/api/v1/state",
            &[("host", "symphony.internal:8080")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn cross_origin_writes_are_refused() {
    let harness = Harness::snapshot();
    let refresh = |headers: &[(&str, &str)]| request(Method::POST, "/api/v1/refresh", headers);
    let (status, _, body) = status_and_json(
        &harness,
        refresh(&[
            ("host", "127.0.0.1:4000"),
            ("origin", "https://evil.example"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        envelope("origin_not_allowed", "Cross-origin request refused")
    );
    let (status, _, _) = status_and_json(
        &harness,
        refresh(&[("host", "127.0.0.1:4000"), ("sec-fetch-site", "cross-site")]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(harness.control.refresh_calls(), 0);

    for headers in [
        vec![
            ("host", "127.0.0.1:4000"),
            ("origin", "http://127.0.0.1:4000"),
        ],
        vec![("host", "127.0.0.1:4000")],
        vec![],
    ] {
        let (status, _, _) = status_and_json(&harness, refresh(&headers)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{headers:?}");
    }
    // Reads are not origin-checked (CORS keeps their responses from other origins).
    let (status, _, _) = status_and_json(
        &harness,
        request(
            Method::GET,
            "/api/v1/state",
            &[("origin", "https://evil.example")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let allowed = Harness::with(
        StaticControlPlane::new(Ok(static_snapshot())),
        Store::disabled(),
        ServerConfig {
            cors_allowed_origins: vec!["https://dash.example".into()],
            ..ServerConfig::default()
        },
    );
    let (status, _, _) = status_and_json(
        &allowed,
        refresh(&[
            ("host", "127.0.0.1:4000"),
            ("origin", "https://dash.example"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn sse_streams_open_with_a_single_use_cookie_ticket() {
    let harness = secured();
    let (status, _, _) =
        status_and_json(&harness, request(Method::GET, "/api/v1/events", &[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = status_and_json(
        &harness,
        request(Method::POST, "/api/v1/events/tickets", &[]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "tickets need the token");

    let (status, headers, body) = status_and_json(
        &harness,
        request(
            Method::POST,
            "/api/v1/events/tickets",
            &[("authorization", &bearer()), ("host", "127.0.0.1:4000")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["expires_in_ms"], 60_000);
    assert!(
        body.get("ticket").is_none(),
        "the ticket never sits in a body"
    );
    let set_cookie = headers["set-cookie"].to_str().unwrap().to_owned();
    assert!(set_cookie.starts_with("symphony_stream="), "{set_cookie}");
    for attribute in ["HttpOnly", "SameSite=Strict", "Path=/api/v1", "Max-Age=60"] {
        assert!(set_cookie.contains(attribute), "{set_cookie}");
    }
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let ticket = cookie.trim_start_matches("symphony_stream=").to_owned();

    // A ticket in the URL is not a credential.
    let (status, _, _) = status_and_json(
        &harness,
        request(Method::GET, &format!("/api/v1/events?ticket={ticket}"), &[]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let response = harness
        .request(request(
            Method::GET,
            "/api/v1/events",
            &[("cookie", &cookie)],
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = SseReader::new(response);
    let first = reader.next().await.unwrap();
    assert_eq!(first.retry, Some(3000));
    let snapshot = reader.next().await.unwrap();
    assert_eq!(snapshot.event.as_deref(), Some("snapshot"));
    drop(reader);

    let (status, _, _) = status_and_json(
        &harness,
        request(Method::GET, "/api/v1/events", &[("cookie", &cookie)]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a ticket works once");
    // A ticket is no key to the rest of the API.
    let (status, _, _) = status_and_json(
        &harness,
        request(Method::GET, "/api/v1/state", &[("cookie", &cookie)]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The bearer token works for the stream too (non-browser clients).
    let response = harness
        .request(request(
            Method::GET,
            "/api/v1/events",
            &[("authorization", &bearer())],
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    harness.shutdown.cancel();
}

#[tokio::test]
async fn non_loopback_binds_need_auth() {
    let control = Arc::new(StaticControlPlane::new(Ok(static_snapshot())));
    let err = serve(
        ServerConfig::new("0.0.0.0", 0),
        control.clone(),
        Store::disabled(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ServerError::AuthRequired { .. }), "{err}");
    assert!(err.to_string().starts_with("auth_required:"), "{err}");

    let shutdown = CancellationToken::new();
    let server = serve(
        ServerConfig {
            auth: Auth::token(TOKEN),
            ..ServerConfig::new("0.0.0.0", 0)
        },
        control,
        Store::disabled(),
        shutdown.clone(),
    )
    .await
    .unwrap();
    let base = format!("http://127.0.0.1:{}", server.port());
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let denied = http
        .get(format!("{base}/api/v1/state"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);
    let allowed = http
        .get(format!("{base}/api/v1/state"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);
    shutdown.cancel();
    server.wait().await.unwrap();
}
