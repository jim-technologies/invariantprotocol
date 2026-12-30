//! Progressive 3-tier lazy MCP tool discovery (`_search`, `_describe`, `_invoke`).
//!
//! When a server exposes hundreds or thousands of RPCs, emitting every full JSON
//! Schema in `tools/list` bloats the initial LLM prompt. [`McpDiscoveryMode::Lazy`]
//! replaces that list with three compact discovery meta-tools plus any explicitly
//! pinned tools, while direct `tools/call` remains available for every visible tool.

use crate::descriptor::ParsedDescriptor;
use crate::errors::error_payload;
use crate::projections::mcp::MCP_PROTOCOL_VERSION;
use crate::schema::SchemaGen;
use crate::server::{ProjectionContext, Server, Tool};
use futures::future::BoxFuture;
use http::{Extensions, HeaderName, HeaderValue};
use parking_lot::RwLock;
use prost_reflect::DynamicMessage;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tonic::Status;
use tonic::metadata::MetadataMap;

pub const DEFAULT_LAZY_SEARCH_LIMIT: usize = 8;
pub const MAX_LAZY_SEARCH_LIMIT: usize = 25;
pub const MAX_CONFIGURABLE_SEARCH_LIMIT: usize = 100;
pub const DEFAULT_LAZY_DESCRIBE_BATCH: usize = 10;
pub const MAX_LAZY_DESCRIBE_BATCH: usize = 20;
pub const DEFAULT_LAZY_META_TOOL_PREFIX: &str = "invariant_tools";
pub const MAX_LAZY_QUERY_CHARS: usize = 512;
pub const MAX_LAZY_QUERY_TERMS: usize = 32;
pub const MAX_LAZY_SERVICE_FILTER_CHARS: usize = 256;
pub const MAX_LAZY_TOOL_NAME_CHARS: usize = 512;
pub const MAX_LAZY_SUMMARY_CHARS: usize = 200;

const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;

/// Per-call context passed to MCP hooks and custom tools.
#[derive(Clone, Default)]
pub struct McpCallContext {
    pub metadata: MetadataMap,
    pub extensions: Extensions,
    pub projection: Option<ProjectionContext>,
}

/// Async handler for a custom [`McpTool`].
pub type McpToolHandler =
    Arc<dyn Fn(Value, McpCallContext) -> BoxFuture<'static, Result<Value, Status>> + Send + Sync>;

/// Custom MCP tool registered alongside projected protobuf RPC tools.
#[derive(Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub handler: McpToolHandler,
}

impl std::fmt::Debug for McpTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("input_schema", &self.input_schema)
            .finish_non_exhaustive()
    }
}

impl McpTool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: McpToolHandler,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            handler,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Status> {
        let trimmed = self.name.trim();
        if trimmed.is_empty() || trimmed != self.name {
            return Err(Status::invalid_argument(format!(
                "MCP tool name {:?} must be a non-empty trimmed string",
                self.name
            )));
        }
        if !self.input_schema.is_object() {
            return Err(Status::invalid_argument(format!(
                "MCP tool {:?} input_schema must be a JSON object",
                self.name
            )));
        }
        Ok(())
    }

    pub(crate) fn catalog_entry(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

/// Context passed to [`McpConfig::before_invoke`] before RPC execution.
pub struct McpInvokeRequest {
    pub tool: Arc<Tool>,
    pub request: DynamicMessage,
    pub arguments: Value,
    pub extra_params: BTreeMap<String, Value>,
    pub context: McpCallContext,
    pub via_lazy_invoke: bool,
}

pub type McpToolFilter = Arc<dyn Fn(&Tool, &McpCallContext) -> bool + Send + Sync>;
pub type McpToolMetadataProvider = Arc<dyn Fn(&Tool) -> BTreeMap<String, Value> + Send + Sync>;
pub type McpBeforeInvokeHook = Arc<
    dyn Fn(McpInvokeRequest) -> BoxFuture<'static, Result<Option<Value>, Status>> + Send + Sync,
>;
pub type McpResultFormatter = Arc<dyn Fn(&Tool, Value, &McpCallContext) -> Value + Send + Sync>;
pub type McpErrorFormatter = Arc<dyn Fn(&Status, &McpCallContext) -> Status + Send + Sync>;

/// Configuration for [`McpDiscoveryMode::Lazy`] progressive 3-tier MCP tool discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyMcpConfig {
    /// Small set of registered tool names still exposed directly in MCP `tools/list`
    /// alongside the 3 discovery meta-tools.
    pub pinned_tools: Vec<String>,
    /// Default maximum number of results returned by `<prefix>_search` when `limit`
    /// is omitted (default `8`, capped by `max_search_limit`).
    pub default_search_limit: usize,
    /// Maximum number of results returned by `<prefix>_search` (default `25`,
    /// configurable up to `100`).
    pub max_search_limit: usize,
    /// Maximum number of tools accepted per `<prefix>_describe` batch
    /// (default `10`, hard-capped to `1..=20`).
    pub max_describe_batch: usize,
    /// Prefix for the 3 discovery meta-tools (`<prefix>_search`, `<prefix>_describe`,
    /// `<prefix>_invoke`). Must match `^[a-z][a-z0-9_]{0,31}$` (default `"invariant_tools"`).
    pub meta_tool_prefix: String,
    /// Allow `_describe` and `_invoke` to resolve unambiguous short method names.
    pub allow_short_method_names: bool,
    /// Include `outputSchema` and `output_description` in `_describe` responses (default `true`).
    pub include_output_schema: bool,
    /// Enrich `_describe` schemas with `buf.validate` constraints (default `true`).
    pub enrich_protovalidate: bool,
    /// Extra JSON Schema properties exposed on `<prefix>_search` and matched against `tool_metadata`.
    pub extra_search_filters: BTreeMap<String, Value>,
    /// Extra JSON Schema properties exposed on `<prefix>_invoke` and forwarded to `before_invoke`.
    pub extra_invoke_properties: BTreeMap<String, Value>,
}

impl Default for LazyMcpConfig {
    fn default() -> Self {
        Self {
            pinned_tools: Vec::new(),
            default_search_limit: DEFAULT_LAZY_SEARCH_LIMIT,
            max_search_limit: MAX_LAZY_SEARCH_LIMIT,
            max_describe_batch: DEFAULT_LAZY_DESCRIBE_BATCH,
            meta_tool_prefix: DEFAULT_LAZY_META_TOOL_PREFIX.to_string(),
            allow_short_method_names: false,
            include_output_schema: true,
            enrich_protovalidate: true,
            extra_search_filters: BTreeMap::new(),
            extra_invoke_properties: BTreeMap::new(),
        }
    }
}

