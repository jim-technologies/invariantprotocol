//! Runtime `buf.validate` (protovalidate) enforcement across Connect/HTTP,
//! native gRPC, MCP, CLI, and remote proxy dispatch.

#![allow(clippy::all)]
#![allow(dead_code, unused_imports)]

mod common;

use base64::Engine;
use invariant::{
    BoxResponseStream, Code, Request, Response, Server, Status,
    projections::{cli::cli_write, http::http_router, mcp::mcp_dispatch},
};
use prost::Message;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncReadExt;
use tonic_types::StatusExt;

mod validate_test {
    include!(concat!(env!("OUT_DIR"), "/validate_test.v1.rs"));
}

const VALIDATE_DESCRIPTOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/validate.binpb"));

#[derive(Clone, Default)]
struct TestValidationService {
    unary_calls: Arc<AtomicUsize>,
    stream_calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl validate_test::validation_service_server::ValidationService for TestValidationService {
    async fn submit_order(
        &self,
        request: Request<validate_test::SubmitOrderRequest>,
    ) -> Result<Response<validate_test::SubmitOrderResponse>, Status> {
        self.unary_calls.fetch_add(1, Ordering::SeqCst);
        let request = request.into_inner();
        Ok(Response::new(validate_test::SubmitOrderResponse {
            account_id: request.account_id,
            item_count: request.items.len() as i32,
        }))
    }

    type WatchOrdersStream = BoxResponseStream<validate_test::SubmitOrderResponse>;

    async fn watch_orders(
        &self,
        request: Request<validate_test::WatchOrdersRequest>,
    ) -> Result<Response<Self::WatchOrdersStream>, Status> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        let request = request.into_inner();
        let count = request.limit.max(1);
        let account_id = request.account_id;
        let stream = futures::stream::iter((0..count).map(move |index| {
            Ok(validate_test::SubmitOrderResponse {
                account_id: account_id.clone(),
                item_count: index + 1,
            })
        }));
        Ok(Response::new(Box::pin(stream)))
    }
}

fn valid_order() -> validate_test::SubmitOrderRequest {
    validate_test::SubmitOrderRequest {
        account_id: "acct_1".into(),
        side: "buy".into(),
        priority: 5,
        items: vec![validate_test::OrderItem {
            sku: "BTC-USD".into(),
            quantity: 2,
        }],
        min_price: 100,
        max_price: 200,
    }
}

fn valid_order_json() -> Value {
    json!({
        "accountId": "acct_1",
        "side": "buy",
        "priority": 5,
        "items": [{"sku": "BTC-USD", "quantity": 2}],
        "minPrice": 100,
        "maxPrice": 200
    })
}

fn validation_server(enabled: bool) -> (Arc<Server>, TestValidationService) {
    let service = TestValidationService::default();
    let server = Server::from_bytes(VALIDATE_DESCRIPTOR)
        .unwrap()
        .with_protovalidate(enabled)
        .unwrap();
    let server = Arc::new(server);
    validate_test::register_validation_service_server(&server, service.clone()).unwrap();
    (server, service)
}

async fn start_http(server: Arc<Server>) -> (String, tokio::task::JoinHandle<()>) {
    let app = http_router(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), task)
}

async fn start_grpc(server: Arc<Server>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let routes = server.grpc_routes();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_routes(routes)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (address, task)
}

fn decode_connect_bad_request(body: &Value) -> tonic_types::pb::BadRequest {
    let detail = body["details"]
        .as_array()
        .expect("Connect error details array")
        .iter()
        .find(|detail| detail["type"] == "google.rpc.BadRequest")
        .unwrap_or_else(|| panic!("missing google.rpc.BadRequest detail in {body}"));
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(detail["value"].as_str().unwrap())
        .unwrap();
    tonic_types::pb::BadRequest::decode(bytes.as_slice()).unwrap()
}

fn pack_connect_envelope(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn unpack_connect_envelopes(mut bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        let flags = bytes[0];
        let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        frames.push((flags, bytes[5..5 + len].to_vec()));
        bytes = &bytes[5 + len..];
    }
    frames
}

async fn run_cli(server: Arc<Server>, args: &[&str]) -> Result<String, Status> {
    let (mut reader, mut writer) = tokio::io::duplex(64 * 1024);
    let args = args
        .iter()
        .map(|value| (*value).to_string())
        .collect::<Vec<_>>();
    let result = cli_write(server, &args, &mut writer).await;
    drop(writer);
    let mut output = String::new();
    reader.read_to_string(&mut output).await.unwrap();
    result.map(|()| output)
}

