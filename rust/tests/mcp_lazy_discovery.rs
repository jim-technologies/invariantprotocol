//! Progressive 3-tier lazy MCP tool discovery integration tests.

#![allow(clippy::all)]
#![allow(dead_code, unused_imports)]

use base64::Engine;
use invariant::{
    BoxResponseStream, Code, LazyMcpConfig, McpDiscoveryMode, Request, Response, Server, Status,
    projections::{http::http_router, mcp::mcp_dispatch},
};
use prost::Message;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto, SourceCodeInfo, field_descriptor_proto,
    source_code_info::Location,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod validate_test {
    include!(concat!(env!("OUT_DIR"), "/validate_test.v1.rs"));
}

const VALIDATE_DESCRIPTOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/validate.binpb"));

fn mcp_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
}

fn parse_tool_text_json(response: &Value) -> Value {
    assert_ne!(
        response["result"]["isError"], true,
        "unexpected MCP tool error: {response}"
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing text content in {response}"));
    serde_json::from_str(text).unwrap_or_else(|err| panic!("invalid JSON {text:?}: {err}"))
}

fn decode_connect_bad_request(error_obj: &Value) -> tonic_types::pb::BadRequest {
    let detail = error_obj["details"]
        .as_array()
        .expect("Connect error details array")
        .iter()
        .find(|detail| detail["type"] == "google.rpc.BadRequest")
        .unwrap_or_else(|| panic!("missing google.rpc.BadRequest detail in {error_obj}"));
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(detail["value"].as_str().unwrap())
        .unwrap();
    tonic_types::pb::BadRequest::decode(bytes.as_slice()).unwrap()
}

/// Build a synthetic `FileDescriptorSet` with 20 services × 13 methods = 260 RPCs
/// and rich `.proto` `source_code_info` comments + schemas (> 100 KB in Full mode).
fn build_260_tool_descriptor() -> Vec<u8> {
    let domains: [(&str, &str, &str); 20] = [
        (
            "acme.workflows.v1",
            "WorkflowService",
            "Durable git-backed workflow orchestration and replay engine.",
        ),
        (
            "acme.graph.v1",
            "GraphService",
            "Canonical knowledge graph entity lineage and relationship queries.",
        ),
        (
            "acme.vcs.v1",
            "PullRequestService",
            "Git pull request review, diff inspection, and merge operations.",
        ),
        (
            "acme.trading.v1",
            "OrderService",
            "Low-latency order routing and exchange execution lifecycle.",
        ),
        (
            "acme.risk.v1",
            "ExposureService",
            "Portfolio drawdown, margin limits, and real-time risk guardrails.",
        ),
        (
            "acme.market.v1",
            "OrderBookService",
            "Normalized prediction market order book snapshots and spreads.",
        ),
        (
            "acme.weather.v1",
            "ForecastService",
            "Ensemble weather model ingestion and station calibration.",
        ),
        (
            "acme.storage.v1",
            "IcebergService",
            "Lakekeeper Iceberg table catalog maintenance and compaction.",
        ),
        (
            "acme.billing.v1",
            "InvoiceService",
            "Customer invoice ledger reconciliation and settlement exports.",
        ),
        (
            "acme.audit.v1",
            "AuditService",
            "Immutable compliance audit trail queries and cryptographic proofs.",
        ),
        (
            "acme.iam.v1",
            "PrincipalService",
            "Service principal credentials, roles, and scoped policy evaluation.",
        ),
        (
            "acme.alerts.v1",
            "EscalationService",
            "Operational incident paging, alert suppression, and runbook links.",
        ),
        (
            "acme.backtest.v1",
            "SimulationService",
            "Historical strategy replay and transaction cost modeling.",
        ),
        (
            "acme.features.v1",
            "FeatureStoreService",
            "Point-in-time feature extraction and training snapshot exports.",
        ),
        (
            "acme.secrets.v1",
            "VaultService",
            "Encrypted secret rotation metadata and key version inventory.",
        ),
        (
            "acme.scheduler.v1",
            "CronService",
            "Periodic ingestion feed scheduling and backfill job control.",
        ),
        (
            "acme.metrics.v1",
            "TelemetryService",
            "Latency histograms, error budgets, and SLO burn rate queries.",
        ),
        (
            "acme.research.v1",
            "ExperimentService",
            "Model training runs, parameter sweeps, and evaluation leaderboards.",
        ),
        (
            "acme.notify.v1",
            "DispatchService",
            "Structured notification routing across Slack, webhooks, and email.",
        ),
        (
            "acme.catalog.v1",
            "DatasetService",
            "Dataset schema registration, ownership metadata, and freshness checks.",
        ),
    ];

    let mut files = Vec::with_capacity(domains.len());
    for (domain_idx, (package, service_name, service_comment)) in domains.iter().enumerate() {
        let mut messages = Vec::new();
        let mut methods = Vec::new();
        let mut locations = Vec::new();

        // Service comment path: [6, 0]
        locations.push(Location {
            path: vec![6, 0],
            leading_comments: Some((*service_comment).to_string()),
            ..Default::default()
        });

        let mut method_specs: Vec<(String, String)> = Vec::with_capacity(13);
        match domain_idx {
            0 => {
                method_specs.push((
                    "ReplayWorkflowExecution".into(),
                    "Replay a deterministic temporaless workflow execution from its durable event history. Supports branching from any checkpoint without side effects.".into(),
                ));
            }
            1 => {
                method_specs.push((
                    "TraceEntityLineage".into(),
                    "Trace upstream and downstream ontology entity lineage edges across snapshots. Returns provenance links for every derivation hop.".into(),
                ));
            }
            2 => {
                method_specs.push((
                    "MergePullRequest".into(),
                    "Merge an approved pull request into its target git branch after verifying required status checks. Emits a signed merge commit.".into(),
                ));
            }
            9 => {
                method_specs.push((
                    "InternalSecretDump".into(),
                    "Internal administrative diagnostic export that must remain hidden when excluded.".into(),
                ));
            }
            _ => {
                method_specs.push((
                    format!("ExecutePrimaryAction{domain_idx}"),
                    format!("Execute the primary workflow operation for {service_name}. Validates preconditions before committing."),
                ));
            }
        }
        for op_idx in 1..13 {
            method_specs.push((
                format!("Operation{op_idx:02}"),
                format!(
                    "Perform routine administrative task {op_idx} on {service_name} within domain {package}. Additional diagnostics are emitted to telemetry."
                ),
            ));
        }

        for (method_idx, (method_name, method_comment)) in method_specs.into_iter().enumerate() {
            let req_name = format!("{method_name}Request");
            let resp_name = format!("{method_name}Response");
            let req_msg_idx = messages.len() as i32;

            let fields = vec![
                FieldDescriptorProto {
                    name: Some("resource_id".into()),
                    number: Some(1),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::String as i32),
                    json_name: Some("resourceId".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("namespace".into()),
                    number: Some(2),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::String as i32),
                    json_name: Some("namespace".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("checkpoint_cursor".into()),
                    number: Some(3),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::String as i32),
                    json_name: Some("checkpointCursor".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("max_results".into()),
                    number: Some(4),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::Int32 as i32),
                    json_name: Some("maxResults".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("dry_run".into()),
                    number: Some(5),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::Bool as i32),
                    json_name: Some("dryRun".into()),
                    ..Default::default()
                },
            ];

            let field_comments = [
                format!("Canonical identifier for {method_name} target resource."),
                format!("Tenant or repository namespace scoping {method_name}."),
                "Opaque pagination or replay checkpoint cursor token.".to_string(),
                "Upper bound on records processed in a single RPC call.".to_string(),
                "When true, validate and plan without persisting mutations.".to_string(),
            ];
            for (field_idx, comment) in field_comments.into_iter().enumerate() {
                locations.push(Location {
                    path: vec![4, req_msg_idx, 2, field_idx as i32],
                    leading_comments: Some(comment),
                    ..Default::default()
                });
            }

            messages.push(DescriptorProto {
                name: Some(req_name.clone()),
                field: fields,
                ..Default::default()
            });
            messages.push(DescriptorProto {
                name: Some(resp_name.clone()),
                field: vec![FieldDescriptorProto {
                    name: Some("status".into()),
                    number: Some(1),
                    label: Some(field_descriptor_proto::Label::Optional as i32),
                    r#type: Some(field_descriptor_proto::Type::String as i32),
                    json_name: Some("status".into()),
                    ..Default::default()
                }],
                ..Default::default()
            });

            locations.push(Location {
                path: vec![6, 0, 2, method_idx as i32],
                leading_comments: Some(method_comment),
                ..Default::default()
            });

            methods.push(MethodDescriptorProto {
                name: Some(method_name),
                input_type: Some(format!(".{package}.{req_name}")),
                output_type: Some(format!(".{package}.{resp_name}")),
                ..Default::default()
            });
        }

        files.push(FileDescriptorProto {
            name: Some(format!("{}/service.proto", package.replace('.', "/"))),
            package: Some((*package).to_string()),
            syntax: Some("proto3".into()),
            message_type: messages,
            service: vec![ServiceDescriptorProto {
                name: Some((*service_name).to_string()),
                method: methods,
                ..Default::default()
            }],
            source_code_info: Some(SourceCodeInfo {
                location: locations,
            }),
            ..Default::default()
        });
    }

    FileDescriptorSet { file: files }.encode_to_vec()
}