/// Controls how registered RPC tools are surfaced through MCP `tools/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum McpDiscoveryMode {
    /// Emit every projected tool and its full JSON Schema in `tools/list` (default).
    #[default]
    Full,
    /// Emit only 3 compact discovery meta-tools (`<prefix>_search`, `<prefix>_describe`,
    /// `<prefix>_invoke`) plus any explicitly configured `pinned_tools`.
    Lazy(LazyMcpConfig),
}

/// Unified MCP configuration shared by stdio and Streamable HTTP projections.
#[derive(Clone)]
pub struct McpConfig {
    pub discovery_mode: McpDiscoveryMode,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub instructions: Option<String>,
    pub supported_protocol_versions: Vec<String>,
    pub extra_tools: Vec<McpTool>,
    pub tool_filter: Option<McpToolFilter>,
    pub tool_metadata: Option<McpToolMetadataProvider>,
    pub before_invoke: Option<McpBeforeInvokeHook>,
    pub result_formatter: Option<McpResultFormatter>,
    pub error_formatter: Option<McpErrorFormatter>,
    pub require_event_stream_accept: bool,
    pub require_protocol_version_header: bool,
    pub response_headers: Vec<(String, String)>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            discovery_mode: McpDiscoveryMode::Full,
            server_name: None,
            server_version: None,
            instructions: None,
            supported_protocol_versions: vec![MCP_PROTOCOL_VERSION.to_string()],
            extra_tools: Vec::new(),
            tool_filter: None,
            tool_metadata: None,
            before_invoke: None,
            result_formatter: None,
            error_formatter: None,
            require_event_stream_accept: true,
            require_protocol_version_header: true,
            response_headers: Vec::new(),
        }
    }
}

impl std::fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpConfig")
            .field("discovery_mode", &self.discovery_mode)
            .field("server_name", &self.server_name)
            .field("server_version", &self.server_version)
            .field("instructions", &self.instructions)
            .field(
                "supported_protocol_versions",
                &self.supported_protocol_versions,
            )
            .field("extra_tools_count", &self.extra_tools.len())
            .field("has_tool_filter", &self.tool_filter.is_some())
            .field("has_tool_metadata", &self.tool_metadata.is_some())
            .field("has_before_invoke", &self.before_invoke.is_some())
            .field("has_result_formatter", &self.result_formatter.is_some())
            .field("has_error_formatter", &self.error_formatter.is_some())
            .field(
                "require_event_stream_accept",
                &self.require_event_stream_accept,
            )
            .field(
                "require_protocol_version_header",
                &self.require_protocol_version_header,
            )
            .field("response_headers", &self.response_headers)
            .finish()
    }
}