#[cfg(feature = "protovalidate")]
#[tokio::test]
async fn connect_http_unary_and_streaming_enforce_all_protovalidate_rules() {
    let (server, service) = validation_server(true);
    let (url, task) = start_http(server).await;
    let client = reqwest::Client::new();
    let unary = format!("{url}/validate_test.v1.ValidationService/SubmitOrder");

    // Valid unary JSON request succeeds.
    let response = client
        .post(&unary)
        .json(&valid_order_json())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["accountId"], "acct_1");
    assert_eq!(body["itemCount"], 1);
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // Individual rule violations across string, int32, repeated, nested, and CEL rules.
    let cases: [(&str, Value, &str, Option<&str>); 9] = [
        (
            "string.min_len",
            {
                let mut payload = valid_order_json();
                payload["accountId"] = json!("ab");
                payload
            },
            "account_id",
            None,
        ),
        (
            "string.max_len",
            {
                let mut payload = valid_order_json();
                payload["accountId"] = json!("a".repeat(25));
                payload
            },
            "account_id",
            None,
        ),
        (
            "string.pattern",
            {
                let mut payload = valid_order_json();
                payload["accountId"] = json!("INVALID_UPPER");
                payload
            },
            "account_id",
            None,
        ),
        (
            "string.in",
            {
                let mut payload = valid_order_json();
                payload["side"] = json!("hold");
                payload
            },
            "side",
            None,
        ),
        (
            "int32.gte",
            {
                let mut payload = valid_order_json();
                payload["priority"] = json!(0);
                payload
            },
            "priority",
            None,
        ),
        (
            "int32.lte",
            {
                let mut payload = valid_order_json();
                payload["priority"] = json!(11);
                payload
            },
            "priority",
            None,
        ),
        (
            "repeated.max_items",
            {
                let mut payload = valid_order_json();
                payload["items"] = json!([
                    {"sku": "AA", "quantity": 1},
                    {"sku": "BB", "quantity": 1},
                    {"sku": "CC", "quantity": 1},
                    {"sku": "DD", "quantity": 1},
                ]);
                payload
            },
            "items",
            None,
        ),
        (
            "nested message fields",
            {
                let mut payload = valid_order_json();
                payload["items"] = json!([{"sku": "x", "quantity": 0}]);
                payload
            },
            "items[0].sku",
            None,
        ),
        (
            "CEL message rule",
            {
                let mut payload = valid_order_json();
                payload["minPrice"] = json!(500);
                payload["maxPrice"] = json!(100);
                payload
            },
            "",
            Some("min_price must be less than or equal to max_price"),
        ),
    ];

    for (label, payload, expected_field, expected_substring) in cases {
        let response = client.post(&unary).json(&payload).send().await.unwrap();
        assert_eq!(response.status(), 400, "{label}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["code"], "invalid_argument", "{label}: {body}");
        let bad_request = decode_connect_bad_request(&body);
        assert!(
            !bad_request.field_violations.is_empty(),
            "{label}: expected BadRequest violations in {body}"
        );
        assert!(
            bad_request
                .field_violations
                .iter()
                .any(|violation| violation.field == expected_field),
            "{label}: expected field {expected_field:?}, got {:?}",
            bad_request.field_violations
        );
        if let Some(expected_substring) = expected_substring {
            assert!(
                body["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(expected_substring)),
                "{label}: {body}"
            );
        }
    }

    // Invalid binary protobuf request is also rejected before invoking the handler.
    let mut bad_proto = valid_order();
    bad_proto.side = "invalid".into();
    let response = client
        .post(&unary)
        .header("content-type", "application/proto")
        .body(bad_proto.encode_to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["code"], "invalid_argument");
    assert_eq!(
        decode_connect_bad_request(&body).field_violations[0].field,
        "side"
    );
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // Connect server-streaming rejects invalid request in end-stream envelope.
    let stream_url = format!("{url}/validate_test.v1.ValidationService/WatchOrders");
    let invalid_stream = client
        .post(&stream_url)
        .header("content-type", "application/connect+json")
        .body(pack_connect_envelope(0, br#"{"accountId":"x","limit":99}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_stream.status(), 200);
    let frames = unpack_connect_envelopes(&invalid_stream.bytes().await.unwrap());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0, 0x02);
    let end: Value = serde_json::from_slice(&frames[0].1).unwrap();
    assert_eq!(end["error"]["code"], "invalid_argument");
    let fields: BTreeSet<String> = decode_connect_bad_request(&end["error"])
        .field_violations
        .into_iter()
        .map(|violation| violation.field)
        .collect();
    assert_eq!(
        fields,
        BTreeSet::from(["account_id".to_string(), "limit".to_string()])
    );
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 0);

    // Connect server-streaming allows valid request.
    let valid_stream = client
        .post(&stream_url)
        .header("content-type", "application/connect+json")
        .body(pack_connect_envelope(
            0,
            br#"{"accountId":"acct_1","limit":2}"#,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(valid_stream.status(), 200);
    let frames = unpack_connect_envelopes(&valid_stream.bytes().await.unwrap());
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[2].0, 0x02);
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 1);

    task.abort();
}

#[cfg(feature = "protovalidate")]
#[tokio::test]
async fn native_grpc_unary_and_server_streaming_enforce_protovalidate() {
    let (server, service) = validation_server(true);
    let (address, task) = start_grpc(server).await;
    let mut client = validate_test::validation_service_client::ValidationServiceClient::connect(
        format!("http://{address}"),
    )
    .await
    .unwrap();

    // Valid unary call succeeds.
    let response = client
        .submit_order(valid_order())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.account_id, "acct_1");
    assert_eq!(response.item_count, 1);
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // Invalid unary call with multiple violations fails before handler runs.
    let invalid = validate_test::SubmitOrderRequest {
        account_id: "BAD".into(),
        side: "short".into(),
        priority: 99,
        items: vec![validate_test::OrderItem {
            sku: "z".into(),
            quantity: 0,
        }],
        min_price: 500,
        max_price: 100,
    };
    let status = client.submit_order(invalid).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(
        status
            .message()
            .contains("min_price must be less than or equal to max_price"),
        "{status}"
    );
    let bad_request = status
        .get_details_bad_request()
        .expect("BadRequest details");
    let fields: BTreeSet<String> = bad_request
        .field_violations
        .iter()
        .map(|violation| violation.field.clone())
        .collect();
    for expected in [
        "account_id",
        "side",
        "priority",
        "items[0].sku",
        "items[0].quantity",
        "",
    ] {
        assert!(
            fields.contains(expected),
            "missing field {expected:?} in {fields:?}"
        );
    }
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // Invalid server-streaming call fails before handler runs.
    let status = client
        .watch_orders(validate_test::WatchOrdersRequest {
            account_id: "a".into(),
            limit: 0,
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    let fields: BTreeSet<String> = status
        .get_details_bad_request()
        .expect("BadRequest details")
        .field_violations
        .into_iter()
        .map(|violation| violation.field)
        .collect();
    assert_eq!(
        fields,
        BTreeSet::from(["account_id".to_string(), "limit".to_string()])
    );
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 0);

    // Valid server-streaming call succeeds.
    let mut stream = client
        .watch_orders(validate_test::WatchOrdersRequest {
            account_id: "acct_1".into(),
            limit: 2,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().item_count, 1);
    assert_eq!(stream.message().await.unwrap().unwrap().item_count, 2);
    assert!(stream.message().await.unwrap().is_none());
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 1);

    task.abort();
}

#[cfg(feature = "protovalidate")]
#[tokio::test]
async fn mcp_and_cli_enforce_protovalidate() {
    let (server, service) = validation_server(true);

    // MCP unary invalid request returns clean structured validation error.
    let mut invalid_args = valid_order_json();
    invalid_args["side"] = json!("hold");
    let response = mcp_dispatch(
        &server,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "validate_test.v1.ValidationService.SubmitOrder",
                "arguments": invalid_args,
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert_eq!(response["result"]["error"]["code"], "invalid_argument");
    assert!(
        response["result"]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("side")),
        "{response}"
    );
    assert_eq!(
        decode_connect_bad_request(&response["result"]["error"]).field_violations[0].field,
        "side"
    );
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 0);

    // MCP streaming invalid request is rejected before stream handler runs.
    let response = mcp_dispatch(
        &server,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "validate_test.v1.ValidationService.WatchOrders",
                "arguments": {"accountId": "x", "limit": 10},
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert_eq!(response["result"]["error"]["code"], "invalid_argument");
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 0);

    // MCP valid request succeeds.
    let response = mcp_dispatch(
        &server,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "validate_test.v1.ValidationService.SubmitOrder",
                "arguments": valid_order_json(),
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(response["result"]["isError"], true, "{response}");
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // CLI invalid request returns InvalidArgument with BadRequest details.
    let status = run_cli(
        server.clone(),
        &[
            "validate_test.v1.ValidationService",
            "SubmitOrder",
            "-r",
            r#"{"accountId":"ab","side":"buy","priority":5,"items":[{"sku":"AA","quantity":1}]}"#,
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert_eq!(
        status.get_details_bad_request().unwrap().field_violations[0].field,
        "account_id"
    );
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // CLI valid request succeeds.
    let output = run_cli(
        server,
        &[
            "validate_test.v1.ValidationService",
            "SubmitOrder",
            "-r",
            &valid_order_json().to_string(),
        ],
    )
    .await
    .unwrap();
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["accountId"], "acct_1");
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "protovalidate")]
#[tokio::test]
async fn protovalidate_toggle_off_skips_validation_and_respects_freeze() {
    // Default is disabled (`false`).
    let server = Arc::new(Server::from_bytes(VALIDATE_DESCRIPTOR).unwrap());
    assert!(!server.protovalidate_enabled());
    server.set_protovalidate(true).unwrap();
    assert!(server.protovalidate_enabled());
    server.set_protovalidate(false).unwrap();
    assert!(!server.protovalidate_enabled());

    let service = TestValidationService::default();
    validate_test::register_validation_service_server(&server, service.clone()).unwrap();
    let (url, http_task) = start_http(server.clone()).await;
    let (grpc_addr, grpc_task) = start_grpc(server.clone()).await;

    // Cannot toggle after freeze.
    assert_eq!(
        server.set_protovalidate(true).unwrap_err().code(),
        Code::FailedPrecondition
    );

    // Invalid payload passes right through Connect HTTP, native gRPC, MCP, and CLI.
    let response = reqwest::Client::new()
        .post(format!(
            "{url}/validate_test.v1.ValidationService/SubmitOrder"
        ))
        .json(&json!({"accountId": "", "side": "invalid", "priority": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let mut grpc_client =
        validate_test::validation_service_client::ValidationServiceClient::connect(format!(
            "http://{grpc_addr}"
        ))
        .await
        .unwrap();
    grpc_client
        .submit_order(validate_test::SubmitOrderRequest::default())
        .await
        .unwrap();

    let mcp = mcp_dispatch(
        &server,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "validate_test.v1.ValidationService.SubmitOrder",
                "arguments": {}
            }
        }),
    )
    .await
    .unwrap();
    assert_ne!(mcp["result"]["isError"], true, "{mcp}");

    run_cli(
        server,
        &[
            "validate_test.v1.ValidationService",
            "SubmitOrder",
            "-r",
            "{}",
        ],
    )
    .await
    .unwrap();

    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 4);
    http_task.abort();
    grpc_task.abort();
}

