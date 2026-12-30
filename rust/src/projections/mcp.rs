//! MCP (Model Context Protocol) projection.
//!
//! Two transports:
//! - `serve_mcp_stdio`: line-delimited JSON-RPC over stdin/stdout
//! - `mcp_dispatch`: one JSON-RPC message in → one JSON-RPC response out,
//!   used by the HTTP projection's `/mcp` route
//!
//! Streaming tools collect each emitted chunk in the terminal `content`
//! array. The HTTP projection can also publish progress counts for that call.

use crate::errors::error_payload;
use crate::projections::mcp_discovery::{
    self, LazyMetaTool, McpCallContext, McpInvokeRequest, handle_lazy_describe, handle_lazy_search,
    parse_lazy_invoke, resolve_visible_tool,
};
use crate::server::{ProjectionContext, Server};
use http::Extensions;
pub use mcp_discovery::{LazyMcpConfig, McpDiscoveryMode};
use parking_lot::Mutex;
use prost_reflect::{DynamicMessage, SerializeOptions};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::metadata::MetadataMap;
use tonic::{Request, Status};

pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const JSONRPC_MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const MAX_PROGRESS_TOKEN_BYTES: usize = 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct McpResponseOptions {
    pub(crate) max_response_bytes: Option<usize>,
    pub(crate) progress: Option<McpProgress>,
}

pub(crate) struct McpProgress {
    sender: mpsc::Sender<usize>,
    last_event: Option<Instant>,
}

impl McpProgress {
    pub(crate) fn new(sender: mpsc::Sender<usize>) -> Self {
        Self {
            sender,
            last_event: None,
        }
    }

    async fn emit(&mut self, count: usize) -> Result<(), Status> {
        let now = Instant::now();
        if self
            .last_event
            .is_none_or(|last| now - last >= PROGRESS_INTERVAL)
        {
            self.last_event = Some(now);
            self.sender
                .send(count)
                .await
                .map_err(|_| Status::cancelled("MCP response stream closed"))?;
        }
        Ok(())
    }
}

pub(crate) fn http_progress_request(msg: &Value) -> Option<(Value, Value)> {
    if msg.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let id = msg.get("id").filter(|id| valid_jsonrpc_id(id))?;
    let token = msg.pointer("/params/_meta/progressToken")?;
    (valid_jsonrpc_id(token) && serde_json::to_vec(token).ok()?.len() <= MAX_PROGRESS_TOKEN_BYTES)
        .then(|| {
            (
                canonical_jsonrpc_id(id.clone()),
                canonical_jsonrpc_id(token.clone()),
            )
        })
}

/// Run the stdio MCP transport. Blocks until stdin closes.
///
/// `tools/call` runs concurrently in spawned tasks so a `notifications/cancelled`
/// arriving on the next line can interrupt a long-running tool. Fast metadata
/// methods (`initialize`, `tools/list`, `ping`) run inline to keep response
/// order deterministic. Mirrors Go's `mcpSession.run` and Python's `_StdioMCP`.
pub async fn serve_mcp_stdio(server: Arc<Server>) -> std::io::Result<()> {
    serve_mcp_session(
        server,
        tokio::io::stdin(),
        tokio::io::stdout(),
        CancellationToken::new(),
    )
    .await
}

pub(crate) async fn serve_mcp_stdio_until_cancelled(
    server: Arc<Server>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    serve_mcp_session(server, tokio::io::stdin(), tokio::io::stdout(), shutdown).await
}