fn make_260_server(mode: McpDiscoveryMode, excludes: &[&str]) -> Arc<Server> {
    let bytes = build_260_tool_descriptor();
    let server = Arc::new(Server::from_bytes(&bytes).unwrap());
    for pattern in excludes {
        server.exclude(*pattern).unwrap();
    }
    server.set_mcp_discovery_mode(mode).unwrap();
    server
        .connect_http(
            &reqwest::Client::new(),
            reqwest::Url::parse("http://127.0.0.1:9").unwrap(),
        )
        .unwrap();
    server
}

#[tokio::test]
async fn full_mode_is_default_and_configuration_is_validated_and_frozen() {
    let server = Arc::new(Server::from_bytes(VALIDATE_DESCRIPTOR).unwrap());
    assert_eq!(server.mcp_discovery_mode(), McpDiscoveryMode::Full);

    // Invalid prefix rejected.
    for bad_prefix in ["", "Upper", "1digit", "bad-dash", &"a".repeat(33)] {
        let status = server
            .set_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig {
                meta_tool_prefix: bad_prefix.into(),
                ..Default::default()
            }))
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{bad_prefix:?}");
    }

    // Invalid pinned_tools rejected.
    for bad_pin in [
        "",
        " padded ",
        "invariant_tools_search",
        "invariant_tools_invoke",
    ] {
        let status = server
            .set_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig {
                pinned_tools: vec![bad_pin.into()],
                ..Default::default()
            }))
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{bad_pin:?}");
    }

    // Full mode exposes all registered tools and does NOT expose meta-tools.
    let full = make_260_server(McpDiscoveryMode::Full, &[]);
    let list = mcp_dispatch(
        &full,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await
    .unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 260);

    let search = mcp_dispatch(
        &full,
        &mcp_call(2, "invariant_tools_search", json!({"query": "workflow"})),
    )
    .await
    .unwrap();
    assert_eq!(search["error"]["code"], -32602);

    // Cannot change discovery mode after freeze.
    assert_eq!(
        full.set_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig::default()))
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
}

