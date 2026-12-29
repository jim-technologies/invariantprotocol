//! OpenAPI 3.1.0 JSON and AI-friendly `llms.txt` Markdown projections derived
//! directly from the registered `FileDescriptorSet` and `source_code_info`.

use crate::projections::mcp_discovery::{
    MAX_LAZY_SUMMARY_CHARS, McpDiscoveryMode, enrich_schema_with_protovalidate,
    first_sentence_summary,
};
use crate::schema::SchemaGen;
use crate::server::{SERVER_NAME, SERVER_VERSION, Server, Tool};
use http::HeaderName;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use tonic::Status;

const OPENAPI_VERSION: &str = "3.1.0";
const JSON_SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";
const MAX_LLMS_PREVIEW_FIELDS: usize = 8;

/// Configuration for generating OpenAPI 3.1.0 JSON and `llms.txt` Markdown
/// documentation from a [`Server`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenApiConfig {
    /// Human-readable API title (`info.title` and `# <title>`).
    pub title: String,
    /// API version (`info.version`).
    pub version: String,
    /// Optional overview description (`info.description` and `llms.txt` summary).
    pub description: Option<String>,
    /// Optional server base URLs (`servers[].url`).
    pub server_urls: Vec<String>,
    /// Emit `BearerAuth` HTTP bearer security scheme (default `true`).
    pub include_bearer_auth: bool,
    /// Optional API-key header name (e.g. `Some("Acme-Api-Key")`).
    pub include_api_key_header: Option<String>,
    /// Optional workspace scoping header name (e.g. `Some("Acme-Workspace-Id")`).
    pub include_workspace_header: Option<String>,
}

impl Default for OpenApiConfig {
    fn default() -> Self {
        Self {
            title: SERVER_NAME.to_string(),
            version: SERVER_VERSION.to_string(),
            description: None,
            server_urls: Vec::new(),
            include_bearer_auth: true,
            include_api_key_header: None,
            include_workspace_header: None,
        }
    }
}

impl OpenApiConfig {
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            version: version.into(),
            ..Default::default()
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_server_url(mut self, url: impl Into<String>) -> Self {
        self.server_urls.push(url.into());
        self
    }

    pub fn with_server_urls(mut self, urls: impl IntoIterator<Item = String>) -> Self {
        self.server_urls = urls.into_iter().collect();
        self
    }

    pub fn with_bearer_auth(mut self, enabled: bool) -> Self {
        self.include_bearer_auth = enabled;
        self
    }

    pub fn with_api_key_header(mut self, header: impl Into<String>) -> Self {
        self.include_api_key_header = Some(header.into());
        self
    }

    pub fn with_workspace_header(mut self, header: impl Into<String>) -> Self {
        self.include_workspace_header = Some(header.into());
        self
    }

    pub(crate) fn validate(self) -> Result<Self, Status> {
        if self.title.trim().is_empty() {
            return Err(Status::invalid_argument(
                "OpenApiConfig.title must be non-empty",
            ));
        }
        if self.version.trim().is_empty() {
            return Err(Status::invalid_argument(
                "OpenApiConfig.version must be non-empty",
            ));
        }
        if let Some(header) = self.include_api_key_header.as_deref() {
            validate_header_name("include_api_key_header", header)?;
        }
        if let Some(header) = self.include_workspace_header.as_deref() {
            validate_header_name("include_workspace_header", header)?;
        }
        Ok(self)
    }
}

fn validate_header_name(field: &str, name: &str) -> Result<(), Status> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()).is_err()
    {
        return Err(Status::invalid_argument(format!(
            "OpenApiConfig.{field} {name:?} must be a valid HTTP header name"
        )));
    }
    Ok(())
}