async fn serve_mcp_session<R, W>(
    server: Arc<Server>,
    input: R,
    output: W,
    shutdown: CancellationToken,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    server.freeze();
    let mut reader = BufReader::new(input);
    let stdout = Arc::new(AsyncMutex::new(output));
    let inflight: Arc<Mutex<HashMap<String, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut line = Vec::new();
    let shutdown_requested = loop {
        line.clear();
        let bytes_read = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break true,
            result = reader.read_until(b'\n', &mut line) => result?,
        };
        if bytes_read == 0 {
            break false;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let msg: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(e) => {
                write_response(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {"code": -32700, "message": format!("Parse error: {e}")},
                    }),
                )
                .await?;
                continue;
            }
        };
        if let Some(response) = invalid_request_response(&msg) {
            write_response(&stdout, &response).await?;
            continue;
        }
        if is_client_response(&msg) {
            continue;
        }

        // Notifications run inline so cancellation takes effect before the
        // next message is read.
        if msg.get("id").is_none() {
            handle_notification(&msg, &inflight);
            continue;
        }

        // `tools/call` is the only method that can block on user code —
        // dispatch concurrently so notifications can interrupt it. Other
        // metadata methods run inline to keep ordering deterministic.
        if msg.get("method").and_then(|v| v.as_str()) != Some("tools/call") {
            if let Some(resp) = mcp_dispatch(&server, &msg).await {
                write_response(&stdout, &resp).await?;
            }
            continue;
        }

        let id_key = id_key(msg.get("id").cloned().unwrap_or(Value::Null));
        let server_clone = server.clone();
        let stdout_clone = stdout.clone();
        let inflight_clone = inflight.clone();
        let id_key_for_done = id_key.clone();
        let (registered, registration) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            // A multi-threaded runtime may poll this task immediately. Wait
            // until its handle is registered so fast calls cannot remove a
            // not-yet-present entry and leave a completed handle behind.
            let _ = registration.await;
            if let Some(resp) = mcp_dispatch(&server_clone, &msg).await {
                let _ = write_response(&stdout_clone, &resp).await;
            }
            inflight_clone.lock().remove(&id_key_for_done);
        });
        inflight.lock().insert(id_key, task);
        let _ = registered.send(());
    };

    // On stdin EOF wait for in-flight tools/call tasks to finish so their
    // responses still reach the client (matches Go's `wg.Wait()`). Cooperative
    // projection shutdown instead aborts and joins them before returning.
    let mut pending: Vec<JoinHandle<()>> = inflight.lock().drain().map(|(_, h)| h).collect();
    if shutdown_requested {
        for task in &pending {
            task.abort();
        }
    }
    while let Some(mut task) = pending.pop() {
        if shutdown_requested {
            let _ = task.await;
            continue;
        }
        tokio::select! {
            _ = shutdown.cancelled() => {
                task.abort();
                for remaining in &pending {
                    remaining.abort();
                }
                let _ = task.await;
                for remaining in pending {
                    let _ = remaining.await;
                }
                return Ok(());
            }
            _ = &mut task => {}
        }
    }
    Ok(())
}

async fn write_response<W: AsyncWrite + Unpin>(
    stdout: &Arc<AsyncMutex<W>>,
    resp: &Value,
) -> std::io::Result<()> {
    let mut body = serde_json::to_vec(resp).unwrap_or_default();
    body.push(b'\n');
    let mut g = stdout.lock().await;
    g.write_all(&body).await?;
    g.flush().await
}

fn handle_notification(msg: &Value, inflight: &Arc<Mutex<HashMap<String, JoinHandle<()>>>>) {
    if msg.get("method").and_then(|v| v.as_str()) != Some("notifications/cancelled") {
        return;
    }
    let Some(request_id) = msg.get("params").and_then(|p| p.get("requestId")).cloned() else {
        return;
    };
    let key = id_key(request_id);
    if let Some(task) = inflight.lock().remove(&key) {
        task.abort();
    }
}

fn id_key(id: Value) -> String {
    // JSON-RPC ids may be string or number; normalize for map keys.
    let id = canonical_jsonrpc_id(id);
    format!("{}:{id}", id_type(&id))
}

fn id_type(id: &Value) -> &'static str {
    match id {
        Value::Number(_) => "num",
        Value::String(_) => "str",
        Value::Null => "null",
        _ => "other",
    }
}

/// Dispatch a single MCP JSON-RPC message. Returns `None` for notifications
/// (no `id` field); otherwise a fully-formed JSON-RPC response.
pub async fn mcp_dispatch(server: &Arc<Server>, msg: &Value) -> Option<Value> {
    mcp_dispatch_with_context(
        server,
        msg,
        MetadataMap::new(),
        Extensions::new(),
        None,
        McpResponseOptions::default(),
    )
    .await
    .expect("unbounded MCP dispatch cannot exceed an HTTP response limit")
}