impl McpConfig {
    pub(crate) fn validate_and_normalize(mut self) -> Result<Self, Status> {
        self.discovery_mode = match self.discovery_mode {
            McpDiscoveryMode::Full => McpDiscoveryMode::Full,
            McpDiscoveryMode::Lazy(lazy) => McpDiscoveryMode::Lazy(lazy.validate_and_normalize()?),
        };

        let mut versions = Vec::new();
        let mut seen_versions = BTreeSet::new();
        for raw in std::mem::take(&mut self.supported_protocol_versions) {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() && seen_versions.insert(trimmed.clone()) {
                versions.push(trimmed);
            }
        }
        if versions.is_empty() {
            return Err(Status::invalid_argument(
                "supported_protocol_versions must contain at least one protocol version",
            ));
        }
        self.supported_protocol_versions = versions;

        let lazy_cfg = match &self.discovery_mode {
            McpDiscoveryMode::Lazy(cfg) => Some(cfg),
            McpDiscoveryMode::Full => None,
        };

        let mut seen_extra = BTreeSet::new();
        for tool in &self.extra_tools {
            tool.validate()?;
            if !seen_extra.insert(tool.name.clone()) {
                return Err(Status::invalid_argument(format!(
                    "duplicate extra MCP tool name {:?}",
                    tool.name
                )));
            }
            if let Some(cfg) = lazy_cfg
                && cfg.match_meta_tool(&tool.name).is_some()
            {
                return Err(Status::invalid_argument(format!(
                    "extra MCP tool {:?} conflicts with a discovery meta-tool",
                    tool.name
                )));
            }
        }

        let mut normalized_headers = Vec::new();
        for (raw_name, value) in std::mem::take(&mut self.response_headers) {
            let name = raw_name.trim().to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            if HeaderName::from_bytes(name.as_bytes()).is_err()
                || HeaderValue::from_str(&value).is_err()
            {
                return Err(Status::invalid_argument(format!(
                    "invalid MCP response header ({raw_name:?}, {value:?})"
                )));
            }
            normalized_headers.push((name, value));
        }
        self.response_headers = normalized_headers;

        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LazyMetaTool {
    Search,
    Describe,
    Invoke,
}

impl LazyMcpConfig {
    pub(crate) fn validate_and_normalize(mut self) -> Result<Self, Status> {
        if !is_valid_meta_tool_prefix(&self.meta_tool_prefix) {
            return Err(Status::invalid_argument(format!(
                "meta_tool_prefix {:?} must match ^[a-z][a-z0-9_]{{0,31}}$",
                self.meta_tool_prefix
            )));
        }
        self.max_search_limit = if self.max_search_limit == 0 {
            MAX_LAZY_SEARCH_LIMIT
        } else {
            self.max_search_limit.min(MAX_CONFIGURABLE_SEARCH_LIMIT)
        };
        self.default_search_limit = if self.default_search_limit == 0 {
            DEFAULT_LAZY_SEARCH_LIMIT.min(self.max_search_limit)
        } else {
            self.default_search_limit.min(self.max_search_limit)
        };
        self.max_describe_batch = if self.max_describe_batch == 0 {
            DEFAULT_LAZY_DESCRIBE_BATCH
        } else {
            self.max_describe_batch.min(MAX_LAZY_DESCRIBE_BATCH)
        };

        let mut seen = BTreeSet::new();
        let raw_pinned = std::mem::take(&mut self.pinned_tools);
        let mut pinned = Vec::with_capacity(raw_pinned.len());
        for name in raw_pinned {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed != name {
                return Err(Status::invalid_argument(format!(
                    "pinned_tools entry {name:?} must be a non-empty trimmed tool name"
                )));
            }
            if self.match_meta_tool(&name).is_some() {
                return Err(Status::invalid_argument(format!(
                    "pinned_tools entry {name:?} conflicts with a discovery meta-tool"
                )));
            }
            if seen.insert(name.clone()) {
                pinned.push(name);
            }
        }
        self.pinned_tools = pinned;

        for (key, schema) in &self.extra_search_filters {
            if key.is_empty() || matches!(key.as_str(), "query" | "service" | "limit") {
                return Err(Status::invalid_argument(format!(
                    "extra_search_filters key {key:?} is empty or conflicts with a built-in parameter"
                )));
            }
            if !schema.is_object() {
                return Err(Status::invalid_argument(format!(
                    "extra_search_filters[{key:?}] schema must be a JSON object"
                )));
            }
        }
        for (key, schema) in &self.extra_invoke_properties {
            if key.is_empty() || matches!(key.as_str(), "tool_name" | "arguments") {
                return Err(Status::invalid_argument(format!(
                    "extra_invoke_properties key {key:?} is empty or conflicts with a built-in parameter"
                )));
            }
            if !schema.is_object() {
                return Err(Status::invalid_argument(format!(
                    "extra_invoke_properties[{key:?}] schema must be a JSON object"
                )));
            }
        }
        Ok(self)
    }

    pub(crate) fn search_tool_name(&self) -> String {
        format!("{}_search", self.meta_tool_prefix)
    }

    pub(crate) fn describe_tool_name(&self) -> String {
        format!("{}_describe", self.meta_tool_prefix)
    }

    pub(crate) fn invoke_tool_name(&self) -> String {
        format!("{}_invoke", self.meta_tool_prefix)
    }

    pub(crate) fn match_meta_tool(&self, name: &str) -> Option<LazyMetaTool> {
        let suffix = name.strip_prefix(&self.meta_tool_prefix)?;
        match suffix {
            "_search" => Some(LazyMetaTool::Search),
            "_describe" => Some(LazyMetaTool::Describe),
            "_invoke" => Some(LazyMetaTool::Invoke),
            _ => None,
        }
    }
}

fn is_valid_meta_tool_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

pub(crate) fn lazy_tool_catalog(
    server: &Server,
    config: &LazyMcpConfig,
    context: Option<&McpCallContext>,
) -> Vec<Value> {
    let mut search_props = Map::new();
    search_props.insert(
        "query".into(),
        json!({
            "type": "string",
            "description": "Search keywords (empty string lists tools alphabetically).",
            "maxLength": MAX_LAZY_QUERY_CHARS
        }),
    );
    search_props.insert(
        "service".into(),
        json!({"type": "string", "description": "Optional service filter."}),
    );
    search_props.insert(
        "limit".into(),
        json!({
            "type": "integer",
            "description": "Max matches to return.",
            "minimum": 1,
            "maximum": config.max_search_limit
        }),
    );
    for (key, prop_schema) in &config.extra_search_filters {
        search_props.insert(key.clone(), prop_schema.clone());
    }

    let mut invoke_props = Map::new();
    invoke_props.insert(
        "tool_name".into(),
        json!({"type": "string", "description": "Registered tool name."}),
    );
    invoke_props.insert(
        "arguments".into(),
        json!({"type": "object", "description": "JSON request payload."}),
    );
    for (key, prop_schema) in &config.extra_invoke_properties {
        invoke_props.insert(key.clone(), prop_schema.clone());
    }

    let mut catalog = vec![
        json!({
            "name": config.search_tool_name(),
            "description": "Search registered RPC tools by keyword, service, or intent.",
            "inputSchema": {
                "type": "object",
                "properties": search_props,
                "additionalProperties": false
            }
        }),
        json!({
            "name": config.describe_tool_name(),
            "description": "Fetch full input/output JSON Schemas for specific tool names.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_names": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "maxItems": config.max_describe_batch,
                        "description": "Registered tool names to describe."
                    }
                },
                "required": ["tool_names"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": config.invoke_tool_name(),
            "description": "Invoke a discovered RPC tool by name with JSON arguments.",
            "inputSchema": {
                "type": "object",
                "properties": invoke_props,
                "required": ["tool_name"],
                "additionalProperties": false
            }
        }),
    ];

    let mcp_cfg = server.mcp_config();
    for pinned in &config.pinned_tools {
        if let Some(tool) = server.tool(pinned) {
            if let (Some(filter), Some(ctx)) = (&mcp_cfg.tool_filter, context)
                && !filter(&tool, ctx)
            {
                continue;
            }
            catalog.push(catalog_entry(&tool));
        }
    }
    for extra_tool in &mcp_cfg.extra_tools {
        catalog.push(extra_tool.catalog_entry());
    }
    catalog
}

fn catalog_entry(tool: &Tool) -> Value {
    let mut entry = Map::new();
    entry.insert("name".into(), Value::String(tool.name.clone()));
    entry.insert(
        "description".into(),
        Value::String(tool.description.clone()),
    );
    entry.insert("inputSchema".into(), tool.input_schema.clone());
    if tool.server_streaming {
        entry.insert("_meta".into(), json!({"streaming": true}));
    }
    Value::Object(entry)
}

// ---------- BM25 search index ----------

struct IndexedTool {
    name: String,
    name_lower: String,
    method_name: String,
    method_lower: String,
    service: String,
    service_lower: String,
    service_simple_lower: String,
    summary: String,
    metadata: BTreeMap<String, Value>,
    weighted_tf: BTreeMap<String, f64>,
    doc_len: f64,
}

/// Immutable, deterministic BM25 index over all visible projected tools, plus a
/// lazy per-tool cache for enriched `_describe` entries.
pub(crate) struct LazyToolIndex {
    docs: Vec<IndexedTool>,
    df: BTreeMap<String, usize>,
    avg_doc_len: f64,
    by_method: BTreeMap<String, Vec<String>>,
    tool_metadata: Option<McpToolMetadataProvider>,
    described_cache: RwLock<BTreeMap<(String, bool, bool), Arc<Value>>>,
}

impl LazyToolIndex {
    pub(crate) fn build(
        tools: &[Arc<Tool>],
        parsed: &ParsedDescriptor,
        tool_metadata: Option<McpToolMetadataProvider>,
    ) -> Self {
        let mut docs = Vec::with_capacity(tools.len());
        let mut df: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_method: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut total_len = 0.0_f64;

        for tool in tools {
            let mut weighted_tf: BTreeMap<String, f64> = BTreeMap::new();
            add_weighted_tokens(&mut weighted_tf, &tool.method_name, 3.0);
            add_weighted_tokens(&mut weighted_tf, &tool.service_full_name, 2.0);
            if tool.description != tool.name {
                add_weighted_tokens(&mut weighted_tf, &tool.description, 2.5);
            }
            if let Some(service_info) = parsed.services.get(&tool.service_full_name)
                && !service_info.comment.is_empty()
            {
                add_weighted_tokens(&mut weighted_tf, &service_info.comment, 1.0);
            }
            if let Some(message_info) = parsed.messages.get(&tool.input_type) {
                if !message_info.comment.is_empty() {
                    add_weighted_tokens(&mut weighted_tf, &message_info.comment, 0.5);
                }
                for field in &message_info.fields {
                    add_weighted_tokens(&mut weighted_tf, &field.name, 0.5);
                    if !field.comment.is_empty() {
                        add_weighted_tokens(&mut weighted_tf, &field.comment, 0.5);
                    }
                }
            }

            let metadata = tool_metadata
                .as_ref()
                .map(|provider| provider(tool))
                .unwrap_or_default();
            for value in metadata.values() {
                if let Some(text) = value.as_str()
                    && !text.is_empty()
                {
                    add_weighted_tokens(&mut weighted_tf, text, 1.0);
                }
            }

            let doc_len: f64 = weighted_tf.values().sum();
            total_len += doc_len;
            for term in weighted_tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }

            let summary = first_sentence_summary(&tool.description, MAX_LAZY_SUMMARY_CHARS);
            let service_lower = tool.service_full_name.to_ascii_lowercase();
            let service_simple_lower = service_lower
                .rsplit('.')
                .next()
                .unwrap_or(&service_lower)
                .to_string();
            docs.push(IndexedTool {
                name: tool.name.clone(),
                name_lower: tool.name.to_ascii_lowercase(),
                method_name: tool.method_name.clone(),
                method_lower: tool.method_name.to_ascii_lowercase(),
                service: tool.service_full_name.clone(),
                service_lower,
                service_simple_lower,
                summary,
                metadata,
                weighted_tf,
                doc_len,
            });
            by_method
                .entry(tool.method_name.clone())
                .or_default()
                .push(tool.name.clone());
        }

