//! OpenAPI 3.1.0 JSON and `llms.txt` Markdown projection integration tests.

#![allow(clippy::all)]
#![allow(dead_code, unused_imports)]

use invariant::{
    BoxResponseStream, Code, LazyMcpConfig, McpDiscoveryMode, OpenApiConfig, Request, Response,
    Server, Status,
    projections::http::{HttpRouterOptions, http_router, http_router_with_options},
};
use prost::Message;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto, SourceCodeInfo, field_descriptor_proto,
    source_code_info::Location,
};
use serde_json::Value;
use std::sync::Arc;

mod validate_test {
    include!(concat!(env!("OUT_DIR"), "/validate_test.v1.rs"));
}

const VALIDATE_DESCRIPTOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/validate.binpb"));

#[derive(Clone, Default)]
struct DummyValidationService;

#[tonic::async_trait]
impl validate_test::validation_service_server::ValidationService for DummyValidationService {
    async fn submit_order(
        &self,
        request: Request<validate_test::SubmitOrderRequest>,
    ) -> Result<Response<validate_test::SubmitOrderResponse>, Status> {
        let inner = request.into_inner();
        Ok(Response::new(validate_test::SubmitOrderResponse {
            account_id: inner.account_id,
            item_count: inner.items.len() as i32,
        }))
    }

    type WatchOrdersStream = BoxResponseStream<validate_test::SubmitOrderResponse>;

    async fn watch_orders(
        &self,
        _request: Request<validate_test::WatchOrdersRequest>,
    ) -> Result<Response<Self::WatchOrdersStream>, Status> {
        Ok(Response::new(Box::pin(futures::stream::empty())))
    }
}

