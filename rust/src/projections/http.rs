//! HTTP / Connect projection.
//!
//! Wire format: Connect protocol — `POST /{package.Service}/{Method}` with
//! `application/json` or `application/proto` for unary and Connect envelopes
//! (`application/connect+json` / `application/connect+proto`) for
//! server-streaming methods.
//!
//! This projection remains intentionally narrow. The official pre-1.0 Rust
//! Connect implementation currently generates Buffa messages and service
//! traits; adopting it would introduce a second application type/handler model
//! beside canonical Prost/Tonic services.

use crate::errors::{error_payload, http_status};
use crate::projections::http_transcoding::{
    HttpTranscoder, MatchedHTTPRoute, TranscodeError, TranscodedResponse,
    decode_transcoded_request, encode_transcoded_response,
};
use crate::projections::mcp::{self, McpProgress, McpResponseOptions};
use crate::projections::mcp_http_modern as modern_mcp;
use crate::server::{ProjectionContext, ProjectionGuard, Server, Tool};
use axum::{
    Router,
    body::Bytes,
    extract::{Request, State},
    http::{Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use base64::Engine;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use prost::Message;
use prost_reflect::DynamicMessage;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tonic::metadata::{KeyAndValueRef, MetadataMap};
use tonic::{Code, Request as GrpcRequest, Response as GrpcResponse, Status};
use tonic_types::{ErrorDetails, StatusExt};

pub const CONTENT_TYPE_JSON: &str = "application/json";
pub const CONTENT_TYPE_PROTO: &str = "application/proto";
pub const CONNECT_STREAM_JSON: &str = "application/connect+json";
pub const CONNECT_STREAM_PROTO: &str = "application/connect+proto";
pub const CONNECT_END_STREAM_FLAG: u8 = 0x02;
pub const CONNECT_TIMEOUT_HEADER: &str = "connect-timeout-ms";
const CONNECT_CONTROL_MAX: usize = 1024 * 1024;
const RESOURCE_EXHAUSTED_END_STREAM: &[u8] = br#"{"error":{"code":"resource_exhausted"}}"#;

/// Application-provided hook invoked before serializing an HTTP/Connect error.
pub type HttpErrorSanitizer = Arc<dyn Fn(&Status) -> Status + Send + Sync>;

/// Options controlling the HTTP/Connect router mounted by
/// [`http_router_with_options`].
#[derive(Clone)]
pub struct HttpRouterOptions {
    /// Mount the MCP Streamable HTTP endpoint at `/mcp`. Defaults to `true`.
    pub enable_mcp: bool,
    /// Mount built-in `/`, `/__invariant/tools`, `/__invariant/descriptor.binpb`,
    /// `/healthz`, and `/readyz` routes. Defaults to `true`.
    pub enable_default_health_routes: bool,
    /// Mount native `google.api.http` REST transcoding routes from descriptors.
    /// Defaults to `true`.
    pub http_transcoding: bool,
    /// Emit and accept proto snake_case field names on transcoded REST JSON
    /// payloads instead of lowerCamelCase ProtoJSON names. Defaults to `false`.
    pub preserve_proto_field_names: bool,
    /// Silently ignore unknown query parameters on transcoded REST calls instead
    /// of returning `400 invalid_argument`. Defaults to `false`.
    pub ignore_unknown_query_params: bool,
    /// Lowercase header names to emit without the `"trailer-"` prefix on unary
    /// Connect HTTP error responses when present in `tonic::Status::metadata()`.
    pub unprefixed_error_headers: Vec<String>,
    /// Optional hook to sanitize `tonic::Status` before HTTP/Connect error
    /// serialization.
    pub error_sanitizer: Option<HttpErrorSanitizer>,
}

impl Default for HttpRouterOptions {
    fn default() -> Self {
        Self {
            enable_mcp: true,
            enable_default_health_routes: true,
            http_transcoding: true,
            preserve_proto_field_names: false,
            ignore_unknown_query_params: false,
            unprefixed_error_headers: Vec::new(),
            error_sanitizer: None,
        }
    }
}

impl std::fmt::Debug for HttpRouterOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRouterOptions")
            .field("enable_mcp", &self.enable_mcp)
            .field(
                "enable_default_health_routes",
                &self.enable_default_health_routes,
            )
            .field("http_transcoding", &self.http_transcoding)
            .field(
                "preserve_proto_field_names",
                &self.preserve_proto_field_names,
            )
            .field(
                "ignore_unknown_query_params",
                &self.ignore_unknown_query_params,
            )
            .field("unprefixed_error_headers", &self.unprefixed_error_headers)
            .field("has_error_sanitizer", &self.error_sanitizer.is_some())
            .finish()
    }
}

#[derive(Clone)]
struct HttpRouterState {
    server: Arc<Server>,
    unprefixed_error_headers: Arc<BTreeSet<String>>,
    error_sanitizer: Option<HttpErrorSanitizer>,
    transcoder: Option<Arc<HttpTranscoder>>,
    preserve_proto_field_names: bool,
    ignore_unknown_query_params: bool,
    openapi_json: Option<Bytes>,
    llms_txt: Option<Bytes>,
}

/// Build the axum `Router` mounting all Connect tool endpoints + catalog +
/// health + MCP HTTP transport. Mount under any prefix via `Router::nest`.
pub fn http_router(server: Arc<Server>) -> Router {
    http_router_with_options(server, HttpRouterOptions::default())
}

/// Build the axum `Router` with explicit [`HttpRouterOptions`]. Mount under
/// any prefix via `Router::nest`.
pub fn http_router_with_options(server: Arc<Server>, options: HttpRouterOptions) -> Router {
    server.freeze();
    let mut router = Router::new();
    if options.enable_default_health_routes {
        router = router
            .route("/", get(catalog_handler))
            .route("/__invariant/tools", get(catalog_handler))
            .route("/__invariant/descriptor.binpb", get(descriptor_handler))
            .route("/healthz", get(health_handler))
            .route("/readyz", get(health_handler));
    }

    let (openapi_json, llms_txt) = if let Some(docs_config) = server.docs_config() {
        router = router
            .route("/openapi.json", get(openapi_handler))
            .route("/llms.txt", get(llms_txt_handler));
        let spec_bytes = serde_json::to_vec(&server.openapi_spec(&docs_config)).unwrap_or_default();
        let llms_bytes = server.llms_txt(&docs_config).into_bytes();
        (Some(Bytes::from(spec_bytes)), Some(Bytes::from(llms_bytes)))
    } else {
        (None, None)
    };

    if options.enable_mcp {
        router = router.route("/mcp", any(mcp_http_handler));
    }

    for tool in server.tools_snapshot() {
        let path = format!("/{}/{}", tool.service_full_name, tool.method_name);
        router = router.route(&path, post(tool_handler));
    }

    let transcoder = if options.http_transcoding {
        HttpTranscoder::from_server(&server).ok().map(Arc::new)
    } else {
        None
    };

    let state = HttpRouterState {
        server,
        unprefixed_error_headers: Arc::new(
            options
                .unprefixed_error_headers
                .into_iter()
                .map(|header| header.to_ascii_lowercase())
                .collect(),
        ),
        error_sanitizer: options.error_sanitizer,
        transcoder,
        preserve_proto_field_names: options.preserve_proto_field_names,
        ignore_unknown_query_params: options.ignore_unknown_query_params,
        openapi_json,
        llms_txt,
    };

    router.fallback(fallback_handler).with_state(state)
}

