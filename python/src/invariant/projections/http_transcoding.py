"""Server-side ``google.api.http`` REST transcoding for Invariant's ASGI projection.

Parses ``google.api.http`` (``HttpRule``, extension 72295728 on ``MethodOptions``)
including ``additional_bindings``, matches AIP-127 path templates, binds path,
query, and JSON/HttpBody payloads into typed protobuf requests, and encodes
responses honoring ``response_body``.
"""

from __future__ import annotations

import base64
import binascii
import json
import math
import re
import urllib.parse
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

import grpc
from google.api import annotations_pb2, http_pb2
from google.protobuf import descriptor_pb2, json_format
from google.protobuf.descriptor import FieldDescriptor
from google.protobuf.message import Message

from invariant.errors import InvariantError, invalid_argument, invalid_argument_from_json_error

_HTTPBODY_TYPE = "google.api.HttpBody"
_FIELD_PATH_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*$")
_TOKEN_RE = re.compile(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$")

_INT32_BOUNDS = (-(1 << 31), (1 << 31) - 1)
_UINT32_BOUNDS = (0, (1 << 32) - 1)
_INT64_BOUNDS = (-(1 << 63), (1 << 63) - 1)
_UINT64_BOUNDS = (0, (1 << 64) - 1)

_WRAPPER_TYPES = frozenset(
    {
        "google.protobuf.BoolValue",
        "google.protobuf.BytesValue",
        "google.protobuf.DoubleValue",
        "google.protobuf.FloatValue",
        "google.protobuf.Int32Value",
        "google.protobuf.Int64Value",
        "google.protobuf.StringValue",
        "google.protobuf.UInt32Value",
        "google.protobuf.UInt64Value",
    }
)


@dataclass(frozen=True, slots=True)
class PathTemplate:
    """Compiled Google AIP-127 HTTP path template."""

    pattern: str
    fields: tuple[str, ...]
    regex: re.Pattern[str]
    has_verb: bool
    has_multi_wildcard: bool
    specificity: tuple[int, int, int, int, int, str]

    @classmethod
    def parse(cls, pattern: str) -> PathTemplate:
        """Parse and compile an AIP-127 path template.

        Supports simple variables (``/v1/tables/{table_id}``), custom verbs
        (``/v1/actions/{action_name}:plan``, ``/v1/{table=tables/*}:append``),
        prefixed/wildcard patterns (``/v1/{name=tables/*}``,
        ``/v1/{name=projects/*/locations/*}``), and trailing multi-segment
        wildcards (``/v1/{path=**}``, ``/v1/{name=operations/**}:cancel``).
        """
        if not pattern.startswith("/"):
            raise ValueError(f"HTTP path template must start with '/': {pattern!r}")

        regex_parts: list[str] = ["^"]
        fields: list[str] = []
        seen_fields: set[str] = set()
        literal_segments = 0
        single_wildcards = 0
        has_multi_wildcard = False
        literal_chars = 0
        index = 0
        length = len(pattern)

        while index < length:
            brace_start = pattern.find("{", index)
            if brace_start == -1:
                tail = pattern[index:]
                if "}" in tail:
                    raise ValueError(f"unmatched '}}' in HTTP path template {pattern!r}")
                regex_parts.append(re.escape(tail))
                literal_chars += len(tail)
                literal_segments += sum(1 for seg in tail.split("/") if seg and not seg.startswith(":"))
                break

            prefix = pattern[index:brace_start]
            if "}" in prefix:
                raise ValueError(f"unmatched '}}' in HTTP path template {pattern!r}")
            if not prefix.endswith("/"):
                raise ValueError(f"variable must start a path segment in HTTP path template {pattern!r}")
            regex_parts.append(re.escape(prefix))
            literal_chars += len(prefix)
            literal_segments += sum(1 for seg in prefix.split("/") if seg)

            brace_end = pattern.find("}", brace_start + 1)
            if brace_end == -1:
                raise ValueError(f"unclosed '{{' in HTTP path template {pattern!r}")
            inner = pattern[brace_start + 1 : brace_end]
            if "{" in inner or not inner:
                raise ValueError(f"invalid variable segment in HTTP path template {pattern!r}")

            if "=" in inner:
                field_path, subpattern = inner.split("=", 1)
            else:
                field_path, subpattern = inner, "*"

            if not _FIELD_PATH_RE.fullmatch(field_path):
                raise ValueError(f"invalid field path {field_path!r} in HTTP path template {pattern!r}")
            if field_path in seen_fields:
                raise ValueError(f"duplicate field path {field_path!r} in HTTP path template {pattern!r}")
            seen_fields.add(field_path)
            fields.append(field_path)

            after = pattern[brace_end + 1 :]
            if after and after[0] not in ("/", ":"):
                raise ValueError(
                    f"variable '{{{inner}}}' must be followed by '/', ':', or end of path in HTTP path template {pattern!r}"
                )

            sub_segments = subpattern.split("/")
            if not sub_segments or any(seg == "" for seg in sub_segments):
                raise ValueError(f"invalid variable pattern {subpattern!r} in HTTP path template {pattern!r}")

            sub_regex: list[str] = []
            for seg_index, sub_seg in enumerate(sub_segments):
                if sub_seg == "*":
                    sub_regex.append("[^/]+")
                    single_wildcards += 1
                elif sub_seg == "**":
                    if seg_index != len(sub_segments) - 1 or "/" in after:
                        raise ValueError(f"'**' wildcard must be the final segment in HTTP path template {pattern!r}")
                    sub_regex.append(".+")
                    has_multi_wildcard = True
                elif "*" in sub_seg:
                    raise ValueError(f"unsupported wildcard segment {sub_seg!r} in HTTP path template {pattern!r}")
                else:
                    sub_regex.append(re.escape(sub_seg))
                    literal_segments += 1
                    literal_chars += len(sub_seg)

            regex_parts.append("(" + "/".join(sub_regex) + ")")
            index = brace_end + 1

        regex_parts.append("$")
        last_segment = pattern.rsplit("/", 1)[-1]
        has_verb = ":" in last_segment and not last_segment.endswith("}")
        specificity = (
            0 if has_multi_wildcard else 1,
            1 if has_verb else 0,
            literal_segments,
            -single_wildcards,
            literal_chars,
            pattern,
        )
        return cls(
            pattern=pattern,
            fields=tuple(fields),
            regex=re.compile("".join(regex_parts)),
            has_verb=has_verb,
            has_multi_wildcard=has_multi_wildcard,
            specificity=specificity,
        )

    def match(self, path: str, *, unquote: bool = False) -> dict[str, str] | None:
        """Match a request path and return captured field values, or None."""
        matched = self.regex.fullmatch(path)
        if matched is None:
            return None
        params: dict[str, str] = {}
        for field_name, raw_value in zip(self.fields, matched.groups(), strict=True):
            params[field_name] = urllib.parse.unquote(raw_value) if unquote else raw_value
        return params


@dataclass(frozen=True, slots=True)
class HTTPTranscodingRule:
    """One compiled ``google.api.http`` binding attached to a registered tool."""

    method: str
    pattern: str
    body: str
    response_body: str
    service_full_name: str
    method_name: str
    tool_name: str
    template: PathTemplate


@dataclass(frozen=True, slots=True)
class MatchedHTTPRoute:
    """Result of matching an inbound HTTP request against a transcoded route."""

    rule: HTTPTranscodingRule
    tool: Any
    path_params: dict[str, str]


def extract_http_rules(fds: descriptor_pb2.FileDescriptorSet | None) -> dict[str, list[http_pb2.HttpRule]]:
    """Extract all ``google.api.http`` rules (including ``additional_bindings``) by ``/service/method``."""
    if fds is None:
        return {}
    rules_by_method: dict[str, list[http_pb2.HttpRule]] = {}
    for file_proto in fds.file:
        package = file_proto.package
        for svc in file_proto.service:
            svc_full = f"{package}.{svc.name}" if package else svc.name
            for method in svc.method:
                if not method.HasField("options"):
                    continue
                opts = method.options
                if not opts.HasExtension(annotations_pb2.http):
                    raw_opts = opts.SerializeToString()
                    if not raw_opts:
                        continue
                    reparsed = descriptor_pb2.MethodOptions()
                    reparsed.ParseFromString(raw_opts)
                    opts = reparsed
                    if not opts.HasExtension(annotations_pb2.http):
                        continue
                primary = opts.Extensions[annotations_pb2.http]
                flattened: list[http_pb2.HttpRule] = [primary]
                flattened.extend(primary.additional_bindings)
                rules_by_method[f"/{svc_full}/{method.name}"] = flattened
    return rules_by_method


def _rule_method_and_pattern(rule: http_pb2.HttpRule) -> tuple[str, str]:
    kind = rule.WhichOneof("pattern")
    if kind == "get":
        return "GET", rule.get
    if kind == "post":
        return "POST", rule.post
    if kind == "put":
        return "PUT", rule.put
    if kind == "delete":
        return "DELETE", rule.delete
    if kind == "patch":
        return "PATCH", rule.patch
    if kind == "custom":
        verb = rule.custom.kind.strip().upper()
        if not verb or not _TOKEN_RE.fullmatch(verb):
            raise ValueError(f"invalid custom HTTP method {rule.custom.kind!r}")
        return verb, rule.custom.path
    raise ValueError("google.api.http rule is missing an HTTP pattern")


class HTTPTranscoder:
    """Immutable compiled router for server-side ``google.api.http`` transcoding."""

    def __init__(self, entries: list[tuple[HTTPTranscodingRule, Any]]) -> None:
        # Higher specificity checked first; preserve alphabetical pattern tie-break.
        ordered = sorted(entries, key=lambda item: item[0].template.specificity, reverse=True)
        self._entries: tuple[tuple[HTTPTranscodingRule, Any], ...] = tuple(ordered)
        self._by_method: dict[str, tuple[tuple[HTTPTranscodingRule, Any], ...]] = {}
        grouped: dict[str, list[tuple[HTTPTranscodingRule, Any]]] = {}
        for entry in self._entries:
            grouped.setdefault(entry[0].method, []).append(entry)
        for method, method_entries in grouped.items():
            self._by_method[method] = tuple(method_entries)

    @classmethod
    def from_server(cls, fds: descriptor_pb2.FileDescriptorSet | None, tools: Mapping[str, Any]) -> HTTPTranscoder:
        rules_by_method = extract_http_rules(fds)
        entries: list[tuple[HTTPTranscodingRule, Any]] = []
        for tool in tools.values():
            method_path = f"/{tool.service_full_name}/{tool.method_name}"
            for raw_rule in rules_by_method.get(method_path, ()):
                http_method, pattern = _rule_method_and_pattern(raw_rule)
                template = PathTemplate.parse(pattern)
                entries.append(
                    (
                        HTTPTranscodingRule(
                            method=http_method,
                            pattern=pattern,
                            body=raw_rule.body,
                            response_body=raw_rule.response_body,
                            service_full_name=tool.service_full_name,
                            method_name=tool.method_name,
                            tool_name=tool.name,
                            template=template,
                        ),
                        tool,
                    )
                )
        return cls(entries)

    @property
    def rules(self) -> tuple[HTTPTranscodingRule, ...]:
        return tuple(rule for rule, _ in self._entries)

    def match(
        self, method: str, path: str, *, unquote: bool = False
    ) -> tuple[MatchedHTTPRoute | None, tuple[str, ...]]:
        """Match ``(method, path)`` against compiled rules.

        Returns ``(MatchedHTTPRoute, ())`` on match, ``(None, allowed_methods)``
        when the path matches another HTTP method (for HTTP 405), or
        ``(None, ())`` when no route matches (for HTTP 404).
        """
        upper = method.upper()
        for rule, tool in self._by_method.get(upper, ()):
            params = rule.template.match(path, unquote=unquote)
            if params is not None:
                return MatchedHTTPRoute(rule=rule, tool=tool, path_params=params), ()

        allowed: list[str] = []
        for rule, _ in self._entries:
            if rule.method == upper or rule.method in allowed:
                continue
            if rule.template.match(path, unquote=unquote) is not None:
                allowed.append(rule.method)
        return None, tuple(sorted(allowed))


def decode_transcoded_request(
    rule: HTTPTranscodingRule,
    tool: Any,
    path_params: Mapping[str, str],
    query_string: bytes,
    body_bytes: bytes,
    content_type: str,
    *,
    ignore_unknown_query_params: bool = False,
) -> Message:
    """Decode HTTP body, query parameters, and path variables into a protobuf request."""
    request: Message = tool.new_request()
    descriptor = request.DESCRIPTOR

    # 1. Decode body when the rule binds one.
    if rule.body:
        _apply_body(request, rule.body, body_bytes, content_type)

    # 2. Bind query parameters when body != "*" (AIP-127).
    if rule.body != "*" and query_string:
        raw_query = query_string.decode("latin-1")
        pairs = urllib.parse.parse_qsl(raw_query, keep_blank_values=True)
        bound_paths = set(path_params)
        body_prefix = rule.body
        for key, value in pairs:
            if not key:
                continue
            if _is_bound_field(key, bound_paths, body_prefix):
                continue
            _apply_field_value(
                request,
                descriptor,
                key,
                value,
                source="query",
                ignore_unknown=ignore_unknown_query_params,
            )

    # 3. Bind path template variables onto the request message.
    for field_path, value in path_params.items():
        _apply_field_value(
            request,
            descriptor,
            field_path,
            value,
            source="path",
            ignore_unknown=False,
        )

    return request


def encode_transcoded_response(
    rule: HTTPTranscodingRule,
    response: Message | None,
    *,
    preserve_proto_field_names: bool = False,
) -> tuple[str, Any]:
    """Encode a protobuf response honoring ``rule.response_body`` and ``google.api.HttpBody``."""
    if response is None:
        return "json", {}

    if not rule.response_body or rule.response_body == "*":
        if response.DESCRIPTOR.full_name == _HTTPBODY_TYPE:
            http_body: Any = response
            return "http_body", (http_body.content_type or "application/octet-stream", bytes(http_body.data))
        return "json", json_format.MessageToDict(response, preserving_proto_field_name=preserve_proto_field_names)

    parts = [part for part in rule.response_body.split(".") if part]
    current: Any = response
    leaf_field: FieldDescriptor | None = None
    parent: Message = response
    for index, part in enumerate(parts):
        field = _lookup_field(current.DESCRIPTOR, part)
        if field is None:
            raise InvariantError(
                grpc.StatusCode.INTERNAL,
                f"response_body field {rule.response_body!r} not found on {response.DESCRIPTOR.full_name}",
            )
        if index == len(parts) - 1:
            parent = current
            leaf_field = field
        else:
            if field.type != FieldDescriptor.TYPE_MESSAGE or field.is_repeated:
                raise InvariantError(
                    grpc.StatusCode.INTERNAL,
                    f"response_body intermediate field {part!r} must be a singular message",
                )
            current = getattr(current, field.name)

    if leaf_field is None:
        raise InvariantError(
            grpc.StatusCode.INTERNAL,
            f"response_body field {rule.response_body!r} not found on {response.DESCRIPTOR.full_name}",
        )
    if leaf_field.type == FieldDescriptor.TYPE_MESSAGE and not leaf_field.is_repeated:
        submsg = getattr(parent, leaf_field.name)
        if submsg.DESCRIPTOR.full_name == _HTTPBODY_TYPE:
            return "http_body", (submsg.content_type or "application/octet-stream", bytes(submsg.data))
        return "json", json_format.MessageToDict(submsg, preserving_proto_field_name=preserve_proto_field_names)

    if leaf_field.is_repeated and not _is_map_field(leaf_field) and leaf_field.type == FieldDescriptor.TYPE_MESSAGE:
        return (
            "json",
            [
                json_format.MessageToDict(item, preserving_proto_field_name=preserve_proto_field_names)
                for item in getattr(parent, leaf_field.name)
            ],
        )

    as_dict = json_format.MessageToDict(
        parent,
        always_print_fields_with_no_presence=True,
        preserving_proto_field_name=preserve_proto_field_names,
    )
    key = leaf_field.name if preserve_proto_field_names else leaf_field.json_name
    if key in as_dict:
        return "json", as_dict[key]
    if leaf_field.is_repeated:
        return "json", {} if _is_map_field(leaf_field) else []
    return "json", None


def _apply_body(request: Message, body_selector: str, body_bytes: bytes, content_type: str) -> None:
    if body_selector == "*":
        if request.DESCRIPTOR.full_name == _HTTPBODY_TYPE:
            http_body: Any = request
            if content_type:
                http_body.content_type = content_type
            http_body.data = body_bytes
            return
        if not body_bytes.strip():
            return
        _require_json_content_type(content_type)
        try:
            json_format.Parse(body_bytes, request, ignore_unknown_fields=False)
        except Exception as exc:
            raise invalid_argument_from_json_error(exc) from None
        return

    parts = [part for part in body_selector.split(".") if part]
    parent: Any = request
    target_field: FieldDescriptor | None = None
    for index, part in enumerate(parts):
        field = _lookup_field(parent.DESCRIPTOR, part)
        if field is None:
            raise invalid_argument(f"body field {body_selector!r} does not exist on {request.DESCRIPTOR.full_name}")
        if index == len(parts) - 1:
            target_field = field
        else:
            if field.type != FieldDescriptor.TYPE_MESSAGE or field.is_repeated:
                raise invalid_argument(f"body intermediate field {part!r} must be a singular message")
            parent = getattr(parent, field.name)

    if target_field is None:
        raise invalid_argument(f"body field {body_selector!r} does not exist on {request.DESCRIPTOR.full_name}")
    if target_field.type == FieldDescriptor.TYPE_MESSAGE and not target_field.is_repeated:
        submsg = getattr(parent, target_field.name)
        if submsg.DESCRIPTOR.full_name == _HTTPBODY_TYPE:
            if content_type:
                submsg.content_type = content_type
            submsg.data = body_bytes
            return
        if not body_bytes.strip():
            return
        _require_json_content_type(content_type)
        try:
            json_format.Parse(body_bytes, submsg, ignore_unknown_fields=False)
        except Exception as exc:
            raise invalid_argument_from_json_error(exc) from None
        return

    if not body_bytes.strip():
        return
    _require_json_content_type(content_type)
    try:
        parsed_value = json.loads(body_bytes)
        json_format.ParseDict({target_field.name: parsed_value}, parent, ignore_unknown_fields=False)
    except Exception as exc:
        raise invalid_argument_from_json_error(exc) from None


def _require_json_content_type(content_type: str) -> None:
    media = content_type.split(";", 1)[0].strip().lower() if content_type else ""
    if media != "application/json":
        raise _UnsupportedMediaTypeError("REST request body requires Content-Type: application/json")


class _UnsupportedMediaTypeError(Exception):
    """Internal signal for HTTP 415 on non-JSON REST payloads."""


def _is_bound_field(key: str, bound_paths: set[str], body_prefix: str) -> bool:
    if key in bound_paths:
        return True
    return bool(body_prefix and (key == body_prefix or key.startswith(f"{body_prefix}.")))


def _lookup_field(descriptor: Any, name: str) -> FieldDescriptor | None:
    field = descriptor.fields_by_name.get(name)
    if field is not None:
        return field
    for candidate in descriptor.fields:
        if candidate.json_name == name:
            return candidate
    return None


def _is_map_field(field: FieldDescriptor) -> bool:
    return bool(
        field.is_repeated
        and field.type == FieldDescriptor.TYPE_MESSAGE
        and field.message_type is not None
        and field.message_type.GetOptions().map_entry
    )


def _apply_field_value(
    message: Message,
    descriptor: Any,
    field_path: str,
    raw_value: str,
    *,
    source: str,
    ignore_unknown: bool,
) -> None:
    parts = field_path.split(".")
    current: Any = message
    current_desc = descriptor

    for index, part in enumerate(parts):
        field = _lookup_field(current_desc, part)
        if field is None:
            if ignore_unknown:
                return
            raise invalid_argument(
                f"unknown {source} parameter {field_path!r}",
                field=field_path,
            )

        is_last = index == len(parts) - 1
        if not is_last:
            if _is_map_field(field):
                if index != len(parts) - 2:
                    raise invalid_argument(
                        f"nested map path {field_path!r} is not supported in {source} parameters",
                        field=field_path,
                    )
                map_entry = field.message_type
                if map_entry is None:
                    raise invalid_argument(f"map field {field_path!r} has no entry descriptor", field=field_path)
                key_field = map_entry.fields_by_name["key"]
                val_field = map_entry.fields_by_name["value"]
                if val_field.type == FieldDescriptor.TYPE_MESSAGE:
                    raise invalid_argument(
                        f"map field {field_path!r} with message values cannot be bound via {source} parameters",
                        field=field_path,
                    )
                map_key = _convert_scalar(key_field, parts[-1], field_path)
                map_val = _convert_scalar(val_field, raw_value, field_path)
                getattr(current, field.name)[map_key] = map_val
                return
            if field.type != FieldDescriptor.TYPE_MESSAGE or field.is_repeated:
                raise invalid_argument(
                    f"field {part!r} in {field_path!r} is not a singular message",
                    field=field_path,
                )
            current = getattr(current, field.name)
            current_desc = field.message_type
            continue

        # Leaf segment.
        if _is_map_field(field):
            raise invalid_argument(
                f"map field {field_path!r} requires a key suffix (e.g. {field.name}.<key>)",
                field=field_path,
            )
        if field.is_repeated:
            if field.type == FieldDescriptor.TYPE_MESSAGE:
                raise invalid_argument(
                    f"repeated message field {field_path!r} cannot be bound via {source} parameters",
                    field=field_path,
                )
            getattr(current, field.name).append(_convert_scalar(field, raw_value, field_path))
            return

        if field.type == FieldDescriptor.TYPE_MESSAGE:
            _set_well_known_message(current, field, raw_value, field_path)
            return

        setattr(current, field.name, _convert_scalar(field, raw_value, field_path))


def _set_well_known_message(parent: Any, field: FieldDescriptor, raw_value: str, field_path: str) -> None:
    msg_type = field.message_type
    if msg_type is None:
        raise invalid_argument(f"message field {field_path!r} has no descriptor", field=field_path)
    full_name = msg_type.full_name
    submsg = getattr(parent, field.name)
    if full_name == "google.protobuf.FieldMask":
        if "_" in raw_value:
            paths = [segment.strip() for segment in raw_value.split(",") if segment.strip()]
            for path_seg in paths:
                if not _FIELD_PATH_RE.fullmatch(path_seg):
                    raise invalid_argument(
                        f"invalid google.protobuf.FieldMask path {path_seg!r} for {field_path!r}",
                        field=field_path,
                    )
            submsg.paths.extend(paths)
            return
        try:
            submsg.FromJsonString(raw_value)
        except ValueError as exc:
            raise invalid_argument(f"invalid {full_name} value for {field_path!r}: {exc}", field=field_path) from None
        return
    if full_name in ("google.protobuf.Timestamp", "google.protobuf.Duration"):
        try:
            submsg.FromJsonString(raw_value)
        except ValueError as exc:
            raise invalid_argument(f"invalid {full_name} value for {field_path!r}: {exc}", field=field_path) from None
        return
    if full_name in _WRAPPER_TYPES:
        value_field = msg_type.fields_by_name["value"]
        submsg.value = _convert_scalar(value_field, raw_value, field_path)
        return
    raise invalid_argument(
        f"message field {field_path!r} ({full_name}) cannot be bound from a scalar value",
        field=field_path,
    )


def _convert_scalar(field: FieldDescriptor, raw: str, field_path: str) -> Any:
    ftype = field.type
    if ftype == FieldDescriptor.TYPE_STRING:
        return raw
    if ftype == FieldDescriptor.TYPE_BOOL:
        lower = raw.strip().lower()
        if lower in ("true", "1"):
            return True
        if lower in ("false", "0"):
            return False
        raise invalid_argument(f"invalid boolean value {raw!r} for {field_path!r}", field=field_path)
    if ftype in (FieldDescriptor.TYPE_INT32, FieldDescriptor.TYPE_SINT32, FieldDescriptor.TYPE_SFIXED32):
        return _parse_int(raw, _INT32_BOUNDS, field_path)
    if ftype in (FieldDescriptor.TYPE_UINT32, FieldDescriptor.TYPE_FIXED32):
        return _parse_int(raw, _UINT32_BOUNDS, field_path)
    if ftype in (FieldDescriptor.TYPE_INT64, FieldDescriptor.TYPE_SINT64, FieldDescriptor.TYPE_SFIXED64):
        return _parse_int(raw, _INT64_BOUNDS, field_path)
    if ftype in (FieldDescriptor.TYPE_UINT64, FieldDescriptor.TYPE_FIXED64):
        return _parse_int(raw, _UINT64_BOUNDS, field_path)
    if ftype in (FieldDescriptor.TYPE_FLOAT, FieldDescriptor.TYPE_DOUBLE):
        try:
            value = float(raw)
        except ValueError:
            raise invalid_argument(f"invalid float value {raw!r} for {field_path!r}", field=field_path) from None
        if not math.isfinite(value):
            raise invalid_argument(f"non-finite float value {raw!r} for {field_path!r}", field=field_path)
        return value
    if ftype == FieldDescriptor.TYPE_BYTES:
        normalized = raw.replace("-", "+").replace("_", "/")
        padded = normalized + "=" * (-len(normalized) % 4)
        try:
            return base64.b64decode(padded.encode("ascii"), validate=True)
        except ValueError, binascii.Error:
            raise invalid_argument(f"invalid base64 bytes value for {field_path!r}", field=field_path) from None
    if ftype == FieldDescriptor.TYPE_ENUM:
        enum_desc = field.enum_type
        if enum_desc is None:
            raise invalid_argument(f"enum field {field_path!r} has no descriptor", field=field_path)
        enum_val = enum_desc.values_by_name.get(raw)
        if enum_val is not None:
            return enum_val.number
        try:
            number = _parse_int(raw, _INT32_BOUNDS, field_path)
        except InvariantError:
            raise invalid_argument(
                f"invalid enum value {raw!r} for {field_path!r} ({enum_desc.full_name})",
                field=field_path,
            ) from None
        if number not in enum_desc.values_by_number:
            raise invalid_argument(
                f"unknown enum number {number} for {field_path!r} ({enum_desc.full_name})",
                field=field_path,
            )
        return number
    raise invalid_argument(f"unsupported field type for {field_path!r}", field=field_path)


def _parse_int(raw: str, bounds: tuple[int, int], field_path: str) -> int:
    text = raw.strip()
    if not text or not text.isascii():
        raise invalid_argument(f"invalid integer value {raw!r} for {field_path!r}", field=field_path)
    try:
        value = int(text, 10)
    except ValueError:
        raise invalid_argument(f"invalid integer value {raw!r} for {field_path!r}", field=field_path) from None
    low, high = bounds
    if not low <= value <= high:
        raise invalid_argument(
            f"integer value {value} out of range [{low}, {high}] for {field_path!r}",
            field=field_path,
        )
    return value


__all__ = [
    "HTTPTranscoder",
    "HTTPTranscodingRule",
    "MatchedHTTPRoute",
    "PathTemplate",
    "decode_transcoded_request",
    "encode_transcoded_response",
    "extract_http_rules",
]