fn sample_docs_config() -> OpenApiConfig {
    OpenApiConfig::new("Acme Control Plane", "2026.12.0")
        .with_description("Canonical ConnectRPC and MCP API for Acme workflows.")
        .with_server_url("https://api.example.com")
        .with_bearer_auth(true)
        .with_api_key_header("Acme-Api-Key")
        .with_workspace_header("Acme-Workspace-Id")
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

fn build_multi_service_descriptor() -> Vec<u8> {
    let make_file =
        |package: &str, service: &str, service_comment: &str, methods: &[(&str, &str)]| {
            let mut messages = Vec::new();
            let mut method_protos = Vec::new();
            let mut locations = vec![Location {
                path: vec![6, 0],
                leading_comments: Some(service_comment.to_string()),
                ..Default::default()
            }];
            for (idx, (method_name, method_comment)) in methods.iter().enumerate() {
                let req = format!("{method_name}Request");
                let resp = format!("{method_name}Response");
                let req_idx = messages.len() as i32;
                messages.push(DescriptorProto {
                    name: Some(req.clone()),
                    field: vec![
                        FieldDescriptorProto {
                            name: Some("entity_id".into()),
                            number: Some(1),
                            label: Some(field_descriptor_proto::Label::Optional as i32),
                            r#type: Some(field_descriptor_proto::Type::String as i32),
                            json_name: Some("entityId".into()),
                            ..Default::default()
                        },
                        FieldDescriptorProto {
                            name: Some("include_deleted".into()),
                            number: Some(2),
                            label: Some(field_descriptor_proto::Label::Optional as i32),
                            r#type: Some(field_descriptor_proto::Type::Bool as i32),
                            proto3_optional: Some(true),
                            oneof_index: Some(0),
                            json_name: Some("includeDeleted".into()),
                            ..Default::default()
                        },
                    ],
                    oneof_decl: vec![prost_types::OneofDescriptorProto {
                        name: Some("_include_deleted".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
                messages.push(DescriptorProto {
                    name: Some(resp.clone()),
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
                    path: vec![4, req_idx, 2, 0],
                    leading_comments: Some(format!("Unique identifier for {method_name}.")),
                    ..Default::default()
                });
                locations.push(Location {
                    path: vec![6, 0, 2, idx as i32],
                    leading_comments: Some((*method_comment).to_string()),
                    ..Default::default()
                });
                method_protos.push(MethodDescriptorProto {
                    name: Some((*method_name).to_string()),
                    input_type: Some(format!(".{package}.{req}")),
                    output_type: Some(format!(".{package}.{resp}")),
                    ..Default::default()
                });
            }
            FileDescriptorProto {
                name: Some(format!("{}/api.proto", package.replace('.', "/"))),
                package: Some(package.to_string()),
                syntax: Some("proto3".into()),
                message_type: messages,
                service: vec![ServiceDescriptorProto {
                    name: Some(service.to_string()),
                    method: method_protos,
                    ..Default::default()
                }],
                source_code_info: Some(SourceCodeInfo {
                    location: locations,
                }),
                ..Default::default()
            }
        };

    FileDescriptorSet {
        file: vec![
            make_file(
                "acme.graph.v1",
                "EntityService",
                "Canonical ontology entity storage and lineage queries.",
                &[
                    (
                        "GetEntity",
                        "Fetch a canonical ontology entity by identifier. Includes current attributes.",
                    ),
                    (
                        "InternalDebugDump",
                        "Internal diagnostic dump that must never leak into public specs.",
                    ),
                ],
            ),
            make_file(
                "acme.vcs.v1",
                "RepoService",
                "Git-backed repository branches and commit operations.",
                &[(
                    "CreateBranch",
                    "Create a new git branch from a target commit SHA.",
                )],
            ),
        ],
    }
    .encode_to_vec()
}

#[test]
fn openapi_spec_is_valid_3_1_deterministic_and_surfaces_comments_and_protovalidate() {
    let server = Arc::new(Server::from_bytes(VALIDATE_DESCRIPTOR).unwrap());
    validate_test::register_validation_service_server(&server, DummyValidationService).unwrap();

    let config = sample_docs_config();
    let spec_a = server.openapi_spec(&config);
    let spec_b = server.openapi_spec(&config);
    assert_eq!(
        serde_json::to_vec(&spec_a).unwrap(),
        serde_json::to_vec(&spec_b).unwrap(),
        "OpenAPI 3.1 output must be byte-deterministic"
    );

    // Top-level OpenAPI 3.1.0 structure.
    assert_eq!(spec_a["openapi"], "3.1.0");
    assert_eq!(
        spec_a["jsonSchemaDialect"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(spec_a["info"]["title"], "Acme Control Plane");
    assert_eq!(spec_a["info"]["version"], "2026.12.0");
    assert_eq!(
        spec_a["info"]["description"],
        "Canonical ConnectRPC and MCP API for Acme workflows."
    );
    assert_eq!(spec_a["servers"][0]["url"], "https://api.example.com");

    // Security schemes & workspace header parameter.
    assert_eq!(
        spec_a["components"]["securitySchemes"]["BearerAuth"]["scheme"],
        "bearer"
    );
    assert_eq!(
        spec_a["components"]["securitySchemes"]["ApiKeyAuth"]["name"],
        "Acme-Api-Key"
    );
    assert_eq!(
        spec_a["components"]["parameters"]["WorkspaceHeader"]["name"],
        "Acme-Workspace-Id"
    );

    // Tags carry service source_code_info comment.
    assert_eq!(
        spec_a["tags"][0]["name"],
        "validate_test.v1.ValidationService"
    );
    assert!(
        spec_a["tags"][0]["description"]
            .as_str()
            .unwrap()
            .contains("buf.validate")
    );

    // Unary RPC path exists; server-streaming WatchOrders is NOT emitted as a unary JSON POST.
    let paths = spec_a["paths"].as_object().unwrap();
    assert!(paths.contains_key("/validate_test.v1.ValidationService/SubmitOrder"));
    assert!(!paths.contains_key("/validate_test.v1.ValidationService/WatchOrders"));

    let op = &paths["/validate_test.v1.ValidationService/SubmitOrder"]["post"];
    assert_eq!(
        op["operationId"],
        "validate_test.v1.ValidationService.SubmitOrder"
    );
    assert_eq!(
        op["summary"],
        "Validate a unary request with standard and CEL constraints."
    );
    assert_eq!(
        op["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/validate_test.v1.SubmitOrderRequest"
    );
    assert_eq!(
        op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/validate_test.v1.SubmitOrderResponse"
    );
    for status in [
        "400", "401", "403", "404", "409", "429", "500", "503", "504",
    ] {
        assert_eq!(
            op["responses"][status]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ConnectError",
            "missing ConnectError response for status {status}"
        );
    }
    assert_eq!(
        op["parameters"][0]["$ref"],
        "#/components/parameters/WorkspaceHeader"
    );

    // Components include ConnectError + request/response schemas with comments & protovalidate.
    let schemas = spec_a["components"]["schemas"].as_object().unwrap();
    assert!(schemas.contains_key("ConnectError"));
    assert!(schemas.contains_key("ConnectErrorDetail"));

    let req_schema = &schemas["validate_test.v1.SubmitOrderRequest"];
    assert!(
        req_schema["properties"]["accountId"]["description"]
            .as_str()
            .unwrap()
            .contains("Account identifier")
    );
    #[cfg(feature = "protovalidate")]
    {
        assert_eq!(req_schema["properties"]["accountId"]["minLength"], 3);
        assert_eq!(req_schema["properties"]["accountId"]["maxLength"], 20);
        assert_eq!(
            req_schema["properties"]["accountId"]["pattern"],
            "^[a-z][a-z0-9_-]*$"
        );
        assert_eq!(
            req_schema["properties"]["side"]["enum"],
            serde_json::json!(["buy", "sell"])
        );
        assert_eq!(req_schema["properties"]["priority"]["minimum"], 1);
        assert_eq!(req_schema["properties"]["priority"]["maximum"], 10);
        assert_eq!(req_schema["properties"]["items"]["maxItems"], 3);
        assert_eq!(req_schema["x-protovalidate-cel"][0]["id"], "min_lte_max");
    }
}

#[test]
fn exclude_filters_hide_internal_methods_and_llms_txt_reflects_lazy_mcp() {
    let server = Arc::new(Server::from_bytes(&build_multi_service_descriptor()).unwrap());
    server.exclude("*.Internal*").unwrap();
    server
        .set_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig {
            pinned_tools: vec![
                "acme.vcs.v1.RepoService.CreateBranch".into(),
                "acme.graph.v1.EntityService.InternalDebugDump".into(),
            ],
            meta_tool_prefix: "acme_tools".into(),
            ..Default::default()
        }))
        .unwrap();
    server
        .connect_http(
            &reqwest::Client::new(),
            reqwest::Url::parse("http://127.0.0.1:9").unwrap(),
        )
        .unwrap();

    let config = sample_docs_config();
    let spec = server.openapi_spec(&config);
    let spec_json = serde_json::to_string(&spec).unwrap();
    assert!(spec_json.contains("/acme.graph.v1.EntityService/GetEntity"));
    assert!(spec_json.contains("/acme.vcs.v1.RepoService/CreateBranch"));
    assert!(
        !spec_json.contains("InternalDebugDump"),
        "excluded internal RPC must never leak into openapi.json"
    );

    let llms_a = server.llms_txt(&config);
    let llms_b = server.llms_txt(&config);
    assert_eq!(llms_a, llms_b, "llms.txt must be deterministic");

    assert!(llms_a.starts_with("# Acme Control Plane\n"));
    assert!(llms_a.contains("Authorization: Bearer <token>"));
    assert!(llms_a.contains("Acme-Api-Key: <api-key>"));
    assert!(llms_a.contains("Acme-Workspace-Id: <workspace-id>"));
    assert!(llms_a.contains("Connect-Protocol-Version: 1"));
    assert!(llms_a.contains("## ConnectRPC Call Pattern"));
    assert!(llms_a.contains("curl -sS -X POST \"https://api.example.com/"));
    assert!(llms_a.contains("-H \"Connect-Protocol-Version: 1\""));
    assert!(llms_a.contains("-H \"Acme-Api-Key: $API_KEY\""));
    assert!(llms_a.contains("-H \"Acme-Workspace-Id: $WORKSPACE_ID\""));
    assert!(llms_a.contains("acme_tools_search"));
    assert!(llms_a.contains("acme_tools_describe"));
    assert!(llms_a.contains("acme_tools_invoke"));
    assert!(llms_a.contains("acme.vcs.v1.RepoService.CreateBranch"));
    assert!(llms_a.contains("POST /acme.graph.v1.EntityService/GetEntity"));
    assert!(llms_a.contains("`entityId*`"));
    assert!(
        !llms_a.contains("InternalDebugDump"),
        "excluded internal RPC must never leak into llms.txt"
    );
}

#[tokio::test]
async fn http_docs_endpoints_are_fail_closed_by_default_and_served_when_enabled() {
    // 1. Default (docs_config = None): fail-closed 404 for both endpoints.
    let closed_server = Arc::new(Server::from_bytes(VALIDATE_DESCRIPTOR).unwrap());
    assert!(closed_server.docs_config().is_none());
    validate_test::register_validation_service_server(&closed_server, DummyValidationService)
        .unwrap();
    let (closed_url, closed_task) = start_http(closed_server.clone()).await;

    // Cannot mutate docs config after freeze.
    assert_eq!(
        closed_server
            .set_docs_config(Some(sample_docs_config()))
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    let client = reqwest::Client::new();
    for path in ["/openapi.json", "/llms.txt"] {
        let resp = client
            .get(format!("{closed_url}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "{path} must be 404 when docs disabled");
    }
    closed_task.abort();

    // 2. Opt-in via `with_docs_config(Some(...))`: serves 200 with canonical headers.
    let docs_server = Arc::new(
        Server::from_bytes(VALIDATE_DESCRIPTOR)
            .unwrap()
            .with_mcp_discovery_mode(McpDiscoveryMode::Lazy(LazyMcpConfig::default()))
            .unwrap()
            .with_docs_config(Some(sample_docs_config()))
            .unwrap(),
    );
    validate_test::register_validation_service_server(&docs_server, DummyValidationService)
        .unwrap();
    let (docs_url, docs_task) = start_http(docs_server).await;

    let openapi_resp = client
        .get(format!("{docs_url}/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(openapi_resp.status(), 200);
    assert_eq!(openapi_resp.headers()["content-type"], "application/json");
    assert_eq!(
        openapi_resp.headers()["cache-control"],
        "public, max-age=60"
    );
    let openapi: Value = openapi_resp.json().await.unwrap();
    assert_eq!(openapi["openapi"], "3.1.0");
    assert_eq!(
        openapi["jsonSchemaDialect"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(
        openapi["paths"]
            .as_object()
            .unwrap()
            .contains_key("/validate_test.v1.ValidationService/SubmitOrder")
    );

    let llms_resp = client
        .get(format!("{docs_url}/llms.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(llms_resp.status(), 200);
    assert_eq!(
        llms_resp.headers()["content-type"],
        "text/markdown; charset=utf-8"
    );
    assert_eq!(llms_resp.headers()["cache-control"], "public, max-age=60");
    let llms_body = llms_resp.text().await.unwrap();
    assert!(llms_body.contains("# Acme Control Plane"));
    assert!(llms_body.contains("invariant_tools_search"));
    assert!(llms_body.contains("POST /validate_test.v1.ValidationService/SubmitOrder"));
    assert!(llms_body.contains("POST /validate_test.v1.ValidationService/WatchOrders"));
    assert!(llms_body.contains("server-streaming"));

    // Works cleanly with `http_router_with_options(enable_mcp: false)` too.
    let no_mcp_server = Arc::new(
        Server::from_bytes(VALIDATE_DESCRIPTOR)
            .unwrap()
            .with_docs_config(Some(sample_docs_config()))
            .unwrap(),
    );
    validate_test::register_validation_service_server(&no_mcp_server, DummyValidationService)
        .unwrap();
    let app = http_router_with_options(
        no_mcp_server,
        HttpRouterOptions {
            enable_mcp: false,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let no_mcp_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    assert_eq!(
        client
            .get(format!("http://{addr}/openapi.json"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("http://{addr}/llms.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .post(format!("http://{addr}/mcp"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    docs_task.abort();
    no_mcp_task.abort();
}
