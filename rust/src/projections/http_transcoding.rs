//! Server-side `google.api.http` REST transcoding for Invariant's HTTP projection.
//!
//! Parses `google.api.http` (`HttpRule`, extension `72295728` on `MethodOptions`)
//! including `additional_bindings`, matches AIP-127 path templates, binds path,
//! query, and JSON/`google.api.HttpBody` payloads into dynamic protobuf
//! requests, and encodes responses honoring `response_body` and
//! `preserve_proto_field_names`.

use crate::descriptor::ParsedDescriptor;
use crate::server::{Server, Tool};
use base64::Engine;
use prost::Message;
use prost::bytes::Bytes;
use prost_reflect::{
    DeserializeOptions, DynamicMessage, FieldDescriptor, Kind, MapKey, MessageDescriptor,
    ReflectMessage, SerializeOptions, Value as ReflectValue,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use tonic::{Code, Status};
use tonic_types::{ErrorDetails, StatusExt};

const GOOGLE_API_HTTP_EXTENSION_NUMBER: u32 = 72_295_728;
const HTTP_BODY_TYPE: &str = "google.api.HttpBody";

/// Minimal `google.api.HttpRule` protobuf representation matching extension `72295728`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct HttpRule {
    #[prost(string, tag = "1")]
    pub selector: String,
    #[prost(oneof = "http_rule::Pattern", tags = "2, 3, 4, 5, 6, 8")]
    pub pattern: Option<http_rule::Pattern>,
    #[prost(string, tag = "7")]
    pub body: String,
    #[prost(string, tag = "12")]
    pub response_body: String,
    #[prost(message, repeated, tag = "11")]
    pub additional_bindings: Vec<HttpRule>,
}

pub mod http_rule {
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Pattern {
        #[prost(string, tag = "2")]
        Get(String),
        #[prost(string, tag = "3")]
        Put(String),
        #[prost(string, tag = "4")]
        Post(String),
        #[prost(string, tag = "5")]
        Delete(String),
        #[prost(string, tag = "6")]
        Patch(String),
        #[prost(message, tag = "8")]
        Custom(super::CustomHttpPattern),
    }
}

/// Custom HTTP verb pattern inside `google.api.HttpRule`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CustomHttpPattern {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(string, tag = "2")]
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentKind {
    Literal(String),
    Wildcard,
    MultiWildcard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateStep {
    Literal(String),
    Capture {
        field: String,
        segments: Vec<SegmentKind>,
        has_multi_wildcard: bool,
    },
}

/// Compiled Google AIP-127 HTTP path template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathTemplate {
    pub pattern: String,
    pub fields: Vec<String>,
    pub has_verb: bool,
    pub has_multi_wildcard: bool,
    steps: Vec<TemplateStep>,
    trailing_verb: Option<String>,
    specificity: (u8, u8, usize, isize, usize, String),
}