        let avg_doc_len = if docs.is_empty() || total_len <= 0.0 {
            1.0
        } else {
            total_len / (docs.len() as f64)
        };
        Self {
            docs,
            df,
            avg_doc_len,
            by_method,
            tool_metadata,
            described_cache: RwLock::new(BTreeMap::new()),
        }
    }

    pub(crate) fn resolve_tool_name(
        &self,
        server: &Server,
        raw_name: &str,
        allow_short_method_names: bool,
        visible_names: Option<&BTreeSet<String>>,
    ) -> Result<Option<String>, Status> {
        let name = raw_name.trim();
        if server.tool(name).is_some() {
            if visible_names.is_some_and(|vis| !vis.contains(name)) {
                return Ok(None);
            }
            return Ok(Some(name.to_string()));
        }
        if !allow_short_method_names {
            return Ok(None);
        }
        let candidates: Vec<&String> = self
            .by_method
            .get(name)
            .into_iter()
            .flatten()
            .filter(|full_name| visible_names.is_none_or(|vis| vis.contains(*full_name)))
            .collect();
        match candidates.len() {
            0 => Ok(None),
            1 => Ok(Some(candidates[0].clone())),
            _ => {
                let mut sorted: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
                sorted.sort_unstable();
                Err(Status::invalid_argument(format!(
                    "ambiguous tool name {name:?}; specify one of: {}",
                    sorted.join(", ")
                )))
            }
        }
    }

    fn described_entry(
        &self,
        parsed: &ParsedDescriptor,
        tool: &Tool,
        include_output_schema: bool,
        enrich_protovalidate: bool,
    ) -> Arc<Value> {
        let key = (
            tool.name.clone(),
            include_output_schema,
            enrich_protovalidate,
        );
        if let Some(cached) = self.described_cache.read().get(&key) {
            return Arc::clone(cached);
        }
        let entry = Arc::new(described_tool_entry(
            parsed,
            tool,
            self.tool_metadata.as_ref(),
            include_output_schema,
            enrich_protovalidate,
        ));
        let mut cache = self.described_cache.write();
        Arc::clone(cache.entry(key).or_insert_with(|| Arc::clone(&entry)))
    }

    fn search(
        &self,
        query: &str,
        service_filter: Option<&str>,
        limit: usize,
        extra_filters: Option<&BTreeMap<String, Value>>,
        visible_names: Option<&BTreeSet<String>>,
    ) -> Value {
        let eligible: Vec<&IndexedTool> = self
            .docs
            .iter()
            .filter(|doc| visible_names.is_none_or(|vis| vis.contains(&doc.name)))
            .collect();
        let total_registered = eligible.len();
        let trimmed_query = query.trim();
        let service_filter_lower = service_filter
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);

        let matching_docs = eligible.into_iter().filter(|doc| {
            service_filter_lower
                .as_deref()
                .is_none_or(|filter| service_matches(doc, filter))
                && metadata_matches(&doc.metadata, extra_filters)
        });

        if trimmed_query.is_empty() {
            let mut entries: Vec<(f64, &IndexedTool)> =
                matching_docs.map(|doc| (0.0, doc)).collect();
            entries.sort_by(|a, b| a.1.name.cmp(&b.1.name));
            let truncated = entries.len() > limit;
            entries.truncate(limit);
            let matches: Vec<Value> = entries
                .into_iter()
                .map(|(score, doc)| search_match_json(doc, score))
                .collect();
            return json!({
                "matches": matches,
                "total_registered": total_registered,
                "truncated": truncated,
            });
        }

        let query_lower = trimmed_query.to_ascii_lowercase();
        let query_terms = capped_query_terms(trimmed_query);
        let corpus_size = self.docs.len() as f64;

        let mut scored: Vec<(f64, &IndexedTool)> = Vec::new();
        for doc in matching_docs {
            let mut score = 0.0_f64;
            let norm = 1.0 - BM25_B + BM25_B * (doc.doc_len / self.avg_doc_len);
            for term in &query_terms {
                if let Some(&tf) = doc.weighted_tf.get(term) {
                    let df = self.df.get(term).copied().unwrap_or(0) as f64;
                    let idf = ((corpus_size - df + 0.5) / (df + 0.5) + 1.0).ln();
                    score += idf * ((tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm));
                } else if term.len() >= 3 {
                    // Discounted prefix fallback so singular/plural or partial stems match.
                    let mut best_partial = 0.0_f64;
                    for (doc_term, &tf) in &doc.weighted_tf {
                        if doc_term.len() >= 3
                            && (doc_term.starts_with(term.as_str())
                                || term.starts_with(doc_term.as_str()))
                        {
                            let df = self.df.get(doc_term).copied().unwrap_or(0) as f64;
                            let idf = ((corpus_size - df + 0.5) / (df + 0.5) + 1.0).ln();
                            let candidate =
                                0.35 * idf * ((tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm));
                            if candidate > best_partial {
                                best_partial = candidate;
                            }
                        }
                    }
                    score += best_partial;
                }
            }

            if doc.name_lower == query_lower {
                score += 10.0;
            } else if doc.method_lower == query_lower {
                score += 5.0;
            }

            if score > 0.0 {
                scored.push(((score * 10_000.0).round() / 10_000.0, doc));
            }
        }

        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let truncated = scored.len() > limit;
        scored.truncate(limit);
        let matches: Vec<Value> = scored
            .into_iter()
            .map(|(score, doc)| search_match_json(doc, score))
            .collect();
        json!({
            "matches": matches,
            "total_registered": total_registered,
            "truncated": truncated,
        })
    }
}