/// Bind a `TcpListener` and serve forever. Honours ctx via tokio cancellation —
/// callers wanting graceful shutdown should spawn this on a task and abort it.
pub async fn serve_http(server: Arc<Server>, port: u16) -> std::io::Result<()> {
    let app = http_router(server);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    axum::serve(listener, app).await
}

// ---------- handlers ----------

async fn catalog_handler(State(state): State<HttpRouterState>) -> impl IntoResponse {
    let catalog = state.server.tool_catalog();
    json_response(StatusCode::OK, &json!({"tools": catalog}))
}

async fn descriptor_handler(State(state): State<HttpRouterState>) -> impl IntoResponse {
    let bytes = state.server.parsed().raw_fds.clone();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_PROTO),
        )],
        bytes,
    )
        .into_response()
}

async fn health_handler() -> impl IntoResponse {
    json_response(StatusCode::OK, &json!({"status": "ok"}))
}

async fn openapi_handler(State(state): State<HttpRouterState>) -> Response {
    let Some(bytes) = state.openapi_json else {
        return not_found_response(&state).into_response();
    };
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(CONTENT_TYPE_JSON),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn llms_txt_handler(State(state): State<HttpRouterState>) -> Response {
    let Some(bytes) = state.llms_txt else {
        return not_found_response(&state).into_response();
    };
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            ),
        ],
        bytes,
    )
        .into_response()
}

fn not_found_response(state: &HttpRouterState) -> Response {
    error_response_with_options(
        &Status::not_found("not found"),
        state.server.max_unary_response_bytes(),
        Some(&state.unprefixed_error_headers),
        state.error_sanitizer.as_ref(),
    )
}

async fn fallback_handler(State(state): State<HttpRouterState>, req: Request) -> Response {
    if let Some(transcoder) = &state.transcoder {
        let method = req.method().as_str();
        let path = req.uri().path();
        let (matched, allowed) = transcoder.match_route(method, path, true);
        if let Some(matched) = matched {
            return transcoded_rest_handler(state, matched, req).await;
        }
        if !allowed.is_empty() {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, allowed.join(", "))],
            )
                .into_response();
        }
    }
    not_found_response(&state)
}

