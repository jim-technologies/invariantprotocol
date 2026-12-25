//! Progressive 3-tier lazy MCP tool discovery (`_search`, `_describe`, `_invoke`).
//!
//! When a server exposes hundreds or thousands of RPCs, emitting every full JSON
//! Schema in `tools/list` bloats the initial LLM prompt. [`McpDiscoveryMode::Lazy`]
//! replaces that list with three compact discovery meta-tools plus any explicitly
//! pinned tools, while direct `tools/call` remains available for every visible tool.

use crate::descriptor::ParsedDescriptor;
use crate::errors::error_payload;
use crate::server::{Server, Tool};
use parking_lot::RwLock;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tonic::Status;

pub const DEFAULT_LAZY_SEARCH_LIMIT: usize = 8;
pub const MAX_LAZY_SEARCH_LIMIT: usize = 25;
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

/// Configuration for [`McpDiscoveryMode::Lazy`] progressive 3-tier MCP tool discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyMcpConfig {
    /// Small set of registered tool names still exposed directly in MCP `tools/list`
    /// alongside the 3 discovery meta-tools.
    pub pinned_tools: Vec<String>,
    /// Default maximum number of results returned by `<prefix>_search` when `limit`
    /// is omitted (default `8`, hard-capped to `1..=25`).
    pub default_search_limit: usize,
    /// Maximum number of tools accepted per `<prefix>_describe` batch
    /// (default `10`, hard-capped to `1..=20`).
    pub max_describe_batch: usize,
    /// Prefix for the 3 discovery meta-tools (`<prefix>_search`, `<prefix>_describe`,
    /// `<prefix>_invoke`). Must match `^[a-z][a-z0-9_]{0,31}$` (default `"invariant_tools"`).
    pub meta_tool_prefix: String,
}

impl Default for LazyMcpConfig {
    fn default() -> Self {
        Self {
            pinned_tools: Vec::new(),
            default_search_limit: DEFAULT_LAZY_SEARCH_LIMIT,
            max_describe_batch: DEFAULT_LAZY_DESCRIBE_BATCH,
            meta_tool_prefix: DEFAULT_LAZY_META_TOOL_PREFIX.to_string(),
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
        self.default_search_limit = if self.default_search_limit == 0 {
            DEFAULT_LAZY_SEARCH_LIMIT
        } else {
            self.default_search_limit.min(MAX_LAZY_SEARCH_LIMIT)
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

pub(crate) fn lazy_tool_catalog(server: &Server, config: &LazyMcpConfig) -> Vec<Value> {
    let mut catalog = vec![
        json!({
            "name": config.search_tool_name(),
            "description": "Search registered RPC tools by keyword, service, or intent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search keywords.", "maxLength": MAX_LAZY_QUERY_CHARS},
                    "service": {"type": "string", "description": "Optional service filter."},
                    "limit": {"type": "integer", "description": "Max matches to return.", "minimum": 1, "maximum": MAX_LAZY_SEARCH_LIMIT}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": config.describe_tool_name(),
            "description": "Fetch full JSON Schemas for specific tool names.",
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
                "properties": {
                    "tool_name": {"type": "string", "description": "Registered tool name."},
                    "arguments": {"type": "object", "description": "JSON request payload."}
                },
                "required": ["tool_name", "arguments"],
                "additionalProperties": false
            }
        }),
    ];

    for pinned in &config.pinned_tools {
        if let Some(tool) = server.tool(pinned) {
            catalog.push(catalog_entry(&tool));
        }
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
    method_lower: String,
    service: String,
    service_lower: String,
    service_simple_lower: String,
    summary: String,
    weighted_tf: BTreeMap<String, f64>,
    doc_len: f64,
}

/// Immutable, deterministic BM25 index over all visible projected tools, plus a
/// lazy per-tool cache for enriched `_describe` entries.
pub(crate) struct LazyToolIndex {
    docs: Vec<IndexedTool>,
    df: BTreeMap<String, usize>,
    avg_doc_len: f64,
    described_cache: RwLock<BTreeMap<String, Arc<Value>>>,
}

impl LazyToolIndex {
    pub(crate) fn build(tools: &[Arc<Tool>], parsed: &ParsedDescriptor) -> Self {
        let mut docs = Vec::with_capacity(tools.len());
        let mut df: BTreeMap<String, usize> = BTreeMap::new();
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
                method_lower: tool.method_name.to_ascii_lowercase(),
                service: tool.service_full_name.clone(),
                service_lower,
                service_simple_lower,
                summary,
                weighted_tf,
                doc_len,
            });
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
            described_cache: RwLock::new(BTreeMap::new()),
        }
    }

    fn described_entry(&self, tool: &Tool) -> Arc<Value> {
        if let Some(cached) = self.described_cache.read().get(&tool.name) {
            return Arc::clone(cached);
        }
        let entry = Arc::new(described_tool_entry(tool));
        let mut cache = self.described_cache.write();
        Arc::clone(
            cache
                .entry(tool.name.clone())
                .or_insert_with(|| Arc::clone(&entry)),
        )
    }