/// Generate a deterministic **OpenAPI 3.1.0** document for all visible
/// registered unary RPCs on `server`.
pub fn openapi_spec(server: &Server, config: &OpenApiConfig) -> Value {
    let parsed = server.parsed();
    let schema_gen = SchemaGen::new(parsed);
    let tools = server.tools_snapshot();

    let mut paths: BTreeMap<String, Value> = BTreeMap::new();
    let mut schemas: BTreeMap<String, Value> = BTreeMap::new();
    let mut active_services: BTreeMap<String, String> = BTreeMap::new();

    schemas.insert("ConnectError".into(), connect_error_schema());
    schemas.insert("ConnectErrorDetail".into(), connect_error_detail_schema());

    for tool in &tools {
        if tool.server_streaming {
            continue;
        }
        active_services
            .entry(tool.service_full_name.clone())
            .or_insert_with(|| {
                parsed
                    .services
                    .get(&tool.service_full_name)
                    .map(|info| info.comment.clone())
                    .unwrap_or_default()
            });

        schemas.entry(tool.input_type.clone()).or_insert_with(|| {
            let mut schema = tool.input_schema.clone();
            enrich_schema_with_protovalidate(&tool.input_desc, &mut schema);
            schema
        });
        schemas.entry(tool.output_type.clone()).or_insert_with(|| {
            let mut schema = schema_gen.message_to_schema(&tool.output_type);
            if let Some(output_desc) = parsed.pool.get_message_by_name(&tool.output_type) {
                enrich_schema_with_protovalidate(&output_desc, &mut schema);
            }
            schema
        });

        let path = format!("/{}/{}", tool.service_full_name, tool.method_name);
        paths.insert(path, connect_unary_path_item(tool, config));
    }

    let mut info = Map::new();
    info.insert("title".into(), Value::String(config.title.clone()));
    info.insert("version".into(), Value::String(config.version.clone()));
    if let Some(description) = config
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        info.insert("description".into(), Value::String(description.to_string()));
    }

    let mut root = Map::new();
    root.insert("openapi".into(), Value::String(OPENAPI_VERSION.into()));
    root.insert(
        "jsonSchemaDialect".into(),
        Value::String(JSON_SCHEMA_DIALECT.into()),
    );
    root.insert("info".into(), Value::Object(info));

    if !config.server_urls.is_empty() {
        let servers = config
            .server_urls
            .iter()
            .map(|url| json!({"url": url}))
            .collect();
        root.insert("servers".into(), Value::Array(servers));
    }

    let mut security_schemes: BTreeMap<String, Value> = BTreeMap::new();
    let mut security_requirements: Vec<Value> = Vec::new();
    if config.include_bearer_auth {
        security_schemes.insert(
            "BearerAuth".into(),
            json!({
                "type": "http",
                "scheme": "bearer",
            }),
        );
        security_requirements.push(json!({"BearerAuth": []}));
    }
    if let Some(api_key_header) = config
        .include_api_key_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        security_schemes.insert(
            "ApiKeyAuth".into(),
            json!({
                "type": "apiKey",
                "in": "header",
                "name": api_key_header,
            }),
        );
        security_requirements.push(json!({"ApiKeyAuth": []}));
    }
    if !security_requirements.is_empty() {
        root.insert("security".into(), Value::Array(security_requirements));
    }

    if !active_services.is_empty() {
        let tags = active_services
            .into_iter()
            .map(|(name, comment)| {
                let mut tag = Map::new();
                tag.insert("name".into(), Value::String(name));
                let trimmed = comment.trim();
                if !trimmed.is_empty() {
                    tag.insert("description".into(), Value::String(trimmed.to_string()));
                }
                Value::Object(tag)
            })
            .collect();
        root.insert("tags".into(), Value::Array(tags));
    }

    root.insert("paths".into(), btree_to_json_object(paths));

    let mut components = Map::new();
    components.insert("schemas".into(), btree_to_json_object(schemas));
    if !security_schemes.is_empty() {
        components.insert(
            "securitySchemes".into(),
            btree_to_json_object(security_schemes),
        );
    }
    if let Some(workspace_header) = config
        .include_workspace_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut parameters = BTreeMap::new();
        parameters.insert(
            "WorkspaceHeader".into(),
            json!({
                "name": workspace_header,
                "in": "header",
                "required": false,
                "description": "Optional workspace identifier scoping the RPC request.",
                "schema": {"type": "string"},
            }),
        );
        components.insert("parameters".into(), btree_to_json_object(parameters));
    }
    root.insert("components".into(), Value::Object(components));

    Value::Object(root)
}