async fn transcoded_rest_handler(
    state: HttpRouterState,
    matched: MatchedHTTPRoute,
    req: Request,
) -> Response {
    let server = state.server.clone();
    let rule = matched.rule;
    let tool = matched.tool;
    let path_params = matched.path_params;
    let headers = req.headers().clone();
    let limits = server.http_limits(&tool);
    let query_string = req.uri().query().unwrap_or_default().to_string();

    let content_encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !content_encoding.is_empty() && content_encoding != "identity" {
        return error_response_with_options(
            &Status::unimplemented(format!(
                "Content-Encoding {content_encoding:?} is not supported"
            )),
            limits.unary_response,
            Some(&state.unprefixed_error_headers),
            state.error_sanitizer.as_ref(),
        );
    }

    let timeout = match parse_connect_timeout(&headers) {
        Ok(timeout) => timeout,
        Err(status) => {
            return error_response_with_options(
                &status,
                limits.unary_response,
                Some(&state.unprefixed_error_headers),
                state.error_sanitizer.as_ref(),
            );
        }
    };
    let projection = ProjectionContext::new(timeout);
    let guard = ProjectionGuard::new(projection.clone());
    let mut req = req;
    let extensions = std::mem::take(req.extensions_mut());

    let max_req = if tool.server_streaming {
        limits.stream_request
    } else {
        limits.unary_request
    };
    let body = if rule.body.is_empty() {
        Bytes::new()
    } else {
        match until_projection_deadline(&projection, read_limited_body(req, max_req)).await {
            Ok(b) => b,
            Err(s) => {
                return error_response_with_options(
                    &s,
                    limits.unary_response,
                    Some(&state.unprefixed_error_headers),
                    state.error_sanitizer.as_ref(),
                );
            }
        }
    };

    let ct = content_type(&headers);
    let dyn_req = match decode_transcoded_request(
        &rule,
        &tool,
        &path_params,
        &query_string,
        &body,
        ct.as_deref(),
        state.ignore_unknown_query_params,
    ) {
        Ok(req_msg) => req_msg,
        Err(TranscodeError::UnsupportedMediaType(msg)) => {
            return unsupported_media_type_response(
                &msg,
                limits.unary_response,
                state.error_sanitizer.as_ref(),
            );
        }
        Err(TranscodeError::Status(status)) => {
            return error_response_with_options(
                &status,
                limits.unary_response,
                Some(&state.unprefixed_error_headers),
                state.error_sanitizer.as_ref(),
            );
        }
    };

    let request = projection_request(&server, &headers, extensions, projection.clone(), dyn_req);

    if tool.server_streaming {
        let use_sse = accepts_media_type(&headers, "text/event-stream");
        let resp_ct = if use_sse {
            "text/event-stream"
        } else {
            "application/x-ndjson"
        };
        let response =
            match until_projection_deadline(&projection, server.invoke_stream(&tool.name, request))
                .await
            {
                Ok(response) => response,
                Err(status) => {
                    return error_response_with_options(
                        &status,
                        limits.unary_response,
                        Some(&state.unprefixed_error_headers),
                        state.error_sanitizer.as_ref(),
                    );
                }
            };
        let (metadata, stream, _) = response.into_parts();
        let body_stream = build_rest_stream(
            stream,
            rule,
            use_sse,
            state.preserve_proto_field_names,
            projection,
            limits.stream_response,
            state.error_sanitizer.clone(),
            guard,
        );
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, resp_ct);
        if use_sse {
            builder = builder
                .header(header::CACHE_CONTROL, "no-store")
                .header("x-accel-buffering", "no");
        }
        let mut response = builder
            .body(axum::body::Body::from_stream(body_stream))
            .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "").into_response());
        append_response_metadata(response.headers_mut(), &metadata, false, None);
        return response;
    }

    let _guard = guard;
    let resp = until_projection_deadline(&projection, server.invoke(&tool.name, request)).await;
    match resp {
        Ok(response) => {
            let (metadata, msg, _) = response.into_parts();
            match encode_transcoded_response(&rule, &msg, state.preserve_proto_field_names) {
                Ok(TranscodedResponse::HttpBody { content_type, data }) => {
                    if limits.unary_response > 0 && data.len() > limits.unary_response {
                        return error_response_with_options(
                            &Status::resource_exhausted(format!(
                                "unary response exceeds {} byte limit",
                                limits.unary_response
                            )),
                            limits.unary_response,
                            Some(&state.unprefixed_error_headers),
                            state.error_sanitizer.as_ref(),
                        );
                    }
                    let mut response = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, content_type)
                        .body(axum::body::Body::from(data))
                        .unwrap_or_else(|_| {
                            (StatusCode::INTERNAL_SERVER_ERROR, "").into_response()
                        });
                    append_response_metadata(response.headers_mut(), &metadata, false, None);
                    response
                }
                Ok(TranscodedResponse::Json(bytes)) => {
                    if limits.unary_response > 0 && bytes.len() > limits.unary_response {
                        return error_response_with_options(
                            &Status::resource_exhausted(format!(
                                "unary response exceeds {} byte limit",
                                limits.unary_response
                            )),
                            limits.unary_response,
                            Some(&state.unprefixed_error_headers),
                            state.error_sanitizer.as_ref(),
                        );
                    }
                    let mut response = (
                        StatusCode::OK,
                        [(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static(CONTENT_TYPE_JSON),
                        )],
                        bytes,
                    )
                        .into_response();
                    append_response_metadata(response.headers_mut(), &metadata, false, None);
                    response
                }
                Err(status) => error_response_with_options(
                    &status,
                    limits.unary_response,
                    Some(&state.unprefixed_error_headers),
                    state.error_sanitizer.as_ref(),
                ),
            }
        }
        Err(status) => error_response_with_options(
            &status,
            limits.unary_response,
            Some(&state.unprefixed_error_headers),
            state.error_sanitizer.as_ref(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_rest_stream(
    mut messages: futures::stream::BoxStream<'static, Result<DynamicMessage, Status>>,
    rule: crate::projections::http_transcoding::HttpTranscodingRule,
    use_sse: bool,
    preserve_proto_field_names: bool,
    projection: ProjectionContext,
    max_response_bytes: usize,
    error_sanitizer: Option<HttpErrorSanitizer>,
    _guard: ProjectionGuard,
) -> futures::stream::BoxStream<'static, Result<Bytes, std::io::Error>> {
    use futures::StreamExt;
    Box::pin(async_stream::stream! {
        loop {
            let item = match until_projection_deadline(
                &projection,
                async { Ok(messages.next().await) },
            )
            .await
            {
                Ok(item) => item,
                Err(err) => {
                    yield Ok(rest_stream_error_chunk(&err, use_sse, error_sanitizer.as_ref()));
                    break;
                }
            };
            match item {
                None => break,
                Some(Ok(msg)) => {
                    let bytes = match encode_transcoded_response(&rule, &msg, preserve_proto_field_names) {
                        Ok(TranscodedResponse::Json(bytes)) => bytes,
                        Ok(TranscodedResponse::HttpBody { data, .. }) => data,
                        Err(err) => {
                            yield Ok(rest_stream_error_chunk(&err, use_sse, error_sanitizer.as_ref()));
                            break;
                        }
                    };
                    if max_response_bytes > 0 && bytes.len() > max_response_bytes {
                        let err = Status::resource_exhausted(format!(
                            "encoded stream response message exceeds {max_response_bytes} byte limit"
                        ));
                        yield Ok(rest_stream_error_chunk(&err, use_sse, error_sanitizer.as_ref()));
                        break;
                    }
                    let mut out = Vec::with_capacity(bytes.len() + 24);
                    if use_sse {
                        out.extend_from_slice(b"event: message\ndata: ");
                        out.extend_from_slice(&bytes);
                        out.extend_from_slice(b"\n\n");
                    } else {
                        out.extend_from_slice(&bytes);
                        out.push(b'\n');
                    }
                    yield Ok(Bytes::from(out));
                }
                Some(Err(err)) => {
                    yield Ok(rest_stream_error_chunk(&err, use_sse, error_sanitizer.as_ref()));
                    break;
                }
            }
        }
    })
}

fn rest_stream_error_chunk(
    status: &Status,
    use_sse: bool,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Bytes {
    let sanitized = sanitize_status(sanitizer, status);
    let payload = serde_json::to_vec(&json!({"error": error_payload(sanitized.as_ref())}))
        .unwrap_or_default();
    let mut out = Vec::with_capacity(payload.len() + 20);
    if use_sse {
        out.extend_from_slice(b"event: error\ndata: ");
        out.extend_from_slice(&payload);
        out.extend_from_slice(b"\n\n");
    } else {
        out.extend_from_slice(&payload);
        out.push(b'\n');
    }
    Bytes::from(out)
}

async fn mcp_http_handler(State(state): State<HttpRouterState>, mut req: Request) -> Response {
    let server = state.server;
    let mcp_cfg = server.mcp_config();
    let mcp_headers = build_mcp_response_headers(&mcp_cfg.response_headers);
    let sanitizer = state.error_sanitizer.as_ref();

    if req.headers().contains_key(header::ORIGIN) {
        return attach_mcp_headers((StatusCode::FORBIDDEN, "").into_response(), &mcp_headers);
    }
    if req.method() != Method::POST {
        return attach_mcp_headers(
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response(),
            &mcp_headers,
        );
    }
    let accept_ok = if mcp_cfg.require_event_stream_accept {
        accepts_media_type(req.headers(), CONTENT_TYPE_JSON)
            && accepts_media_type(req.headers(), "text/event-stream")
    } else {
        accepts_mcp_json(req.headers())
    };
    if !accept_ok {
        return attach_mcp_headers(
            (StatusCode::NOT_ACCEPTABLE, "").into_response(),
            &mcp_headers,
        );
    }
    let mut content_types = req.headers().get_all(header::CONTENT_TYPE).iter();
    if !matches_ct(
        content_types.next().and_then(|value| value.to_str().ok()),
        CONTENT_TYPE_JSON,
    ) || content_types.next().is_some()
    {
        return attach_mcp_headers(
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "").into_response(),
            &mcp_headers,
        );
    }
    let max_response_bytes = server.max_unary_response_bytes();
    let headers = req.headers().clone();
    let timeout = match parse_connect_timeout(&headers) {
        Ok(timeout) => timeout,
        Err(status) => {
            return attach_mcp_headers(
                error_response_with_options(&status, max_response_bytes, None, sanitizer),
                &mcp_headers,
            );
        }
    };
    let projection = ProjectionContext::new(timeout);
    let guard = ProjectionGuard::new(projection.clone());
    let extensions = std::mem::take(req.extensions_mut());
    let body = match until_projection_deadline(
        &projection,
        read_limited_body(req, server.max_unary_request_bytes()),
    )
    .await
    {
        Ok(b) => b,
        Err(s) => {
            return attach_mcp_headers(
                error_response_with_options(&s, max_response_bytes, None, sanitizer),
                &mcp_headers,
            );
        }
    };
    let default_version = mcp_cfg
        .supported_protocol_versions
        .first()
        .cloned()
        .unwrap_or_else(|| mcp::MCP_PROTOCOL_VERSION.to_string());
    let msg: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32700, "message": "Parse error"},
            });
            if let Some(status) = projection_deadline_error(&projection) {
                return attach_mcp_headers(
                    error_response_with_options(&status, max_response_bytes, None, sanitizer),
                    &mcp_headers,
                );
            }
            return attach_mcp_headers(
                mcp_json_response(
                    StatusCode::OK,
                    &resp,
                    max_response_bytes,
                    &default_version,
                    sanitizer,
                ),
                &mcp_headers,
            );
        }
    };
    if let Some(response) = crate::projections::mcp::invalid_request_response(&msg) {
        if let Some(status) = projection_deadline_error(&projection) {
            return attach_mcp_headers(
                error_response_with_options(&status, max_response_bytes, None, sanitizer),
                &mcp_headers,
            );
        }
        return attach_mcp_headers(
            mcp_json_response(
                StatusCode::OK,
                &response,
                max_response_bytes,
                &default_version,
                sanitizer,
            ),
            &mcp_headers,
        );
    }
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (wire_version, result_fields) = if modern_mcp::is_request(&headers, &msg) {
        if let Some(status) = projection_deadline_error(&projection) {
            return attach_mcp_headers(
                error_response_with_options(&status, max_response_bytes, None, sanitizer),
                &mcp_headers,
            );
        }
        let fields = Some(modern_mcp::result_fields(&server, method));
        if let Some((status, reply)) = modern_mcp::immediate_reply(&headers, &msg) {
            let reply = modern_mcp::decorate(reply, fields);
            return attach_mcp_headers(
                mcp_json_response(
                    status,
                    &reply,
                    max_response_bytes,
                    modern_mcp::VERSION,
                    sanitizer,
                ),
                &mcp_headers,
            );
        }
        (modern_mcp::VERSION.to_string(), fields)
    } else {
        let mut versions = headers.get_all("mcp-protocol-version").iter();
        let allow_missing = !mcp_cfg.require_protocol_version_header || method == "initialize";
        let (version_valid, selected_version) = match versions.next() {
            None => (allow_missing, default_version.clone()),
            Some(version) => {
                let valid =
                    version.to_str().ok().is_some_and(|v| {
                        mcp_cfg.supported_protocol_versions.iter().any(|s| s == v)
                    }) && versions.next().is_none();
                let chosen = version
                    .to_str()
                    .ok()
                    .map(str::to_string)
                    .unwrap_or_else(|| default_version.clone());
                (valid, chosen)
            }
        };
        if !version_valid {
            if let Some(status) = projection_deadline_error(&projection) {
                return attach_mcp_headers(
                    error_response_with_options(&status, max_response_bytes, None, sanitizer),
                    &mcp_headers,
                );
            }
            return attach_mcp_headers((StatusCode::BAD_REQUEST, "").into_response(), &mcp_headers);
        }
        if mcp::is_client_response(&msg) {
            if let Some(status) = projection_deadline_error(&projection) {
                return attach_mcp_headers(
                    error_response_with_options(&status, max_response_bytes, None, sanitizer),
                    &mcp_headers,
                );
            }
            return attach_mcp_headers(
                mcp_empty_response(StatusCode::ACCEPTED, &selected_version),
                &mcp_headers,
            );
        }
        (selected_version, None)
    };

    // Account for the modern result fields while collecting tool chunks.
    let overhead = result_fields.as_ref().map_or(0, |fields| {
        serde_json::to_vec(fields)
            .expect("serialize MCP result fields")
            .len()
    });
    let metadata = server.incoming_http_metadata(&headers);
    let mut response_options = McpResponseOptions {
        max_response_bytes: Some(max_response_bytes.saturating_sub(overhead)),
        progress: None,
    };
    let progress = McpSse::for_call(&msg, max_response_bytes, wire_version.clone()).map(|events| {
        let (sender, receiver) = mpsc::channel(1);
        response_options.progress = Some(McpProgress::new(sender));
        (events, receiver)
    });
    let dispatch = async move {
        until_projection_deadline(
            &projection,
            mcp::mcp_dispatch_with_context(
                &server,
                &msg,
                metadata,
                extensions,
                Some(projection.clone()),
                response_options,
            ),
        )
        .await
    };
    let result = if let Some((events, mut receiver)) = progress {
        let mut dispatch = Box::pin(dispatch);
        tokio::select! {
            biased;
            Some(first) = receiver.recv() => {
                return attach_mcp_headers(
                    events.response(first, receiver, dispatch, guard, result_fields),
                    &mcp_headers,
                );
            }
            result = &mut dispatch => {
                // One poll can emit progress and finish an immediately ready tool.
                if let Ok(first) = receiver.try_recv() {
                    return attach_mcp_headers(
                        events.response(first, receiver, std::future::ready(result), guard, result_fields),
                        &mcp_headers,
                    );
                }
                result
            }
        }
    } else {
        dispatch.await
    };
    let resp = match result {
        Ok(Some(resp)) => {
            let negotiated_version = resp
                .pointer("/result/protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| wire_version.clone());
            let resp = modern_mcp::decorate(resp, result_fields);
            mcp_json_response(
                StatusCode::OK,
                &resp,
                max_response_bytes,
                &negotiated_version,
                sanitizer,
            )
        }
        Ok(None) => mcp_empty_response(StatusCode::ACCEPTED, &wire_version),
        Err(status) => error_response_with_options(&status, max_response_bytes, None, sanitizer),
    };
    attach_mcp_headers(resp, &mcp_headers)
}