impl PathTemplate {
    /// Parse and compile an AIP-127 path template.
    ///
    /// Supports simple variables (`/v1/entities/{id}`), custom verbs
    /// (`/v1/tables/{table_id}:append`, `/v1/{table=tables/*}:append`),
    /// prefixed/wildcard patterns (`/v1/{name=tables/*}`), and trailing
    /// multi-segment wildcards (`/v1/{path=**}`,
    /// `/v1/{path=operations/**}:cancel`).
    pub fn parse(pattern: &str) -> Result<Self, Status> {
        if !pattern.starts_with('/') {
            return Err(Status::invalid_argument(format!(
                "HTTP path template must start with '/': {pattern:?}"
            )));
        }

        let mut steps = Vec::new();
        let mut fields = Vec::new();
        let mut seen_fields = BTreeSet::new();
        let mut trailing_verb: Option<String> = None;
        let mut literal_segments: usize = 0;
        let mut single_wildcards: usize = 0;
        let mut has_multi_wildcard = false;
        let mut literal_chars: usize = 0;

        let mut index = 0usize;
        while index < pattern.len() {
            let Some(rel_open) = pattern[index..].find('{') else {
                let tail = &pattern[index..];
                if tail.contains('}') {
                    return Err(Status::invalid_argument(format!(
                        "unmatched '}}' in HTTP path template {pattern:?}"
                    )));
                }
                if index == 0 {
                    // Pure literal template without variables.
                    let trimmed = tail.strip_prefix('/').unwrap_or(tail);
                    if !trimmed.is_empty() {
                        for seg in trimmed.split('/') {
                            steps.push(TemplateStep::Literal(seg.to_string()));
                            if !seg.is_empty() && !seg.starts_with(':') {
                                literal_segments += 1;
                            }
                        }
                    }
                    literal_chars += tail.len();
                } else {
                    // Trailing literal after a variable: either "/..." or ":verb".
                    if let Some(verb) = tail.strip_prefix(':') {
                        if verb.is_empty() || verb.contains('/') {
                            return Err(Status::invalid_argument(format!(
                                "invalid custom verb in HTTP path template {pattern:?}"
                            )));
                        }
                        trailing_verb = Some(tail.to_string());
                        literal_chars += tail.len();
                    } else if let Some(rest) = tail.strip_prefix('/') {
                        for seg in rest.split('/') {
                            steps.push(TemplateStep::Literal(seg.to_string()));
                            if !seg.is_empty() && !seg.starts_with(':') {
                                literal_segments += 1;
                            }
                        }
                        literal_chars += tail.len();
                    }
                }
                break;
            };

            let brace_start = index + rel_open;
            let prefix = &pattern[index..brace_start];
            if prefix.contains('}') {
                return Err(Status::invalid_argument(format!(
                    "unmatched '}}' in HTTP path template {pattern:?}"
                )));
            }
            if !prefix.ends_with('/') {
                return Err(Status::invalid_argument(format!(
                    "variable must start a path segment in HTTP path template {pattern:?}"
                )));
            }
            literal_chars += prefix.len();
            let prefix_trimmed = prefix.strip_prefix('/').unwrap_or(prefix);
            if !prefix_trimmed.is_empty() {
                for seg in prefix_trimmed.split('/') {
                    if !seg.is_empty() {
                        steps.push(TemplateStep::Literal(seg.to_string()));
                        literal_segments += 1;
                    }
                }
            }

            let Some(rel_close) = pattern[brace_start + 1..].find('}') else {
                return Err(Status::invalid_argument(format!(
                    "unclosed '{{' in HTTP path template {pattern:?}"
                )));
            };
            let brace_end = brace_start + 1 + rel_close;
            let inner = &pattern[brace_start + 1..brace_end];
            if inner.is_empty() || inner.contains('{') {
                return Err(Status::invalid_argument(format!(
                    "invalid variable segment in HTTP path template {pattern:?}"
                )));
            }

            let (field_path, subpattern) = match inner.split_once('=') {
                Some((field, sub)) => (field, sub),
                None => (inner, "*"),
            };
            if !is_valid_field_path(field_path) {
                return Err(Status::invalid_argument(format!(
                    "invalid field path {field_path:?} in HTTP path template {pattern:?}"
                )));
            }
            if !seen_fields.insert(field_path.to_string()) {
                return Err(Status::invalid_argument(format!(
                    "duplicate field path {field_path:?} in HTTP path template {pattern:?}"
                )));
            }
            fields.push(field_path.to_string());

            let after = &pattern[brace_end + 1..];
            if !after.is_empty() && !after.starts_with('/') && !after.starts_with(':') {
                return Err(Status::invalid_argument(format!(
                    "variable '{{{inner}}}' must be followed by '/', ':', or end of path in HTTP path template {pattern:?}"
                )));
            }

            let sub_segments: Vec<&str> = subpattern.split('/').collect();
            if sub_segments.is_empty() || sub_segments.iter().any(|seg| seg.is_empty()) {
                return Err(Status::invalid_argument(format!(
                    "invalid variable pattern {subpattern:?} in HTTP path template {pattern:?}"
                )));
            }

            let mut compiled_sub = Vec::with_capacity(sub_segments.len());
            let mut var_has_multi = false;
            for (seg_idx, sub_seg) in sub_segments.iter().enumerate() {
                if *sub_seg == "*" {
                    compiled_sub.push(SegmentKind::Wildcard);
                    single_wildcards += 1;
                } else if *sub_seg == "**" {
                    if seg_idx != sub_segments.len() - 1 || after.contains('/') {
                        return Err(Status::invalid_argument(format!(
                            "'**' wildcard must be the final segment in HTTP path template {pattern:?}"
                        )));
                    }
                    compiled_sub.push(SegmentKind::MultiWildcard);
                    var_has_multi = true;
                    has_multi_wildcard = true;
                } else if sub_seg.contains('*') {
                    return Err(Status::invalid_argument(format!(
                        "unsupported wildcard segment {sub_seg:?} in HTTP path template {pattern:?}"
                    )));
                } else {
                    compiled_sub.push(SegmentKind::Literal((*sub_seg).to_string()));
                    literal_segments += 1;
                    literal_chars += sub_seg.len();
                }
            }

            steps.push(TemplateStep::Capture {
                field: field_path.to_string(),
                segments: compiled_sub,
                has_multi_wildcard: var_has_multi,
            });
            index = brace_end + 1;
        }

        let last_segment = pattern.rsplit('/').next().unwrap_or("");
        let has_verb = last_segment.contains(':') && !last_segment.ends_with('}');
        let specificity = (
            u8::from(!has_multi_wildcard),
            u8::from(has_verb),
            literal_segments,
            -(single_wildcards as isize),
            literal_chars,
            pattern.to_string(),
        );

        Ok(Self {
            pattern: pattern.to_string(),
            fields,
            has_verb,
            has_multi_wildcard,
            steps,
            trailing_verb,
            specificity,
        })
    }