pub(crate) async fn mcp_dispatch_with_context(
    server: &Arc<Server>,
    msg: &Value,
    metadata: MetadataMap,
    extensions: Extensions,
    projection: Option<ProjectionContext>,
    response: McpResponseOptions,
) -> Result<Option<Value>, Status> {
    server.freeze();
    if let Some(response) = invalid_request_response(msg) {
        return Ok(Some(response));
    }
    if is_client_response(msg) {
        return Ok(None);
    }
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .expect("validated JSON-RPC method");
    let Some(id) = msg.get("id").cloned().map(canonical_jsonrpc_id) else {
        return Ok(None);
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Ok(Some(invalid_params(id)));
    }

    let response = match method {
        "initialize" => {
            if !valid_initialize_params(&params) {
                return Ok(Some(invalid_params(id)));
            }
            let mcp_cfg = server.mcp_config();
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION);
            let negotiated = if mcp_cfg
                .supported_protocol_versions
                .iter()
                .any(|v| v == requested)
            {
                requested.to_string()
            } else {
                mcp_cfg
                    .supported_protocol_versions
                    .first()
                    .cloned()
                    .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string())
            };
            let mut result = json!({
                "protocolVersion": negotiated,
                "capabilities": {"tools": {}},
                "serverInfo": {
                    "name": server.mcp_server_name(),
                    "version": server.mcp_server_version(),
                },
            });
            if let Some(instructions) = mcp_cfg.instructions.as_deref().filter(|s| !s.is_empty())
                && let Some(obj) = result.as_object_mut()
            {
                obj.insert(
                    "instructions".into(),
                    Value::String(instructions.to_string()),
                );
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            })
        }
        "tools/list" => {
            let call_ctx = McpCallContext {
                metadata,
                extensions,
                projection,
            };
            let tools = server.mcp_tool_catalog_with_context(&call_ctx);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": Value::Array(tools)},
            })
        }
        "tools/call" => {
            if !params.get("name").is_some_and(Value::is_string)
                || params
                    .get("arguments")
                    .is_some_and(|arguments| !arguments.is_object())
            {
                return Ok(Some(invalid_params(id)));
            }
            tools_call(
                server, id, &params, metadata, extensions, projection, response,
            )
            .await?
        }
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("Method not found: {method}")},
        }),
    };
    Ok(Some(response))
}

fn valid_initialize_params(params: &Value) -> bool {
    let Some(params) = params.as_object() else {
        return false;
    };
    let Some(client_info) = params.get("clientInfo").and_then(Value::as_object) else {
        return false;
    };
    params.get("protocolVersion").is_some_and(Value::is_string)
        && params.get("capabilities").is_some_and(Value::is_object)
        && client_info.get("name").is_some_and(Value::is_string)
        && client_info.get("version").is_some_and(Value::is_string)
}

pub(crate) fn invalid_request_response(msg: &Value) -> Option<Value> {
    let Some(object) = msg.as_object() else {
        return Some(invalid_request(Value::Null));
    };
    if is_client_response(msg) {
        return None;
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !object.get("method").is_some_and(Value::is_string)
        || object.get("id").is_some_and(|id| !valid_jsonrpc_id(id))
    {
        return Some(invalid_request(Value::Null));
    }
    None
}

pub(crate) fn is_client_response(msg: &Value) -> bool {
    let Some(object) = msg.as_object() else {
        return false;
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || object.contains_key("method")
    {
        return false;
    }
    match (object.get("result"), object.get("error")) {
        (Some(result), None) => {
            result.is_object() && object.get("id").is_some_and(valid_jsonrpc_id)
        }
        (None, Some(error)) => {
            object.get("id").is_none_or(valid_jsonrpc_id)
                && error.as_object().is_some_and(|error| {
                    error.get("code").is_some_and(valid_jsonrpc_integer)
                        && error.get("message").is_some_and(Value::is_string)
                })
        }
        _ => false,
    }
}

fn valid_jsonrpc_id(id: &Value) -> bool {
    match id {
        Value::String(_) => true,
        Value::Number(_) => jsonrpc_safe_integer(id).is_some(),
        _ => false,
    }
}

fn canonical_jsonrpc_id(id: Value) -> Value {
    match jsonrpc_safe_integer(&id) {
        Some(integer) => Value::Number(integer.into()),
        None => id,
    }
}

fn jsonrpc_safe_integer(value: &Value) -> Option<i64> {
    let number = value.as_number()?;
    if let Some(integer) = number.as_i64() {
        return (-JSONRPC_MAX_SAFE_INTEGER..=JSONRPC_MAX_SAFE_INTEGER)
            .contains(&integer)
            .then_some(integer);
    }
    if let Some(integer) = number.as_u64() {
        return (integer <= JSONRPC_MAX_SAFE_INTEGER as u64).then_some(integer as i64);
    }
    let float = number.as_f64()?;
    (float.is_finite()
        && float.fract() == 0.0
        && float >= -(JSONRPC_MAX_SAFE_INTEGER as f64)
        && float <= JSONRPC_MAX_SAFE_INTEGER as f64)
        .then_some(if float == 0.0 { 0 } else { float as i64 })
}

fn valid_jsonrpc_integer(value: &Value) -> bool {
    value
        .as_number()
        .is_some_and(|number| number.is_i64() || number.is_u64())
}

fn invalid_request(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32600, "message": "Invalid Request"},
    })
}