struct McpSse {
    id: Value,
    token: Value,
    max_bytes: usize,
    fallback: Vec<u8>,
    version: String,
}

impl McpSse {
    fn for_call(message: &Value, max_bytes: usize, version: String) -> Option<Self> {
        let (id, token) = mcp::http_progress_request(message)?;
        let fallback = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32603, "message": "MCP response failed"},
        }))
        .ok()?;
        let events = Self {
            id,
            token,
            max_bytes,
            fallback,
            version,
        };
        (events.fallback.len() <= max_bytes && events.progress_event(1).is_some()).then_some(events)
    }

    fn progress_event(&self, count: usize) -> Option<Bytes> {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {"progressToken": self.token, "progress": count},
        }))
        .ok()?;
        (payload.len() <= self.max_bytes).then(|| sse_frame(&payload))
    }

    fn response(
        self,
        first: usize,
        mut progress: mpsc::Receiver<usize>,
        dispatch: impl Future<Output = Result<Option<Value>, Status>> + Send + 'static,
        guard: ProjectionGuard,
        result_fields: Option<Map<String, Value>>,
    ) -> Response {
        let version = self.version.clone();
        let body = async_stream::stream! {
            let _guard = guard;
            tokio::pin!(dispatch);
            if let Some(event) = self.progress_event(first) {
                yield Ok::<_, Infallible>(event);
            }
            let result = loop {
                tokio::select! {
                    biased;
                    Some(count) = progress.recv() => {
                        if let Some(event) = self.progress_event(count) {
                            yield Ok(event);
                        }
                    }
                    result = &mut dispatch => break result,
                }
            };
            if let Ok(count) = progress.try_recv()
                && let Some(event) = self.progress_event(count)
            {
                yield Ok(event);
            }
            let response = result.unwrap_or_else(|error| Some(mcp::error_result(self.id, &error)));
            let payload = response
                .map(|response| modern_mcp::decorate(response, result_fields))
                .and_then(|value| serde_json::to_vec(&value).ok())
                .filter(|payload| payload.len() <= self.max_bytes)
                .unwrap_or(self.fallback);
            yield Ok(sse_frame(&payload));
        };
        let version_header = HeaderValue::from_str(&version)
            .unwrap_or_else(|_| HeaderValue::from_static(mcp::MCP_PROTOCOL_VERSION));
        (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    HeaderName::from_static("x-accel-buffering"),
                    HeaderValue::from_static("no"),
                ),
                (
                    HeaderName::from_static("mcp-protocol-version"),
                    version_header,
                ),
            ],
            axum::body::Body::from_stream(body),
        )
            .into_response()
    }
}

