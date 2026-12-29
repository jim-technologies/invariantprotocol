"""Progressive 3-tier lazy MCP tool discovery (``_search``, ``_describe``, ``_invoke``).

When a server exposes dozens or hundreds of RPCs, emitting every full JSON
Schema in ``tools/list`` bloats the initial LLM prompt. ``McpDiscoveryMode.LAZY``
replaces that list with three compact discovery meta-tools plus any explicitly
pinned or extra custom tools, while direct ``tools/call`` remains available for
every visible tool.
"""

from __future__ import annotations

import copy
import json
import math
import re
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass, field
from enum import Enum
from typing import TYPE_CHECKING, Any, cast

from google.protobuf import descriptor_pb2
from google.protobuf.message import Message

from buf.validate import validate_pb2
from invariant.errors import InvariantError, invalid_argument, not_found

if TYPE_CHECKING:
    from invariant.descriptor import ParsedDescriptor
    from invariant.schema import SchemaGenerator
    from invariant.server import Server, Tool

DEFAULT_LAZY_SEARCH_LIMIT = 8
MAX_LAZY_SEARCH_LIMIT = 25
MAX_CONFIGURABLE_SEARCH_LIMIT = 100
DEFAULT_LAZY_DESCRIBE_BATCH = 10
MAX_LAZY_DESCRIBE_BATCH = 20
DEFAULT_LAZY_META_TOOL_PREFIX = "invariant_tools"
MAX_LAZY_QUERY_CHARS = 512
MAX_LAZY_QUERY_TERMS = 32
MAX_LAZY_SERVICE_FILTER_CHARS = 256
MAX_LAZY_TOOL_NAME_CHARS = 512
MAX_LAZY_SUMMARY_CHARS = 200

_BM25_K1 = 1.5
_BM25_B = 0.75
_PREFIX_RE = re.compile(r"^[a-z][a-z0-9_]{0,31}$")
_RESERVED_SEARCH_PARAMS = frozenset({"query", "service", "limit"})
_RESERVED_INVOKE_PARAMS = frozenset({"tool_name", "arguments"})


class McpDiscoveryMode(Enum):
    """Controls how registered RPC tools are surfaced through MCP ``tools/list``."""

    FULL = "full"
    LAZY = "lazy"


class _LazyMetaTool(Enum):
    SEARCH = "search"
    DESCRIBE = "describe"
    INVOKE = "invoke"


@dataclass(frozen=True, slots=True)
class MCPTool:
    """Custom MCP tool registered alongside projected protobuf RPC tools."""

    name: str
    description: str
    input_schema: dict[str, Any]
    handler: Callable[[dict[str, Any], Any], Awaitable[dict[str, Any] | str]]

    def __post_init__(self) -> None:
        trimmed = self.name.strip()
        if not trimmed or trimmed != self.name:
            raise ValueError(f"MCP tool name {self.name!r} must be a non-empty trimmed string")
        if not isinstance(self.input_schema, dict):
            raise ValueError(f"MCP tool {self.name!r} input_schema must be a dict")
        if not callable(self.handler):
            raise ValueError(f"MCP tool {self.name!r} handler must be callable")

    def catalog_entry(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": copy.deepcopy(self.input_schema),
        }


@dataclass(frozen=True, slots=True)
class MCPInvokeRequest:
    """Context object passed to ``MCPConfig.before_invoke`` before RPC execution."""

    tool: Tool
    request: Message
    arguments: Mapping[str, Any]
    extra_params: Mapping[str, Any]
    context: Any
    via_lazy_invoke: bool = False


MCPToolFilter = Callable[["Tool", Any], bool]
MCPToolMetadataProvider = Callable[["Tool"], Mapping[str, Any]]
MCPBeforeInvokeHook = Callable[[MCPInvokeRequest], Awaitable[dict[str, Any] | None]]
MCPResultFormatter = Callable[["Tool", dict[str, Any], Any], dict[str, Any]]
MCPErrorFormatter = Callable[[Exception, Any], InvariantError]


