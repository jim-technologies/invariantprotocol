//! Connect/HTTP projection tests over the same generated registration.

mod common;

use common::{TestGreetService, greet, registered_server};
use invariant::{
    BoxResponseStream, Code, MethodConfig, ProjectionContext, Response, Status,
    projections::http::{HttpRouterOptions, http_router, http_router_with_options},
};
use prost::Message;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tonic_types::{ErrorDetails, StatusExt};

async fn start_http(server: Arc<invariant::Server>) -> (String, tokio::task::JoinHandle<()>) {
    let app = http_router(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), task)
}

async fn start_http_with_options(
    server: Arc<invariant::Server>,
    options: HttpRouterOptions,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = http_router_with_options(server, options);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), task)
}

fn mcp_initialize(protocol_version: &str) -> serde_json::Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol_version,
            "capabilities": {},
            "clientInfo": {"name": "invariant-test", "version": "1.0"},
        },
    })
}

#[tokio::test]
async fn unary_json_and_proto_use_the_registered_generated_implementation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let service = TestGreetService::default().with_greet(move |request| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let request = request.into_inner();
            Ok(Response::new(greet::GreetResponse {
                message: format!("Projected {}", request.name),
                mood: request.mood.unwrap_or_default(),
                tags: request.tags,
                response_label: if request.name == "ProtoJSON" {
                    "canonical".into()
                } else {
                    String::new()
                },
                response_count: if request.name == "ProtoJSON" {
                    9_007_199_254_740_993
                } else {
                    0
                },
            }))
        }
    });
    let server = registered_server(service);
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .header("accept", "application/proto")
        .json(&serde_json::json!({
            "name": "JSON",
            "mood": "MOOD_HAPPY",
            "tags": {"format": "json"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["message"], "Projected JSON");
    assert_eq!(body["mood"], "MOOD_HAPPY");
    assert_eq!(body["tags"]["format"], "json");

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&serde_json::json!({"name": "ProtoJSON"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["wireDisplayLabel"], "canonical");
    assert_eq!(body["wireResponseCount"], "9007199254740993");
    assert!(body.get("response_label").is_none());
    assert!(body.get("response_count").is_none());

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .header("content-type", "application/proto")
        .header("accept", "application/json")
        .body(
            greet::GreetRequest {
                name: "Proto".into(),
                ..Default::default()
            }
            .encode_to_vec(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/proto");
    let response = greet::GreetResponse::decode(response.bytes().await.unwrap()).unwrap();
    assert_eq!(response.message, "Projected Proto");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    task.abort();
}

#[tokio::test]
async fn catalog_descriptor_health_and_connect_error_shape_are_conventional() {
    let service = TestGreetService::default()
        .with_greet(|_| async { Err(Status::new(Code::Cancelled, "client left")) });
    let server = registered_server(service);
    let (url, task) = start_http(server).await;

    let catalog: serde_json::Value = reqwest::get(format!("{url}/"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["tools"].as_array().unwrap().len(), 3);
    for path in ["/healthz", "/readyz"] {
        let body: serde_json::Value = reqwest::get(format!("{url}{path}"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body, serde_json::json!({"status": "ok"}));
    }
    let descriptor = reqwest::get(format!("{url}/__invariant/descriptor.binpb"))
        .await
        .unwrap();
    assert_eq!(descriptor.headers()["content-type"], "application/proto");
    prost_types::FileDescriptorSet::decode(descriptor.bytes().await.unwrap()).unwrap();

    let response = reqwest::Client::new()
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&serde_json::json!({"name": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 499);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["code"], "canceled");
    assert_eq!(body["message"], "client left");
    task.abort();
}

#[tokio::test]
async fn unknown_json_field_has_a_connect_bad_request_detail() {
    let (url, task) = start_http(registered_server(TestGreetService::default())).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&serde_json::json!({"name": "x", "invented": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["code"], "invalid_argument");
    assert_eq!(
        body["details"][0]["type"], "google.rpc.BadRequest",
        "{body}"
    );
    assert!(
        body["details"][0]["value"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    task.abort();
}

#[tokio::test]
async fn unary_request_limit_and_connect_timeout_are_enforced() {
    let cancelled = Arc::new(AtomicUsize::new(0));
    let observed = cancelled.clone();
    let service = TestGreetService::default().with_greet(move |request| {
        let observed = observed.clone();
        async move {
            if request.get_ref().name == "fast" {
                return Ok(Response::new(greet::GreetResponse {
                    message: "fast".into(),
                    ..Default::default()
                }));
            }
            if request.get_ref().name == "cpu" {
                let deadline = std::time::Instant::now() + Duration::from_millis(20);
                while std::time::Instant::now() < deadline {
                    std::hint::spin_loop();
                }
                return Ok(Response::new(greet::GreetResponse {
                    message: "too late".into(),
                    ..Default::default()
                }));
            }
            let projection = request
                .extensions()
                .get::<ProjectionContext>()
                .unwrap()
                .clone();
            tokio::spawn(async move {
                projection.cancelled().await;
                observed.store(1, Ordering::SeqCst);
            });
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(Response::new(greet::GreetResponse::default()))
        }
    });
    let server = registered_server(service);
    server.set_max_unary_request_bytes(64).unwrap();
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&serde_json::json!({"name": "x".repeat(128)}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "resource_exhausted"
    );

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .header("connect-timeout-ms", "20")
        .json(&serde_json::json!({"name": "slow"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "deadline_exceeded"
    );

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .header("connect-timeout-ms", "1")
        .json(&serde_json::json!({"name": "cpu"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "deadline_exceeded"
    );

    for invalid_timeout in ["0", "-1", "+1", "1.0", "abc", "12345678901"] {
        let response = client
            .post(format!("{url}/greet.v1.GreetService/Greet"))
            .header("connect-timeout-ms", invalid_timeout)
            .json(&serde_json::json!({"name": "fast"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{invalid_timeout:?}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_argument",
            "{invalid_timeout:?}"
        );
    }

    tokio::time::timeout(Duration::from_secs(1), async {
        while cancelled.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn http_requires_canonical_content_types_and_rejects_unsupported_encoding() {
    let (url, task) = start_http(registered_server(TestGreetService::default())).await;
    let client = reqwest::Client::new();
    let unary = format!("{url}/greet.v1.GreetService/Greet");

    for content_type in [None, Some("text/plain"), Some("application/connect+json")] {
        let mut request = client.post(&unary).body(r#"{"name":"Ada"}"#);
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 415);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_argument"
        );
    }

    let response = client
        .post(&unary)
        .header("content-type", "application/json")
        .header("content-encoding", "gzip")
        .body(r#"{"name":"Ada"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 501);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "unimplemented"
    );

    let stream = format!("{url}/greet.v1.GreetService/StreamGreet");
    for content_type in [None, Some("application/json")] {
        let mut request = client.post(&stream).body(Vec::<u8>::new());
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 415);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_argument"
        );
    }
    task.abort();
}

#[tokio::test]
async fn unary_error_responses_are_bounded_by_the_configured_response_limit() {
    fn rich_error_service() -> TestGreetService {
        TestGreetService::default().with_greet(|_| async {
            Err(Status::with_error_details(
                Code::InvalidArgument,
                "invalid",
                ErrorDetails::with_bad_request_violation("name", "x".repeat(4096)),
            ))
        })
    }

    let limited = registered_server(rich_error_service());
    limited.set_max_unary_response_bytes(160).unwrap();
    let (url, task) = start_http(limited).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body = response.bytes().await.unwrap();
    assert!(body.len() <= 160);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
        "resource_exhausted"
    );
    task.abort();

    let tiny = registered_server(rich_error_service());
    tiny.set_max_unary_response_bytes(1).unwrap();
    let (url, task) = start_http(tiny).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert!(response.bytes().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn http_middleware_extensions_reach_the_tonic_request() {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TrustedPrincipal(&'static str);

    let service = TestGreetService::default().with_greet(|request| async move {
        assert_eq!(
            request.extensions().get::<TrustedPrincipal>(),
            Some(&TrustedPrincipal("alice"))
        );
        Ok(Response::new(greet::GreetResponse {
            message: "authenticated".into(),
            ..Default::default()
        }))
    });
    let server = registered_server(service);
    let app = http_router(server).layer(axum::middleware::from_fn(
        |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
            request.extensions_mut().insert(TrustedPrincipal("alice"));
            next.run(request).await
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let response = reqwest::Client::new()
        .post(format!("http://{address}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    task.abort();
}

async fn mcp_extensions_round_trip(streaming: bool) {
    #[derive(Clone)]
    struct TrustedPrincipal(String);
    #[derive(Clone)]
    struct AdmissionPermit(Arc<()>);

    fn check_context<T>(
        request: &tonic::Request<T>,
        expected: &str,
        permit: &Arc<()>,
    ) -> Result<(), Status> {
        let principal = request
            .extensions()
            .get::<TrustedPrincipal>()
            .ok_or_else(|| Status::unauthenticated("trusted principal required"))?;
        assert_eq!(principal.0, expected);
        assert!(Arc::ptr_eq(
            &request.extensions().get::<AdmissionPermit>().unwrap().0,
            permit,
        ));
        assert!(request.metadata().get("authorization").is_none());
        assert!(request.metadata().get("x-principal").is_none());
        assert_eq!(
            request.metadata().get("x-request-id").unwrap(),
            "context-test"
        );
        let projection = request.extensions().get::<ProjectionContext>().unwrap();
        assert!(projection.deadline().is_some());
        assert!(!projection.is_cancelled());
        Ok(())
    }

    let permit = Arc::new(());
    let unary_permit = permit.clone();
    let stream_permit = permit.clone();
    let service = TestGreetService::default()
        .with_greet(move |request| {
            let permit = unary_permit.clone();
            async move {
                check_context(&request, &request.get_ref().name, &permit)?;
                Ok(Response::new(greet::GreetResponse {
                    message: request.into_inner().name,
                    ..Default::default()
                }))
            }
        })
        .with_stream(move |request| {
            let permit = stream_permit.clone();
            async move {
                check_context(&request, &request.get_ref().name, &permit)?;
                let name = request.into_inner().name;
                Ok(Response::new(
                    Box::pin(futures::stream::iter((0..2).map(move |_| {
                        Ok(greet::GreetResponse {
                            message: name.clone(),
                            ..Default::default()
                        })
                    }))) as BoxResponseStream<_>,
                ))
            }
        });
    let server = registered_server(service);
    server
        .use_http_metadata_mapper(Arc::new(|_| {
            let mut metadata = tonic::metadata::MetadataMap::new();
            metadata.insert("authorization", "untrusted".parse().unwrap());
            metadata.insert("x-principal", "untrusted".parse().unwrap());
            metadata.insert("x-request-id", "context-test".parse().unwrap());
            metadata
        }))
        .unwrap();
    let app = http_router(server).layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let permit = permit.clone();
            async move {
                let principal = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| match value {
                        "Bearer alice" => Some("alice"),
                        "Bearer bob" => Some("bob"),
                        _ => None,
                    });
                if let Some(principal) = principal {
                    request
                        .extensions_mut()
                        .insert(TrustedPrincipal(principal.into()));
                    request.extensions_mut().insert(AdmissionPermit(permit));
                }
                next.run(request).await
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{address}/greet.v1.GreetService/Greet"))
        .bearer_auth("alice")
        .header("connect-timeout-ms", "2000")
        .json(&json!({"name": "alice"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["message"],
        "alice"
    );

    let method = if streaming { "StreamGreet" } else { "Greet" };
    for principal in [Some("alice"), Some("bob"), None] {
        let mut request = client
            .post(format!("http://{address}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .header("connect-timeout-ms", "2000")
            .header("x-principal", "mallory")
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": format!("greet.v1.GreetService.{method}"),
                    "arguments": {"name": principal.unwrap_or("anonymous")},
                },
            }));
        if let Some(principal) = principal {
            request = request.bearer_auth(principal);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        if let Some(principal) = principal {
            assert_ne!(body["result"]["isError"], true, "{body}");
            let content = body["result"]["content"].as_array().unwrap();
            assert_eq!(content.len(), if streaming { 2 } else { 1 });
            for block in content {
                let message: serde_json::Value =
                    serde_json::from_str(block["text"].as_str().unwrap()).unwrap();
                assert_eq!(message["message"], principal);
            }
        } else {
            assert_eq!(body["result"]["isError"], true, "{body}");
            assert!(body.to_string().contains("trusted principal required"));
        }
    }
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn mcp_http_preserves_unary_request_extensions() {
    mcp_extensions_round_trip(false).await;
}

#[tokio::test]
async fn mcp_http_preserves_streaming_request_extensions() {
    mcp_extensions_round_trip(true).await;
}

#[tokio::test]
async fn four_http_limits_are_independent_and_method_overrides_are_scoped() {
    let service = TestGreetService::default().with_greet(|request| async move {
        Ok(Response::new(greet::GreetResponse {
            message: request.into_inner().name.repeat(8),
            ..Default::default()
        }))
    });
    let server = registered_server(service);
    assert_eq!(server.max_unary_request_bytes(), 16 * 1024 * 1024);
    assert_eq!(server.max_unary_response_bytes(), 16 * 1024 * 1024);
    assert_eq!(server.max_stream_request_bytes(), 16 * 1024 * 1024);
    assert_eq!(server.max_stream_response_bytes(), 16 * 1024 * 1024);
    server.set_max_unary_request_bytes(64).unwrap();
    server.set_max_unary_response_bytes(64).unwrap();
    server
        .configure_method(
            "/greet.v1.GreetService/GreetGroup",
            MethodConfig {
                max_unary_request_bytes: 512,
                max_unary_response_bytes: 512,
                ..Default::default()
            },
        )
        .unwrap();
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "x".repeat(128)}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "resource_exhausted"
    );

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "small-response"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "resource_exhausted"
    );

    let response = client
        .post(format!("{url}/greet.v1.GreetService/GreetGroup"))
        .json(&json!({"people": [{"name": "y".repeat(96)}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["count"],
        1
    );
    task.abort();
}

#[tokio::test]
async fn http_metadata_is_filtered_and_response_metadata_and_context_are_tonic_shaped() {
    let service = TestGreetService::default().with_greet(|request| async move {
        assert_eq!(request.metadata().get("traceparent").unwrap(), "trace-1");
        assert_eq!(request.metadata().get("x-request-id").unwrap(), "request-2");
        assert_eq!(request.metadata().get("x-custom-safe").unwrap(), "safe-3");
        for denied in [
            "authorization",
            "authorization-bin",
            "proxy-authorization-bin",
            "authentication-bin",
            "api-key-bin",
            "x-api-key-bin",
            "cookie-bin",
            "set-cookie-bin",
            "x-tenant-id",
            "x-role",
            "invariant-internal-user",
        ] {
            assert!(!request.metadata().contains_key(denied));
        }
        assert_eq!(
            request
                .metadata()
                .get_bin("trace-bin")
                .unwrap()
                .to_bytes()
                .unwrap(),
            b"\x01\x02".as_slice()
        );
        let context = request.extensions().get::<ProjectionContext>().unwrap();
        assert!(context.deadline().is_some());
        assert!(!context.is_cancelled());
        assert!(request.metadata().contains_key("grpc-timeout"));

        if request.get_ref().name == "fail" {
            let mut metadata = tonic::metadata::MetadataMap::new();
            metadata.insert("x-error-id", "error-5".parse().unwrap());
            return Err(Status::with_metadata(
                Code::FailedPrecondition,
                "no",
                metadata,
            ));
        }
        let mut response = Response::new(greet::GreetResponse {
            message: "ok".into(),
            ..Default::default()
        });
        response
            .metadata_mut()
            .insert("x-response-id", "response-4".parse().unwrap());
        response
            .metadata_mut()
            .insert("authorization", "Bearer trusted-handler".parse().unwrap());
        response
            .metadata_mut()
            .insert("x-tenant", "trusted-tenant".parse().unwrap());
        response
            .metadata_mut()
            .insert("set-cookie", "session=trusted".parse().unwrap());
        Ok(response)
    });
    let server = registered_server(service);
    server
        .use_http_metadata_mapper(Arc::new(|headers| {
            let mut metadata = invariant::default_http_metadata_mapper(headers);
            for (key, value) in [
                ("x-custom-safe", "safe-3"),
                ("authorization", "Bearer attacker"),
                ("x-tenant-id", "tenant-a"),
                ("x-role", "admin"),
                ("invariant-internal-user", "root"),
            ] {
                metadata.insert(key, value.parse().unwrap());
            }
            for key in [
                "trace-bin",
                "authorization-bin",
                "proxy-authorization-bin",
                "authentication-bin",
                "api-key-bin",
                "x-api-key-bin",
                "cookie-bin",
                "set-cookie-bin",
            ] {
                metadata.insert_bin(key, tonic::metadata::MetadataValue::from_bytes(b"\x01\x02"));
            }
            metadata
        }))
        .unwrap();
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::new();
    let endpoint = format!("{url}/greet.v1.GreetService/Greet");

    let response = client
        .post(&endpoint)
        .header("traceparent", "trace-1")
        .header("x-request-id", "request-2")
        .header("connect-timeout-ms", "1000")
        .json(&json!({"name": "ok"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-response-id"], "response-4");
    assert_eq!(
        response.headers()["authorization"],
        "Bearer trusted-handler"
    );
    assert_eq!(response.headers()["x-tenant"], "trusted-tenant");
    assert_eq!(response.headers()["set-cookie"], "session=trusted");

    let response = client
        .post(&endpoint)
        .header("traceparent", "trace-1")
        .header("x-request-id", "request-2")
        .header("connect-timeout-ms", "1000")
        .json(&json!({"name": "fail"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(response.headers()["trailer-x-error-id"], "error-5");
    task.abort();
}

#[tokio::test]
async fn building_http_projection_freezes_registration() {
    let server = registered_server(TestGreetService::default());
    let _router = http_router(server.clone());
    assert_eq!(
        server.set_max_unary_request_bytes(128).unwrap_err().code(),
        Code::FailedPrecondition
    );
}

#[tokio::test]
async fn mcp_streamable_http_subset_enforces_current_transport_contract() {
    let (url, task) = start_http(registered_server(TestGreetService::default())).await;
    let client = reqwest::Client::new();
    let endpoint = format!("{url}/mcp");

    let get = client.get(&endpoint).send().await.unwrap();
    assert_eq!(get.status(), 405);
    assert_eq!(get.headers()["allow"], "POST");
    assert_eq!(
        client
            .get(&endpoint)
            .header("origin", "https://attacker.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    let initialize = mcp_initialize("2025-11-25");
    assert_eq!(
        client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .json(&initialize)
            .send()
            .await
            .unwrap()
            .status(),
        406
    );
    assert_eq!(
        client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("origin", "null")
            .json(&initialize)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    for accept in [
        "application/json, text/event-stream;q=0",
        "application/json, text/event-stream;q=bogus",
        "application/json, text/event-stream;q=NaN",
        "application/json, text/event-stream;q=2",
    ] {
        assert_eq!(
            client
                .post(&endpoint)
                .header("content-type", "application/json")
                .header("accept", accept)
                .json(&initialize)
                .send()
                .await
                .unwrap()
                .status(),
            406
        );
    }

    for (name, value, status) in [
        ("content-type", "application/json", 415),
        ("mcp-protocol-version", "2025-11-25", 400),
    ] {
        let response = client
            .post(&endpoint)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .header(name, value)
            .json(&initialize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{name}");
    }

    let response = client
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("accept", "APPLICATION/JSON, TEXT/EVENT-STREAM")
        .json(&initialize)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["mcp-protocol-version"], "2025-11-25");
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["result"]["protocolVersion"],
        "2025-11-25"
    );
    let response = client
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&mcp_initialize("2099-01-01"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["result"]["protocolVersion"],
        "2025-11-25"
    );

    for invalid in [
        json!(42),
        json!([]),
        json!({"id": 1, "method": "ping"}),
        json!({"jsonrpc": "1.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 3}),
        json!({"jsonrpc": "2.0", "id": 4, "method": 7}),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 9_007_199_254_740_992_i64, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": -9_007_199_254_740_992_i64, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 5, "result": "not-an-object"}),
        json!({"jsonrpc": "2.0", "id": 5, "result": {}, "error": {}}),
        json!({"jsonrpc": "2.0", "result": {}}),
        json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32601, "message": "missing"}}),
        json!({"jsonrpc": "2.0", "error": {"code": 1.5, "message": "bad code"}}),
    ] {
        let response = client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            -32600
        );
    }

    for version in [None, Some("2024-11-05"), Some("2026-07-28")] {
        let mut request = client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
        if let Some(version) = version {
            request = request.header("mcp-protocol-version", version);
        }
        assert_eq!(request.send().await.unwrap().status(), 400);
    }

    let response = client
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert!(response.bytes().await.unwrap().is_empty());

    for client_response in [
        json!({"jsonrpc": "2.0", "id": 3, "result": {}}),
        json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "unknown request"}}),
    ] {
        let response = client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&client_response)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
        assert!(response.bytes().await.unwrap().is_empty());
    }

    for request in [
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping", "params": []}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": [], "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "greet.v1.GreetService.Greet", "arguments": []}}),
    ] {
        let response = client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["error"]["code"],
            -32602
        );
    }

    task.abort();
}

#[tokio::test]
async fn mcp_http_responses_use_the_global_unary_response_limit() {
    let limited = registered_server(TestGreetService::default());
    limited.set_max_unary_response_bytes(160).unwrap();
    let (url, task) = start_http(limited).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap()["code"],
        "resource_exhausted"
    );
    task.abort();

    let tiny = registered_server(TestGreetService::default());
    tiny.set_max_unary_response_bytes(1).unwrap();
    let (url, task) = start_http(tiny).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body("{bad json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert!(response.bytes().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn mcp_http_bounds_server_stream_collection_before_handler_completion() {
    let produced = Arc::new(AtomicUsize::new(0));
    let service = TestGreetService::default().with_stream({
        let produced = produced.clone();
        move |request| {
            let produced = produced.clone();
            async move {
                let request = request.into_inner();
                let stream = async_stream::stream! {
                    for index in 0..request.count {
                        produced.fetch_add(1, Ordering::SeqCst);
                        yield Ok(greet::GreetResponse {
                            message: format!("chunk-{index}-xxxxxxxxxxxxxxxx"),
                            ..Default::default()
                        });
                    }
                    if request.name == "error" {
                        yield Err(Status::invalid_argument("x".repeat(2048)));
                    }
                };
                Ok(Response::new(Box::pin(stream) as BoxResponseStream<_>))
            }
        }
    });
    let server = registered_server(service);
    server.set_max_unary_response_bytes(512).unwrap();

    let direct = invariant::projections::mcp::mcp_dispatch(
        &server,
        &json!({
            "jsonrpc": "2.0",
            "id": "direct",
            "method": "tools/call",
            "params": {
                "name": "greet.v1.GreetService.StreamGreet",
                "arguments": {"name": "direct", "count": 20}
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(direct["result"]["content"].as_array().unwrap().len(), 20);
    assert_eq!(produced.load(Ordering::SeqCst), 20);

    let (url, task) = start_http(server).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "bounded",
            "method": "tools/call",
            "params": {
                "name": "greet.v1.GreetService.StreamGreet",
                "arguments": {"name": "bounded", "count": 1000}
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body = response.bytes().await.unwrap();
    assert!(body.len() <= 512);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["code"], "resource_exhausted");
    assert!(produced.load(Ordering::SeqCst) < 1020);

    let produced_before_error = produced.load(Ordering::SeqCst);
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "bounded-error",
            "method": "tools/call",
            "params": {
                "name": "greet.v1.GreetService.StreamGreet",
                "arguments": {"name": "error", "count": 1}
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body = response.bytes().await.unwrap();
    assert!(body.len() <= 512);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["code"], "resource_exhausted");
    assert_eq!(produced.load(Ordering::SeqCst), produced_before_error + 1);
    task.abort();
}

const MODERN_MCP_VERSION: &str = "2026-07-28";
const MCP_VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const MCP_CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";

#[tokio::test]
async fn mcp_http_modern_discover_and_route_mirrors_are_validated() {
    use base64::Engine;

    let (url, task) = start_http(registered_server(TestGreetService::default())).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = |method: &str, version: &str| {
        client
            .post(format!("{url}/mcp"))
            .header("accept", "application/json")
            .header("accept", "text/event-stream")
            .header("mcp-protocol-version", version)
            .header("mcp-method", method)
    };
    let body = |method: &str, version: &str| {
        json!({
            "jsonrpc": "2.0", "id": 3, "method": method,
            "params": {"_meta": {MCP_VERSION_META: version, MCP_CAPABILITIES_META: {}}},
        })
    };

    let discover = request("server/discover", MODERN_MCP_VERSION)
        .json(&body("server/discover", MODERN_MCP_VERSION))
        .send()
        .await
        .unwrap();
    assert_eq!(discover.status(), 200);
    let discover: serde_json::Value = discover.json().await.unwrap();
    let result = &discover["result"];
    assert_eq!(
        result["supportedVersions"],
        json!([MODERN_MCP_VERSION, "2025-11-25"])
    );
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["cacheScope"], "private");
    assert_eq!(result["ttlMs"], 0);
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "invariant-protocol"
    );

    let catalog = request("tools/list", MODERN_MCP_VERSION)
        .json(&body("tools/list", MODERN_MCP_VERSION))
        .send()
        .await
        .unwrap();
    assert_eq!(catalog.status(), 200);
    let catalog: serde_json::Value = catalog.json().await.unwrap();
    assert_eq!(catalog["result"]["cacheScope"], "private");
    assert!(!catalog["result"]["tools"].as_array().unwrap().is_empty());

    const TOOL: &str = "greet.v1.GreetService.Greet";
    let mut call = body("tools/call", MODERN_MCP_VERSION);
    call["params"]["name"] = json!(TOOL);
    call["params"]["arguments"] = json!({"name": "Ada"});
    let encoded_name = format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode(TOOL)
    );
    let valid = request("tools/call", MODERN_MCP_VERSION)
        .header("mcp-name", &encoded_name)
        .json(&call)
        .send()
        .await
        .unwrap();
    assert_eq!(valid.status(), 200);
    let valid: serde_json::Value = valid.json().await.unwrap();
    assert_eq!(valid["result"]["resultType"], "complete");
    assert!(
        valid["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Hi Ada")
    );

    for request in [
        request("tools/list", MODERN_MCP_VERSION).header("mcp-name", TOOL),
        request("tools/call", MODERN_MCP_VERSION),
        request("tools/call", MODERN_MCP_VERSION).header("mcp-name", "=?base64?%?="),
        request("tools/call", MODERN_MCP_VERSION)
            .header("mcp-name", TOOL)
            .header("mcp-name", "other"),
        request("tools/call", "2025-11-25").header("mcp-name", TOOL),
    ] {
        let rejected = request.json(&call).send().await.unwrap();
        assert_eq!(rejected.status(), 400);
        let rejected: serde_json::Value = rejected.json().await.unwrap();
        assert_eq!(rejected["error"]["code"], -32020);
    }

    let mut no_caps = body("tools/list", MODERN_MCP_VERSION);
    no_caps["params"]["_meta"] = json!({MCP_VERSION_META: MODERN_MCP_VERSION});
    let no_caps = request("tools/list", MODERN_MCP_VERSION)
        .json(&no_caps)
        .send()
        .await
        .unwrap();
    assert_eq!(no_caps.status(), 400);
    assert_eq!(
        no_caps.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        -32602
    );
    let unsupported = request("server/discover", "2099-01-01")
        .json(&body("server/discover", "2099-01-01"))
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), 400);
    assert_eq!(
        unsupported.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        -32022
    );
    let unknown = request("ping", MODERN_MCP_VERSION)
        .json(&body("ping", MODERN_MCP_VERSION))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(
        unknown.json::<serde_json::Value>().await.unwrap()["error"]["code"],
        -32601
    );
    task.abort();
}

fn mcp_sse_call(client: &reqwest::Client, url: &str, version: &str) -> reqwest::RequestBuilder {
    const TOOL: &str = "greet.v1.GreetService.StreamGreet";
    let mut meta = json!({"progressToken": "progress\nwith newline"});
    let mut request = client
        .post(format!("{url}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", version);
    if version == MODERN_MCP_VERSION {
        request = request
            .header("mcp-method", "tools/call")
            .header("mcp-name", TOOL);
        meta[MCP_VERSION_META] = json!(version);
        meta[MCP_CAPABILITIES_META] = json!({});
    }
    request.json(&json!({
        "jsonrpc": "2.0",
        "id": "stream-1",
        "method": "tools/call",
        "params": {
            "name": TOOL,
            "arguments": {"count": 30},
            "_meta": meta,
        }
    }))
}

async fn mcp_sse_read(
    response: &mut reqwest::Response,
    pending: &mut Vec<u8>,
) -> serde_json::Value {
    let end = loop {
        if let Some(index) = pending.windows(2).position(|bytes| bytes == b"\n\n") {
            break index;
        }
        let chunk = response
            .chunk()
            .await
            .unwrap()
            .expect("truncated SSE event");
        pending.extend_from_slice(&chunk);
    };
    let event = pending.drain(..end + 2).collect::<Vec<_>>();
    let payload = event.strip_prefix(b"event: message\ndata: ").unwrap();
    let payload = payload.strip_suffix(b"\n\n").unwrap();
    assert!(!payload.contains(&b'\n'), "embedded newline in SSE data");
    serde_json::from_slice(payload).unwrap()
}

struct StreamDropSignal(Arc<tokio::sync::Notify>);

impl Drop for StreamDropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tokio::test]
async fn mcp_http_sse_streams_before_completion_and_scopes_cancellation() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for (version, conclusion) in [
        ("2025-11-25", "success"),
        ("2025-11-25", "disconnect"),
        ("2025-11-25", "deadline"),
        (MODERN_MCP_VERSION, "success"),
        (MODERN_MCP_VERSION, "disconnect"),
        (MODERN_MCP_VERSION, "deadline"),
    ] {
        let proceed = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let (context_sender, mut context_receiver) = tokio::sync::mpsc::channel(1);
        let service = TestGreetService::default().with_stream({
            let proceed = proceed.clone();
            let dropped = dropped.clone();
            move |request| {
                let projection = request.extensions().get::<ProjectionContext>().unwrap().clone();
                context_sender.try_send(projection).unwrap();
                let proceed = proceed.clone();
                let dropped = dropped.clone();
                async move {
                    let stream = async_stream::stream! {
                        let _observe_drop = StreamDropSignal(dropped);
                        yield Ok(greet::GreetResponse { message: "first\nvalue".into(), ..Default::default() });
                        proceed.notified().await;
                        yield Ok(greet::GreetResponse { message: "second".into(), ..Default::default() });
                    };
                    Ok(Response::new(Box::pin(stream) as BoxResponseStream<_>))
                }
            }
        });
        let (url, task) = start_http(registered_server(service)).await;
        let mut request = mcp_sse_call(&client, &url, version);
        if conclusion == "deadline" {
            request = request.header("connect-timeout-ms", "500");
        }
        let mut response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["mcp-protocol-version"], version);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.headers().contains_key("mcp-session-id"));
        let mut pending = Vec::new();
        assert_eq!(
            mcp_sse_read(&mut response, &mut pending).await,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": "progress\nwith newline", "progress": 1},
            }),
        );
        let context = context_receiver.try_recv().unwrap();
        if conclusion == "disconnect" {
            drop(response);
            tokio::time::timeout(Duration::from_secs(5), context.cancelled())
                .await
                .expect("request context was not cancelled after the client disconnected");
        } else {
            if conclusion == "success" {
                proceed.notify_one();
            }
            let mut terminal = mcp_sse_read(&mut response, &mut pending).await;
            if terminal["method"] == "notifications/progress" {
                assert_eq!(terminal["params"]["progress"], 2);
                terminal = mcp_sse_read(&mut response, &mut pending).await;
            }
            assert_eq!(terminal["id"], "stream-1");
            if version == MODERN_MCP_VERSION {
                assert_eq!(terminal["result"]["resultType"], "complete");
            } else {
                assert!(terminal["result"].get("resultType").is_none());
            }
            if conclusion == "success" {
                let content = terminal["result"]["content"].as_array().unwrap();
                assert_eq!(content.len(), 2);
                for (chunk, expected) in content.iter().zip(["first\nvalue", "second"]) {
                    let output: serde_json::Value =
                        serde_json::from_str(chunk["text"].as_str().unwrap()).unwrap();
                    assert_eq!(output["message"], expected);
                }
            } else {
                assert_eq!(terminal["result"]["isError"], true);
                assert_eq!(terminal["result"]["error"]["code"], "deadline_exceeded");
                assert!(context.is_cancelled());
            }
            assert!(pending.is_empty());
            assert!(response.chunk().await.unwrap().is_none());
        }
        tokio::time::timeout(Duration::from_secs(5), dropped.notified())
            .await
            .expect("application stream stayed alive after request termination");
        task.abort();
    }
}

#[tokio::test]
async fn mcp_http_sse_preserves_the_response_limit_for_immediately_ready_tools() {
    let produced = Arc::new(AtomicUsize::new(0));
    let service = TestGreetService::default().with_stream({
        let produced = produced.clone();
        move |request| {
            let produced = produced.clone();
            async move {
                let stream = async_stream::stream! {
                    for _ in 0..request.into_inner().count {
                        produced.fetch_add(1, Ordering::Relaxed);
                        yield Ok(greet::GreetResponse { message: "x".repeat(64), ..Default::default() });
                    }
                };
                Ok(Response::new(Box::pin(stream) as BoxResponseStream<_>))
            }
        }
    });
    let server = registered_server(service);
    server.set_max_unary_response_bytes(256).unwrap();
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut response = mcp_sse_call(&client, &url, "2025-11-25")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut pending = Vec::new();
    assert_eq!(
        mcp_sse_read(&mut response, &mut pending).await["params"]["progress"],
        1
    );
    let terminal = mcp_sse_read(&mut response, &mut pending).await;
    assert_eq!(terminal["id"], "stream-1");
    assert_eq!(terminal["result"]["error"]["code"], "resource_exhausted");
    assert!(produced.load(Ordering::Relaxed) < 30);
    assert!(response.chunk().await.unwrap().is_none());
    task.abort();
}

#[tokio::test]
async fn mcp_http_transport_timeout_is_a_bounded_connect_error() {
    let service = TestGreetService::default().with_greet(|_| async {
        let deadline = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < deadline {
            std::hint::spin_loop();
        }
        Ok(Response::new(greet::GreetResponse::default()))
    });
    let server = registered_server(service);
    server.set_max_unary_response_bytes(160).unwrap();
    let (url, task) = start_http(server).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header("connect-timeout-ms", "1")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "greet.v1.GreetService.Greet",
                "arguments": {"name": "slow"}
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 504);
    let body = response.bytes().await.unwrap();
    assert!(body.len() <= 160);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
        "deadline_exceeded"
    );
    task.abort();
}

#[tokio::test]
async fn mcp_http_rejects_malformed_connect_timeouts() {
    let (url, task) = start_http(registered_server(TestGreetService::default())).await;
    let client = reqwest::Client::new();
    for invalid_timeout in ["0", "-1", "+1", "1.0", "abc", "12345678901"] {
        let response = client
            .post(format!("{url}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("connect-timeout-ms", invalid_timeout)
            .json(&mcp_initialize("2025-11-25"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{invalid_timeout:?}");
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_argument",
            "{invalid_timeout:?}"
        );
    }
    task.abort();
}

#[tokio::test]
async fn http_router_options_can_disable_mcp_while_serving_rpc_routes() {
    let options = HttpRouterOptions {
        enable_mcp: false,
        ..Default::default()
    };
    let (url, task) =
        start_http_with_options(registered_server(TestGreetService::default()), options).await;
    let client = reqwest::Client::new();

    let post_mcp = client
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&mcp_initialize("2025-11-25"))
        .send()
        .await
        .unwrap();
    assert_eq!(post_mcp.status(), 404);
    assert_eq!(
        post_mcp.json::<serde_json::Value>().await.unwrap()["code"],
        "not_found"
    );

    let get_mcp = client.get(format!("{url}/mcp")).send().await.unwrap();
    assert_eq!(get_mcp.status(), 404);

    let rpc = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rpc.status(), 200);
    assert_eq!(
        rpc.json::<serde_json::Value>().await.unwrap()["message"],
        "Hi Ada"
    );

    let health = client.get(format!("{url}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    task.abort();
}

#[tokio::test]
async fn http_router_options_emit_configured_unprefixed_error_headers() {
    let service = TestGreetService::default().with_greet(|_| async {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("acme-idempotency-outcome", "recorded".parse().unwrap());
        metadata.insert("acme-error-id", "error-5".parse().unwrap());
        metadata.insert("content-type", "text/plain".parse().unwrap());
        Err(Status::with_metadata(
            Code::FailedPrecondition,
            "duplicate request",
            metadata,
        ))
    });
    let options = HttpRouterOptions {
        enable_mcp: true,
        unprefixed_error_headers: vec!["acme-idempotency-outcome".into(), "content-type".into()],
        ..Default::default()
    };
    let (url, task) = start_http_with_options(registered_server(service), options).await;
    let client = reqwest::Client::new();

    for response in [
        client
            .post(format!("{url}/greet.v1.GreetService/Greet"))
            .json(&json!({"name": "Ada"}))
            .send()
            .await
            .unwrap(),
        client
            .post(format!("{url}/greet.v1.GreetService/Greet"))
            .header("content-type", "application/proto")
            .body(
                greet::GreetRequest {
                    name: "Ada".into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            )
            .send()
            .await
            .unwrap(),
    ] {
        assert_eq!(response.status(), 400);
        assert_eq!(response.headers()["acme-idempotency-outcome"], "recorded");
        assert!(
            !response
                .headers()
                .contains_key("trailer-acme-idempotency-outcome")
        );
        assert_eq!(response.headers()["trailer-acme-error-id"], "error-5");
        assert!(!response.headers().contains_key("acme-error-id"));
        assert_eq!(response.headers()["content-type"], "application/json");
    }
    task.abort();
}

#[tokio::test]
async fn default_http_router_preserves_mcp_and_trailer_prefixed_error_headers() {
    let defaults = HttpRouterOptions::default();
    assert!(defaults.enable_mcp);
    assert!(defaults.unprefixed_error_headers.is_empty());

    let service = TestGreetService::default().with_greet(|_| async {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("acme-idempotency-outcome", "recorded".parse().unwrap());
        metadata.insert("acme-error-id", "error-5".parse().unwrap());
        Err(Status::with_metadata(
            Code::FailedPrecondition,
            "duplicate request",
            metadata,
        ))
    });
    let (url, task) = start_http(registered_server(service)).await;
    let client = reqwest::Client::new();

    let mcp = client
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&mcp_initialize("2025-11-25"))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp.status(), 200);

    let response = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.headers()["trailer-acme-idempotency-outcome"],
        "recorded"
    );
    assert!(!response.headers().contains_key("acme-idempotency-outcome"));
    assert_eq!(response.headers()["trailer-acme-error-id"], "error-5");
    assert!(!response.headers().contains_key("acme-error-id"));
    task.abort();
}

#[tokio::test]
async fn http_router_options_can_disable_default_health_and_catalog_routes() {
    let options = HttpRouterOptions {
        enable_default_health_routes: false,
        ..Default::default()
    };
    let (url, task) =
        start_http_with_options(registered_server(TestGreetService::default()), options).await;
    let client = reqwest::Client::new();

    for omitted in [
        "/",
        "/__invariant/tools",
        "/__invariant/descriptor.binpb",
        "/healthz",
        "/readyz",
    ] {
        let resp = client.get(format!("{url}{omitted}")).send().await.unwrap();
        assert_eq!(resp.status(), 404, "expected 404 for omitted {omitted}");
    }

    // ConnectRPC, REST transcoding, and MCP remain mounted.
    let rpc = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rpc.status(), 200);
    assert_eq!(
        rpc.json::<serde_json::Value>().await.unwrap()["message"],
        "Hi Ada"
    );

    let rest = client
        .get(format!("{url}/v1/greet/Ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(rest.status(), 200);
    assert_eq!(
        rest.json::<serde_json::Value>().await.unwrap()["message"],
        "Hi Ada"
    );

    let mcp = client
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&mcp_initialize("2025-11-25"))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp.status(), 200);
    task.abort();
}

#[tokio::test]
async fn http_router_error_sanitizer_redacts_unary_stream_rest_and_not_found_errors() {
    let service = TestGreetService::default()
        .with_greet(|_| async {
            Err(Status::internal(
                "postgres://secret_user:secret_pass@db.internal:5432/prod",
            ))
        })
        .with_stream(|_| async {
            let stream =
                futures::stream::iter([Err(Status::internal("internal stream DSN leaked"))]);
            Ok(Response::new(Box::pin(stream) as BoxResponseStream<_>))
        });

    let options = HttpRouterOptions {
        error_sanitizer: Some(Arc::new(|status| {
            if status.code() == Code::Internal {
                Status::internal("internal server error")
            } else {
                Status::new(status.code(), format!("sanitized: {}", status.message()))
            }
        })),
        ..Default::default()
    };
    let (url, task) = start_http_with_options(registered_server(service), options).await;
    let client = reqwest::Client::new();

    // 1. Connect unary error is sanitized.
    let unary = client
        .post(format!("{url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unary.status(), 500);
    let unary_body: serde_json::Value = unary.json().await.unwrap();
    assert_eq!(unary_body["code"], "internal");
    assert_eq!(unary_body["message"], "internal server error");

    // 2. Transcoded REST error is sanitized.
    let rest = client
        .get(format!("{url}/v1/greet/Ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(rest.status(), 500);
    let rest_body: serde_json::Value = rest.json().await.unwrap();
    assert_eq!(rest_body["code"], "internal");
    assert_eq!(rest_body["message"], "internal server error");

    // 3. Connect server-streaming mid-stream error is sanitized.
    let req_bytes = br#"{"name":"Ada","count":1}"#;
    let mut envelope = Vec::with_capacity(5 + req_bytes.len());
    envelope.push(0);
    envelope.extend_from_slice(&(req_bytes.len() as u32).to_be_bytes());
    envelope.extend_from_slice(req_bytes);
    let stream_resp = client
        .post(format!("{url}/greet.v1.GreetService/StreamGreet"))
        .header("content-type", "application/connect+json")
        .body(envelope)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), 200);
    let raw = stream_resp.bytes().await.unwrap();
    assert!(raw.len() > 5);
    assert_eq!(raw[0], 0x02);
    let end: serde_json::Value = serde_json::from_slice(&raw[5..]).unwrap();
    assert_eq!(end["error"]["code"], "internal");
    assert_eq!(end["error"]["message"], "internal server error");

    // 4. 404 Not Found passes through sanitizer too.
    let missing = client
        .get(format!("{url}/v1/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let missing_body: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(missing_body["message"], "sanitized: not found");
    task.abort();
}