fn connect_unary_path_item(tool: &Tool, config: &OpenApiConfig) -> Value {
    let summary = if tool.description.trim().is_empty() || tool.description == tool.name {
        tool.method_name.clone()
    } else {
        first_sentence_summary(&tool.description, MAX_LAZY_SUMMARY_CHARS)
    };

    let mut op = Map::new();
    op.insert("operationId".into(), Value::String(tool.name.clone()));
    op.insert(
        "tags".into(),
        Value::Array(vec![Value::String(tool.service_full_name.clone())]),
    );
    op.insert("summary".into(), Value::String(summary));
    if !tool.description.trim().is_empty() && tool.description != tool.name {
        op.insert(
            "description".into(),
            Value::String(tool.description.clone()),
        );
    }

    if config
        .include_workspace_header
        .as_deref()
        .is_some_and(|header| !header.trim().is_empty())
    {
        op.insert(
            "parameters".into(),
            json!([{"$ref": "#/components/parameters/WorkspaceHeader"}]),
        );
    }

    op.insert(
        "requestBody".into(),
        json!({
            "required": true,
            "content": {
                "application/json": {
                    "schema": {
                        "$ref": format!("#/components/schemas/{}", tool.input_type)
                    }
                }
            }
        }),
    );

    let mut responses = BTreeMap::new();
    responses.insert(
        "200".into(),
        json!({
            "description": "Successful ConnectRPC response.",
            "content": {
                "application/json": {
                    "schema": {
                        "$ref": format!("#/components/schemas/{}", tool.output_type)
                    }
                }
            }
        }),
    );
    for (status, description) in [
        (
            "400",
            "Bad request (`invalid_argument`, `failed_precondition`, or `out_of_range`).",
        ),
        ("401", "Authentication required (`unauthenticated`)."),
        ("403", "Permission denied (`permission_denied`)."),
        ("404", "Resource or method not found (`not_found`)."),
        ("409", "Conflict (`already_exists` or `aborted`)."),
        (
            "429",
            "Rate limit or payload budget exceeded (`resource_exhausted`).",
        ),
        (
            "500",
            "Internal server error (`internal`, `unknown`, or `data_loss`).",
        ),
        ("503", "Service unavailable (`unavailable`)."),
        ("504", "Gateway timeout (`deadline_exceeded`)."),
    ] {
        responses.insert(
            status.into(),
            json!({
                "description": description,
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ConnectError"}
                    }
                }
            }),
        );
    }
    op.insert("responses".into(), btree_to_json_object(responses));

    let mut item = Map::new();
    item.insert("post".into(), Value::Object(op));
    Value::Object(item)
}

fn connect_error_schema() -> Value {
    json!({
        "type": "object",
        "description": "Canonical ConnectRPC unary error payload.",
        "properties": {
            "code": {
                "type": "string",
                "description": "ConnectRPC canonical error code.",
                "enum": [
                    "canceled",
                    "unknown",
                    "invalid_argument",
                    "deadline_exceeded",
                    "not_found",
                    "already_exists",
                    "permission_denied",
                    "resource_exhausted",
                    "failed_precondition",
                    "aborted",
                    "out_of_range",
                    "unimplemented",
                    "internal",
                    "unavailable",
                    "data_loss",
                    "unauthenticated"
                ]
            },
            "message": {
                "type": "string",
                "description": "Human-readable error message."
            },
            "details": {
                "type": "array",
                "description": "Optional structured protobuf error details.",
                "items": {"$ref": "#/components/schemas/ConnectErrorDetail"}
            }
        },
        "required": ["code", "message"],
        "additionalProperties": false
    })
}

fn connect_error_detail_schema() -> Value {
    json!({
        "type": "object",
        "description": "Single protobuf error detail attached to a ConnectError.",
        "properties": {
            "type": {
                "type": "string",
                "description": "Fully-qualified protobuf message type name (e.g. google.rpc.BadRequest)."
            },
            "value": {
                "type": "string",
                "contentEncoding": "base64",
                "description": "Standard unpadded base64-encoded protobuf message bytes."
            }
        },
        "required": ["type", "value"],
        "additionalProperties": false
    })
}