@dataclass(frozen=True, slots=True)
class LazyMcpConfig:
    """Configuration for ``McpDiscoveryMode.LAZY`` progressive 3-tier discovery."""

    pinned_tools: tuple[str, ...] = ()
    default_search_limit: int = DEFAULT_LAZY_SEARCH_LIMIT
    max_search_limit: int = MAX_LAZY_SEARCH_LIMIT
    max_describe_batch: int = DEFAULT_LAZY_DESCRIBE_BATCH
    meta_tool_prefix: str = DEFAULT_LAZY_META_TOOL_PREFIX
    allow_short_method_names: bool = False
    include_output_schema: bool = True
    enrich_protovalidate: bool = True
    extra_search_filters: Mapping[str, dict[str, Any]] = field(default_factory=dict)
    extra_invoke_properties: Mapping[str, dict[str, Any]] = field(default_factory=dict)

    @property
    def search_tool_name(self) -> str:
        return f"{self.meta_tool_prefix}_search"

    @property
    def describe_tool_name(self) -> str:
        return f"{self.meta_tool_prefix}_describe"

    @property
    def invoke_tool_name(self) -> str:
        return f"{self.meta_tool_prefix}_invoke"

    def match_meta_tool(self, name: str) -> _LazyMetaTool | None:
        if not name.startswith(self.meta_tool_prefix):
            return None
        suffix = name[len(self.meta_tool_prefix) :]
        if suffix == "_search":
            return _LazyMetaTool.SEARCH
        if suffix == "_describe":
            return _LazyMetaTool.DESCRIBE
        if suffix == "_invoke":
            return _LazyMetaTool.INVOKE
        return None

    def validate_and_normalize(self) -> LazyMcpConfig:
        if not _PREFIX_RE.fullmatch(self.meta_tool_prefix):
            raise ValueError(f"meta_tool_prefix {self.meta_tool_prefix!r} must match ^[a-z][a-z0-9_]{{0,31}}$")
        if self.max_search_limit < 0 or self.default_search_limit < 0 or self.max_describe_batch < 0:
            raise ValueError("lazy MCP search/describe limits must be non-negative")

        max_search = (
            MAX_LAZY_SEARCH_LIMIT
            if self.max_search_limit == 0
            else min(self.max_search_limit, MAX_CONFIGURABLE_SEARCH_LIMIT)
        )
        default_search = (
            min(DEFAULT_LAZY_SEARCH_LIMIT, max_search)
            if self.default_search_limit == 0
            else min(self.default_search_limit, max_search)
        )
        max_describe = (
            DEFAULT_LAZY_DESCRIBE_BATCH
            if self.max_describe_batch == 0
            else min(self.max_describe_batch, MAX_LAZY_DESCRIBE_BATCH)
        )

        seen: set[str] = set()
        pinned: list[str] = []
        for raw_name in self.pinned_tools:
            trimmed = raw_name.strip()
            if not trimmed or trimmed != raw_name:
                raise ValueError(f"pinned_tools entry {raw_name!r} must be a non-empty trimmed tool name")
            if self.match_meta_tool(raw_name) is not None:
                raise ValueError(f"pinned_tools entry {raw_name!r} conflicts with a discovery meta-tool")
            if raw_name not in seen:
                seen.add(raw_name)
                pinned.append(raw_name)

        search_filters: dict[str, dict[str, Any]] = {}
        for key, schema in self.extra_search_filters.items():
            if not key or key in _RESERVED_SEARCH_PARAMS:
                raise ValueError(f"extra_search_filters key {key!r} is empty or conflicts with a built-in parameter")
            search_filters[key] = copy.deepcopy(schema)

        invoke_props: dict[str, dict[str, Any]] = {}
        for key, schema in self.extra_invoke_properties.items():
            if not key or key in _RESERVED_INVOKE_PARAMS:
                raise ValueError(f"extra_invoke_properties key {key!r} is empty or conflicts with a built-in parameter")
            invoke_props[key] = copy.deepcopy(schema)

        return LazyMcpConfig(
            pinned_tools=tuple(pinned),
            default_search_limit=default_search,
            max_search_limit=max_search,
            max_describe_batch=max_describe,
            meta_tool_prefix=self.meta_tool_prefix,
            allow_short_method_names=self.allow_short_method_names,
            include_output_schema=self.include_output_schema,
            enrich_protovalidate=self.enrich_protovalidate,
            extra_search_filters=search_filters,
            extra_invoke_properties=invoke_props,
        )


@dataclass(frozen=True, slots=True)
class MCPConfig:
    """Unified public MCP configuration shared by stdio and Streamable HTTP."""

    discovery_mode: McpDiscoveryMode = McpDiscoveryMode.FULL
    lazy: LazyMcpConfig | None = None
    server_name: str | None = None
    server_version: str | None = None
    instructions: str | None = None
    supported_protocol_versions: tuple[str, ...] = ("2025-11-25",)
    extra_tools: tuple[MCPTool, ...] = ()
    tool_filter: MCPToolFilter | None = None
    tool_metadata: MCPToolMetadataProvider | None = None
    before_invoke: MCPBeforeInvokeHook | None = None
    result_formatter: MCPResultFormatter | None = None
    error_formatter: MCPErrorFormatter | None = None
    require_event_stream_accept: bool = True
    require_protocol_version_header: bool = True
    response_headers: tuple[tuple[str, str], ...] = ()

    def validate_and_normalize(self) -> MCPConfig:
        if not isinstance(self.discovery_mode, McpDiscoveryMode):
            raise ValueError(f"discovery_mode must be McpDiscoveryMode, got {self.discovery_mode!r}")

        normalized_lazy: LazyMcpConfig | None = None
        if self.discovery_mode is McpDiscoveryMode.LAZY:
            normalized_lazy = (self.lazy or LazyMcpConfig()).validate_and_normalize()
        elif self.lazy is not None:
            raise ValueError("lazy config can only be set when discovery_mode is McpDiscoveryMode.LAZY")

        versions = tuple(dict.fromkeys(v.strip() for v in self.supported_protocol_versions if v.strip()))
        if not versions:
            raise ValueError("supported_protocol_versions must contain at least one protocol version")

        seen_extra: set[str] = set()
        extra_tools: list[MCPTool] = []
        for tool in self.extra_tools:
            if not isinstance(tool, MCPTool):
                raise ValueError(f"extra_tools entries must be MCPTool instances, got {tool!r}")
            if tool.name in seen_extra:
                raise ValueError(f"duplicate extra MCP tool name {tool.name!r}")
            if normalized_lazy is not None and normalized_lazy.match_meta_tool(tool.name) is not None:
                raise ValueError(f"extra MCP tool {tool.name!r} conflicts with a discovery meta-tool")
            seen_extra.add(tool.name)
            extra_tools.append(tool)

        return MCPConfig(
            discovery_mode=self.discovery_mode,
            lazy=normalized_lazy,
            server_name=self.server_name,
            server_version=self.server_version,
            instructions=self.instructions,
            supported_protocol_versions=versions,
            extra_tools=tuple(extra_tools),
            tool_filter=self.tool_filter,
            tool_metadata=self.tool_metadata,
            before_invoke=self.before_invoke,
            result_formatter=self.result_formatter,
            error_formatter=self.error_formatter,
            require_event_stream_accept=self.require_event_stream_accept,
            require_protocol_version_header=self.require_protocol_version_header,
            response_headers=tuple((k.strip().lower(), v) for k, v in self.response_headers if k.strip()),
        )