fn search_match_json(doc: &IndexedTool, score: f64) -> Value {
    let mut obj = Map::new();
    for (key, value) in &doc.metadata {
        obj.insert(key.clone(), value.clone());
    }
    obj.insert("name".into(), Value::String(doc.name.clone()));
    obj.insert("service".into(), Value::String(doc.service.clone()));
    obj.insert("method".into(), Value::String(doc.method_name.clone()));
    obj.insert("summary".into(), Value::String(doc.summary.clone()));
    obj.insert("score".into(), json!(score));
    Value::Object(obj)
}

fn metadata_matches(
    metadata: &BTreeMap<String, Value>,
    extra_filters: Option<&BTreeMap<String, Value>>,
) -> bool {
    let Some(filters) = extra_filters else {
        return true;
    };
    for (key, wanted) in filters {
        if wanted.is_null() || wanted.as_str().is_some_and(str::is_empty) {
            continue;
        }
        if metadata.get(key) != Some(wanted) {
            return false;
        }
    }
    true
}

#[derive(Serialize)]
struct DescribeOutput<'a> {
    tools: &'a [&'a Value],
    not_found: Vec<&'a str>,
}

fn capped_query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for term in tokenize(query) {
        if !terms.contains(&term) {
            terms.push(term);
            if terms.len() >= MAX_LAZY_QUERY_TERMS {
                break;
            }
        }
    }
    terms
}