    /// Match a request path against this template and return captured field
    /// values (percent-decoded when `unquote` is `true`).
    pub fn match_path(&self, path: &str, unquote: bool) -> Option<BTreeMap<String, String>> {
        if !path.starts_with('/') {
            return None;
        }
        let candidate = match &self.trailing_verb {
            Some(verb) => path.strip_suffix(verb.as_str())?,
            None => path,
        };
        if !candidate.starts_with('/') {
            return None;
        }
        let raw_rest = &candidate[1..];
        let segs: Vec<&str> = if raw_rest.is_empty() {
            Vec::new()
        } else {
            raw_rest.split('/').collect()
        };

        let mut pos = 0usize;
        let mut params = BTreeMap::new();
        for (step_idx, step) in self.steps.iter().enumerate() {
            match step {
                TemplateStep::Literal(lit) => {
                    let seg = segs.get(pos)?;
                    if seg != lit {
                        return None;
                    }
                    pos += 1;
                }
                TemplateStep::Capture {
                    field,
                    segments,
                    has_multi_wildcard,
                } => {
                    if *has_multi_wildcard {
                        // "**" is guaranteed to be the final segment of the final step.
                        if step_idx != self.steps.len() - 1 {
                            return None;
                        }
                        let prefix_count = segments.len() - 1;
                        if segs.len() <= pos + prefix_count {
                            return None;
                        }
                        for kind in &segments[..prefix_count] {
                            let seg = segs.get(pos)?;
                            if !segment_matches(kind, seg) {
                                return None;
                            }
                            pos += 1;
                        }
                        let rest = &segs[pos..];
                        if rest.is_empty() || rest.iter().any(|s| s.is_empty()) {
                            return None;
                        }
                        let start_idx = pos - prefix_count;
                        let raw_val = segs[start_idx..].join("/");
                        pos = segs.len();
                        let decoded = if unquote {
                            percent_decode(&raw_val)?
                        } else {
                            raw_val
                        };
                        params.insert(field.clone(), decoded);
                    } else {
                        if pos + segments.len() > segs.len() {
                            return None;
                        }
                        let start = pos;
                        for kind in segments {
                            let seg = segs.get(pos)?;
                            if !segment_matches(kind, seg) {
                                return None;
                            }
                            pos += 1;
                        }
                        let raw_val = segs[start..pos].join("/");
                        let decoded = if unquote {
                            percent_decode(&raw_val)?
                        } else {
                            raw_val
                        };
                        params.insert(field.clone(), decoded);
                    }
                }
            }
        }

        if pos != segs.len() {
            return None;
        }
        Some(params)
    }
}

fn segment_matches(kind: &SegmentKind, seg: &str) -> bool {
    match kind {
        SegmentKind::Literal(lit) => seg == lit,
        SegmentKind::Wildcard => !seg.is_empty(),
        SegmentKind::MultiWildcard => !seg.is_empty(),
    }
}