def lazy_tool_catalog(server: Server, config: LazyMcpConfig, *, context: Any = None) -> list[dict[str, Any]]:
    """Build the compact MCP ``tools/list`` payload for ``McpDiscoveryMode.LAZY``."""
    search_props: dict[str, Any] = {
        "query": {
            "type": "string",
            "description": "Search keywords (empty string lists tools alphabetically).",
            "maxLength": MAX_LAZY_QUERY_CHARS,
        },
        "service": {
            "type": "string",
            "description": "Optional service name or package prefix filter.",
        },
        "limit": {
            "type": "integer",
            "description": "Max matches to return.",
            "minimum": 1,
            "maximum": config.max_search_limit,
        },
    }
    for key, prop_schema in config.extra_search_filters.items():
        search_props[key] = copy.deepcopy(prop_schema)

    invoke_props: dict[str, Any] = {
        "tool_name": {"type": "string", "description": "Registered tool name."},
        "arguments": {"type": "object", "description": "JSON request payload."},
    }
    for key, prop_schema in config.extra_invoke_properties.items():
        invoke_props[key] = copy.deepcopy(prop_schema)

    catalog: list[dict[str, Any]] = [
        {
            "name": config.search_tool_name,
            "description": "Search registered RPC tools by keyword, service, or intent.",
            "inputSchema": {
                "type": "object",
                "properties": search_props,
                "additionalProperties": False,
            },
        },
        {
            "name": config.describe_tool_name,
            "description": "Fetch full input/output JSON Schemas for specific tool names.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_names": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "maxItems": config.max_describe_batch,
                        "description": "Registered tool names to describe.",
                    }
                },
                "required": ["tool_names"],
                "additionalProperties": False,
            },
        },
        {
            "name": config.invoke_tool_name,
            "description": "Invoke a discovered RPC tool by name with JSON arguments.",
            "inputSchema": {
                "type": "object",
                "properties": invoke_props,
                "required": ["tool_name"],
                "additionalProperties": False,
            },
        },
    ]

    tool_filter = server._mcp_config.tool_filter
    for pinned_name in config.pinned_tools:
        tool = server._tools.get(pinned_name)
        if tool is None:
            continue
        if tool_filter is not None and not tool_filter(tool.public_metadata(), context):
            continue
        entry: dict[str, Any] = {
            "name": tool.name,
            "description": tool.description,
            "inputSchema": copy.deepcopy(tool.input_schema),
        }
        if tool.server_streaming:
            entry["_meta"] = {"streaming": True}
        catalog.append(entry)

    for extra_tool in server._mcp_config.extra_tools:
        catalog.append(extra_tool.catalog_entry())

    return catalog


# ---------- BM25 deterministic search index ----------


@dataclass(frozen=True, slots=True)
class _IndexedTool:
    name: str
    name_lower: str
    method_name: str
    method_lower: str
    service: str
    service_lower: str
    service_simple_lower: str
    summary: str
    metadata: dict[str, Any]
    weighted_tf: dict[str, float]
    doc_len: float