    fn search<'a>(
        &'a self,
        query: &str,
        service_filter: Option<&str>,
        limit: usize,
    ) -> SearchOutput<'a> {
        let total_registered = self.docs.len();
        let trimmed_query = query.trim();
        let service_filter_lower = service_filter
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);

        let matching_docs = self.docs.iter().filter(|doc| {
            service_filter_lower
                .as_deref()
                .is_none_or(|filter| service_matches(doc, filter))
        });

        if trimmed_query.is_empty() {
            let mut entries: Vec<SearchMatch<'a>> = matching_docs
                .map(|doc| SearchMatch {
                    name: doc.name.as_str(),
                    service: doc.service.as_str(),
                    summary: doc.summary.as_str(),
                    score: 0.0,
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(b.name));
            let truncated = entries.len() > limit;
            entries.truncate(limit);
            return SearchOutput {
                matches: entries,
                total_registered,
                truncated,
            };
        }

        let query_lower = trimmed_query.to_ascii_lowercase();
        let query_terms = capped_query_terms(trimmed_query);
        let corpus_size = self.docs.len() as f64;

        let mut scored: Vec<SearchMatch<'a>> = Vec::new();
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
                scored.push(SearchMatch {
                    name: doc.name.as_str(),
                    service: doc.service.as_str(),
                    summary: doc.summary.as_str(),
                    score: (score * 10_000.0).round() / 10_000.0,
                });
            }
        }

        scored.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.name.cmp(b.name)));
        let truncated = scored.len() > limit;
        scored.truncate(limit);
        SearchOutput {
            matches: scored,
            total_registered,
            truncated,
        }
    }
}

#[derive(Serialize)]
struct SearchMatch<'a> {
    name: &'a str,
    service: &'a str,
    summary: &'a str,
    score: f64,
}

#[derive(Serialize)]
struct SearchOutput<'a> {
    matches: Vec<SearchMatch<'a>>,
    total_registered: usize,
    truncated: bool,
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
) -> Value {
    match run_lazy_search(server, config, arguments) {
        Ok(text) => tool_text_result(id, text),
        Err(status) => meta_error_result(id, &status),
    }
}

fn run_lazy_search(
    server: &Server,
    config: &LazyMcpConfig,
    arguments: &Value,
) -> Result<String, Status> {
    let Some(obj) = arguments.as_object() else {
        return Err(Status::invalid_argument(
            "search arguments must be a JSON object",
        ));
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "query" | "service" | "limit") {
            return Err(Status::invalid_argument(format!(
                "unknown search parameter {key:?}"
            )));
        }
    }
    let Some(query) = obj.get("query").and_then(Value::as_str) else {
        return Err(Status::invalid_argument("query must be a string"));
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
                    "limit must be between 1 and {MAX_LAZY_SEARCH_LIMIT}"
                )));
            }
            usize::try_from(raw)
                .unwrap_or(MAX_LAZY_SEARCH_LIMIT)
                .min(MAX_LAZY_SEARCH_LIMIT)
        }
    };

    let output = server.lazy_mcp_index().search(query, service, limit);
    serde_json::to_string(&output)
        .map_err(|err| Status::internal(format!("serialize search response: {err}")))
}

pub(crate) fn handle_lazy_describe(
    server: &Server,
    config: &LazyMcpConfig,
    id: Value,
    arguments: &Value,
) -> Value {
    match run_lazy_describe(server, config, arguments) {
        Ok(text) => tool_text_result(id, text),
        Err(status) => meta_error_result(id, &status),
    }
}

fn run_lazy_describe(
    server: &Server,
    config: &LazyMcpConfig,
    arguments: &Value,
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
        if let Some(tool) = server.tool(name) {
            described.push(index.described_entry(&tool));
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

fn described_tool_entry(tool: &Tool) -> Value {
    let mut input_schema = tool.input_schema.clone();
    enrich_schema_with_protovalidate(&tool.input_desc, &mut input_schema);

    let mut entry = Map::new();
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
    entry.insert("inputSchema".into(), input_schema);
    if tool.server_streaming {
        entry.insert("_meta".into(), json!({"streaming": true}));
    }
    Value::Object(entry)
}

pub(crate) fn parse_lazy_invoke<'a>(
    config: &LazyMcpConfig,
    arguments: &'a Value,
) -> Result<(&'a str, Option<&'a Value>), Status> {
    let Some(obj) = arguments.as_object() else {
        return Err(Status::invalid_argument(
            "invoke arguments must be a JSON object",
        ));
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "tool_name" | "arguments") {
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
    Ok((tool_name, target_args))
}

fn tool_text_result(id: Value, text: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"type": "text", "text": text}]},
    })
}

fn meta_error_result(id: Value, err: &Status) -> Value {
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
            tokenize("medallion.ontology.v1.EntityService.CreateOntologyEntity"),
            vec![
                "medallion",
                "ontology",
                "v1",
                "entity",
                "service",
                "create",
                "ontology",
                "entity"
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
            meta_tool_prefix: "medallion_v1".into(),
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