fn sse_frame(payload: &[u8]) -> Bytes {
    let mut bytes = Vec::with_capacity(payload.len() + 23);
    bytes.extend_from_slice(b"event: message\ndata: ");
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(b"\n\n");
    Bytes::from(bytes)
}

fn accepts_media_type(headers: &HeaderMap, expected: &str) -> bool {
    headers.get_all(header::ACCEPT).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|candidate| {
                let mut parts = candidate.split(';');
                if !parts
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case(expected)
                {
                    return false;
                }
                parts.all(|parameter| {
                    let Some((name, value)) = parameter.trim().split_once('=') else {
                        return true;
                    };
                    !name.trim().eq_ignore_ascii_case("q")
                        || value
                            .trim()
                            .parse::<f32>()
                            .is_ok_and(|quality| quality > 0.0 && quality <= 1.0)
                })
            })
        })
    })
}

fn accepts_mcp_json(headers: &HeaderMap) -> bool {
    let values: Vec<&str> = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    if values.is_empty() || values.iter().all(|v| v.trim().is_empty()) {
        return true;
    }
    accepts_media_type(headers, CONTENT_TYPE_JSON)
        || accepts_media_type(headers, "application/*")
        || accepts_media_type(headers, "*/*")
}

fn build_mcp_response_headers(pairs: &[(String, String)]) -> Vec<(HeaderName, HeaderValue)> {
    pairs
        .iter()
        .filter_map(|(k, v)| {
            let name = HeaderName::from_bytes(k.as_bytes()).ok()?;
            let value = HeaderValue::from_str(v).ok()?;
            Some((name, value))
        })
        .collect()
}

fn attach_mcp_headers(mut resp: Response, extra: &[(HeaderName, HeaderValue)]) -> Response {
    if extra.is_empty() {
        return resp;
    }
    let headers = resp.headers_mut();
    for (name, value) in extra {
        if !headers.contains_key(name) {
            headers.insert(name.clone(), value.clone());
        }
    }
    resp
}

fn mcp_json_response(
    status: StatusCode,
    value: &serde_json::Value,
    max_response_bytes: usize,
    version: &str,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_default();
    if max_response_bytes > 0 && body.len() > max_response_bytes {
        return error_response_with_options(
            &Status::resource_exhausted("encoded MCP response exceeds configured byte limit"),
            max_response_bytes,
            None,
            sanitizer,
        );
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, CONTENT_TYPE_JSON)
        .header("mcp-protocol-version", version)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "").into_response())
}

fn mcp_empty_response(status: StatusCode, version: &str) -> Response {
    Response::builder()
        .status(status)
        .header("mcp-protocol-version", version)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "").into_response())
}

async fn tool_handler(State(state): State<HttpRouterState>, req: Request) -> Response {
    let server = state.server;
    let sanitizer = state.error_sanitizer.as_ref();
    if req.method() != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, "").into_response();
    }
    let path = req.uri().path().to_string();
    let tool = match find_tool_by_path(&server, &path) {
        Some(t) => t,
        None => {
            return error_response_with_options(
                &Status::not_found(format!("unknown tool path {path:?}")),
                server.max_unary_response_bytes(),
                Some(&state.unprefixed_error_headers),
                sanitizer,
            );
        }
    };

    if tool.server_streaming {
        return stream_tool_handler(server, tool, req, state.error_sanitizer).await;
    }

    let headers = req.headers().clone();
    let limits = server.http_limits(&tool);
    let content_type = content_type(&headers);
    let json_request = matches_ct(content_type.as_deref(), CONTENT_TYPE_JSON);
    let proto_request = is_proto(content_type.as_deref());
    if !json_request && !proto_request {
        return unsupported_media_type_response(
            &format!(
                "unary tools require Content-Type: {CONTENT_TYPE_JSON} or {CONTENT_TYPE_PROTO}"
            ),
            limits.unary_response,
            sanitizer,
        );
    }
    let content_encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !content_encoding.is_empty() && content_encoding != "identity" {
        return error_response_with_options(
            &Status::unimplemented(format!(
                "Content-Encoding {content_encoding:?} is not supported"
            )),
            limits.unary_response,
            Some(&state.unprefixed_error_headers),
            sanitizer,
        );
    }
    let timeout = match parse_connect_timeout(&headers) {
        Ok(timeout) => timeout,
        Err(status) => {
            return error_response_with_options(
                &status,
                limits.unary_response,
                Some(&state.unprefixed_error_headers),
                sanitizer,
            );
        }
    };
    let projection = ProjectionContext::new(timeout);
    let _guard = ProjectionGuard::new(projection.clone());
    let mut req = req;
    let extensions = std::mem::take(req.extensions_mut());

    let body =
        match until_projection_deadline(&projection, read_limited_body(req, limits.unary_request))
            .await
        {
            Ok(b) => b,
            Err(s) => {
                return error_response_with_options(
                    &s,
                    limits.unary_response,
                    Some(&state.unprefixed_error_headers),
                    sanitizer,
                );
            }
        };

    let dyn_req = match decode_request(&tool, proto_request, &body) {
        Ok(d) => d,
        Err(s) => {
            return error_response_with_options(
                &s,
                limits.unary_response,
                Some(&state.unprefixed_error_headers),
                sanitizer,
            );
        }
    };

    let request = projection_request(&server, &headers, extensions, projection.clone(), dyn_req);
    let resp = until_projection_deadline(&projection, server.invoke(&tool.name, request)).await;

    match resp {
        Ok(response) => encode_response(response, proto_request, limits.unary_response, sanitizer),
        Err(s) => error_response_with_options(
            &s,
            limits.unary_response,
            Some(&state.unprefixed_error_headers),
            sanitizer,
        ),
    }
}