fn service_matches(doc: &IndexedTool, filter_lower: &str) -> bool {
    let filter_lower = filter_lower.trim_end_matches('.');
    doc.service_lower == filter_lower
        || doc.service_simple_lower == filter_lower
        || doc
            .service_lower
            .strip_prefix(filter_lower)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn add_weighted_tokens(target: &mut BTreeMap<String, f64>, text: &str, weight: f64) {
    for token in tokenize(text) {
        *target.entry(token).or_insert(0.0) += weight;
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() && ch.is_uppercase() {
            let prev = chars[index - 1];
            let next_is_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_is_lower) {
                tokens.push(std::mem::take(&mut current));
            }
        }
        for lower in ch.to_lowercase() {
            current.push(lower);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn first_sentence_summary(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }

    let chars: Vec<char> = collapsed.chars().collect();
    let mut sentence_end = chars.len();
    for (idx, &ch) in chars.iter().enumerate() {
        if matches!(ch, '.' | '!' | '?') {
            let at_boundary = chars.get(idx + 1).is_none_or(|next| next.is_whitespace());
            if at_boundary {
                sentence_end = idx + 1;
                break;
            }
        }
    }

    if sentence_end <= max_chars {
        return chars[..sentence_end].iter().collect();
    }
    if max_chars <= 3 {
        return chars[..max_chars].iter().collect();
    }
    let cutoff = max_chars - 3;
    let slice: String = chars[..cutoff].iter().collect();
    let trimmed = slice.trim_end();
    format!("{trimmed}...")
}

// ---------- Meta-tool handlers ----------

pub(crate) fn handle_lazy_search(
    server: &Server,
    config: &LazyMcpConfig,
    id: Value,
    arguments: &Value,
    context: &McpCallContext,
) -> Value {
    match run_lazy_search(server, config, arguments, context) {
        Ok(text) => tool_text_result(id, text),
        Err(status) => meta_error_result(server, id, &status, context),
    }
}

fn run_lazy_search(
    server: &Server,
    config: &LazyMcpConfig,
    arguments: &Value,
    context: &McpCallContext,
) -> Result<String, Status> {
    let Some(obj) = arguments.as_object() else {
        return Err(Status::invalid_argument(
            "search arguments must be a JSON object",
        ));
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "query" | "service" | "limit")
            && !config.extra_search_filters.contains_key(key)
        {
            return Err(Status::invalid_argument(format!(
                "unknown search parameter {key:?}"
            )));
        }
    }
    let query = match obj.get("query") {
        None => "",
        Some(Value::String(q)) => q.as_str(),
        Some(_) => return Err(Status::invalid_argument("query must be a string")),
    };
    if query.chars().count() > MAX_LAZY_QUERY_CHARS {
        return Err(Status::invalid_argument(format!(
            "query exceeds maximum length of {MAX_LAZY_QUERY_CHARS} characters"
        )));
    }
    let service = match obj.get("service") {
        None | Some(Value::Null) => None,
        Some(Value::String(service)) => {
            if service.chars().count() > MAX_LAZY_SERVICE_FILTER_CHARS {
                return Err(Status::invalid_argument(format!(
                    "service filter exceeds maximum length of {MAX_LAZY_SERVICE_FILTER_CHARS} characters"
                )));
            }
            Some(service.as_str())
        }
        Some(_) => {
            return Err(Status::invalid_argument("service filter must be a string"));
        }
    };
    let limit = match obj.get("limit") {
        None | Some(Value::Null) => config.default_search_limit,
        Some(value) => {
            let raw = value
                .as_i64()
                .ok_or_else(|| Status::invalid_argument("limit must be an integer"))?;
            if raw < 1 {
                return Err(Status::invalid_argument(format!(
                    "limit must be between 1 and {}",
                    config.max_search_limit
                )));
            }
            usize::try_from(raw)
                .unwrap_or(config.max_search_limit)
                .min(config.max_search_limit)
        }
    };

    let mut extra_filters = BTreeMap::new();
    for key in config.extra_search_filters.keys() {
        if let Some(val) = obj.get(key) {
            extra_filters.insert(key.clone(), val.clone());
        }
    }
    let visible_names = visible_tool_names(server, context);
    let output = server.lazy_mcp_index().search(
        query,
        service,
        limit,
        (!extra_filters.is_empty()).then_some(&extra_filters),
        visible_names.as_ref(),
    );
    serde_json::to_string(&output)
        .map_err(|err| Status::internal(format!("serialize search response: {err}")))
}

pub(crate) fn handle_lazy_describe(
    server: &Server,
    config: &LazyMcpConfig,
    id: Value,
    arguments: &Value,
    context: &McpCallContext,
) -> Value {
    match run_lazy_describe(server, config, arguments, context) {
        Ok(text) => tool_text_result(id, text),
        Err(status) => meta_error_result(server, id, &status, context),
    }
}

fn run_lazy_describe(
    server: &Server,
    config: &LazyMcpConfig,
    arguments: &Value,
    context: &McpCallContext,
) -> Result<String, Status> {
    let Some(obj) = arguments.as_object() else {
        return Err(Status::invalid_argument(
            "describe arguments must be a JSON object",
        ));
    };
    for key in obj.keys() {
        if key != "tool_names" {
            return Err(Status::invalid_argument(format!(
                "unknown describe parameter {key:?}"
            )));
        }
    }
    let Some(raw_names) = obj.get("tool_names").and_then(Value::as_array) else {
        return Err(Status::invalid_argument(
            "tool_names must be an array of strings",
        ));
    };
    if raw_names.is_empty() || raw_names.len() > config.max_describe_batch {
        return Err(Status::invalid_argument(format!(
            "tool_names must contain between 1 and {} items",
            config.max_describe_batch
        )));
    }

    let index = server.lazy_mcp_index();
    let visible_names = visible_tool_names(server, context);
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut described: Vec<Arc<Value>> = Vec::new();
    let mut not_found: Vec<&str> = Vec::new();
    for item in raw_names {
        let Some(raw_name) = item.as_str() else {
            return Err(Status::invalid_argument(
                "each entry in tool_names must be a string",
            ));
        };
        let name = raw_name.trim();
        if name.is_empty() || name.chars().count() > MAX_LAZY_TOOL_NAME_CHARS {
            return Err(Status::invalid_argument(
                "each tool_names entry must be a non-empty string within 512 characters",
            ));
        }
        if !seen.insert(name) {
            continue;
        }
        if config.match_meta_tool(name).is_some() {
            not_found.push(name);
            continue;
        }
        let resolved = index.resolve_tool_name(
            server,
            name,
            config.allow_short_method_names,
            visible_names.as_ref(),
        )?;
        let Some(resolved_name) = resolved else {
            not_found.push(name);
            continue;
        };
        if let Some(tool) = server.tool(&resolved_name) {
            described.push(index.described_entry(
                server.parsed(),
                &tool,
                config.include_output_schema,
                config.enrich_protovalidate,
            ));
        } else {
            not_found.push(name);
        }
    }

    let tool_refs: Vec<&Value> = described.iter().map(Arc::as_ref).collect();
    let output = DescribeOutput {
        tools: &tool_refs,
        not_found,
    };
    serde_json::to_string(&output)
        .map_err(|err| Status::internal(format!("serialize describe response: {err}")))
}

fn described_tool_entry(
    parsed: &ParsedDescriptor,
    tool: &Tool,
    tool_metadata: Option<&McpToolMetadataProvider>,
    include_output_schema: bool,
    enrich_protovalidate: bool,
) -> Value {
    let mut input_schema = tool.input_schema.clone();
    if enrich_protovalidate {
        enrich_schema_with_protovalidate(&tool.input_desc, &mut input_schema);
    }

    let mut entry = Map::new();
    if let Some(provider) = tool_metadata {
        for (key, value) in provider(tool) {
            entry.insert(key, value);
        }
    }
    entry.insert("name".into(), Value::String(tool.name.clone()));
    entry.insert(
        "service".into(),
        Value::String(tool.service_full_name.clone()),
    );
    entry.insert("method".into(), Value::String(tool.method_name.clone()));
    entry.insert(
        "description".into(),
        Value::String(tool.description.clone()),
    );
    entry.insert(
        "summary".into(),
        Value::String(first_sentence_summary(
            &tool.description,
            MAX_LAZY_SUMMARY_CHARS,
        )),
    );
    entry.insert("input_type".into(), Value::String(tool.input_type.clone()));
    entry.insert(
        "output_type".into(),
        Value::String(tool.output_type.clone()),
    );
    entry.insert("inputSchema".into(), input_schema);
    if include_output_schema {
        let output_desc_text = parsed
            .messages
            .get(&tool.output_type)
            .map(|msg| msg.comment.clone())
            .unwrap_or_default();
        let mut output_schema = SchemaGen::new(parsed).message_to_schema(&tool.output_type);
        if enrich_protovalidate
            && let Some(output_desc) = parsed.pool.get_message_by_name(&tool.output_type)
        {
            enrich_schema_with_protovalidate(&output_desc, &mut output_schema);
        }
        entry.insert("output_description".into(), Value::String(output_desc_text));
        entry.insert("outputSchema".into(), output_schema);
    }
    if tool.server_streaming {
        entry.insert("_meta".into(), json!({"streaming": true}));
    }
    Value::Object(entry)
}

pub(crate) struct ParsedLazyInvoke<'a> {
    pub(crate) tool_name: &'a str,
    pub(crate) arguments: Option<&'a Value>,
    pub(crate) extra_params: BTreeMap<String, Value>,
}

pub(crate) fn parse_lazy_invoke<'a>(
    config: &LazyMcpConfig,
    arguments: &'a Value,
) -> Result<ParsedLazyInvoke<'a>, Status> {
    let Some(obj) = arguments.as_object() else {
        return Err(Status::invalid_argument(
            "invoke arguments must be a JSON object",
        ));
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "tool_name" | "arguments")
            && !config.extra_invoke_properties.contains_key(key)
        {
            return Err(Status::invalid_argument(format!(
                "unknown invoke parameter {key:?}"
            )));
        }
    }
    let Some(tool_name) = obj.get("tool_name").and_then(Value::as_str) else {
        return Err(Status::invalid_argument(
            "tool_name must be a non-empty string",
        ));
    };
    let tool_name = tool_name.trim();
    if tool_name.is_empty() || tool_name.chars().count() > MAX_LAZY_TOOL_NAME_CHARS {
        return Err(Status::invalid_argument(
            "tool_name must be a non-empty string within 512 characters",
        ));
    }
    if config.match_meta_tool(tool_name).is_some() {
        return Err(Status::invalid_argument(format!(
            "cannot recursively invoke discovery meta-tool {tool_name:?}"
        )));
    }
    let target_args = match obj.get("arguments") {
        None => None,
        Some(value @ Value::Object(_)) => Some(value),
        Some(_) => {
            return Err(Status::invalid_argument("arguments must be a JSON object"));
        }
    };
    let mut extra_params = BTreeMap::new();
    for key in config.extra_invoke_properties.keys() {
        if let Some(val) = obj.get(key) {
            extra_params.insert(key.clone(), val.clone());
        }
    }
    Ok(ParsedLazyInvoke {
        tool_name,
        arguments: target_args,
        extra_params,
    })
}