fn btree_to_json_object(entries: BTreeMap<String, Value>) -> Value {
    let mut map = Map::with_capacity(entries.len());
    for (key, value) in entries {
        map.insert(key, value);
    }
    Value::Object(map)
}

/// Generate crisp, AI-friendly `llms.txt` Markdown documentation for all
/// visible registered services and RPCs on `server`.
pub fn llms_txt(server: &Server, config: &OpenApiConfig) -> String {
    let parsed = server.parsed();
    let tools = server.tools_snapshot();
    let mut grouped: BTreeMap<String, Vec<Arc<Tool>>> = BTreeMap::new();
    for tool in &tools {
        grouped
            .entry(tool.service_full_name.clone())
            .or_default()
            .push(tool.clone());
    }
    for service_tools in grouped.values_mut() {
        service_tools.sort_by(|a, b| a.method_name.cmp(&b.method_name));
    }

    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "# {}", config.title);
    let _ = writeln!(out);

    let overview = config
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("ConnectRPC and MCP API surface generated from canonical protobuf contracts.");
    let _ = writeln!(out, "> {overview} (v{})", config.version);
    let _ = writeln!(out);

    if !config.server_urls.is_empty() {
        let _ = writeln!(out, "## Base URLs");
        for url in &config.server_urls {
            let _ = writeln!(out, "- `{url}`");
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## Authentication & Headers");
    if config.include_bearer_auth {
        let _ = writeln!(out, "- `Authorization: Bearer <token>`");
    }
    if let Some(api_key_header) = config
        .include_api_key_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "- `{api_key_header}: <api-key>`");
    }
    if let Some(workspace_header) = config
        .include_workspace_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "- `{workspace_header}: <workspace-id>`");
    }
    let _ = writeln!(
        out,
        "- `Connect-Protocol-Version: 1` (`-H \"Connect-Protocol-Version: 1\"`) for ConnectRPC v1 requests"
    );
    let _ = writeln!(
        out,
        "- `Content-Type: application/json` for unary ConnectRPC JSON (`application/proto` for binary protobuf)"
    );
    let _ = writeln!(out);

    let sample_url = config
        .server_urls
        .first()
        .map(|url| url.trim_end_matches('/'))
        .unwrap_or("https://api.example.com");
    let sample_path = tools
        .iter()
        .find(|tool| !tool.server_streaming)
        .map(|tool| format!("/{}/{}", tool.service_full_name, tool.method_name))
        .unwrap_or_else(|| "/package.Service/Method".to_string());

    let _ = writeln!(out, "## ConnectRPC Call Pattern");
    let _ = writeln!(
        out,
        "Invoke any unary RPC with `POST /<package.Service>/<Method>` and a JSON request payload:"
    );
    let _ = writeln!(out, "```bash");
    let _ = writeln!(out, "curl -sS -X POST \"{sample_url}{sample_path}\" \\");
    let _ = writeln!(out, "  -H \"Content-Type: application/json\" \\");
    let _ = writeln!(out, "  -H \"Connect-Protocol-Version: 1\" \\");
    if config.include_bearer_auth {
        let _ = writeln!(out, "  -H \"Authorization: Bearer $TOKEN\" \\");
    }
    if let Some(api_key_header) = config
        .include_api_key_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "  -H \"{api_key_header}: $API_KEY\" \\");
    }
    if let Some(workspace_header) = config
        .include_workspace_header
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(out, "  -H \"{workspace_header}: $WORKSPACE_ID\" \\");
    }
    let _ = writeln!(out, "  -d '{{}}'");
    let _ = writeln!(out, "```");
    let _ = writeln!(out, "- OpenAPI 3.1 JSON: `GET /openapi.json`");
    let _ = writeln!(
        out,
        "- Protobuf FileDescriptorSet: `GET /__invariant/descriptor.binpb`"
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## MCP Tool Discovery");
    match server.mcp_discovery_mode() {
        McpDiscoveryMode::Lazy(lazy) => {
            let search = lazy.search_tool_name();
            let describe = lazy.describe_tool_name();
            let invoke = lazy.invoke_tool_name();
            let _ = writeln!(
                out,
                "Progressive 3-tier lazy MCP discovery is enabled over `POST /mcp` (`{search}` -> `{describe}` -> `{invoke}`):"
            );
            let _ = writeln!(
                out,
                "1. `{search}` — BM25 search across all {} visible RPCs (`query`, optional `service`, `limit <= 25`).",
                tools.len()
            );
            let _ = writeln!(
                out,
                "2. `{describe}` — fetch full JSON Schemas and validation rules for `1..={}` tool names.",
                lazy.max_describe_batch
            );
            let _ = writeln!(
                out,
                "3. `{invoke}` — call any discovered RPC (`tool_name`, `arguments`) through the standard auth and validation pipeline."
            );
            let visible_pins: Vec<&str> = lazy
                .pinned_tools
                .iter()
                .filter(|name| server.tool(name).is_some())
                .map(String::as_str)
                .collect();
            if !visible_pins.is_empty() {
                let _ = writeln!(
                    out,
                    "- Pinned tools exposed directly in `tools/list`: {}",
                    visible_pins
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        McpDiscoveryMode::Full => {
            let _ = writeln!(
                out,
                "Full MCP catalog mode is active over `POST /mcp` (`tools/list` exposes all {} visible tools directly).",
                tools.len()
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Services & RPCs");
    if grouped.is_empty() {
        let _ = writeln!(out, "No visible RPCs registered.");
        return out;
    }

    for (service_name, service_tools) in grouped {
        let _ = writeln!(out);
        let _ = writeln!(out, "### `{service_name}`");
        if let Some(service_info) = parsed.services.get(&service_name)
            && !service_info.comment.trim().is_empty()
        {
            let _ = writeln!(
                out,
                "{}",
                first_sentence_summary(&service_info.comment, MAX_LAZY_SUMMARY_CHARS)
            );
        }
        let _ = writeln!(out);
        for tool in service_tools {
            let summary = if tool.description.trim().is_empty() || tool.description == tool.name {
                tool.method_name.clone()
            } else {
                first_sentence_summary(&tool.description, MAX_LAZY_SUMMARY_CHARS)
            };
            let stream_tag = if tool.server_streaming {
                " *(server-streaming, `application/connect+json`)*"
            } else {
                ""
            };
            let fields_note = key_request_fields_summary(&tool);
            let _ = writeln!(
                out,
                "- `POST /{}/{}`{stream_tag} — {summary}{fields_note}",
                tool.service_full_name, tool.method_name
            );
        }
    }

    out
}

fn key_request_fields_summary(tool: &Tool) -> String {
    let Some(properties) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return String::new();
    };
    if properties.is_empty() {
        return String::new();
    }
    let required: std::collections::BTreeSet<&str> = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let mut names: Vec<String> = properties
        .keys()
        .map(|name| {
            if required.contains(name.as_str()) {
                format!("`{name}*`")
            } else {
                format!("`{name}`")
            }
        })
        .collect();
    names.sort();
    let truncated = names.len() > MAX_LLMS_PREVIEW_FIELDS;
    names.truncate(MAX_LLMS_PREVIEW_FIELDS);
    if truncated {
        names.push("...".to_string());
    }
    format!(" (fields: {})", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_empty_metadata_and_invalid_headers() {
        assert_eq!(
            OpenApiConfig::new("", "1.0.0")
                .validate()
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            OpenApiConfig::new("API", " ")
                .validate()
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            OpenApiConfig::new("API", "1.0.0")
                .with_api_key_header("bad\nheader")
                .validate()
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            OpenApiConfig::new("API", "1.0.0")
                .with_workspace_header(" spaced ")
                .validate()
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        let valid = OpenApiConfig::new("Acme API", "1.0.0")
            .with_description("Canonical service API")
            .with_server_url("https://api.example.com")
            .with_api_key_header("Acme-Api-Key")
            .with_workspace_header("Acme-Workspace-Id")
            .validate()
            .unwrap();
        assert!(valid.include_bearer_auth);
        assert_eq!(
            valid.include_workspace_header.as_deref(),
            Some("Acme-Workspace-Id")
        );
    }
}