#[tokio::test]
async fn lazy_mode_with_260_tools_shrinks_tools_list_and_ranks_with_bm25() {
    let full_server = make_260_server(McpDiscoveryMode::Full, &[]);
    let lazy_server = make_260_server(McpDiscoveryMode::Lazy(LazyMcpConfig::default()), &[]);

    let list_req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let full_list = mcp_dispatch(&full_server, &list_req).await.unwrap();
    let lazy_list = mcp_dispatch(&lazy_server, &list_req).await.unwrap();

    // Cached lazy catalog shares the exact same Arc<[Value]> allocation after freeze.
    let cached_a = lazy_server.mcp_tool_catalog_shared();
    let cached_b = lazy_server.mcp_tool_catalog_shared();
    assert!(Arc::ptr_eq(&cached_a, &cached_b));

    let full_bytes = serde_json::to_vec(&full_list).unwrap().len();
    let lazy_bytes = serde_json::to_vec(&lazy_list).unwrap().len();
    assert!(
        full_bytes > 100_000,
        "expected Full tools/list > 100 KB, got {full_bytes} bytes"
    );
    assert!(
        lazy_bytes < 1_536,
        "expected Lazy tools/list < 1.5 KB, got {lazy_bytes} bytes"
    );

    let lazy_names: Vec<&str> = lazy_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        lazy_names,
        [
            "invariant_tools_search",
            "invariant_tools_describe",
            "invariant_tools_invoke",
        ]
    );

    // BM25 ranking uses `.proto` source_code_info comments and identifiers.
    for (query, expected_tool, expected_summary_prefix) in [
        (
            "replay deterministic workflow durable event history",
            "acme.workflows.v1.WorkflowService.ReplayWorkflowExecution",
            "Replay a deterministic temporaless workflow execution from its durable event history.",
        ),
        (
            "trace ontology entity lineage provenance",
            "acme.graph.v1.GraphService.TraceEntityLineage",
            "Trace upstream and downstream ontology entity lineage edges across snapshots.",
        ),
        (
            "merge approved pull request git branch",
            "acme.vcs.v1.PullRequestService.MergePullRequest",
            "Merge an approved pull request into its target git branch after verifying required status checks.",
        ),
    ] {
        let first = mcp_dispatch(
            &lazy_server,
            &mcp_call(10, "invariant_tools_search", json!({"query": query})),
        )
        .await
        .unwrap();
        let second = mcp_dispatch(
            &lazy_server,
            &mcp_call(10, "invariant_tools_search", json!({"query": query})),
        )
        .await
        .unwrap();
        assert_eq!(first, second, "search must be deterministic");

        let parsed = parse_tool_text_json(&first);
        assert_eq!(parsed["total_registered"], 260);
        let matches = parsed["matches"].as_array().unwrap();
        assert!(!matches.is_empty());
        assert!(matches.len() <= 8);

        let top3: Vec<&str> = matches
            .iter()
            .take(3)
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(
            top3.contains(&expected_tool),
            "query {query:?}: expected {expected_tool} in top 3, got {top3:?}"
        );
        let matched = matches
            .iter()
            .find(|entry| entry["name"] == expected_tool)
            .unwrap();
        let summary = matched["summary"].as_str().unwrap();
        assert_eq!(summary, expected_summary_prefix);
        assert!(summary.chars().count() <= 200);
        assert!(!summary.contains('\n'));
        assert!(matched["score"].as_f64().unwrap() > 0.0);
    }

    // Service filter scopes search results cleanly.
    let filtered = parse_tool_text_json(
        &mcp_dispatch(
            &lazy_server,
            &mcp_call(
                11,
                "invariant_tools_search",
                json!({"query": "workflow", "service": "WorkflowService", "limit": 20}),
            ),
        )
        .await
        .unwrap(),
    );
    let filtered_matches = filtered["matches"].as_array().unwrap();
    assert!(!filtered_matches.is_empty());
    assert!(
        filtered_matches
            .iter()
            .all(|entry| entry["service"] == "acme.workflows.v1.WorkflowService")
    );

    // Empty query is bounded by default limit; limit > 25 is hard-capped at 25.
    let empty_query = parse_tool_text_json(
        &mcp_dispatch(
            &lazy_server,
            &mcp_call(12, "invariant_tools_search", json!({"query": ""})),
        )
        .await
        .unwrap(),
    );
    assert_eq!(empty_query["matches"].as_array().unwrap().len(), 8);
    assert_eq!(empty_query["total_registered"], 260);
    assert_eq!(empty_query["truncated"], true);

    let capped = parse_tool_text_json(
        &mcp_dispatch(
            &lazy_server,
            &mcp_call(
                13,
                "invariant_tools_search",
                json!({"query": "", "limit": 100}),
            ),
        )
        .await
        .unwrap(),
    );
    assert_eq!(capped["matches"].as_array().unwrap().len(), 25);
    assert_eq!(capped["truncated"], true);

    // Huge query (> 512 chars) and invalid limits are rejected cleanly.
    for bad_args in [
        json!({"query": "x".repeat(513)}),
        json!({"query": "workflow", "limit": 0}),
        json!({"query": "workflow", "limit": -5}),
        json!({"query": 42}),
        json!({"query": "workflow", "extra": true}),
    ] {
        let rejected = mcp_dispatch(
            &lazy_server,
            &mcp_call(14, "invariant_tools_search", bad_args.clone()),
        )
        .await
        .unwrap();
        assert_eq!(rejected["result"]["isError"], true, "{bad_args}");
        assert_eq!(
            rejected["result"]["error"]["code"], "invalid_argument",
            "{bad_args}"
        );
    }

    // `_describe` trims whitespace around tool names, deduplicates, and returns full schemas.
    let described = parse_tool_text_json(
        &mcp_dispatch(
            &lazy_server,
            &mcp_call(
                15,
                "invariant_tools_describe",
                json!({
                    "tool_names": [
                        "  acme.workflows.v1.WorkflowService.ReplayWorkflowExecution  ",
                        "acme.workflows.v1.WorkflowService.ReplayWorkflowExecution",
                        "acme.graph.v1.GraphService.TraceEntityLineage",
                        "does.not.Exist",
                        "invariant_tools_search",
                    ]
                }),
            ),
        )
        .await
        .unwrap(),
    );
    // Repeated `_describe` call serves identical cached Arc<Value> entries.
    let described_again = parse_tool_text_json(
        &mcp_dispatch(
            &lazy_server,
            &mcp_call(
                15,
                "invariant_tools_describe",
                json!({
                    "tool_names": [
                        "acme.workflows.v1.WorkflowService.ReplayWorkflowExecution",
                        "acme.graph.v1.GraphService.TraceEntityLineage",
                        "does.not.Exist",
                        "invariant_tools_search",
                    ]
                }),
            ),
        )
        .await
        .unwrap(),
    );
    assert_eq!(described, described_again);
    let tools = described["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(
        tools[0]["name"],
        "acme.workflows.v1.WorkflowService.ReplayWorkflowExecution"
    );
    assert!(
        tools[0]["inputSchema"]["properties"]["resourceId"]["description"]
            .as_str()
            .unwrap()
            .contains("ReplayWorkflowExecution")
    );
    assert_eq!(
        described["not_found"],
        json!(["does.not.Exist", "invariant_tools_search"])
    );

    // `_describe` bounds empty, whitespace-only, and oversized batches cleanly.
    for bad_batch in [
        json!({"tool_names": []}),
        json!({"tool_names": ["   "]}),
        json!({"tool_names": (0..11).map(|i| format!("t.{i}")).collect::<Vec<_>>()}),
        json!({"tool_names": [123]}),
    ] {
        let rejected = mcp_dispatch(
            &lazy_server,
            &mcp_call(16, "invariant_tools_describe", bad_batch.clone()),
        )
        .await
        .unwrap();
        assert_eq!(rejected["result"]["isError"], true, "{bad_batch}");
        assert_eq!(
            rejected["result"]["error"]["code"], "invalid_argument",
            "{bad_batch}"
        );
    }
}