fn is_valid_field_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('.').all(|part| {
            let mut chars = part.chars();
            let Some(first) = chars.next() else {
                return false;
            };
            (first.is_ascii_alphabetic() || first == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
}

pub(crate) fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// One compiled `google.api.http` binding attached to a registered tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpTranscodingRule {
    pub method: String,
    pub pattern: String,
    pub body: String,
    pub response_body: String,
    pub service_full_name: String,
    pub method_name: String,
    pub tool_name: String,
    pub template: PathTemplate,
}

/// Result of matching an inbound HTTP request against a transcoded route.
#[derive(Clone)]
pub struct MatchedHTTPRoute {
    pub rule: HttpTranscodingRule,
    pub tool: Arc<Tool>,
    pub path_params: BTreeMap<String, String>,
}

/// Extract all `google.api.http` rules (including `additional_bindings`) keyed
/// by `/<package.Service>/<Method>`.
pub fn extract_http_rules(parsed: &ParsedDescriptor) -> BTreeMap<String, Vec<HttpRule>> {
    let mut out = BTreeMap::new();
    let http_ext = parsed.pool.get_extension_by_name("google.api.http");

    for service in parsed.pool.services() {
        let svc_name = service.full_name();
        for method in service.methods() {
            let options = method.options();
            let extracted = if let Some(ext) = &http_ext {
                options
                    .has_extension(ext)
                    .then(|| options.get_extension(ext))
                    .and_then(|val| val.as_message().cloned())
                    .and_then(|msg| HttpRule::decode(msg.encode_to_vec().as_slice()).ok())
            } else {
                extract_http_rule_from_unknown(&options)
            };
            let Some(primary) = extracted else {
                continue;
            };
            let mut flattened = Vec::with_capacity(1 + primary.additional_bindings.len());
            let mut head = primary.clone();
            let extras = std::mem::take(&mut head.additional_bindings);
            flattened.push(head);
            flattened.extend(extras);
            out.insert(format!("/{svc_name}/{}", method.name()), flattened);
        }
    }
    out
}

#[derive(prost::Message)]
struct RawHttpRuleExtension {
    #[prost(message, optional, tag = "72295728")]
    http: Option<HttpRule>,
}

fn extract_http_rule_from_unknown(options: &DynamicMessage) -> Option<HttpRule> {
    for unknown in options.unknown_fields() {
        if unknown.number() == GOOGLE_API_HTTP_EXTENSION_NUMBER {
            let mut buf = Vec::new();
            unknown.encode(&mut buf);
            if let Ok(ext) = RawHttpRuleExtension::decode(buf.as_slice()) {
                return ext.http;
            }
        }
    }
    None
}

fn rule_method_and_pattern(rule: &HttpRule) -> Result<(String, String), Status> {
    match rule.pattern.as_ref() {
        Some(http_rule::Pattern::Get(path)) => Ok(("GET".into(), path.clone())),
        Some(http_rule::Pattern::Post(path)) => Ok(("POST".into(), path.clone())),
        Some(http_rule::Pattern::Put(path)) => Ok(("PUT".into(), path.clone())),
        Some(http_rule::Pattern::Delete(path)) => Ok(("DELETE".into(), path.clone())),
        Some(http_rule::Pattern::Patch(path)) => Ok(("PATCH".into(), path.clone())),
        Some(http_rule::Pattern::Custom(custom)) => {
            let verb = custom.kind.trim().to_ascii_uppercase();
            if !is_http_token(&verb) {
                return Err(Status::invalid_argument(format!(
                    "invalid custom HTTP method {:?}",
                    custom.kind
                )));
            }
            Ok((verb, custom.path.clone()))
        }
        None => Err(Status::invalid_argument(
            "google.api.http rule is missing an HTTP pattern",
        )),
    }
}

fn is_http_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Compiled router for server-side `google.api.http` REST transcoding.
#[derive(Clone)]
pub struct HttpTranscoder {
    entries: Vec<(HttpTranscodingRule, Arc<Tool>)>,
    by_method: HashMap<String, Vec<(HttpTranscodingRule, Arc<Tool>)>>,
}

impl HttpTranscoder {
    /// Compile all `google.api.http` rules for currently registered visible tools.
    pub fn from_server(server: &Server) -> Result<Self, Status> {
        let rules_by_method = extract_http_rules(server.parsed());
        let mut entries: Vec<(HttpTranscodingRule, Arc<Tool>)> = Vec::new();
        for tool in server.tools_snapshot() {
            let method_path = format!("/{}/{}", tool.service_full_name, tool.method_name);
            let Some(rules) = rules_by_method.get(&method_path) else {
                continue;
            };
            for raw_rule in rules {
                let (http_method, pattern) = rule_method_and_pattern(raw_rule)?;
                let template = PathTemplate::parse(&pattern)?;
                let rule = HttpTranscodingRule {
                    method: http_method,
                    pattern,
                    body: raw_rule.body.clone(),
                    response_body: raw_rule.response_body.clone(),
                    service_full_name: tool.service_full_name.clone(),
                    method_name: tool.method_name.clone(),
                    tool_name: tool.name.clone(),
                    template,
                };
                entries.push((rule, tool.clone()));
            }
        }
        // Higher specificity checked first; alphabetical tie-break on pattern.
        entries.sort_by(|a, b| b.0.template.specificity.cmp(&a.0.template.specificity));

        let mut by_method: HashMap<String, Vec<(HttpTranscodingRule, Arc<Tool>)>> = HashMap::new();
        for entry in &entries {
            by_method
                .entry(entry.0.method.clone())
                .or_default()
                .push(entry.clone());
        }
        Ok(Self { entries, by_method })
    }

    pub fn rules(&self) -> Vec<&HttpTranscodingRule> {
        self.entries.iter().map(|(rule, _)| rule).collect()
    }

    /// Match `(method, path)` against compiled rules.
    ///
    /// Returns `(Some(MatchedHTTPRoute), vec![])` on match,
    /// `(None, allowed_methods)` when the path matches another HTTP method
    /// (for HTTP 405), or `(None, vec![])` when no route matches (for HTTP 404).
    pub fn match_route(
        &self,
        method: &str,
        path: &str,
        unquote: bool,
    ) -> (Option<MatchedHTTPRoute>, Vec<String>) {
        let upper = method.to_ascii_uppercase();
        if let Some(method_entries) = self.by_method.get(&upper) {
            for (rule, tool) in method_entries {
                if let Some(path_params) = rule.template.match_path(path, unquote) {
                    return (
                        Some(MatchedHTTPRoute {
                            rule: rule.clone(),
                            tool: tool.clone(),
                            path_params,
                        }),
                        Vec::new(),
                    );
                }
            }
        }

        let mut allowed = BTreeSet::new();
        for (rule, _) in &self.entries {
            if rule.method != upper && rule.template.match_path(path, unquote).is_some() {
                allowed.insert(rule.method.clone());
            }
        }
        (None, allowed.into_iter().collect())
    }
}

/// Error returned while decoding a transcoded REST request.
pub enum TranscodeError {
    UnsupportedMediaType(String),
    Status(Status),
}

impl From<Status> for TranscodeError {
    fn from(status: Status) -> Self {
        Self::Status(status)
    }
}

/// Decode HTTP body, query parameters, and path variables into a `DynamicMessage`.
pub fn decode_transcoded_request(
    rule: &HttpTranscodingRule,
    tool: &Tool,
    path_params: &BTreeMap<String, String>,
    query_string: &str,
    body_bytes: &[u8],
    content_type: Option<&str>,
    ignore_unknown_query_params: bool,
) -> Result<DynamicMessage, TranscodeError> {
    let mut request = DynamicMessage::new(tool.input_desc.clone());

    // 1. Decode body when the rule binds one.
    if !rule.body.is_empty() {
        apply_body(&mut request, &rule.body, body_bytes, content_type)?;
    }

    // 2. Bind query parameters when body != "*" (AIP-127).
    if rule.body != "*" && !query_string.is_empty() {
        for (key, value) in parse_query_pairs(query_string) {
            if key.is_empty() || is_bound_field(&key, path_params, &rule.body) {
                continue;
            }
            apply_field_value(
                &mut request,
                &key,
                &value,
                "query",
                ignore_unknown_query_params,
            )?;
        }
    }

    // 3. Bind path template variables onto the request message.
    for (field_path, value) in path_params {
        apply_field_value(&mut request, field_path, value, "path", false)?;
    }

    Ok(request)
}

/// Encoded response returned by `encode_transcoded_response`.
pub enum TranscodedResponse {
    Json(Vec<u8>),
    HttpBody { content_type: String, data: Vec<u8> },
}

/// Encode a `DynamicMessage` response honoring `rule.response_body`,
/// `google.api.HttpBody`, and `preserve_proto_field_names`.
pub fn encode_transcoded_response(
    rule: &HttpTranscodingRule,
    response: &DynamicMessage,
    preserve_proto_field_names: bool,
) -> Result<TranscodedResponse, Status> {
    if rule.response_body.is_empty() || rule.response_body == "*" {
        return encode_message_or_http_body(response, preserve_proto_field_names);
    }

    let parts: Vec<&str> = rule
        .response_body
        .split('.')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return encode_message_or_http_body(response, preserve_proto_field_names);
    }

    let mut current = response.clone();
    for (idx, part) in parts.iter().enumerate() {
        let Some(field) = lookup_field(&current.descriptor(), part) else {
            return Err(Status::internal(format!(
                "response_body field {:?} not found on {}",
                rule.response_body,
                response.descriptor().full_name()
            )));
        };
        if idx < parts.len() - 1 {
            if !matches!(field.kind(), Kind::Message(_)) || field.is_list() || field.is_map() {
                return Err(Status::internal(format!(
                    "response_body intermediate field {part:?} must be a singular message"
                )));
            }
            let sub = current
                .get_field(&field)
                .as_message()
                .cloned()
                .unwrap_or_else(|| {
                    let Kind::Message(desc) = field.kind() else {
                        unreachable!();
                    };
                    DynamicMessage::new(desc)
                });
            current = sub;
            continue;
        }

        // Leaf field.
        if matches!(field.kind(), Kind::Message(_)) && !field.is_list() && !field.is_map() {
            let sub = current
                .get_field(&field)
                .as_message()
                .cloned()
                .unwrap_or_else(|| {
                    let Kind::Message(desc) = field.kind() else {
                        unreachable!();
                    };
                    DynamicMessage::new(desc)
                });
            return encode_message_or_http_body(&sub, preserve_proto_field_names);
        }

        if field.is_list()
            && !field.is_map()
            && let Kind::Message(_) = field.kind()
        {
            let opts = SerializeOptions::new().use_proto_field_name(preserve_proto_field_names);
            let mut items = Vec::new();
            if let Some(list) = current.get_field(&field).as_list() {
                for item in list {
                    let Some(item_msg) = item.as_message() else {
                        continue;
                    };
                    let mut buf = Vec::new();
                    let mut ser = serde_json::Serializer::new(&mut buf);
                    item_msg
                        .serialize_with_options(&mut ser, &opts)
                        .map_err(|e| Status::internal(format!("marshal response item: {e}")))?;
                    let val: serde_json::Value = serde_json::from_slice(&buf)
                        .map_err(|e| Status::internal(format!("marshal response item: {e}")))?;
                    items.push(val);
                }
            }
            let bytes = serde_json::to_vec(&serde_json::Value::Array(items))
                .map_err(|e| Status::internal(format!("marshal response array: {e}")))?;
            return Ok(TranscodedResponse::Json(bytes));
        }

        let opts = SerializeOptions::new()
            .use_proto_field_name(preserve_proto_field_names)
            .skip_default_fields(false);
        let mut buf = Vec::new();
        let mut ser = serde_json::Serializer::new(&mut buf);
        current
            .serialize_with_options(&mut ser, &opts)
            .map_err(|e| Status::internal(format!("marshal response: {e}")))?;
        let obj: serde_json::Value = serde_json::from_slice(&buf)
            .map_err(|e| Status::internal(format!("marshal response: {e}")))?;
        let key = if preserve_proto_field_names {
            field.name()
        } else {
            field.json_name()
        };
        let selected = obj.get(key).cloned().unwrap_or_else(|| {
            if field.is_map() {
                serde_json::json!({})
            } else if field.is_list() {
                serde_json::json!([])
            } else {
                serde_json::Value::Null
            }
        });
        let bytes = serde_json::to_vec(&selected)
            .map_err(|e| Status::internal(format!("marshal response value: {e}")))?;
        return Ok(TranscodedResponse::Json(bytes));
    }

    encode_message_or_http_body(response, preserve_proto_field_names)
}