class LazyToolIndex:
    """Immutable deterministic BM25 index over registered RPC tools."""

    def __init__(
        self,
        *,
        docs: list[_IndexedTool],
        df: dict[str, int],
        avg_doc_len: float,
        by_method: dict[str, list[str]],
        fds: descriptor_pb2.FileDescriptorSet | None,
        parsed: ParsedDescriptor,
        schema_gen: SchemaGenerator,
        tool_metadata: MCPToolMetadataProvider | None,
    ) -> None:
        self._docs = docs
        self._df = df
        self._avg_doc_len = avg_doc_len
        self._by_method = by_method
        self._fds = fds
        self._parsed = parsed
        self._schema_gen = schema_gen
        self._tool_metadata = tool_metadata
        self._message_protos = _index_message_protos(fds)
        self._described_cache: dict[tuple[str, bool, bool], dict[str, Any]] = {}

    @classmethod
    def build(
        cls,
        tools: Sequence[Any],
        parsed: ParsedDescriptor,
        schema_gen: SchemaGenerator,
        *,
        fds: descriptor_pb2.FileDescriptorSet | None = None,
        tool_metadata: MCPToolMetadataProvider | None = None,
    ) -> LazyToolIndex:
        docs: list[_IndexedTool] = []
        df: dict[str, int] = {}
        by_method: dict[str, list[str]] = {}
        total_len = 0.0

        for tool in sorted(tools, key=lambda item: item.name):
            weighted_tf: dict[str, float] = {}
            _add_weighted_tokens(weighted_tf, tool.method_name, 3.0)
            _add_weighted_tokens(weighted_tf, tool.service_full_name, 2.0)
            if tool.description != tool.name:
                _add_weighted_tokens(weighted_tf, tool.description, 2.5)
            svc_info = parsed.services.get(tool.service_full_name)
            if svc_info is not None and svc_info.comment:
                _add_weighted_tokens(weighted_tf, svc_info.comment, 1.0)
            msg_info = parsed.messages.get(tool.input_type)
            if msg_info is not None:
                if msg_info.comment:
                    _add_weighted_tokens(weighted_tf, msg_info.comment, 0.5)
                for field_info in msg_info.fields:
                    _add_weighted_tokens(weighted_tf, field_info.name, 0.5)
                    if field_info.comment:
                        _add_weighted_tokens(weighted_tf, field_info.comment, 0.5)

            metadata: dict[str, Any] = {}
            if tool_metadata is not None:
                raw_meta = tool_metadata(tool.public_metadata() if hasattr(tool, "public_metadata") else tool)
                metadata = dict(raw_meta)
                for value in metadata.values():
                    if isinstance(value, str) and value:
                        _add_weighted_tokens(weighted_tf, value, 1.0)

            doc_len = sum(weighted_tf.values())
            total_len += doc_len
            for term in weighted_tf:
                df[term] = df.get(term, 0) + 1

            service_lower = tool.service_full_name.lower()
            service_simple_lower = service_lower.rsplit(".", 1)[-1]
            docs.append(
                _IndexedTool(
                    name=tool.name,
                    name_lower=tool.name.lower(),
                    method_name=tool.method_name,
                    method_lower=tool.method_name.lower(),
                    service=tool.service_full_name,
                    service_lower=service_lower,
                    service_simple_lower=service_simple_lower,
                    summary=first_sentence_summary(tool.description, MAX_LAZY_SUMMARY_CHARS),
                    metadata=metadata,
                    weighted_tf=weighted_tf,
                    doc_len=doc_len,
                )
            )
            by_method.setdefault(tool.method_name, []).append(tool.name)

        avg_doc_len = (total_len / len(docs)) if docs and total_len > 0.0 else 1.0
        return cls(
            docs=docs,
            df=df,
            avg_doc_len=avg_doc_len,
            by_method=by_method,
            fds=fds,
            parsed=parsed,
            schema_gen=schema_gen,
            tool_metadata=tool_metadata,
        )

    def resolve_tool_name(
        self,
        raw_name: str,
        *,
        all_tools: Mapping[str, Any],
        allow_short_method_names: bool,
        visible_names: set[str] | None = None,
    ) -> str | None:
        name = raw_name.strip()
        if name in all_tools:
            if visible_names is not None and name not in visible_names:
                return None
            return name
        if not allow_short_method_names:
            return None
        candidates = [
            full_name
            for full_name in self._by_method.get(name, ())
            if visible_names is None or full_name in visible_names
        ]
        if len(candidates) == 1:
            return candidates[0]
        if len(candidates) > 1:
            choices = ", ".join(sorted(candidates))
            raise invalid_argument(f"ambiguous tool name {name!r}; specify one of: {choices}")
        return None

    def search(
        self,
        query: str,
        service_filter: str | None,
        limit: int,
        *,
        extra_filters: Mapping[str, Any] | None = None,
        visible_names: set[str] | None = None,
    ) -> dict[str, Any]:
        eligible = [doc for doc in self._docs if visible_names is None or doc.name in visible_names]
        total_registered = len(eligible)

        service_lower = service_filter.strip().lower() if service_filter and service_filter.strip() else None
        filtered = [
            doc
            for doc in eligible
            if (service_lower is None or _service_matches(doc, service_lower))
            and _metadata_matches(doc.metadata, extra_filters)
        ]

        trimmed_query = query.strip()
        if not trimmed_query:
            ordered = sorted(filtered, key=lambda doc: doc.name)
            truncated = len(ordered) > limit
            return {
                "matches": [
                    {
                        **doc.metadata,
                        "name": doc.name,
                        "service": doc.service,
                        "method": doc.method_name,
                        "summary": doc.summary,
                        "score": 0.0,
                    }
                    for doc in ordered[:limit]
                ],
                "total_registered": total_registered,
                "truncated": truncated,
            }

        query_lower = trimmed_query.lower()
        query_terms = capped_query_terms(trimmed_query)
        corpus_size = float(len(self._docs))

        scored: list[tuple[float, _IndexedTool]] = []
        for doc in filtered:
            score = 0.0
            norm = 1.0 - _BM25_B + _BM25_B * (doc.doc_len / self._avg_doc_len)
            for term in query_terms:
                tf = doc.weighted_tf.get(term)
                if tf is not None:
                    df = float(self._df.get(term, 0))
                    idf = math.log((corpus_size - df + 0.5) / (df + 0.5) + 1.0)
                    score += idf * ((tf * (_BM25_K1 + 1.0)) / (tf + _BM25_K1 * norm))
                elif len(term) >= 3:
                    best_partial = 0.0
                    for doc_term, doc_tf in doc.weighted_tf.items():
                        if len(doc_term) >= 3 and (doc_term.startswith(term) or term.startswith(doc_term)):
                            df = float(self._df.get(doc_term, 0))
                            idf = math.log((corpus_size - df + 0.5) / (df + 0.5) + 1.0)
                            candidate = 0.35 * idf * ((doc_tf * (_BM25_K1 + 1.0)) / (doc_tf + _BM25_K1 * norm))
                            if candidate > best_partial:
                                best_partial = candidate
                    score += best_partial

            if doc.name_lower == query_lower:
                score += 10.0
            elif doc.method_lower == query_lower:
                score += 5.0

            if score > 0.0:
                scored.append((round(score, 4), doc))

        scored.sort(key=lambda pair: (-pair[0], pair[1].name))
        truncated = len(scored) > limit
        return {
            "matches": [
                {
                    **doc.metadata,
                    "name": doc.name,
                    "service": doc.service,
                    "method": doc.method_name,
                    "summary": doc.summary,
                    "score": score,
                }
                for score, doc in scored[:limit]
            ],
            "total_registered": total_registered,
            "truncated": truncated,
        }

    def described_entry(
        self,
        tool: Any,
        *,
        include_output_schema: bool = True,
        enrich_protovalidate: bool = True,
    ) -> dict[str, Any]:
        cache_key = (tool.name, include_output_schema, enrich_protovalidate)
        cached = self._described_cache.get(cache_key)
        if cached is not None:
            return copy.deepcopy(cached)

        input_schema = copy.deepcopy(tool.input_schema)
        if enrich_protovalidate and self._message_protos:
            enrich_schema_with_protovalidate(self._message_protos, tool.input_type, input_schema)

        metadata = (
            dict(self._tool_metadata(tool.public_metadata() if hasattr(tool, "public_metadata") else tool))
            if self._tool_metadata is not None
            else {}
        )
        entry: dict[str, Any] = {
            **metadata,
            "name": tool.name,
            "service": tool.service_full_name,
            "method": tool.method_name,
            "description": tool.description,
            "summary": first_sentence_summary(tool.description, MAX_LAZY_SUMMARY_CHARS),
            "input_type": tool.input_type,
            "output_type": tool.output_type,
            "inputSchema": input_schema,
        }
        if include_output_schema:
            output_msg = self._parsed.messages.get(tool.output_type)
            entry["output_description"] = output_msg.comment if output_msg is not None else ""
            entry["outputSchema"] = self._schema_gen.message_to_schema(tool.output_type)
        if tool.server_streaming:
            entry["_meta"] = {"streaming": True}

        self._described_cache[cache_key] = entry
        return copy.deepcopy(entry)