/// Connect server-streaming wire path.
///
/// Request body is a single envelope wrapping the request (JSON or binary
/// proto). Response body is zero or more message envelopes, then one
/// end-stream envelope (flags=0x02) carrying `{}` on success or
/// `{"error": {...}}` on failure. End-stream payload is always JSON
/// regardless of message content-type — per Connect spec.
async fn stream_tool_handler(
    server: Arc<Server>,
    tool: Arc<crate::server::Tool>,
    req: Request,
    error_sanitizer: Option<HttpErrorSanitizer>,
) -> Response {
    let sanitizer = error_sanitizer.as_ref();
    let headers = req.headers().clone();
    let limits = server.http_limits(&tool);
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let binary = matches_ct(ct, CONNECT_STREAM_PROTO);
    if !binary && !matches_ct(ct, CONNECT_STREAM_JSON) {
        return unsupported_media_type_response(
            &format!(
                "streaming tools require Content-Type: {CONNECT_STREAM_JSON} or {CONNECT_STREAM_PROTO}"
            ),
            limits.stream_response,
            sanitizer,
        );
    }
    let resp_ct = if binary {
        CONNECT_STREAM_PROTO
    } else {
        CONNECT_STREAM_JSON
    };
    let timeout = match parse_connect_timeout(&headers) {
        Ok(timeout) => timeout,
        Err(status) => {
            return connect_stream_error_response(resp_ct, &status, sanitizer);
        }
    };
    let projection = ProjectionContext::new(timeout);
    let guard = ProjectionGuard::new(projection.clone());
    let mut req = req;
    let extensions = std::mem::take(req.extensions_mut());

    let body = match until_projection_deadline(
        &projection,
        read_limited_body(req, limits.stream_request.saturating_add(5)),
    )
    .await
    {
        Ok(b) => b,
        Err(s) => {
            return connect_stream_error_response(resp_ct, &s, sanitizer);
        }
    };

    // Single envelope on the request side.
    let req_bytes = match unpack_envelope(&body, limits.stream_request) {
        Ok((_flags, data)) => data,
        Err(s) => {
            return connect_stream_error_response(resp_ct, &s, sanitizer);
        }
    };

    let dyn_req = match decode_request(&tool, binary, req_bytes) {
        Ok(d) => d,
        Err(s) => {
            return connect_stream_error_response(resp_ct, &s, sanitizer);
        }
    };

    let request = projection_request(&server, &headers, extensions, projection.clone(), dyn_req);
    let response =
        match until_projection_deadline(&projection, server.invoke_stream(&tool.name, request))
            .await
        {
            Ok(response) => response,
            Err(status) => {
                return connect_stream_error_response(resp_ct, &status, sanitizer);
            }
        };
    let (metadata, stream, _) = response.into_parts();
    let body_stream = build_connect_stream(
        stream,
        binary,
        projection,
        limits.stream_response,
        error_sanitizer,
        guard,
    );

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, resp_ct)
        .body(axum::body::Body::from_stream(body_stream))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "").into_response());
    append_response_metadata(response.headers_mut(), &metadata, false, None);
    response
}

fn build_connect_stream(
    mut messages: futures::stream::BoxStream<'static, Result<DynamicMessage, Status>>,
    binary: bool,
    projection: ProjectionContext,
    max_response_bytes: usize,
    error_sanitizer: Option<HttpErrorSanitizer>,
    _guard: ProjectionGuard,
) -> futures::stream::BoxStream<'static, Result<Bytes, std::io::Error>> {
    use futures::StreamExt;
    Box::pin(async_stream::stream! {
        let mut end_payload = Bytes::from_static(b"{}");

        loop {
            let item = match until_projection_deadline(
                &projection,
                async { Ok(messages.next().await) },
            )
            .await
            {
                Ok(item) => item,
                Err(err) => {
                    end_payload = end_envelope_for_error(&err, error_sanitizer.as_ref());
                    break;
                }
            };
            match item {
                None => break,
                Some(Ok(msg)) => {
                    let payload = if binary {
                        msg.encode_to_vec()
                    } else {
                        let opts = prost_reflect::SerializeOptions::new();
                        let mut buf = Vec::with_capacity(128);
                        let mut ser = serde_json::Serializer::new(&mut buf);
                        if msg.serialize_with_options(&mut ser, &opts).is_err() {
                            let err = Status::internal("marshal stream chunk");
                            end_payload = end_envelope_for_error(&err, error_sanitizer.as_ref());
                            break;
                        }
                        buf
                    };
                    if payload.len() > max_response_bytes {
                        let err = Status::resource_exhausted(format!(
                            "stream response message exceeds {max_response_bytes} byte limit"
                        ));
                        end_payload = end_envelope_for_error(&err, error_sanitizer.as_ref());
                        break;
                    }
                    yield Ok(Bytes::from(pack_envelope(0, &payload)));
                }
                Some(Err(s)) => {
                    end_payload = end_envelope_for_error(&s, error_sanitizer.as_ref());
                    break;
                }
            }
        }

        yield Ok(Bytes::from(pack_envelope(CONNECT_END_STREAM_FLAG, &end_payload)));
    })
}

fn end_envelope_for_error(err: &Status, sanitizer: Option<&HttpErrorSanitizer>) -> Bytes {
    let err = sanitize_status(sanitizer, err);
    let err = err.as_ref();
    let metadata = connect_end_stream_metadata(err.metadata());
    let payload = if metadata.is_empty() {
        serde_json::json!({"error": error_payload(err)})
    } else {
        serde_json::json!({"error": error_payload(err), "metadata": metadata})
    };
    let encoded = serde_json::to_vec(&payload).unwrap_or_default();
    if encoded.len() <= CONNECT_CONTROL_MAX {
        return Bytes::from(encoded);
    }
    Bytes::from_static(RESOURCE_EXHAUSTED_END_STREAM)
}

fn connect_stream_error_response(
    content_type: &'static str,
    status: &Status,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Response {
    let payload = end_envelope_for_error(status, sanitizer);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        pack_envelope(CONNECT_END_STREAM_FLAG, &payload),
    )
        .into_response()
}