pub(crate) fn resolve_visible_tool(
    server: &Server,
    raw_name: &str,
    allow_short_method_names: bool,
    context: &McpCallContext,
) -> Result<Arc<Tool>, Status> {
    let visible_names = visible_tool_names(server, context);
    let resolved = server.lazy_mcp_index().resolve_tool_name(
        server,
        raw_name,
        allow_short_method_names,
        visible_names.as_ref(),
    )?;
    let Some(resolved_name) = resolved else {
        return Err(Status::not_found(format!("unknown tool: {raw_name}")));
    };
    server
        .tool(&resolved_name)
        .ok_or_else(|| Status::not_found(format!("unknown tool: {raw_name}")))
}

pub(crate) fn visible_tool_names(
    server: &Server,
    context: &McpCallContext,
) -> Option<BTreeSet<String>> {
    let filter = server.mcp_config().tool_filter?;
    Some(
        server
            .tools_snapshot()
            .into_iter()
            .filter(|tool| filter(tool, context))
            .map(|tool| tool.name.clone())
            .collect(),
    )
}

fn tool_text_result(id: Value, text: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"type": "text", "text": text}]},
    })
}

fn meta_error_result(server: &Server, id: Value, err: &Status, context: &McpCallContext) -> Value {
    let formatted = server.format_mcp_error(err, context);
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": formatted.message()}],
            "isError": true,
            "error": error_payload(&formatted),
        },
    })
}

// ---------- Protovalidate metadata enrichment for `_describe` ----------

#[cfg(feature = "protovalidate")]
pub(crate) fn enrich_schema_with_protovalidate(
    desc: &prost_reflect::MessageDescriptor,
    schema: &mut Value,
) {
    let mut visiting = BTreeSet::new();
    enrich_message_schema(desc, schema, &mut visiting);
}

#[cfg(not(feature = "protovalidate"))]
pub(crate) fn enrich_schema_with_protovalidate(
    _desc: &prost_reflect::MessageDescriptor,
    _schema: &mut Value,
) {
}

#[cfg(feature = "protovalidate")]
fn enrich_message_schema(
    desc: &prost_reflect::MessageDescriptor,
    schema: &mut Value,
    visiting: &mut BTreeSet<String>,
) {
    use prost_protovalidate::types::{FieldConstraintsExt, MessageConstraintsExt};
    use prost_reflect::Kind;

    if !visiting.insert(desc.full_name().to_string()) {
        return;
    }
    let Some(schema_obj) = schema.as_object_mut() else {
        visiting.remove(desc.full_name());
        return;
    };

    if let Ok(Some(msg_rules)) = desc.message_constraints() {
        let cel_entries = collect_cel_metadata(&msg_rules.cel, &msg_rules.cel_expression);
        if !cel_entries.is_empty() {
            schema_obj.insert("x-protovalidate-cel".into(), Value::Array(cel_entries));
        }
    }

    let Some(properties) = schema_obj
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    else {
        visiting.remove(desc.full_name());
        return;
    };

    for field in desc.fields() {
        let Some(prop) = properties.get_mut(field.json_name()) else {
            continue;
        };
        if let Ok(Some(rules)) = field.field_constraints() {
            apply_field_rules(prop, &rules);
        }
        if field.is_map() {
            if let Kind::Message(entry) = field.kind()
                && let Kind::Message(value_desc) = entry.map_entry_value_field().kind()
                && let Some(additional) = prop.get_mut("additionalProperties")
            {
                enrich_message_schema(&value_desc, additional, visiting);
            }
        } else if field.is_list() {
            if let Kind::Message(item_desc) = field.kind()
                && let Some(items) = prop.get_mut("items")
            {
                enrich_message_schema(&item_desc, items, visiting);
            }
        } else if let Kind::Message(nested_desc) = field.kind() {
            enrich_message_schema(&nested_desc, prop, visiting);
        }
    }

    visiting.remove(desc.full_name());
}

#[cfg(feature = "protovalidate")]
fn collect_cel_metadata(
    rules: &[prost_protovalidate::types::Rule],
    expressions: &[String],
) -> Vec<Value> {
    let mut out = Vec::new();
    for rule in rules {
        let mut entry = Map::new();
        if let Some(id) = rule.id.as_deref().filter(|s| !s.is_empty()) {
            entry.insert("id".into(), Value::String(id.to_string()));
        }
        if let Some(message) = rule.message.as_deref().filter(|s| !s.is_empty()) {
            entry.insert("message".into(), Value::String(message.to_string()));
        }
        if let Some(expression) = rule.expression.as_deref().filter(|s| !s.is_empty()) {
            entry.insert("expression".into(), Value::String(expression.to_string()));
        }
        if !entry.is_empty() {
            out.push(Value::Object(entry));
        }
    }
    for expression in expressions {
        if !expression.is_empty() {
            out.push(json!({"expression": expression}));
        }
    }
    out
}