def tokenize(text: str) -> list[str]:
    """Split identifiers and prose into lowercase tokens across delimiters, camelCase, and acronyms."""
    tokens: list[str] = []
    current: list[str] = []
    length = len(text)
    for index, ch in enumerate(text):
        if not ch.isalnum():
            if current:
                tokens.append("".join(current))
                current = []
            continue
        if current and ch.isupper():
            prev = text[index - 1]
            next_is_lower = index + 1 < length and text[index + 1].islower()
            if prev.islower() or prev.isdigit() or (prev.isupper() and next_is_lower):
                tokens.append("".join(current))
                current = []
        current.append(ch.lower())
    if current:
        tokens.append("".join(current))
    return tokens


def capped_query_terms(query: str) -> list[str]:
    terms: list[str] = []
    seen: set[str] = set()
    for term in tokenize(query):
        if term not in seen:
            seen.add(term)
            terms.append(term)
            if len(terms) >= MAX_LAZY_QUERY_TERMS:
                break
    return terms


def first_sentence_summary(text: str, max_chars: int = MAX_LAZY_SUMMARY_CHARS) -> str:
    collapsed = " ".join(text.split())
    if not collapsed:
        return ""
    sentence_end = len(collapsed)
    for idx, ch in enumerate(collapsed):
        if ch in ".!?":
            at_boundary = idx + 1 == len(collapsed) or collapsed[idx + 1].isspace()
            if at_boundary:
                sentence_end = idx + 1
                break
    if sentence_end <= max_chars:
        return collapsed[:sentence_end]
    if max_chars <= 3:
        return collapsed[:max_chars]
    return collapsed[: max_chars - 3].rstrip() + "..."


def _add_weighted_tokens(target: dict[str, float], text: str, weight: float) -> None:
    for token in tokenize(text):
        target[token] = target.get(token, 0.0) + weight


def _service_matches(doc: _IndexedTool, filter_lower: str) -> bool:
    normalized = filter_lower.rstrip(".")
    return (
        doc.service_lower == normalized
        or doc.service_simple_lower == normalized
        or doc.service_lower.startswith(f"{normalized}.")
    )


def _metadata_matches(metadata: Mapping[str, Any], extra_filters: Mapping[str, Any] | None) -> bool:
    if not extra_filters:
        return True
    for key, wanted in extra_filters.items():
        if wanted is None or wanted == "":
            continue
        actual = metadata.get(key)
        if actual != wanted:
            return False
    return True


# ---------- Meta-tool handlers ----------


def handle_lazy_search(
    server: Server,
    config: LazyMcpConfig,
    msg_id: Any,
    arguments: Any,
    *,
    context: Any = None,
) -> dict[str, Any]:
    try:
        payload = _run_lazy_search(server, config, arguments, context=context)
    except InvariantError as err:
        return _meta_error_result(server, msg_id, err, context=context)
    return _tool_text_result(msg_id, json.dumps(payload, sort_keys=True))