fn pack_envelope(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn unpack_envelope(data: &[u8], max_message_bytes: usize) -> Result<(u8, &[u8]), Status> {
    if data.len() < 5 {
        return Err(Status::invalid_argument(
            "stream request body shorter than envelope header",
        ));
    }
    let flags = data[0];
    if flags & !0x03 != 0 {
        return Err(Status::invalid_argument(format!(
            "request envelope has unsupported reserved flags 0x{:02x}",
            flags & !0x03
        )));
    }
    if flags & 0x01 != 0 {
        return Err(Status::unimplemented(
            "compressed request envelopes are not supported",
        ));
    }
    if flags & CONNECT_END_STREAM_FLAG != 0 {
        return Err(Status::invalid_argument(
            "request envelope must not use the end-stream flag",
        ));
    }
    let size = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
    if size > max_message_bytes {
        return Err(Status::resource_exhausted(format!(
            "stream request message exceeds {max_message_bytes} byte limit"
        )));
    }
    if data.len() < 5 + size {
        return Err(Status::invalid_argument("stream request body truncated"));
    }
    if data.len() != 5 + size {
        return Err(Status::invalid_argument(
            "stream request body must contain exactly one envelope",
        ));
    }
    Ok((flags, &data[5..5 + size]))
}

fn matches_ct(value: Option<&str>, want: &str) -> bool {
    let Some(v) = value else { return false };
    v.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case(want)
}

fn projection_request(
    server: &Server,
    headers: &HeaderMap,
    extensions: Extensions,
    projection: ProjectionContext,
    message: DynamicMessage,
) -> GrpcRequest<DynamicMessage> {
    let mut request = GrpcRequest::new(message);
    *request.metadata_mut() = server.incoming_http_metadata(headers);
    *request.extensions_mut() = extensions;
    if let Some(remaining) = projection.remaining() {
        request.set_timeout(remaining);
    }
    request.extensions_mut().insert(projection);
    request
}

async fn until_projection_deadline<T>(
    projection: &ProjectionContext,
    future: impl std::future::Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    let Some(deadline) = projection.deadline() else {
        return future.await;
    };
    if let Some(status) = projection_deadline_error(projection) {
        return Err(status);
    }
    match tokio::time::timeout_at(deadline, future).await {
        Ok(result) => projection_deadline_error(projection).map_or(result, Err),
        Err(_) => {
            projection.cancel();
            Err(Status::deadline_exceeded("projection deadline exceeded"))
        }
    }
}

fn projection_deadline_error(projection: &ProjectionContext) -> Option<Status> {
    projection
        .deadline()
        .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        .then(|| {
            projection.cancel();
            Status::deadline_exceeded("projection deadline exceeded")
        })
}

// ---------- request / response helpers ----------

fn find_tool_by_path(server: &Server, path: &str) -> Option<Arc<Tool>> {
    // path format: /{package.Service}/{Method}
    let stripped = path.strip_prefix('/')?;
    let (service, method) = stripped.rsplit_once('/')?;
    server
        .tools_snapshot()
        .into_iter()
        .find(|t| t.service_full_name == service && t.method_name == method)
}

fn parse_connect_timeout(headers: &HeaderMap) -> Result<Option<Duration>, Status> {
    let Some(value) = headers.get(CONNECT_TIMEOUT_HEADER) else {
        return Ok(None);
    };
    let raw = value.to_str().map_err(|_| {
        Status::invalid_argument("Connect-Timeout-Ms must be a positive ASCII integer")
    })?;
    if raw.is_empty() || raw.len() > 10 || raw.as_bytes().iter().any(|byte| !byte.is_ascii_digit())
    {
        return Err(Status::invalid_argument(
            "Connect-Timeout-Ms must contain 1 to 10 ASCII digits",
        ));
    }
    let ms: u64 = raw
        .parse()
        .map_err(|_| Status::invalid_argument("Connect-Timeout-Ms is out of range"))?;
    if ms == 0 {
        return Err(Status::invalid_argument(
            "Connect-Timeout-Ms must be greater than zero",
        ));
    }
    Ok(Some(Duration::from_millis(ms)))
}

fn content_type(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn is_proto(ct: Option<&str>) -> bool {
    let Some(ct) = ct else { return false };
    ct.split(';').next().unwrap_or("").trim() == CONTENT_TYPE_PROTO
}

async fn read_limited_body(req: Request, max: usize) -> Result<Bytes, Status> {
    let collected = Limited::new(req.into_body(), max)
        .collect()
        .await
        .map_err(|error| {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                Status::resource_exhausted(format!("request body exceeds {max} byte limit"))
            } else {
                Status::invalid_argument(format!("read body: {error}"))
            }
        })?;
    Ok(collected.to_bytes())
}

fn decode_request(tool: &Tool, want_proto: bool, body: &[u8]) -> Result<DynamicMessage, Status> {
    if want_proto {
        return DynamicMessage::decode(tool.input_desc.clone(), body)
            .map_err(|e| Status::invalid_argument(format!("decode binary proto: {e}")));
    }
    if body.is_empty() || body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(DynamicMessage::new(tool.input_desc.clone()));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let opts = prost_reflect::DeserializeOptions::new();
    DynamicMessage::deserialize_with_options(tool.input_desc.clone(), &mut deserializer, &opts)
        .map_err(|e| invalid_argument_from_json_error(&e.to_string()))
}

fn encode_response(
    response: GrpcResponse<DynamicMessage>,
    want_proto: bool,
    max_response_bytes: usize,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Response {
    let (metadata, msg, _) = response.into_parts();
    if want_proto {
        let bytes = msg.encode_to_vec();
        if bytes.len() > max_response_bytes {
            return error_response_with_options(
                &Status::resource_exhausted(format!(
                    "unary response exceeds {max_response_bytes} byte limit"
                )),
                max_response_bytes,
                None,
                sanitizer,
            );
        }
        let mut response = (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static(CONTENT_TYPE_PROTO),
            )],
            bytes,
        )
            .into_response();
        append_response_metadata(response.headers_mut(), &metadata, false, None);
        return response;
    }
    let opts = prost_reflect::SerializeOptions::new();
    let mut buf = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::new(&mut buf);
    if let Err(e) = msg.serialize_with_options(&mut ser, &opts) {
        return error_response_with_options(
            &Status::internal(format!("marshal response: {e}")),
            max_response_bytes,
            None,
            sanitizer,
        );
    }
    if buf.len() > max_response_bytes {
        return error_response_with_options(
            &Status::resource_exhausted(format!(
                "unary response exceeds {max_response_bytes} byte limit"
            )),
            max_response_bytes,
            None,
            sanitizer,
        );
    }
    let mut response = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        )],
        buf,
    )
        .into_response();
    append_response_metadata(response.headers_mut(), &metadata, false, None);
    response
}

fn json_response(status: StatusCode, value: &serde_json::Value) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_default();
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        )],
        body,
    )
        .into_response()
}

fn sanitize_status<'a>(
    sanitizer: Option<&HttpErrorSanitizer>,
    status: &'a Status,
) -> std::borrow::Cow<'a, Status> {
    match sanitizer {
        Some(hook) => std::borrow::Cow::Owned(hook(status)),
        None => std::borrow::Cow::Borrowed(status),
    }
}