fn encode_message_or_http_body(
    message: &DynamicMessage,
    preserve_proto_field_names: bool,
) -> Result<TranscodedResponse, Status> {
    if message.descriptor().full_name() == HTTP_BODY_TYPE {
        let content_type = message
            .get_field_by_name("content_type")
            .and_then(|v| v.as_str().map(str::to_string))
            .filter(|ct| !ct.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let data = message
            .get_field_by_name("data")
            .and_then(|v| v.as_bytes().map(|b| b.to_vec()))
            .unwrap_or_default();
        return Ok(TranscodedResponse::HttpBody { content_type, data });
    }
    let opts = SerializeOptions::new().use_proto_field_name(preserve_proto_field_names);
    let mut buf = Vec::with_capacity(128);
    let mut ser = serde_json::Serializer::new(&mut buf);
    message
        .serialize_with_options(&mut ser, &opts)
        .map_err(|e| Status::internal(format!("marshal response: {e}")))?;
    Ok(TranscodedResponse::Json(buf))
}

fn apply_body(
    request: &mut DynamicMessage,
    body_selector: &str,
    body_bytes: &[u8],
    content_type: Option<&str>,
) -> Result<(), TranscodeError> {
    if body_selector == "*" {
        if request.descriptor().full_name() == HTTP_BODY_TYPE {
            set_http_body(request, content_type, body_bytes);
            return Ok(());
        }
        if body_bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        require_json_content_type(content_type)?;
        let mut de = serde_json::Deserializer::from_slice(body_bytes);
        let parsed = DynamicMessage::deserialize_with_options(
            request.descriptor(),
            &mut de,
            &DeserializeOptions::new(),
        )
        .map_err(|e| invalid_argument_from_json_error(&e.to_string()))?;
        *request = parsed;
        return Ok(());
    }

    let parts: Vec<&str> = body_selector.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err(Status::invalid_argument(format!(
            "body field {body_selector:?} does not exist on {}",
            request.descriptor().full_name()
        ))
        .into());
    }

    let leaf_name = parts[parts.len() - 1];
    let parent = descend_message_path(request, &parts[..parts.len() - 1], body_selector)?;
    let parent_desc = parent.descriptor();
    let Some(target_field) = lookup_field(&parent_desc, leaf_name) else {
        return Err(Status::invalid_argument(format!(
            "body field {body_selector:?} does not exist on {}",
            parent_desc.full_name()
        ))
        .into());
    };

    if let Kind::Message(sub_desc) = target_field.kind()
        && !target_field.is_list()
        && !target_field.is_map()
    {
        if sub_desc.full_name() == HTTP_BODY_TYPE {
            let mut submsg = DynamicMessage::new(sub_desc);
            set_http_body(&mut submsg, content_type, body_bytes);
            parent.set_field(&target_field, ReflectValue::Message(submsg));
            return Ok(());
        }
        if body_bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        require_json_content_type(content_type)?;
        let mut de = serde_json::Deserializer::from_slice(body_bytes);
        let submsg =
            DynamicMessage::deserialize_with_options(sub_desc, &mut de, &DeserializeOptions::new())
                .map_err(|e| invalid_argument_from_json_error(&e.to_string()))?;
        parent.set_field(&target_field, ReflectValue::Message(submsg));
        return Ok(());
    }

    if body_bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    require_json_content_type(content_type)?;
    let parsed_value: serde_json::Value = serde_json::from_slice(body_bytes)
        .map_err(|e| invalid_argument_from_json_error(&e.to_string()))?;
    let mut wrapper = serde_json::Map::new();
    wrapper.insert(target_field.name().to_string(), parsed_value);
    let parsed_parent = DynamicMessage::deserialize_with_options(
        parent_desc,
        serde_json::Value::Object(wrapper),
        &DeserializeOptions::new(),
    )
    .map_err(|e| invalid_argument_from_json_error(&e.to_string()))?;
    if parsed_parent.has_field(&target_field) {
        let val = parsed_parent.get_field(&target_field).into_owned();
        parent.set_field(&target_field, val);
    }
    Ok(())
}