def _run_lazy_search(
    server: Server,
    config: LazyMcpConfig,
    arguments: Any,
    *,
    context: Any = None,
) -> dict[str, Any]:
    if not isinstance(arguments, dict):
        raise invalid_argument("search arguments must be a JSON object")
    allowed_keys = _RESERVED_SEARCH_PARAMS | set(config.extra_search_filters)
    for key in arguments:
        if key not in allowed_keys:
            raise invalid_argument(f"unknown search parameter {key!r}")

    raw_query = arguments.get("query", "")
    if not isinstance(raw_query, str):
        raise invalid_argument("query must be a string")
    if len(raw_query) > MAX_LAZY_QUERY_CHARS:
        raise invalid_argument(f"query exceeds maximum length of {MAX_LAZY_QUERY_CHARS} characters")

    raw_service = arguments.get("service")
    service: str | None
    if raw_service is None:
        service = None
    elif isinstance(raw_service, str):
        if len(raw_service) > MAX_LAZY_SERVICE_FILTER_CHARS:
            raise invalid_argument(
                f"service filter exceeds maximum length of {MAX_LAZY_SERVICE_FILTER_CHARS} characters"
            )
        service = raw_service
    else:
        raise invalid_argument("service filter must be a string")

    raw_limit = arguments.get("limit")
    if raw_limit is None:
        limit = config.default_search_limit
    elif isinstance(raw_limit, bool) or not isinstance(raw_limit, int):
        raise invalid_argument("limit must be an integer")
    elif raw_limit < 1:
        raise invalid_argument(f"limit must be between 1 and {config.max_search_limit}")
    else:
        limit = min(raw_limit, config.max_search_limit)

    extra_filters = {key: arguments[key] for key in config.extra_search_filters if key in arguments}
    visible_names = _visible_tool_names(server, context)
    return server._lazy_index().search(
        raw_query,
        service,
        limit,
        extra_filters=extra_filters or None,
        visible_names=visible_names,
    )


def handle_lazy_describe(
    server: Server,
    config: LazyMcpConfig,
    msg_id: Any,
    arguments: Any,
    *,
    context: Any = None,
) -> dict[str, Any]:
    try:
        payload = _run_lazy_describe(server, config, arguments, context=context)
    except InvariantError as err:
        return _meta_error_result(server, msg_id, err, context=context)
    return _tool_text_result(msg_id, json.dumps(payload, sort_keys=True))


def _run_lazy_describe(
    server: Server,
    config: LazyMcpConfig,
    arguments: Any,
    *,
    context: Any = None,
) -> dict[str, Any]:
    if not isinstance(arguments, dict):
        raise invalid_argument("describe arguments must be a JSON object")
    for key in arguments:
        if key != "tool_names":
            raise invalid_argument(f"unknown describe parameter {key!r}")

    raw_names = arguments.get("tool_names")
    if not isinstance(raw_names, list):
        raise invalid_argument("tool_names must be an array of strings")
    if not raw_names or len(raw_names) > config.max_describe_batch:
        raise invalid_argument(f"tool_names must contain between 1 and {config.max_describe_batch} items")

    index = server._lazy_index()
    visible_names = _visible_tool_names(server, context)
    seen: set[str] = set()
    described: list[dict[str, Any]] = []
    not_found_names: list[str] = []

    for item in raw_names:
        if not isinstance(item, str):
            raise invalid_argument("each entry in tool_names must be a string")
        name = item.strip()
        if not name or len(name) > MAX_LAZY_TOOL_NAME_CHARS:
            raise invalid_argument(
                f"each tool_names entry must be a non-empty string within {MAX_LAZY_TOOL_NAME_CHARS} characters"
            )
        if name in seen:
            continue
        seen.add(name)
        if config.match_meta_tool(name) is not None:
            not_found_names.append(name)
            continue
        resolved = index.resolve_tool_name(
            name,
            all_tools=server._tools,
            allow_short_method_names=config.allow_short_method_names,
            visible_names=visible_names,
        )
        if resolved is None:
            not_found_names.append(name)
            continue
        tool = server._tools[resolved]
        described.append(
            index.described_entry(
                tool,
                include_output_schema=config.include_output_schema,
                enrich_protovalidate=config.enrich_protovalidate,
            )
        )

    return {"tools": described, "not_found": not_found_names}


def parse_lazy_invoke(
    config: LazyMcpConfig,
    arguments: Any,
) -> tuple[str, dict[str, Any], dict[str, Any]]:
    """Parse ``<prefix>_invoke`` arguments into ``(tool_name, tool_arguments, extra_params)``."""
    if not isinstance(arguments, dict):
        raise invalid_argument("invoke arguments must be a JSON object")
    allowed_keys = _RESERVED_INVOKE_PARAMS | set(config.extra_invoke_properties)
    for key in arguments:
        if key not in allowed_keys:
            raise invalid_argument(f"unknown invoke parameter {key!r}")

    raw_tool_name = arguments.get("tool_name")
    if not isinstance(raw_tool_name, str):
        raise invalid_argument("tool_name must be a non-empty string")
    tool_name = raw_tool_name.strip()
    if not tool_name or len(tool_name) > MAX_LAZY_TOOL_NAME_CHARS:
        raise invalid_argument(f"tool_name must be a non-empty string within {MAX_LAZY_TOOL_NAME_CHARS} characters")
    if config.match_meta_tool(tool_name) is not None:
        raise invalid_argument(f"cannot recursively invoke discovery meta-tool {tool_name!r}")

    raw_args = arguments.get("arguments", {})
    if not isinstance(raw_args, dict):
        raise invalid_argument("arguments must be a JSON object")

    extra_params = {key: arguments[key] for key in config.extra_invoke_properties if key in arguments}
    return tool_name, raw_args, extra_params