#[cfg(feature = "protovalidate")]
#[tokio::test]
async fn remote_http_proxy_and_existing_greet_service_enforce_protovalidate() {
    // Remote HTTP proxy validates before forwarding upstream.
    let (backend, backend_service) = validation_server(false);
    let (backend_url, backend_task) = start_http(backend).await;

    let proxy = Arc::new(
        Server::from_bytes(VALIDATE_DESCRIPTOR)
            .unwrap()
            .with_protovalidate(true)
            .unwrap(),
    );
    proxy
        .connect_http(
            &reqwest::Client::new(),
            reqwest::Url::parse(&backend_url).unwrap(),
        )
        .unwrap();
    let (proxy_url, proxy_task) = start_http(proxy).await;

    let client = reqwest::Client::new();
    let invalid = client
        .post(format!(
            "{proxy_url}/validate_test.v1.ValidationService/SubmitOrder"
        ))
        .json(&json!({"accountId": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(backend_service.unary_calls.load(Ordering::SeqCst), 0);

    let valid = client
        .post(format!(
            "{proxy_url}/validate_test.v1.ValidationService/SubmitOrder"
        ))
        .json(&valid_order_json())
        .send()
        .await
        .unwrap();
    assert_eq!(valid.status(), 200);
    assert_eq!(backend_service.unary_calls.load(Ordering::SeqCst), 1);

    backend_task.abort();
    proxy_task.abort();

    // Existing greet.v1 descriptor already carries (buf.validate.field).string.min_len = 1.
    let greet_server = common::registered_server(common::TestGreetService::default());
    greet_server.set_protovalidate(true).unwrap();
    let (greet_url, greet_task) = start_http(greet_server).await;

    let invalid = client
        .post(format!("{greet_url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    let body: Value = invalid.json().await.unwrap();
    assert_eq!(body["code"], "invalid_argument");
    assert_eq!(
        decode_connect_bad_request(&body).field_violations[0].field,
        "name"
    );

    let valid = client
        .post(format!("{greet_url}/greet.v1.GreetService/Greet"))
        .json(&json!({"name": "Ada"}))
        .send()
        .await
        .unwrap();
    assert_eq!(valid.status(), 200);
    greet_task.abort();
}

#[cfg(not(feature = "protovalidate"))]
#[test]
fn disabled_feature_rejects_enabling_protovalidate_cleanly() {
    let server = Server::from_bytes(VALIDATE_DESCRIPTOR).unwrap();
    assert!(!server.protovalidate_enabled());
    server.set_protovalidate(false).unwrap();
    assert_eq!(
        server.set_protovalidate(true).unwrap_err().code(),
        Code::Unimplemented
    );
}