fn descend_message_path<'a>(
    mut current: &'a mut DynamicMessage,
    parts: &[&str],
    full_path: &str,
) -> Result<&'a mut DynamicMessage, Status> {
    for part in parts {
        let desc = current.descriptor();
        let Some(field) = lookup_field(&desc, part) else {
            return Err(Status::invalid_argument(format!(
                "body field {full_path:?} does not exist on {}",
                desc.full_name()
            )));
        };
        if !matches!(field.kind(), Kind::Message(_)) || field.is_list() || field.is_map() {
            return Err(Status::invalid_argument(format!(
                "body intermediate field {part:?} must be a singular message"
            )));
        }
        current = current
            .get_field_mut(&field)
            .as_message_mut()
            .expect("singular message field");
    }
    Ok(current)
}

fn set_http_body(message: &mut DynamicMessage, content_type: Option<&str>, body_bytes: &[u8]) {
    if let Some(ct) = content_type.filter(|ct| !ct.is_empty()) {
        message.set_field_by_name("content_type", ReflectValue::String(ct.to_string()));
    }
    message.set_field_by_name(
        "data",
        ReflectValue::Bytes(Bytes::copy_from_slice(body_bytes)),
    );
}

fn require_json_content_type(content_type: Option<&str>) -> Result<(), TranscodeError> {
    let media = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if !media.eq_ignore_ascii_case("application/json") {
        return Err(TranscodeError::UnsupportedMediaType(
            "REST request body requires Content-Type: application/json".to_string(),
        ));
    }
    Ok(())
}

fn is_bound_field(key: &str, path_params: &BTreeMap<String, String>, body_prefix: &str) -> bool {
    if path_params.contains_key(key) {
        return true;
    }
    !body_prefix.is_empty() && (key == body_prefix || key.starts_with(&format!("{body_prefix}.")))
}

fn lookup_field(desc: &MessageDescriptor, name: &str) -> Option<FieldDescriptor> {
    desc.get_field_by_name(name)
        .or_else(|| desc.get_field_by_json_name(name))
}

fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_form_component(raw_k), decode_form_component(raw_v))
        })
        .collect()
}

fn decode_form_component(input: &str) -> String {
    let replaced = input.replace('+', " ");
    percent_decode(&replaced).unwrap_or(replaced)
}