def resolve_visible_tool(
    server: Server,
    raw_name: str,
    *,
    allow_short_method_names: bool,
    context: Any,
) -> Any:
    """Resolve a registered RPC tool by name while enforcing ``tool_filter``."""
    visible_names = _visible_tool_names(server, context)
    resolved = server._lazy_index().resolve_tool_name(
        raw_name,
        all_tools=server._tools,
        allow_short_method_names=allow_short_method_names,
        visible_names=visible_names,
    )
    if resolved is None:
        raise not_found(f"unknown tool: {raw_name}")
    return server._tools[resolved]


def _visible_tool_names(server: Server, context: Any) -> set[str] | None:
    tool_filter = server._mcp_config.tool_filter
    if tool_filter is None:
        return None
    return {name for name, tool in server._tools.items() if tool_filter(tool.public_metadata(), context)}


def _tool_text_result(msg_id: Any, text: str) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": msg_id,
        "result": {"content": [{"type": "text", "text": text}]},
    }


def _meta_error_result(server: Server, msg_id: Any, err: InvariantError, *, context: Any = None) -> dict[str, Any]:
    formatter = server._mcp_config.error_formatter
    if formatter is not None:
        err = formatter(err, context)
    return {
        "jsonrpc": "2.0",
        "id": msg_id,
        "result": {
            "content": [{"type": "text", "text": err.message}],
            "isError": True,
            "error": err.to_payload(),
        },
    }


# ---------- Protovalidate metadata enrichment for `_describe` ----------


def _index_message_protos(
    fds: descriptor_pb2.FileDescriptorSet | None,
) -> dict[str, descriptor_pb2.DescriptorProto]:
    if fds is None:
        return {}
    out: dict[str, descriptor_pb2.DescriptorProto] = {}

    def walk(msg: descriptor_pb2.DescriptorProto, full_name: str) -> None:
        out[full_name] = msg
        for nested in msg.nested_type:
            walk(nested, f"{full_name}.{nested.name}")

    for file_proto in fds.file:
        package = file_proto.package
        for msg_proto in file_proto.message_type:
            full_name = f"{package}.{msg_proto.name}" if package else msg_proto.name
            walk(msg_proto, full_name)
    return out


def enrich_schema_with_protovalidate(
    message_protos: Mapping[str, descriptor_pb2.DescriptorProto],
    message_full_name: str,
    schema: dict[str, Any],
    *,
    _visiting: set[str] | None = None,
) -> None:
    """Enrich a JSON Schema in-place with ``buf.validate`` field & message constraints."""
    visiting = _visiting if _visiting is not None else set()
    if message_full_name in visiting:
        return
    msg_proto = message_protos.get(message_full_name)
    if msg_proto is None or not isinstance(schema, dict):
        return

    visiting.add(message_full_name)
    try:
        msg_rules = _extract_message_rules(msg_proto)
        if msg_rules is not None:
            cel_entries = _collect_cel_metadata(msg_rules.cel, msg_rules.cel_expression)
            if cel_entries:
                schema["x-protovalidate-cel"] = cel_entries

        properties = schema.get("properties")
        if not isinstance(properties, dict):
            return

        for field_proto in msg_proto.field:
            prop_key = field_proto.json_name or field_proto.name
            prop = properties.get(prop_key)
            if not isinstance(prop, dict):
                continue

            rules = _extract_field_rules(field_proto)
            if rules is not None:
                _apply_field_rules(prop, rules)

            if field_proto.type == descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE and field_proto.type_name:
                target_type = field_proto.type_name.lstrip(".")
                target_proto = message_protos.get(target_type)
                is_map = bool(
                    target_proto is not None and target_proto.HasField("options") and target_proto.options.map_entry
                )
                if is_map and target_proto is not None:
                    val_field = next((f for f in target_proto.field if f.name == "value"), None)
                    additional = prop.get("additionalProperties")
                    if (
                        val_field is not None
                        and val_field.type == descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE
                        and isinstance(additional, dict)
                    ):
                        enrich_schema_with_protovalidate(
                            message_protos,
                            val_field.type_name.lstrip("."),
                            additional,
                            _visiting=visiting,
                        )
                elif field_proto.label == descriptor_pb2.FieldDescriptorProto.LABEL_REPEATED:
                    items = prop.get("items")
                    if isinstance(items, dict):
                        enrich_schema_with_protovalidate(message_protos, target_type, items, _visiting=visiting)
                else:
                    enrich_schema_with_protovalidate(message_protos, target_type, prop, _visiting=visiting)
    finally:
        visiting.discard(message_full_name)


_VALIDATE_PB2: Any = cast(Any, validate_pb2)
_MESSAGE_RULES_EXT: Any = _VALIDATE_PB2.message
_FIELD_RULES_EXT: Any = _VALIDATE_PB2.field


def _extract_message_rules(msg_proto: descriptor_pb2.DescriptorProto) -> Any | None:
    if not msg_proto.HasField("options"):
        return None
    opts: Any = msg_proto.options
    if not opts.HasExtension(_MESSAGE_RULES_EXT):
        raw = opts.SerializeToString()
        if not raw:
            return None
        reparsed: Any = descriptor_pb2.MessageOptions()
        reparsed.ParseFromString(raw)
        opts = reparsed
        if not opts.HasExtension(_MESSAGE_RULES_EXT):
            return None
    return opts.Extensions[_MESSAGE_RULES_EXT]