#[tokio::test]
async fn lazy_mode_respects_pinned_tools_custom_prefix_and_visibility_filters() {
    let config = LazyMcpConfig {
        pinned_tools: vec![
            "acme.vcs.v1.PullRequestService.MergePullRequest".into(),
            "acme.audit.v1.AuditService.InternalSecretDump".into(),
            "missing.v1.Unknown.Op".into(),
        ],
        default_search_limit: 5,
        max_describe_batch: 4,
        meta_tool_prefix: "acme_ops".into(),
        ..Default::default()
    };
    let server = make_260_server(McpDiscoveryMode::Lazy(config), &["*.Internal*"]);

    let list = mcp_dispatch(
        &server,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await
    .unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "acme_ops_search",
            "acme_ops_describe",
            "acme_ops_invoke",
            "acme.vcs.v1.PullRequestService.MergePullRequest",
        ]
    );

    // Excluded internal tool must never appear in `_search`, `_describe`, or `_invoke`.
    let search = parse_tool_text_json(
        &mcp_dispatch(
            &server,
            &mcp_call(
                2,
                "acme_ops_search",
                json!({"query": "InternalSecretDump secret diagnostic", "limit": 25}),
            ),
        )
        .await
        .unwrap(),
    );
    assert_eq!(search["total_registered"], 259);
    assert!(
        search["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["name"] != "acme.audit.v1.AuditService.InternalSecretDump")
    );

    let describe = parse_tool_text_json(
        &mcp_dispatch(
            &server,
            &mcp_call(
                3,
                "acme_ops_describe",
                json!({"tool_names": ["acme.audit.v1.AuditService.InternalSecretDump"]}),
            ),
        )
        .await
        .unwrap(),
    );
    assert!(describe["tools"].as_array().unwrap().is_empty());
    assert_eq!(
        describe["not_found"],
        json!(["acme.audit.v1.AuditService.InternalSecretDump"])
    );

    let invoke = mcp_dispatch(
        &server,
        &mcp_call(
            4,
            "acme_ops_invoke",
            json!({
                "tool_name": "acme.audit.v1.AuditService.InternalSecretDump",
                "arguments": {}
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(invoke["result"]["isError"], true);
    assert_eq!(invoke["result"]["error"]["code"], "not_found");
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrustedPrincipal(String);

#[derive(Clone, Default)]
struct AuthValidationService {
    unary_calls: Arc<AtomicUsize>,
    stream_calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl validate_test::validation_service_server::ValidationService for AuthValidationService {
    async fn submit_order(
        &self,
        request: Request<validate_test::SubmitOrderRequest>,
    ) -> Result<Response<validate_test::SubmitOrderResponse>, Status> {
        let principal = request
            .extensions()
            .get::<TrustedPrincipal>()
            .ok_or_else(|| Status::unauthenticated("trusted principal required"))?;
        assert_eq!(principal.0, "alice");
        self.unary_calls.fetch_add(1, Ordering::SeqCst);
        let inner = request.into_inner();
        Ok(Response::new(validate_test::SubmitOrderResponse {
            account_id: inner.account_id,
            item_count: inner.items.len() as i32,
        }))
    }

    type WatchOrdersStream = BoxResponseStream<validate_test::SubmitOrderResponse>;

    async fn watch_orders(
        &self,
        request: Request<validate_test::WatchOrdersRequest>,
    ) -> Result<Response<Self::WatchOrdersStream>, Status> {
        let principal = request
            .extensions()
            .get::<TrustedPrincipal>()
            .ok_or_else(|| Status::unauthenticated("trusted principal required"))?;
        assert_eq!(principal.0, "alice");
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        let inner = request.into_inner();
        let count = inner.limit.max(1);
        let account_id = inner.account_id;
        let stream = futures::stream::iter((0..count).map(move |index| {
            Ok(validate_test::SubmitOrderResponse {
                account_id: account_id.clone(),
                item_count: index + 1,
            })
        }));
        Ok(Response::new(Box::pin(stream)))
    }
}

#[tokio::test]
async fn lazy_invoke_executes_real_rpc_with_auth_protovalidate_streaming_and_recursion_guard() {
    let service = AuthValidationService::default();
    let server = Arc::new(
        Server::from_bytes(VALIDATE_DESCRIPTOR)
            .unwrap()
            .with_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig {
                pinned_tools: vec!["validate_test.v1.ValidationService.WatchOrders".into()],
                ..Default::default()
            }))
            .unwrap(),
    );
    #[cfg(feature = "protovalidate")]
    server.set_protovalidate(true).unwrap();

    validate_test::register_validation_service_server(&server, service.clone()).unwrap();

    let app = http_router(server).layer(axum::middleware::from_fn(
        |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
            if request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                == Some("Bearer alice")
            {
                request
                    .extensions_mut()
                    .insert(TrustedPrincipal("alice".into()));
            }
            next.run(request).await
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let post_mcp = |payload: Value, auth: bool| {
        let mut req = client
            .post(format!("http://{address}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .json(&payload);
        if auth {
            req = req.bearer_auth("alice");
        }
        async move {
            let response = req.send().await.unwrap();
            assert_eq!(response.status(), 200);
            response.json::<Value>().await.unwrap()
        }
    };

    // 1. tools/list has the 3 meta-tools + 1 pinned tool.
    let list = post_mcp(
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        true,
    )
    .await;
    let listed: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [
            "invariant_tools_search",
            "invariant_tools_describe",
            "invariant_tools_invoke",
            "validate_test.v1.ValidationService.WatchOrders",
        ]
    );

    // 2. Tier 1: `_search` finds SubmitOrder.
    let search = parse_tool_text_json(
        &post_mcp(
            mcp_call(
                2,
                "invariant_tools_search",
                json!({"query": "submit order"}),
            ),
            true,
        )
        .await,
    );
    assert_eq!(
        search["matches"][0]["name"],
        "validate_test.v1.ValidationService.SubmitOrder"
    );

    // 3. Tier 2: `_describe` returns full schema with field descriptions + buf.validate metadata.
    let described = parse_tool_text_json(
        &post_mcp(
            mcp_call(
                3,
                "invariant_tools_describe",
                json!({"tool_names": ["validate_test.v1.ValidationService.SubmitOrder"]}),
            ),
            true,
        )
        .await,
    );
    let schema = &described["tools"][0]["inputSchema"];
    assert!(
        schema["properties"]["accountId"]["description"]
            .as_str()
            .unwrap()
            .contains("Account identifier")
    );
    #[cfg(feature = "protovalidate")]
    {
        assert_eq!(schema["properties"]["accountId"]["minLength"], 3);
        assert_eq!(schema["properties"]["accountId"]["maxLength"], 20);
        assert_eq!(
            schema["properties"]["accountId"]["pattern"],
            "^[a-z][a-z0-9_-]*$"
        );
        assert_eq!(schema["properties"]["side"]["enum"], json!(["buy", "sell"]));
        assert_eq!(schema["properties"]["priority"]["minimum"], 1);
        assert_eq!(schema["properties"]["priority"]["maximum"], 10);
        assert_eq!(schema["properties"]["items"]["minItems"], 1);
        assert_eq!(schema["properties"]["items"]["maxItems"], 3);
        assert_eq!(
            schema["properties"]["items"]["items"]["properties"]["sku"]["minLength"],
            2
        );
        assert_eq!(schema["x-protovalidate-cel"][0]["id"], "min_lte_max");
    }

    let valid_order = json!({
        "accountId": "acct_1",
        "side": "buy",
        "priority": 5,
        "items": [{"sku": "BTC-USD", "quantity": 2}],
        "minPrice": 100,
        "maxPrice": 200
    });

    // 4. Tier 3: `_invoke` enforces auth middleware.
    let unauth = post_mcp(
        mcp_call(
            4,
            "invariant_tools_invoke",
            json!({
                "tool_name": "validate_test.v1.ValidationService.SubmitOrder",
                "arguments": valid_order,
            }),
        ),
        false,
    )
    .await;
    assert_eq!(unauth["result"]["isError"], true);
    assert_eq!(unauth["result"]["error"]["code"], "unauthenticated");
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 0);

    // 5. Tier 3: `_invoke` enforces `protovalidate` with `google.rpc.BadRequest` before handler runs.
    #[cfg(feature = "protovalidate")]
    {
        let invalid = post_mcp(
            mcp_call(
                5,
                "invariant_tools_invoke",
                json!({
                    "tool_name": "validate_test.v1.ValidationService.SubmitOrder",
                    "arguments": {
                        "accountId": "ab",
                        "side": "hold",
                        "priority": 99,
                        "items": [{"sku": "x", "quantity": 0}],
                        "minPrice": 500,
                        "maxPrice": 100
                    },
                }),
            ),
            true,
        )
        .await;
        assert_eq!(invalid["result"]["isError"], true, "{invalid}");
        assert_eq!(invalid["result"]["error"]["code"], "invalid_argument");
        let bad_request = decode_connect_bad_request(&invalid["result"]["error"]);
        let fields: std::collections::BTreeSet<String> = bad_request
            .field_violations
            .into_iter()
            .map(|v| v.field)
            .collect();
        assert!(fields.contains("account_id"));
        assert!(fields.contains("side"));
        assert!(fields.contains("items[0].sku"));
        assert_eq!(service.unary_calls.load(Ordering::SeqCst), 0);
    }

    // 6. Tier 3: `_invoke` executes the real RPC on valid input.
    let ok = parse_tool_text_json(
        &post_mcp(
            mcp_call(
                6,
                "invariant_tools_invoke",
                json!({
                    "tool_name": "validate_test.v1.ValidationService.SubmitOrder",
                    "arguments": valid_order,
                }),
            ),
            true,
        )
        .await,
    );
    assert_eq!(ok["accountId"], "acct_1");
    assert_eq!(ok["itemCount"], 1);
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 1);

    // 7. Tier 3: `_invoke` supports server-streaming RPCs too.
    let stream_resp = post_mcp(
        mcp_call(
            7,
            "invariant_tools_invoke",
            json!({
                "tool_name": "validate_test.v1.ValidationService.WatchOrders",
                "arguments": {"accountId": "acct_1", "limit": 2},
            }),
        ),
        true,
    )
    .await;
    assert_ne!(stream_resp["result"]["isError"], true, "{stream_resp}");
    assert_eq!(
        stream_resp["result"]["content"].as_array().unwrap().len(),
        2
    );
    assert_eq!(service.stream_calls.load(Ordering::SeqCst), 1);

    // 8. Recursion guard: `_invoke` rejects invoking any discovery meta-tool.
    for meta_name in [
        "invariant_tools_search",
        "invariant_tools_describe",
        "invariant_tools_invoke",
    ] {
        let recursive = post_mcp(
            mcp_call(
                8,
                "invariant_tools_invoke",
                json!({"tool_name": meta_name, "arguments": {}}),
            ),
            true,
        )
        .await;
        assert_eq!(recursive["result"]["isError"], true, "{meta_name}");
        assert_eq!(
            recursive["result"]["error"]["code"], "invalid_argument",
            "{meta_name}"
        );
    }

    // 9. Direct `tools/call` for any registered tool still works in Lazy mode.
    let direct = parse_tool_text_json(
        &post_mcp(
            mcp_call(
                9,
                "validate_test.v1.ValidationService.SubmitOrder",
                valid_order,
            ),
            true,
        )
        .await,
    );
    assert_eq!(direct["accountId"], "acct_1");
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 2);

    task.abort();
}

#[tokio::test]
async fn fde_mcp_hooks_extra_tools_filtering_metadata_and_relaxed_http_flags() {
    use invariant::{McpConfig, McpTool};
    use std::collections::BTreeMap;

    #[derive(Clone)]
    struct CallerContext {
        caller: String,
        role: String,
    }

    let service = AuthValidationService::default();
    let mut extra_search_filters = BTreeMap::new();
    extra_search_filters.insert(
        "tier".to_string(),
        json!({"type": "string", "enum": ["read", "write"]}),
    );
    let mut extra_invoke_properties = BTreeMap::new();
    extra_invoke_properties.insert("dry_run".to_string(), json!({"type": "boolean"}));

    let lazy = LazyMcpConfig {
        meta_tool_prefix: "app_tools".into(),
        allow_short_method_names: true,
        include_output_schema: true,
        enrich_protovalidate: true,
        extra_search_filters,
        extra_invoke_properties,
        ..Default::default()
    };

    let extra_tool = McpTool::new(
        "inspect_overview",
        "Compact workspace summary.",
        json!({"type": "object", "properties": {"limit": {"type": "integer"}}}),
        Arc::new(|args, ctx| {
            Box::pin(async move {
                let caller = ctx
                    .extensions
                    .get::<CallerContext>()
                    .map(|c| c.caller.clone())
                    .unwrap_or_else(|| "anon".into());
                Ok(json!({
                    "caller": caller,
                    "limit": args.get("limit").and_then(Value::as_i64).unwrap_or(10),
                }))
            })
        }),
    );

    let mcp_config = McpConfig {
        discovery_mode: McpDiscoveryMode::Lazy(lazy),
        server_name: Some("example-service".into()),
        server_version: Some("2.0.0".into()),
        instructions: Some("Use app_tools_search before calling tools.".into()),
        supported_protocol_versions: vec!["2025-11-25".into(), "2025-06-18".into()],
        extra_tools: vec![extra_tool],
        tool_filter: Some(Arc::new(|tool, ctx| {
            tool.method_name != "WatchOrders"
                || ctx
                    .extensions
                    .get::<CallerContext>()
                    .is_some_and(|c| c.role == "admin")
        })),
        tool_metadata: Some(Arc::new(|tool| {
            let tier = if tool.method_name == "WatchOrders" {
                "read"
            } else {
                "write"
            };
            BTreeMap::from([("tier".into(), json!(tier))])
        })),
        before_invoke: Some(Arc::new(|req| {
            Box::pin(async move {
                if req.via_lazy_invoke
                    && req.extra_params.get("dry_run").and_then(Value::as_bool) == Some(true)
                {
                    let caller = req
                        .context
                        .extensions
                        .get::<CallerContext>()
                        .map(|c| c.caller.clone())
                        .unwrap_or_default();
                    return Ok(Some(json!({
                        "status": "approval_required",
                        "tool": req.tool.name,
                        "caller": caller,
                    })));
                }
                Ok(None)
            })
        })),
        result_formatter: Some(Arc::new(
            |tool, data, _ctx| json!({"tool": tool.method_name, "data": data}),
        )),
        error_formatter: Some(Arc::new(|status, _ctx| {
            Status::new(status.code(), format!("sanitized:{}", status.message()))
        })),
        require_event_stream_accept: false,
        require_protocol_version_header: false,
        response_headers: vec![
            ("Cache-Control".into(), "no-store".into()),
            ("X-Content-Type-Options".into(), "nosniff".into()),
        ],
    };

    let server = Arc::new(
        Server::from_bytes(VALIDATE_DESCRIPTOR)
            .unwrap()
            .with_mcp_config(mcp_config)
            .unwrap(),
    );
    #[cfg(feature = "protovalidate")]
    server.set_protovalidate(true).unwrap();
    validate_test::register_validation_service_server(&server, service.clone()).unwrap();

    let app = http_router(server).layer(axum::middleware::from_fn(
        |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
            if let Some(caller) = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(|auth| auth.strip_prefix("Bearer ").unwrap_or("anon").to_string())
            {
                let role = if caller == "admin" { "admin" } else { "member" };
                request.extensions_mut().insert(CallerContext {
                    caller: caller.clone(),
                    role: role.to_string(),
                });
                request.extensions_mut().insert(TrustedPrincipal(caller));
            }
            next.run(request).await
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let endpoint = format!("http://{address}/mcp");
    let client = reqwest::Client::new();

    // 1. Relaxed flags still preserve Origin 403 and non-POST 405 Allow: POST.
    let origin_rej = client
        .post(&endpoint)
        .header("origin", "https://evil.example")
        .header("accept", "application/json")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(origin_rej.status(), 403);
    assert_eq!(origin_rej.headers()["cache-control"], "no-store");

    let method_rej = client.get(&endpoint).send().await.unwrap();
    assert_eq!(method_rej.status(), 405);
    assert_eq!(method_rej.headers()["allow"], "POST");

    // 2. Initialize negotiates supported version and returns custom serverInfo + instructions.
    // Notice Accept: application/json (no text/event-stream) and NO mcp-protocol-version header!
    let init_resp = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("authorization", "Bearer alice")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "cli", "version": "1.0"}
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), 200);
    assert_eq!(init_resp.headers()["mcp-protocol-version"], "2025-06-18");
    assert_eq!(init_resp.headers()["cache-control"], "no-store");
    assert_eq!(init_resp.headers()["x-content-type-options"], "nosniff");
    let init_json: Value = init_resp.json().await.unwrap();
    assert_eq!(init_json["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        init_json["result"]["serverInfo"],
        json!({"name": "example-service", "version": "2.0.0"})
    );
    assert_eq!(
        init_json["result"]["instructions"],
        "Use app_tools_search before calling tools."
    );

    // 3. tools/list works WITHOUT mcp-protocol-version header and includes extra_tools + extra schemas.
    let list_resp: Value = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("authorization", "Bearer alice")
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "app_tools_search",
            "app_tools_describe",
            "app_tools_invoke",
            "inspect_overview",
        ]
    );
    assert!(tools[0]["inputSchema"]["properties"]["tier"].is_object());
    assert!(tools[2]["inputSchema"]["properties"]["dry_run"].is_object());

    // 4. Extra MCPTool receives CallerContext from Axum extensions.
    let extra_resp: Value = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("authorization", "Bearer alice")
        .json(&mcp_call(3, "inspect_overview", json!({"limit": 5})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        parse_tool_text_json(&extra_resp),
        json!({"caller": "alice", "limit": 5})
    );

    // 5. tool_filter hides WatchOrders for member, exposes for admin; extra_search_filters filters by tier.
    let member_search = parse_tool_text_json(
        &client
            .post(&endpoint)
            .header("accept", "application/json")
            .header("authorization", "Bearer alice")
            .json(&mcp_call(4, "app_tools_search", json!({"tier": "write"})))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap(),
    );
    assert_eq!(member_search["total_registered"], 1);
    assert_eq!(
        member_search["matches"][0]["name"],
        "validate_test.v1.ValidationService.SubmitOrder"
    );
    assert_eq!(member_search["matches"][0]["tier"], "write");

    let admin_search = parse_tool_text_json(
        &client
            .post(&endpoint)
            .header("accept", "application/json")
            .header("authorization", "Bearer admin")
            .json(&mcp_call(
                5,
                "app_tools_search",
                json!({"query": "", "tier": "read"}),
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap(),
    );
    assert_eq!(admin_search["total_registered"], 2);
    assert_eq!(
        admin_search["matches"][0]["name"],
        "validate_test.v1.ValidationService.WatchOrders"
    );

    // 6. _describe supports short method name, metadata, protovalidate enrichment, and outputSchema.
    let described = parse_tool_text_json(
        &client
            .post(&endpoint)
            .header("accept", "application/json")
            .header("authorization", "Bearer alice")
            .json(&mcp_call(
                6,
                "app_tools_describe",
                json!({"tool_names": ["SubmitOrder", "WatchOrders"]}),
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap(),
    );
    assert_eq!(described["tools"].as_array().unwrap().len(), 1);
    assert_eq!(described["not_found"], json!(["WatchOrders"]));
    let desc0 = &described["tools"][0];
    assert_eq!(desc0["tier"], "write");
    assert!(desc0["outputSchema"]["properties"]["accountId"].is_object());
    assert!(desc0["outputSchema"]["properties"]["itemCount"].is_object());
    #[cfg(feature = "protovalidate")]
    assert_eq!(
        desc0["inputSchema"]["properties"]["accountId"]["minLength"],
        3
    );

    // 7. before_invoke dry_run short-circuits without executing RPC.
    let dry_run = parse_tool_text_json(
        &client
            .post(&endpoint)
            .header("accept", "application/json")
            .header("authorization", "Bearer alice")
            .json(&mcp_call(
                7,
                "app_tools_invoke",
                json!({
                    "tool_name": "SubmitOrder",
                    "arguments": {
                        "accountId": "acct_1",
                        "side": "buy",
                        "priority": 5,
                        "items": [{"sku": "SKU-1", "quantity": 1}],
                        "minPrice": 10,
                        "maxPrice": 20
                    },
                    "dry_run": true
                }),
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap(),
    );
    assert_eq!(
        dry_run,
        json!({
            "status": "approval_required",
            "tool": "validate_test.v1.ValidationService.SubmitOrder",
            "caller": "alice",
        })
    );
    assert_eq!(service.unary_calls.load(Ordering::SeqCst), 0);

    // 8. Normal _invoke with short method name applies result_formatter.
    let real_call = parse_tool_text_json(
        &client
            .post(&endpoint)
            .header("accept", "application/json")
            .header("authorization", "Bearer alice")
            .json(&mcp_call(
                8,
                "app_tools_invoke",
                json!({
                    "tool_name": "SubmitOrder",
                    "arguments": {
                        "accountId": "acct_1",
                        "side": "buy",
                        "priority": 5,
                        "items": [{"sku": "SKU-1", "quantity": 1}],
                        "minPrice": 10,
                        "maxPrice": 20
                    }
                }),
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap(),
    );
    assert_eq!(
        real_call,
        json!({"tool": "SubmitOrder", "data": {"accountId": "acct_1", "itemCount": 1}})
    );

    // 9. error_formatter wraps errors in meta-tools and RPC tools.
    let bad_search: Value = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("authorization", "Bearer alice")
        .json(&mcp_call(9, "app_tools_search", json!({"unknown": 1})))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bad_search["result"]["isError"], true);
    assert!(
        bad_search["result"]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("sanitized:")
    );

    // 10. Modern MCP (2026-07-28) serverInfo uses configured server_name & server_version.
    let modern: Value = client
        .post(&endpoint)
        .header("accept", "application/json")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "server/discover")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        modern["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
        json!({"name": "example-service", "version": "2.0.0"})
    );

    task.abort();
}