#[cfg(feature = "protovalidate")]
fn apply_field_rules(prop: &mut Value, rules: &prost_protovalidate::types::FieldRules) {
    use prost_protovalidate::types::{
        field_rules::Type as RuleType, int32_rules, string_rules, u_int32_rules,
    };

    let Some(obj) = prop.as_object_mut() else {
        return;
    };
    let cel_entries = collect_cel_metadata(&rules.cel, &rules.cel_expression);
    if !cel_entries.is_empty() {
        obj.insert("x-protovalidate-cel".into(), Value::Array(cel_entries));
    }
    let Some(rule_type) = &rules.r#type else {
        return;
    };

    match rule_type {
        RuleType::String(s) => {
            if let Some(val) = &s.r#const {
                obj.insert("const".into(), Value::String(val.clone()));
            }
            if let Some(len) = s.len {
                obj.insert("minLength".into(), json!(len));
                obj.insert("maxLength".into(), json!(len));
            }
            if let Some(min_len) = s.min_len {
                obj.insert("minLength".into(), json!(min_len));
            }
            if let Some(max_len) = s.max_len {
                obj.insert("maxLength".into(), json!(max_len));
            }
            if let Some(pattern) = &s.pattern {
                obj.insert("pattern".into(), Value::String(pattern.clone()));
            }
            if !s.r#in.is_empty() {
                obj.insert(
                    "enum".into(),
                    Value::Array(s.r#in.iter().cloned().map(Value::String).collect()),
                );
            }
            if let Some(well_known) = &s.well_known {
                let format = match well_known {
                    string_rules::WellKnown::Email(true) => Some("email"),
                    string_rules::WellKnown::Hostname(true) => Some("hostname"),
                    string_rules::WellKnown::Ipv4(true) => Some("ipv4"),
                    string_rules::WellKnown::Ipv6(true) => Some("ipv6"),
                    string_rules::WellKnown::Uri(true) => Some("uri"),
                    string_rules::WellKnown::UriRef(true) => Some("uri-reference"),
                    string_rules::WellKnown::Uuid(true) => Some("uuid"),
                    _ => None,
                };
                if let Some(format) = format {
                    obj.insert("format".into(), Value::String(format.to_string()));
                }
            }
        }
        RuleType::Int32(n) => {
            if let Some(val) = n.r#const {
                obj.insert("const".into(), json!(val));
            }
            if let Some(gt) = &n.greater_than {
                match gt {
                    int32_rules::GreaterThan::Gte(v) => {
                        obj.insert("minimum".into(), json!(v));
                    }
                    int32_rules::GreaterThan::Gt(v) => {
                        obj.insert("exclusiveMinimum".into(), json!(v));
                    }
                }
            }
            if let Some(lt) = &n.less_than {
                match lt {
                    int32_rules::LessThan::Lte(v) => {
                        obj.insert("maximum".into(), json!(v));
                    }
                    int32_rules::LessThan::Lt(v) => {
                        obj.insert("exclusiveMaximum".into(), json!(v));
                    }
                }
            }
            if !n.r#in.is_empty() {
                obj.insert(
                    "enum".into(),
                    Value::Array(n.r#in.iter().map(|v| json!(v)).collect()),
                );
            }
        }
        RuleType::Uint32(n) => {
            if let Some(val) = n.r#const {
                obj.insert("const".into(), json!(val));
            }
            if let Some(gt) = &n.greater_than {
                match gt {
                    u_int32_rules::GreaterThan::Gte(v) => {
                        obj.insert("minimum".into(), json!(v));
                    }
                    u_int32_rules::GreaterThan::Gt(v) => {
                        obj.insert("exclusiveMinimum".into(), json!(v));
                    }
                }
            }
            if let Some(lt) = &n.less_than {
                match lt {
                    u_int32_rules::LessThan::Lte(v) => {
                        obj.insert("maximum".into(), json!(v));
                    }
                    u_int32_rules::LessThan::Lt(v) => {
                        obj.insert("exclusiveMaximum".into(), json!(v));
                    }
                }
            }
            if !n.r#in.is_empty() {
                obj.insert(
                    "enum".into(),
                    Value::Array(n.r#in.iter().map(|v| json!(v)).collect()),
                );
            }
        }
        RuleType::Repeated(r) => {
            if let Some(min_items) = r.min_items {
                obj.insert("minItems".into(), json!(min_items));
            }
            if let Some(max_items) = r.max_items {
                obj.insert("maxItems".into(), json!(max_items));
            }
            if r.unique == Some(true) {
                obj.insert("uniqueItems".into(), Value::Bool(true));
            }
            if let Some(item_rules) = r.items.as_deref()
                && let Some(items_schema) = obj.get_mut("items")
            {
                apply_field_rules(items_schema, item_rules);
            }
        }
        RuleType::Map(m) => {
            if let Some(min_pairs) = m.min_pairs {
                obj.insert("minProperties".into(), json!(min_pairs));
            }
            if let Some(max_pairs) = m.max_pairs {
                obj.insert("maxProperties".into(), json!(max_pairs));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_splits_delimiters_camel_case_and_acronyms() {
        assert_eq!(
            tokenize("acme.graph.v1.EntityService.CreateGraphEntity"),
            vec![
                "acme", "graph", "v1", "entity", "service", "create", "graph", "entity"
            ]
        );
        assert_eq!(tokenize("GetHTTPResponse"), vec!["get", "http", "response"]);
        assert_eq!(tokenize("order_v2_status"), vec!["order", "v2", "status"]);

        let many_terms = (0..100)
            .map(|i| format!("t{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let capped = capped_query_terms(&many_terms);
        assert_eq!(capped.len(), MAX_LAZY_QUERY_TERMS);
        assert_eq!(capped[0], "t00");
        assert_eq!(capped[MAX_LAZY_QUERY_TERMS - 1], "t31");
    }

    #[test]
    fn first_sentence_summary_keeps_one_line_and_respects_unicode_char_bound() {
        assert_eq!(
            first_sentence_summary("Create an entity.\nSecond sentence ignored.", 200),
            "Create an entity."
        );
        assert_eq!(
            first_sentence_summary("Supports v1.0 payloads. More detail here.", 200),
            "Supports v1.0 payloads."
        );
        let long_unicode = "α".repeat(250);
        let summary = first_sentence_summary(&long_unicode, MAX_LAZY_SUMMARY_CHARS);
        assert!(summary.chars().count() <= MAX_LAZY_SUMMARY_CHARS);
        assert!(summary.ends_with("..."));
    }

    #[test]
    fn lazy_config_validates_prefix_and_caps_limits() {
        for bad in ["", "Upper", "1abc", "has-dash", "has.dot", &"a".repeat(33)] {
            let err = LazyMcpConfig {
                meta_tool_prefix: bad.to_string(),
                ..Default::default()
            }
            .validate_and_normalize()
            .unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad:?}");
        }

        let normalized = LazyMcpConfig {
            pinned_tools: vec!["a.Svc.Op".into(), "a.Svc.Op".into()],
            default_search_limit: 99,
            max_describe_batch: 99,
            meta_tool_prefix: "acme_v1".into(),
            ..Default::default()
        }
        .validate_and_normalize()
        .unwrap();
        assert_eq!(normalized.default_search_limit, MAX_LAZY_SEARCH_LIMIT);
        assert_eq!(normalized.max_describe_batch, MAX_LAZY_DESCRIBE_BATCH);
        assert_eq!(normalized.pinned_tools, vec!["a.Svc.Op"]);

        let collision = LazyMcpConfig {
            pinned_tools: vec!["invariant_tools_search".into()],
            ..Default::default()
        }
        .validate_and_normalize()
        .unwrap_err();
        assert_eq!(collision.code(), tonic::Code::InvalidArgument);
    }
}