def _extract_field_rules(field_proto: descriptor_pb2.FieldDescriptorProto) -> Any | None:
    if not field_proto.HasField("options"):
        return None
    opts: Any = field_proto.options
    if not opts.HasExtension(_FIELD_RULES_EXT):
        raw = opts.SerializeToString()
        if not raw:
            return None
        reparsed: Any = descriptor_pb2.FieldOptions()
        reparsed.ParseFromString(raw)
        opts = reparsed
        if not opts.HasExtension(_FIELD_RULES_EXT):
            return None
    return opts.Extensions[_FIELD_RULES_EXT]


def _collect_cel_metadata(rules: Sequence[Any], expressions: Sequence[str]) -> list[dict[str, str]]:
    out: list[dict[str, str]] = []
    for rule in rules:
        entry: dict[str, str] = {}
        if rule.id:
            entry["id"] = rule.id
        if rule.message:
            entry["message"] = rule.message
        if rule.expression:
            entry["expression"] = rule.expression
        if entry:
            out.append(entry)
    for expression in expressions:
        if expression:
            out.append({"expression": expression})
    return out


_NUMERIC_RULE_KINDS = frozenset(
    {
        "int32",
        "sint32",
        "sfixed32",
        "uint32",
        "fixed32",
        "int64",
        "sint64",
        "sfixed64",
        "uint64",
        "fixed64",
        "float",
        "double",
    }
)

_STRING_WELL_KNOWN_FORMATS: Mapping[str, str] = {
    "email": "email",
    "hostname": "hostname",
    "ipv4": "ipv4",
    "ipv6": "ipv6",
    "uri": "uri",
    "uri_ref": "uri-reference",
    "uuid": "uuid",
}


def _apply_field_rules(prop: dict[str, Any], rules: Any) -> None:
    cel_entries = _collect_cel_metadata(rules.cel, rules.cel_expression)
    if cel_entries:
        prop["x-protovalidate-cel"] = cel_entries

    kind = rules.WhichOneof("type")
    if kind is None:
        return

    if kind == "string":
        s = rules.string
        if s.HasField("const"):
            prop["const"] = s.const
        if s.HasField("len"):
            prop["minLength"] = s.len
            prop["maxLength"] = s.len
        if s.HasField("min_len"):
            prop["minLength"] = s.min_len
        if s.HasField("max_len"):
            prop["maxLength"] = s.max_len
        if s.HasField("pattern"):
            prop["pattern"] = s.pattern
        in_values = list(getattr(s, "in"))
        if in_values:
            prop["enum"] = in_values
        well_known = s.WhichOneof("well_known")
        if well_known in _STRING_WELL_KNOWN_FORMATS and getattr(s, well_known) is True:
            prop["format"] = _STRING_WELL_KNOWN_FORMATS[well_known]
        return

    if kind in _NUMERIC_RULE_KINDS:
        num = getattr(rules, kind)
        if num.HasField("const"):
            prop["const"] = num.const
        gt = num.WhichOneof("greater_than")
        if gt == "gte":
            prop["minimum"] = num.gte
        elif gt == "gt":
            prop["exclusiveMinimum"] = num.gt
        lt = num.WhichOneof("less_than")
        if lt == "lte":
            prop["maximum"] = num.lte
        elif lt == "lt":
            prop["exclusiveMaximum"] = num.lt
        in_values = list(getattr(num, "in"))
        if in_values:
            prop["enum"] = in_values
        return

    if kind == "repeated":
        rep = rules.repeated
        if rep.HasField("min_items"):
            prop["minItems"] = rep.min_items
        if rep.HasField("max_items"):
            prop["maxItems"] = rep.max_items
        if rep.HasField("unique") and rep.unique:
            prop["uniqueItems"] = True
        if rep.HasField("items") and isinstance(prop.get("items"), dict):
            _apply_field_rules(prop["items"], rep.items)
        return

    if kind == "map":
        mp = rules.map
        if mp.HasField("min_pairs"):
            prop["minProperties"] = mp.min_pairs
        if mp.HasField("max_pairs"):
            prop["maxProperties"] = mp.max_pairs


__all__ = [
    "DEFAULT_LAZY_DESCRIBE_BATCH",
    "DEFAULT_LAZY_META_TOOL_PREFIX",
    "DEFAULT_LAZY_SEARCH_LIMIT",
    "MAX_LAZY_DESCRIBE_BATCH",
    "MAX_LAZY_QUERY_CHARS",
    "MAX_LAZY_QUERY_TERMS",
    "MAX_LAZY_SEARCH_LIMIT",
    "MAX_LAZY_SERVICE_FILTER_CHARS",
    "MAX_LAZY_SUMMARY_CHARS",
    "MAX_LAZY_TOOL_NAME_CHARS",
    "LazyMcpConfig",
    "LazyToolIndex",
    "MCPBeforeInvokeHook",
    "MCPConfig",
    "MCPErrorFormatter",
    "MCPInvokeRequest",
    "MCPResultFormatter",
    "MCPTool",
    "MCPToolFilter",
    "MCPToolMetadataProvider",
    "McpDiscoveryMode",
    "capped_query_terms",
    "enrich_schema_with_protovalidate",
    "first_sentence_summary",
    "tokenize",
]