fn invalid_params(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32602, "message": "Invalid params"},
    })
}

async fn tools_call(
    server: &Arc<Server>,
    id: Value,
    params: &Value,
    metadata: MetadataMap,
    extensions: Extensions,
    projection: Option<ProjectionContext>,
    response: McpResponseOptions,
) -> Result<Value, Status> {
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let empty_arguments = Value::Object(serde_json::Map::new());
    let arguments = params.get("arguments").unwrap_or(&empty_arguments);
    let call_ctx = McpCallContext {
        metadata,
        extensions,
        projection,
    };

    if let Some(extra_tool) = server.mcp_extra_tool(tool_name) {
        return Ok(
            match (extra_tool.handler)(arguments.clone(), call_ctx.clone()).await {
                Ok(outcome) => {
                    let text = match outcome {
                        Value::String(s) => s,
                        other => serde_json::to_string(&other).unwrap_or_default(),
                    };
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"content": [{"type": "text", "text": text}]},
                    })
                }
                Err(status) => {
                    let formatted = server.format_mcp_error(&status, &call_ctx);
                    error_result(id, &formatted)
                }
            },
        );
    }

    if let Some(config) = server.lazy_mcp_config()
        && let Some(meta_op) = config.match_meta_tool(tool_name)
    {
        return match meta_op {
            LazyMetaTool::Search => Ok(handle_lazy_search(
                server, &config, id, arguments, &call_ctx,
            )),
            LazyMetaTool::Describe => Ok(handle_lazy_describe(
                server, &config, id, arguments, &call_ctx,
            )),
            LazyMetaTool::Invoke => {
                let parsed = match parse_lazy_invoke(&config, arguments) {
                    Ok(parsed) => parsed,
                    Err(status) => {
                        let formatted = server.format_mcp_error(&status, &call_ctx);
                        return Ok(error_result(id, &formatted));
                    }
                };
                let tool = match resolve_visible_tool(
                    server,
                    parsed.tool_name,
                    config.allow_short_method_names,
                    &call_ctx,
                ) {
                    Ok(tool) => tool,
                    Err(status) => {
                        let formatted = server.format_mcp_error(&status, &call_ctx);
                        return Ok(error_result(id, &formatted));
                    }
                };
                dispatch_tool(
                    server,
                    id,
                    tool,
                    parsed.arguments.unwrap_or(&empty_arguments),
                    call_ctx,
                    parsed.extra_params,
                    true,
                    response,
                )
                .await
            }
        };
    }

    let mcp_cfg = server.mcp_config();
    let Some(tool) = server.tool(tool_name) else {
        return Ok(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32602, "message": format!("Unknown tool: {tool_name}")},
        }));
    };
    if let Some(filter) = &mcp_cfg.tool_filter
        && !filter(&tool, &call_ctx)
    {
        return Ok(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32602, "message": format!("Unknown tool: {tool_name}")},
        }));
    }
    dispatch_tool(
        server,
        id,
        tool,
        arguments,
        call_ctx,
        BTreeMap::new(),
        false,
        response,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_tool(
    server: &Arc<Server>,
    id: Value,
    tool: Arc<crate::server::Tool>,
    arguments: &Value,
    call_ctx: McpCallContext,
    extra_params: BTreeMap<String, Value>,
    via_lazy_invoke: bool,
    response: McpResponseOptions,
) -> Result<Value, Status> {
    let dyn_req = match build_dyn_request(&tool, arguments) {
        Ok(r) => r,
        Err(s) => {
            let formatted = server.format_mcp_error(&s, &call_ctx);
            return Ok(error_result(id, &formatted));
        }
    };

    let mcp_cfg = server.mcp_config();
    if let Some(before_invoke) = &mcp_cfg.before_invoke {
        let invoke_req = McpInvokeRequest {
            tool: tool.clone(),
            request: dyn_req.clone(),
            arguments: arguments.clone(),
            extra_params,
            context: call_ctx.clone(),
            via_lazy_invoke,
        };
        match before_invoke(invoke_req).await {
            Ok(Some(short_circuit)) => {
                let text = serde_json::to_string(&short_circuit).unwrap_or_default();
                return Ok(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"content": [{"type": "text", "text": text}]},
                }));
            }
            Ok(None) => {}
            Err(status) => {
                let formatted = server.format_mcp_error(&status, &call_ctx);
                return Ok(error_result(id, &formatted));
            }
        }
    }

    let mut request = Request::new(dyn_req);
    *request.metadata_mut() = call_ctx.metadata.clone();
    *request.extensions_mut() = call_ctx.extensions.clone();
    if let Some(projection) = &call_ctx.projection {
        if let Some(remaining) = projection.remaining() {
            request.set_timeout(remaining);
        }
        request.extensions_mut().insert(projection.clone());
    }
    if tool.server_streaming {
        return stream_tools_call(server, id, &tool.name, request, &call_ctx, response).await;
    }
    Ok(match server.invoke(&tool.name, request).await {
        Ok(resp) => {
            let text = if let Some(formatter) = &mcp_cfg.result_formatter {
                let raw_json = serialize_message_value(resp.get_ref());
                let formatted = formatter(&tool, raw_json, &call_ctx);
                serde_json::to_string(&formatted).unwrap_or_default()
            } else {
                serialize_message(resp.get_ref())
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": text}]},
            })
        }
        Err(s) => {
            let formatted = server.format_mcp_error(&s, &call_ctx);
            error_result(id, &formatted)
        }
    })
}