fn apply_field_value(
    message: &mut DynamicMessage,
    field_path: &str,
    raw_value: &str,
    source: &str,
    ignore_unknown: bool,
) -> Result<(), Status> {
    let parts: Vec<&str> = field_path.split('.').collect();
    let mut current = message;

    for idx in 0..parts.len() {
        let part = parts[idx];
        let desc = current.descriptor();
        let Some(field) = lookup_field(&desc, part) else {
            if ignore_unknown {
                return Ok(());
            }
            return Err(bad_field(
                field_path,
                format!("unknown {source} parameter {field_path:?}"),
            ));
        };

        let is_last = idx == parts.len() - 1;
        if !is_last {
            if field.is_map() {
                if idx != parts.len() - 2 {
                    return Err(bad_field(
                        field_path,
                        format!(
                            "nested map path {field_path:?} is not supported in {source} parameters"
                        ),
                    ));
                }
                let Kind::Message(map_entry) = field.kind() else {
                    return Err(bad_field(
                        field_path,
                        format!("map field {field_path:?} has no entry descriptor"),
                    ));
                };
                let key_field = map_entry.map_entry_key_field();
                let val_field = map_entry.map_entry_value_field();
                if matches!(val_field.kind(), Kind::Message(_)) {
                    return Err(bad_field(
                        field_path,
                        format!(
                            "map field {field_path:?} with message values cannot be bound via {source} parameters"
                        ),
                    ));
                }
                let map_key =
                    convert_scalar(&key_field.kind(), parts[parts.len() - 1], field_path)?
                        .into_map_key()
                        .ok_or_else(|| {
                            bad_field(
                                field_path,
                                format!("unsupported map key type for {field_path:?}"),
                            )
                        })?;
                let map_val = convert_scalar(&val_field.kind(), raw_value, field_path)?;
                let map = current
                    .get_field_mut(&field)
                    .as_map_mut()
                    .expect("map field");
                map.insert(map_key, map_val);
                return Ok(());
            }

            if !matches!(field.kind(), Kind::Message(_)) || field.is_list() {
                return Err(bad_field(
                    field_path,
                    format!("field {part:?} in {field_path:?} is not a singular message"),
                ));
            }
            current = current
                .get_field_mut(&field)
                .as_message_mut()
                .expect("singular message field");
            continue;
        }

        // Leaf segment.
        if field.is_map() {
            return Err(bad_field(
                field_path,
                format!(
                    "map field {field_path:?} requires a key suffix (e.g. {}.<key>)",
                    field.name()
                ),
            ));
        }
        if field.is_list() {
            if matches!(field.kind(), Kind::Message(_)) {
                return Err(bad_field(
                    field_path,
                    format!(
                        "repeated message field {field_path:?} cannot be bound via {source} parameters"
                    ),
                ));
            }
            let val = convert_scalar(&field.kind(), raw_value, field_path)?;
            current
                .get_field_mut(&field)
                .as_list_mut()
                .expect("list field")
                .push(val);
            return Ok(());
        }

        if let Kind::Message(msg_desc) = field.kind() {
            let submsg = build_well_known_message(msg_desc, raw_value, field_path)?;
            current.set_field(&field, ReflectValue::Message(submsg));
            return Ok(());
        }

        let val = convert_scalar(&field.kind(), raw_value, field_path)?;
        current.set_field(&field, val);
        return Ok(());
    }

    Ok(())
}

fn build_well_known_message(
    msg_desc: MessageDescriptor,
    raw_value: &str,
    field_path: &str,
) -> Result<DynamicMessage, Status> {
    let full_name = msg_desc.full_name().to_string();
    match full_name.as_str() {
        "google.protobuf.FieldMask" => {
            if raw_value.contains('_') {
                let mut paths = Vec::new();
                for segment in raw_value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !is_valid_field_path(segment) {
                        return Err(bad_field(
                            field_path,
                            format!(
                                "invalid google.protobuf.FieldMask path {segment:?} for {field_path:?}"
                            ),
                        ));
                    }
                    paths.push(ReflectValue::String(segment.to_string()));
                }
                let mut msg = DynamicMessage::new(msg_desc);
                msg.set_field_by_name("paths", ReflectValue::List(paths));
                return Ok(msg);
            }
            DynamicMessage::deserialize_with_options(
                msg_desc,
                serde_json::Value::String(raw_value.to_string()),
                &DeserializeOptions::new(),
            )
            .map_err(|e| {
                bad_field(
                    field_path,
                    format!("invalid {full_name} value for {field_path:?}: {e}"),
                )
            })
        }
        "google.protobuf.Timestamp" | "google.protobuf.Duration" => {
            DynamicMessage::deserialize_with_options(
                msg_desc,
                serde_json::Value::String(raw_value.to_string()),
                &DeserializeOptions::new(),
            )
            .map_err(|e| {
                bad_field(
                    field_path,
                    format!("invalid {full_name} value for {field_path:?}: {e}"),
                )
            })
        }
        "google.protobuf.BoolValue"
        | "google.protobuf.BytesValue"
        | "google.protobuf.DoubleValue"
        | "google.protobuf.FloatValue"
        | "google.protobuf.Int32Value"
        | "google.protobuf.Int64Value"
        | "google.protobuf.StringValue"
        | "google.protobuf.UInt32Value"
        | "google.protobuf.UInt64Value" => {
            let value_field = msg_desc.get_field_by_name("value").ok_or_else(|| {
                bad_field(field_path, format!("wrapper {full_name} missing value"))
            })?;
            let val = convert_scalar(&value_field.kind(), raw_value, field_path)?;
            let mut msg = DynamicMessage::new(msg_desc);
            msg.set_field(&value_field, val);
            Ok(msg)
        }
        _ => Err(bad_field(
            field_path,
            format!(
                "message field {field_path:?} ({full_name}) cannot be bound from a scalar value"
            ),
        )),
    }
}

