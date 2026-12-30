//! Modern MCP Streamable HTTP validation and result decoration.

use super::mcp::MCP_PROTOCOL_VERSION;
use crate::server::Server;
use base64::Engine;
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};

pub(crate) const VERSION: &str = "2026-07-28";
const VERSION_HEADER: &str = "mcp-protocol-version";
const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";

fn metadata(message: &Value) -> Option<&Map<String, Value>> {
    message.pointer("/params/_meta").and_then(Value::as_object)
}

pub(crate) fn is_request(headers: &HeaderMap, message: &Value) -> bool {
    headers
        .get_all(VERSION_HEADER)
        .iter()
        .any(|value| value == VERSION)
        || metadata(message).is_some_and(|meta| meta.contains_key(VERSION_META))
        || message.get("method").and_then(Value::as_str) == Some("server/discover")
        || (headers
            .get(VERSION_HEADER)
            .is_none_or(|value| value != MCP_PROTOCOL_VERSION)
            && headers.contains_key(METHOD_HEADER))
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    (!value.is_empty() && value.trim() == value && values.next().is_none()).then_some(value)
}

fn is_name_header_matching(headers: &HeaderMap, name: &str) -> bool {
    let Some(header) = single_header(headers, NAME_HEADER) else {
        return false;
    };
    if let Some(encoded) = header
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="))
    {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .is_ok_and(|decoded| decoded == name.as_bytes());
    }
    header == name
}

pub(crate) fn immediate_reply(headers: &HeaderMap, message: &Value) -> Option<(StatusCode, Value)> {
    let (Some(method), Some(id)) = (
        message.get("method").and_then(Value::as_str),
        message.get("id"),
    ) else {
        return Some((
            StatusCode::BAD_REQUEST,
            json!({
                "jsonrpc": "2.0", "error": {"code": -32600, "message": "Expected an MCP request"}
            }),
        ));
    };
    let error = |status, code, description| {
        Some((
            status,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": description}}),
        ))
    };

    let version = single_header(headers, VERSION_HEADER);
    let meta = metadata(message);
    let body_version = meta
        .and_then(|meta| meta.get(VERSION_META))
        .and_then(Value::as_str);
    if version.is_none() || version != body_version {
        return error(
            StatusCode::BAD_REQUEST,
            -32020,
            "Invalid MCP-Protocol-Version header",
        );
    }
    if version != Some(VERSION) {
        return Some((
            StatusCode::BAD_REQUEST,
            json!({
                "jsonrpc": "2.0", "id": id,
                "error": {
                    "code": -32022, "message": "Unsupported protocol version",
                    "data": {"supported": [VERSION, MCP_PROTOCOL_VERSION], "requested": version},
                }
            }),
        ));
    }

    if single_header(headers, METHOD_HEADER) != Some(method) {
        return error(StatusCode::BAD_REQUEST, -32020, "Invalid Mcp-Method header");
    }
    let name_field = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    };
    if name_field.is_some_and(|field| {
        !message
            .get("params")
            .and_then(|params| params.get(field))
            .and_then(Value::as_str)
            .is_some_and(|name| is_name_header_matching(headers, name))
    }) {
        return error(StatusCode::BAD_REQUEST, -32020, "Invalid Mcp-Name header");
    }

    if meta
        .and_then(|meta| meta.get("io.modelcontextprotocol/clientInfo"))
        .is_some_and(|client| {
            !client.get("name").is_some_and(Value::is_string)
                || !client.get("version").is_some_and(Value::is_string)
        })
    {
        return error(StatusCode::BAD_REQUEST, -32602, "Invalid client metadata");
    }
    if !meta
        .and_then(|meta| meta.get("io.modelcontextprotocol/clientCapabilities"))
        .is_some_and(Value::is_object)
    {
        return error(
            StatusCode::BAD_REQUEST,
            -32602,
            "Expected MCP client capabilities",
        );
    }

    match method {
        "server/discover" => Some((
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"supportedVersions": [VERSION, MCP_PROTOCOL_VERSION], "capabilities": {"tools": {}}},
            }),
        )),
        "tools/list" | "tools/call" => None,
        _ => error(StatusCode::NOT_FOUND, -32601, "Method not found"),
    }
}

pub(crate) fn result_fields(server: &Server, method: &str) -> Map<String, Value> {
    let mut fields = Map::from_iter([
        ("resultType".into(), json!("complete")),
        (
            "_meta".into(),
            json!({
                "io.modelcontextprotocol/serverInfo": {
                    "name": server.mcp_server_name(),
                    "version": server.mcp_server_version(),
                }
            }),
        ),
    ]);
    if matches!(method, "server/discover" | "tools/list") {
        fields.insert("ttlMs".into(), json!(0));
        fields.insert("cacheScope".into(), json!("private"));
    }
    fields
}

pub(crate) fn decorate(mut response: Value, fields: Option<Map<String, Value>>) -> Value {
    if let Some(fields) = fields
        && let Some(result) = response.get_mut("result").and_then(Value::as_object_mut)
    {
        result.extend(fields);
    }
    response
}