fn error_response_with_options(
    status: &Status,
    max_response_bytes: usize,
    unprefixed_error_headers: Option<&BTreeSet<String>>,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Response {
    let sanitized = sanitize_status(sanitizer, status);
    let status = sanitized.as_ref();
    let mut code = status.code();
    let mut body = serde_json::to_vec(&error_payload(status)).unwrap_or_default();
    let mut preserve_metadata = true;
    if max_response_bytes > 0 && body.len() > max_response_bytes {
        code = Code::ResourceExhausted;
        body = serde_json::to_vec(&json!({"code": "resource_exhausted"})).unwrap_or_default();
        preserve_metadata = false;
        if body.len() > max_response_bytes {
            body.clear();
        }
    }
    let http_status =
        StatusCode::from_u16(http_status(code)).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (
        http_status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        )],
        body,
    )
        .into_response();
    if preserve_metadata {
        append_response_metadata(
            response.headers_mut(),
            status.metadata(),
            true,
            unprefixed_error_headers,
        );
    }
    response
}

fn unsupported_media_type_response(
    message: &str,
    max_response_bytes: usize,
    sanitizer: Option<&HttpErrorSanitizer>,
) -> Response {
    let raw = Status::invalid_argument(message);
    let sanitized = sanitize_status(sanitizer, &raw);
    let mut body = serde_json::to_vec(&error_payload(sanitized.as_ref())).unwrap_or_default();
    if max_response_bytes > 0 && body.len() > max_response_bytes {
        body.clear();
    }
    (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        )],
        body,
    )
        .into_response()
}

fn append_response_metadata(
    headers: &mut HeaderMap,
    metadata: &MetadataMap,
    trailers: bool,
    unprefixed_error_headers: Option<&BTreeSet<String>>,
) {
    for item in metadata.iter() {
        let (key, value) = match item {
            KeyAndValueRef::Ascii(key, value) => {
                let Ok(value) = value.to_str() else {
                    continue;
                };
                (key.as_str(), value.to_string())
            }
            KeyAndValueRef::Binary(key, value) => {
                let Ok(value) = value.to_bytes() else {
                    continue;
                };
                (
                    key.as_str(),
                    base64::engine::general_purpose::STANDARD_NO_PAD.encode(value),
                )
            }
        };
        if reserved_response_metadata(key) {
            continue;
        }
        let unprefixed = unprefixed_error_headers.is_some_and(|set| set.contains(key));
        let name = if trailers && !unprefixed {
            format!("trailer-{key}")
        } else {
            key.to_string()
        };
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) else {
            continue;
        };
        headers.append(name, value);
    }
}

fn connect_end_stream_metadata(metadata: &MetadataMap) -> BTreeMap<String, Vec<String>> {
    let mut output = BTreeMap::new();
    for item in metadata.iter() {
        let (key, value) = match item {
            KeyAndValueRef::Ascii(key, value) => {
                let Ok(value) = value.to_str() else {
                    continue;
                };
                (key.as_str(), value.to_string())
            }
            KeyAndValueRef::Binary(key, value) => {
                let Ok(value) = value.to_bytes() else {
                    continue;
                };
                (
                    key.as_str(),
                    base64::engine::general_purpose::STANDARD_NO_PAD.encode(value),
                )
            }
        };
        if !reserved_response_metadata(key) {
            output
                .entry(key.to_string())
                .or_insert_with(Vec::new)
                .push(value);
        }
    }
    output
}

fn reserved_response_metadata(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let logical_key = key.strip_suffix("-bin").unwrap_or(&key);
    logical_key.starts_with("grpc-")
        || logical_key.starts_with("connect-")
        || logical_key.starts_with("invariant-internal-")
        || logical_key.starts_with("x-invariant-internal-")
        || logical_key.starts_with("trailer-")
        || matches!(
            logical_key,
            "te" | "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "transfer-encoding"
                | "upgrade"
                | "content-length"
                | "content-type"
                | "content-encoding"
                | "accept-encoding"
                | "content-range"
                | "trailer"
        )
}

/// Extract `unknown field "..."` from protobuf JSON parse errors and surface
/// it as a structured `BadRequest` detail. Mirrors Go's
/// `invalidArgumentFromJSONError`.
fn invalid_argument_from_json_error(msg: &str) -> Status {
    let mut field = None;
    for (needle, terminator) in [
        ("unknown field \"", '"'),
        ("no field named \"", '"'),
        ("unrecognized field name '", '\''),
    ] {
        if let Some(start) = msg.find(needle) {
            let after = &msg[start + needle.len()..];
            if let Some(end) = after.find(terminator) {
                field = Some(after[..end].to_string());
                break;
            }
        }
    }
    if let Some(f) = field {
        return Status::with_error_details(
            Code::InvalidArgument,
            format!("proto: {msg}"),
            ErrorDetails::with_bad_request_violation(f, format!("proto: {msg}")),
        );
    }
    Status::invalid_argument(format!("proto: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn projection_deadline_is_checked_before_poll_and_after_completion() {
        let projection = ProjectionContext::new(Some(Duration::from_millis(1)));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let polled = Cell::new(false);
        let result = until_projection_deadline(&projection, async {
            polled.set(true);
            Ok(())
        })
        .await;
        assert_eq!(result.unwrap_err().code(), Code::DeadlineExceeded);
        assert!(!polled.get());

        let projection = ProjectionContext::new(Some(Duration::from_millis(1)));
        let result = until_projection_deadline(&projection, async {
            let finished_at = std::time::Instant::now() + Duration::from_millis(10);
            while std::time::Instant::now() < finished_at {
                std::hint::spin_loop();
            }
            Ok(())
        })
        .await;
        assert_eq!(result.unwrap_err().code(), Code::DeadlineExceeded);
        assert!(projection.is_cancelled());
    }

    #[test]
    fn connect_timeout_requires_a_positive_unpadded_ascii_integer() {
        for invalid in [
            b"0".as_slice(),
            b"-1",
            b"+1",
            b" 1",
            b"1 ",
            b"1.0",
            b"abc",
            b"12345678901",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                CONNECT_TIMEOUT_HEADER,
                HeaderValue::from_bytes(invalid).unwrap(),
            );
            assert_eq!(
                parse_connect_timeout(&headers).unwrap_err().code(),
                Code::InvalidArgument,
                "{invalid:?}"
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert(CONNECT_TIMEOUT_HEADER, HeaderValue::from_static("1"));
        assert_eq!(
            parse_connect_timeout(&headers).unwrap(),
            Some(Duration::from_millis(1))
        );
        headers.insert(
            CONNECT_TIMEOUT_HEADER,
            HeaderValue::from_static("9999999999"),
        );
        assert_eq!(
            parse_connect_timeout(&headers).unwrap(),
            Some(Duration::from_millis(9_999_999_999))
        );
    }
}