async fn stream_tools_call(
    server: &Arc<Server>,
    id: Value,
    tool_name: &str,
    request: Request<DynamicMessage>,
    call_ctx: &McpCallContext,
    response: McpResponseOptions,
) -> Result<Value, Status> {
    use futures::StreamExt;
    let McpResponseOptions {
        max_response_bytes,
        mut progress,
    } = response;
    // The HTTP unary response limit must also bound collection of streaming
    // tool chunks. Direct dispatch and stdio have no HTTP response budget.
    let mut encoded_response_bytes = max_response_bytes.map(|_| {
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "result": {"content": []},
        }))
        .unwrap_or_default()
        .len()
    });
    if max_response_bytes
        .zip(encoded_response_bytes)
        .is_some_and(|(limit, encoded)| encoded > limit)
    {
        return Err(mcp_response_limit_error());
    }
    let mut stream = match server.invoke_stream(tool_name, request).await {
        Ok(response) => response.into_inner(),
        Err(status) => {
            let formatted = server.format_mcp_error(&status, call_ctx);
            return Ok(error_result(id, &formatted));
        }
    };
    let mut content: Vec<Value> = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(msg) => {
                let text = serialize_message(&msg);
                let block = json!({"type": "text", "text": text});
                if let (Some(limit), Some(encoded)) =
                    (max_response_bytes, encoded_response_bytes.as_mut())
                {
                    let block_bytes = serde_json::to_vec(&block).unwrap_or_default().len();
                    let next = encoded
                        .saturating_add(usize::from(!content.is_empty()))
                        .saturating_add(block_bytes);
                    if next > limit {
                        return Err(mcp_response_limit_error());
                    }
                    *encoded = next;
                }
                content.push(block);
                if let Some(progress) = progress.as_mut() {
                    progress.emit(content.len()).await?;
                }
            }
            Err(s) => {
                let formatted = server.format_mcp_error(&s, call_ctx);
                content.push(json!({"type": "text", "text": formatted.message()}));
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": content,
                        "isError": true,
                        "error": error_payload(&formatted),
                    },
                });
                return bounded_mcp_stream_response(response, max_response_bytes);
            }
        }
    }
    bounded_mcp_stream_response(
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"content": content},
        }),
        max_response_bytes,
    )
}