fn convert_scalar(kind: &Kind, raw: &str, field_path: &str) -> Result<ReflectValue, Status> {
    match kind {
        Kind::String => Ok(ReflectValue::String(raw.to_string())),
        Kind::Bool => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(ReflectValue::Bool(true)),
            "false" | "0" => Ok(ReflectValue::Bool(false)),
            _ => Err(bad_field(
                field_path,
                format!("invalid boolean value {raw:?} for {field_path:?}"),
            )),
        },
        Kind::Int32 | Kind::Sint32 | Kind::Sfixed32 => {
            parse_int::<i32>(raw, field_path).map(ReflectValue::I32)
        }
        Kind::Uint32 | Kind::Fixed32 => parse_int::<u32>(raw, field_path).map(ReflectValue::U32),
        Kind::Int64 | Kind::Sint64 | Kind::Sfixed64 => {
            parse_int::<i64>(raw, field_path).map(ReflectValue::I64)
        }
        Kind::Uint64 | Kind::Fixed64 => parse_int::<u64>(raw, field_path).map(ReflectValue::U64),
        Kind::Float => {
            let value: f32 = raw.trim().parse().map_err(|_| {
                bad_field(
                    field_path,
                    format!("invalid float value {raw:?} for {field_path:?}"),
                )
            })?;
            if !value.is_finite() {
                return Err(bad_field(
                    field_path,
                    format!("non-finite float value {raw:?} for {field_path:?}"),
                ));
            }
            Ok(ReflectValue::F32(value))
        }
        Kind::Double => {
            let value: f64 = raw.trim().parse().map_err(|_| {
                bad_field(
                    field_path,
                    format!("invalid float value {raw:?} for {field_path:?}"),
                )
            })?;
            if !value.is_finite() {
                return Err(bad_field(
                    field_path,
                    format!("non-finite float value {raw:?} for {field_path:?}"),
                ));
            }
            Ok(ReflectValue::F64(value))
        }
        Kind::Bytes => {
            let normalized = raw.replace('-', "+").replace('_', "/");
            let pad = (4 - (normalized.len() % 4)) % 4;
            let mut padded = normalized;
            for _ in 0..pad {
                padded.push('=');
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(padded.as_bytes())
                .map_err(|_| {
                    bad_field(
                        field_path,
                        format!("invalid base64 bytes value for {field_path:?}"),
                    )
                })?;
            Ok(ReflectValue::Bytes(Bytes::from(decoded)))
        }
        Kind::Enum(enum_desc) => {
            if let Some(val) = enum_desc.get_value_by_name(raw) {
                return Ok(ReflectValue::EnumNumber(val.number()));
            }
            let number = parse_int::<i32>(raw, field_path).map_err(|_| {
                bad_field(
                    field_path,
                    format!(
                        "invalid enum value {raw:?} for {field_path:?} ({})",
                        enum_desc.full_name()
                    ),
                )
            })?;
            if enum_desc.get_value(number).is_none() {
                return Err(bad_field(
                    field_path,
                    format!(
                        "unknown enum number {number} for {field_path:?} ({})",
                        enum_desc.full_name()
                    ),
                ));
            }
            Ok(ReflectValue::EnumNumber(number))
        }
        Kind::Message(_) => Err(bad_field(
            field_path,
            format!("unsupported field type for {field_path:?}"),
        )),
    }
}

fn parse_int<T: std::str::FromStr>(raw: &str, field_path: &str) -> Result<T, Status> {
    let text = raw.trim();
    if text.is_empty() || !text.is_ascii() {
        return Err(bad_field(
            field_path,
            format!("invalid integer value {raw:?} for {field_path:?}"),
        ));
    }
    text.parse::<T>().map_err(|_| {
        bad_field(
            field_path,
            format!("integer value {raw:?} invalid or out of range for {field_path:?}"),
        )
    })
}

fn bad_field(field_path: &str, message: String) -> Status {
    Status::with_error_details(
        Code::InvalidArgument,
        message.clone(),
        ErrorDetails::with_bad_request_violation(field_path, message),
    )
}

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

/// Kept for type-checking compatibility of map keys if needed.
#[allow(dead_code)]
fn _ensure_map_key_exhaustive(key: MapKey) -> MapKey {
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_template_validation_and_specificity() {
        for bad in [
            "v1/no-leading-slash",
            "/v1/{unclosed",
            "/v1/unopened}",
            "/v1/{}",
            "/v1/{a{b}}",
            "/v1/foo{id}",
            "/v1/{id}bar",
            "/v1/{123invalid}",
            "/v1/{a}/{a}",
            "/v1/{a=tables//foo}",
            "/v1/{a=**}/more",
            "/v1/{a=foo*bar}",
        ] {
            assert!(
                PathTemplate::parse(bad).is_err(),
                "expected invalid template error for {bad:?}"
            );
        }

        let t_verb = PathTemplate::parse("/v1/tables/{table_id}:append").unwrap();
        let t_plain = PathTemplate::parse("/v1/tables/{table_id}").unwrap();
        let t_prefix = PathTemplate::parse("/v1/{name=tables/*}").unwrap();
        let t_multi = PathTemplate::parse("/v1/{path=**}").unwrap();

        assert!(t_verb.specificity > t_plain.specificity);
        assert!(t_plain.specificity > t_multi.specificity);
        assert!(t_prefix.specificity > t_multi.specificity);

        assert_eq!(
            t_verb.match_path("/v1/tables/events:append", false),
            Some(BTreeMap::from([("table_id".into(), "events".into())]))
        );
        assert_eq!(
            t_prefix.match_path("/v1/tables/events", false),
            Some(BTreeMap::from([("name".into(), "tables/events".into())]))
        );
        assert_eq!(t_prefix.match_path("/v1/tables/events/extra", false), None);
        assert_eq!(
            t_multi.match_path("/v1/a/b/c", false),
            Some(BTreeMap::from([("path".into(), "a/b/c".into())]))
        );
        assert_eq!(
            t_plain.match_path("/v1/tables/my%20table%2F1", true),
            Some(BTreeMap::from([("table_id".into(), "my table/1".into())]))
        );
    }
}