fn bounded_mcp_stream_response(
    response: Value,
    max_response_bytes: Option<usize>,
) -> Result<Value, Status> {
    if max_response_bytes.is_some_and(|limit| {
        serde_json::to_vec(&response)
            .expect("serialize MCP JSON value")
            .len()
            > limit
    }) {
        return Err(mcp_response_limit_error());
    }
    Ok(response)
}

fn mcp_response_limit_error() -> Status {
    Status::resource_exhausted("encoded MCP response exceeds configured byte limit")
}

fn build_dyn_request(
    tool: &Arc<crate::server::Tool>,
    arguments: &Value,
) -> Result<DynamicMessage, Status> {
    if arguments.is_null() || arguments.as_object().is_some_and(serde_json::Map::is_empty) {
        return Ok(DynamicMessage::new(tool.input_desc.clone()));
    }
    let opts = prost_reflect::DeserializeOptions::new();
    DynamicMessage::deserialize_with_options(tool.input_desc.clone(), arguments, &opts)
        .map_err(|e| Status::invalid_argument(format!("proto: {e}")))
}

fn serialize_message(msg: &DynamicMessage) -> String {
    let opts = SerializeOptions::new();
    let mut buf = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::pretty(&mut buf);
    let _ = msg.serialize_with_options(&mut ser, &opts);
    String::from_utf8(buf).unwrap_or_default()
}

fn serialize_message_value(msg: &DynamicMessage) -> Value {
    let opts = SerializeOptions::new();
    let mut buf = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::new(&mut buf);
    if msg.serialize_with_options(&mut ser, &opts).is_err() {
        return json!({});
    }
    serde_json::from_slice(&buf).unwrap_or_else(|_| json!({}))
}

pub(crate) fn error_result(id: Value, err: &Status) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": err.message()}],
            "isError": true,
            "error": error_payload(err),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_server() -> Arc<Server> {
        let descriptor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../python/tests/proto/descriptor.binpb");
        Arc::new(Server::from_descriptor(descriptor.to_str().unwrap()).unwrap())
    }

    #[tokio::test]
    async fn numeric_ids_use_the_portable_safe_integer_range_and_canonical_zero() {
        let server = test_server();
        for raw_id in ["-0", "0", "1.0", "9007199254740991", "-9007199254740991"] {
            let message: Value = serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","id":{raw_id},"method":"ping"}}"#
            ))
            .unwrap();
            let response = mcp_dispatch(&server, &message).await.unwrap();
            let expected: Value = serde_json::from_str(raw_id).unwrap();
            let expected = canonical_jsonrpc_id(expected);
            assert_eq!(response["id"], expected, "{raw_id}");
        }

        for raw_id in ["9007199254740992", "-9007199254740992"] {
            let message: Value = serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","id":{raw_id},"method":"ping"}}"#
            ))
            .unwrap();
            let response = mcp_dispatch(&server, &message).await.unwrap();
            assert!(response["id"].is_null(), "{raw_id}");
            assert_eq!(response["error"]["code"], -32600, "{raw_id}");
        }

        assert_eq!(id_key(serde_json::from_str("-0").unwrap()), "num:0");
        assert_eq!(id_key(json!(0)), "num:0");
    }

    #[tokio::test]
    async fn stdio_rejects_valid_json_with_invalid_request_shapes() {
        let server = test_server();
        let (mut input, session_input) = tokio::io::duplex(4096);
        let (session_output, mut output) = tokio::io::duplex(4096);
        let session = tokio::spawn(serve_mcp_session(
            server,
            session_input,
            session_output,
            CancellationToken::new(),
        ));

        input.write_all(&[0xff, b'\n']).await.unwrap();
        for message in [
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
            json!({"jsonrpc": "2.0", "id": 8, "result": "not-an-object"}),
            json!({"jsonrpc": "2.0", "id": 8, "result": {}, "error": {}}),
            json!({"jsonrpc": "2.0", "result": {}}),
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32601, "message": "missing"}}),
            json!({"jsonrpc": "2.0", "error": {"code": 1.5, "message": "bad code"}}),
        ] {
            input
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        }
        for message in [
            json!({"jsonrpc": "2.0", "id": 9, "result": {}}),
            json!({"jsonrpc": "2.0", "id": "response-10", "error": {"code": -32601, "message": "missing"}}),
            json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "unknown request"}}),
        ] {
            input
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        }
        input
            .write_all(
                format!(
                    "{}\n",
                    json!({"jsonrpc": "2.0", "id": 11, "method": "ping", "params": []})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        input.shutdown().await.unwrap();
        session.await.unwrap().unwrap();

        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await.unwrap();
        let responses = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 18);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert!(
            responses[1..17]
                .iter()
                .all(|response| response["error"]["code"] == -32600)
        );
        assert!(
            responses[1..17]
                .iter()
                .all(|response| response["id"].is_null())
        );
        assert_eq!(responses[17]["id"], 11);
        assert_eq!(responses[17]["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn stdio_shutdown_aborts_and_joins_in_flight_tool_calls() {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(signal) = self.0.take() {
                    let _ = signal.send(());
                }
            }
        }

        let server = test_server();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));
        server
            .use_shared_unary(Arc::new({
                let entered = entered.clone();
                move |_, _, _| {
                    let entered = entered.clone();
                    let dropped_tx = dropped_tx
                        .lock()
                        .take()
                        .expect("only one tool call is expected");
                    Box::pin(async move {
                        let _signal = DropSignal(Some(dropped_tx));
                        entered.notify_one();
                        futures::future::pending::<Result<crate::server::ErasedResponse, Status>>()
                            .await
                    })
                }
            }))
            .unwrap();
        server
            .connect_http(
                &reqwest::Client::new(),
                reqwest::Url::parse("https://example.test").unwrap(),
            )
            .unwrap();

        let (mut input, session_input) = tokio::io::duplex(4096);
        let (session_output, mut output) = tokio::io::duplex(4096);
        let shutdown = CancellationToken::new();
        let session = tokio::spawn(serve_mcp_session(
            server,
            session_input,
            session_output,
            shutdown.clone(),
        ));
        input
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "greet.v1.GreetService.Greet",
                            "arguments": {"name": "slow"},
                        },
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        shutdown.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), session)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx)
            .await
            .unwrap()
            .unwrap();

        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn stdio_cancellation_notification_aborts_the_matching_call_without_a_response() {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(signal) = self.0.take() {
                    let _ = signal.send(());
                }
            }
        }

        let server = test_server();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));
        server
            .use_shared_unary(Arc::new({
                let entered = entered.clone();
                move |_, _, _| {
                    let entered = entered.clone();
                    let dropped_tx = dropped_tx
                        .lock()
                        .take()
                        .expect("only one tool call is expected");
                    Box::pin(async move {
                        let _signal = DropSignal(Some(dropped_tx));
                        entered.notify_one();
                        futures::future::pending::<Result<crate::server::ErasedResponse, Status>>()
                            .await
                    })
                }
            }))
            .unwrap();
        server
            .connect_http(
                &reqwest::Client::new(),
                reqwest::Url::parse("https://example.test").unwrap(),
            )
            .unwrap();

        let (mut input, session_input) = tokio::io::duplex(4096);
        let (session_output, mut output) = tokio::io::duplex(4096);
        let session = tokio::spawn(serve_mcp_session(
            server,
            session_input,
            session_output,
            CancellationToken::new(),
        ));
        input
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": "cancel-me",
                        "method": "tools/call",
                        "params": {
                            "name": "greet.v1.GreetService.Greet",
                            "arguments": {"name": "slow"},
                        },
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        input
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": {"requestId": "cancel-me"},
                    })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        input.shutdown().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), session)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx)
            .await
            .unwrap()
            .unwrap();

        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }
}
