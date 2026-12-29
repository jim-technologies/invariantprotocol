"""HTTP projection — pure-ASGI app serving Connect, ``google.api.http`` REST, and MCP.

Routes:
  - Custom ``ASGIRoute`` / ``ASGIMount`` entries (highest priority)
  - POST /{package.Service}/{Method}      — invoke a tool (Connect protocol)
  - GET  /{package.Service}/{Method}      — Connect unary GET when ``encoding`` query is set
  - ``google.api.http`` REST bindings     — transcoded HTTP/JSON routes from descriptor
  - POST /mcp                             — MCP Streamable HTTP request
  - GET  /                                — tool catalog (same shape as MCP tools/list)
  - GET  /__invariant/tools               — tool catalog
  - GET  /__invariant/descriptor.binpb    — raw FileDescriptorSet bytes
  - GET  /healthz                         — liveness probe
  - GET  /readyz                          — readiness probe

Content types:
  - application/json and application/proto for Connect unary calls
  - application/connect+json and application/connect+proto for Connect streaming calls
  - application/json (or google.api.HttpBody) for transcoded REST calls

Headers honored:
  - Connect-Timeout-Ms: server cancels the call after the requested deadline.

Errors are emitted in Connect / Google AIP JSON format:
  {"code": "invalid_argument", "message": "...", "details": [...]}
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import inspect
import json
import time
import urllib.parse
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from types import MappingProxyType
from typing import TYPE_CHECKING, Any

import grpc
from google.protobuf import json_format

from invariant.errors import (
    InvariantError,
    as_invariant_error,
    http_status_for,
    invalid_argument,
    invalid_argument_from_json_error,
    not_found,
)
from invariant.http_types import (
    DEFAULT_HTTP_MESSAGE_BYTES,
    ASGIApp,
    ASGIMiddleware,
    ASGIMount,
    ASGIRoute,
    HTTPContextFactory,
    HTTPErrorHandler,
    HTTPHeaders,
    HTTPRequestInfo,
    LifespanFactory,
)
from invariant.projection_context import Metadata, ProjectionContext
from invariant.projections.http_transcoding import (
    HTTPTranscoder,
    MatchedHTTPRoute,
    PathTemplate,
    _UnsupportedMediaTypeError,
    decode_transcoded_request,
    encode_transcoded_response,
)

if TYPE_CHECKING:
    from invariant.server import Server

PROTO_CONTENT_TYPE = "application/proto"
CONNECT_STREAM_JSON = "application/connect+json"
CONNECT_STREAM_PROTO = "application/connect+proto"
CONNECT_END_STREAM_FLAG = 0x02
CONNECT_STREAM_MAX_REQUEST = DEFAULT_HTTP_MESSAGE_BYTES
CONNECT_STREAM_MAX_RESPONSE = DEFAULT_HTTP_MESSAGE_BYTES
HTTP_MAX_UNARY_REQUEST = DEFAULT_HTTP_MESSAGE_BYTES
HTTP_MAX_UNARY_RESPONSE = DEFAULT_HTTP_MESSAGE_BYTES
CONNECT_CONTROL_MAX = 1024 * 1024
SequenceHeader = tuple[tuple[bytes, bytes], ...]

# Backward-compatible alias for internal references.
_HTTPHeaders = HTTPHeaders


class _HTTPDisconnectedError(Exception):
    pass


@dataclass(frozen=True, slots=True)
class _HTTPRoute:
    tool: Any
    max_unary_request: int
    max_unary_response: int
    max_stream_request: int
    max_stream_response: int


@dataclass(frozen=True, slots=True)
class _CompiledASGIRoute:
    route: ASGIRoute
    template: PathTemplate
    methods: frozenset[str]
    any_method: bool


def _normalize_rpc_prefixes(prefixes: Sequence[str]) -> tuple[str, ...]:
    normalized: list[str] = []
    for raw in prefixes:
        prefix = raw.strip()
        if not prefix.startswith("/") or prefix == "/" or prefix.endswith("/"):
            raise ValueError(f"rpc_prefixes entries must be absolute paths without a trailing slash: {raw!r}")
        if prefix not in normalized:
            normalized.append(prefix)
    return tuple(normalized)


def _encode_header_pairs(pairs: Sequence[tuple[str, str]]) -> SequenceHeader:
    return tuple((k.strip().lower().encode("ascii"), v.encode("latin-1")) for k, v in pairs if k.strip())


def build_asgi_app(
    server: Server,
    *,
    routes: Sequence[ASGIRoute] = (),
    mounts: Sequence[ASGIMount] = (),
    middleware: Sequence[ASGIMiddleware] = (),
    lifespan: LifespanFactory | None = None,
    http_transcoding: bool = True,
    preserve_proto_field_names: bool = False,
    ignore_unknown_query_params: bool = False,
    enable_mcp: bool = True,
    context_factory: HTTPContextFactory | None = None,
    error_handler: HTTPErrorHandler | None = None,
    default_response_headers: Sequence[tuple[str, str]] = (),
    rpc_prefixes: Sequence[str] = (),
) -> ASGIApp:
    """Build a pure-ASGI 3.0 application for the registered tools.

    Per-tool generated request factories were captured at service registration,
    so request dispatch does not depend on the process-global descriptor pool.
    """
    server._freeze()
    connect_routes: dict[str, _HTTPRoute] = {}
    for tool in server._tools.values():
        connect_routes[f"/{tool.service_full_name}/{tool.method_name}"] = _HTTPRoute(
            tool=tool,
            max_unary_request=server._method_limit(tool, "max_unary_request_bytes", server._http_max_unary_request),
            max_unary_response=server._method_limit(tool, "max_unary_response_bytes", server._http_max_unary_response),
            max_stream_request=server._method_limit(
                tool, "max_stream_request_bytes", server._connect_stream_max_request
            ),
            max_stream_response=server._method_limit(
                tool, "max_stream_response_bytes", server._connect_stream_max_response
            ),
        )

    compiled_custom_routes: tuple[_CompiledASGIRoute, ...] = tuple(
        sorted(
            (
                _CompiledASGIRoute(
                    route=route,
                    template=PathTemplate.parse(route.path),
                    methods=frozenset(route.methods),
                    any_method="*" in route.methods,
                )
                for route in routes
            ),
            key=lambda item: item.template.specificity,
            reverse=True,
        )
    )
    sorted_mounts: tuple[ASGIMount, ...] = tuple(sorted(mounts, key=lambda item: len(item.prefix), reverse=True))
    transcoder = HTTPTranscoder.from_server(server._fds, server._tools) if http_transcoding else None
    normalized_rpc_prefixes = _normalize_rpc_prefixes(rpc_prefixes)
    encoded_default_headers = _encode_header_pairs(default_response_headers)

    async def core_app(scope, receive, send):
        if scope["type"] == "lifespan":
            await _serve_lifespan(receive, send, lifespan)
            return
        if scope["type"] != "http":
            return

        effective_send = _wrap_default_headers(send, encoded_default_headers) if encoded_default_headers else send
        method = str(scope["method"]).upper()
        path = _mounted_path(scope)
        raw_match_path, unquote_params = _match_path_for_scope(scope, path)
        raw_path_bytes = scope.get("raw_path") if isinstance(scope.get("raw_path"), bytes) else b""
        query_string_bytes = scope.get("query_string") if isinstance(scope.get("query_string"), bytes) else b""
        headers = _headers_dict(scope.get("headers", []))

        # 1. Custom pure-ASGI routes take precedence over built-ins and transcoding.
        custom_allowed: list[str] = []
        for compiled in compiled_custom_routes:
            params = compiled.template.match(raw_match_path, unquote=unquote_params)
            if params is None:
                continue
            if compiled.any_method or method in compiled.methods:
                route_scope = dict(scope)
                route_scope["path_params"] = params
                await compiled.route.handler(route_scope, receive, effective_send)
                return
            for allowed_method in compiled.route.methods:
                if allowed_method not in custom_allowed:
                    custom_allowed.append(allowed_method)

        # 2. Mounted pure-ASGI sub-applications (longest prefix match).
        for mount in sorted_mounts:
            if _mount_matches(path, mount.prefix):
                mount_scope = _mount_scope(scope, path, mount) if mount.strip_prefix else scope
                await mount.app(mount_scope, receive, effective_send)
                return

        # 3. MCP Streamable HTTP transport.
        if enable_mcp and path == "/mcp":
            await _serve_mcp_http(
                effective_send,
                receive,
                server,
                headers,
                scope,
                path=path,
                raw_path=raw_path_bytes,
                query_string=query_string_bytes,
                context_factory=context_factory,
                error_handler=error_handler,
            )
            return

        # 4. Built-in liveness/readiness probes.
        if method == "GET" and path in ("/healthz", "/readyz"):
            await _send_json(effective_send, 200, {"status": "ok"})
            return

        # 5. Built-in catalog & descriptor endpoints (and rpc_prefixes aliases).
        rpc_path, used_rpc_prefix = _strip_rpc_prefix(path, normalized_rpc_prefixes)
        if method == "GET" and rpc_path in ("/", "/__invariant/tools"):
            req_info = HTTPRequestInfo(
                method=method,
                path=path,
                raw_path=raw_path_bytes,
                query_string=query_string_bytes,
                headers=headers,
                scope=scope,
                route_kind="catalog",
            )
            if await _authorize_metadata_route(effective_send, server, req_info, context_factory, error_handler):
                await _send_json(
                    effective_send,
                    200,
                    {"tools": server.tool_catalog()},
                    max_bytes=server._http_max_unary_response,
                )
            return
        if method == "GET" and rpc_path == "/__invariant/descriptor.binpb":
            req_info = HTTPRequestInfo(
                method=method,
                path=path,
                raw_path=raw_path_bytes,
                query_string=query_string_bytes,
                headers=headers,
                scope=scope,
                route_kind="descriptor",
            )
            if await _authorize_metadata_route(effective_send, server, req_info, context_factory, error_handler):
                await _send_descriptor(effective_send, server)
            return

        # 6. Canonical ConnectRPC routes (POST /{service}/{method} and Connect GET).
        connect_route = connect_routes.get(rpc_path)
        if connect_route is not None:
            if method == "POST":
                if connect_route.tool.server_streaming:
                    await _serve_stream(
                        effective_send,
                        receive,
                        server,
                        connect_route,
                        headers,
                        scope,
                        path=path,
                        raw_path=raw_path_bytes,
                        query_string=query_string_bytes,
                        context_factory=context_factory,
                    )
                    return
                await _serve_connect_unary(
                    effective_send,
                    receive,
                    server,
                    connect_route,
                    headers,
                    scope,
                    path=path,
                    raw_path=raw_path_bytes,
                    query_string=query_string_bytes,
                    preserve_proto_field_names=preserve_proto_field_names and used_rpc_prefix,
                    context_factory=context_factory,
                    error_handler=error_handler,
                )
                return
            if (
                method == "GET"
                and not connect_route.tool.server_streaming
                and _has_connect_get_encoding(query_string_bytes)
            ):
                await _serve_connect_get(
                    effective_send,
                    receive,
                    server,
                    connect_route,
                    headers,
                    scope,
                    path=path,
                    raw_path=raw_path_bytes,
                    query_string=query_string_bytes,
                    preserve_proto_field_names=preserve_proto_field_names and used_rpc_prefix,
                    context_factory=context_factory,
                    error_handler=error_handler,
                )
                return
            await _send_status(effective_send, 405, extra_headers=((b"allow", b"POST"),))
            return

        # 7. Native google.api.http REST transcoding routes.
        if transcoder is not None:
            matched, allowed_methods = transcoder.match(method, raw_match_path, unquote=unquote_params)
            if matched is not None:
                route_limits = connect_routes[f"/{matched.rule.service_full_name}/{matched.rule.method_name}"]
                await _serve_transcoded_rest(
                    effective_send,
                    receive,
                    server,
                    matched,
                    route_limits,
                    headers,
                    scope,
                    path=path,
                    raw_path=raw_path_bytes,
                    query_string=query_string_bytes,
                    preserve_proto_field_names=preserve_proto_field_names,
                    ignore_unknown_query_params=ignore_unknown_query_params,
                    context_factory=context_factory,
                    error_handler=error_handler,
                )
                return
            if allowed_methods:
                combined_allow = tuple(dict.fromkeys((*custom_allowed, *allowed_methods)))
                await _send_status(
                    effective_send,
                    405,
                    extra_headers=((b"allow", ", ".join(combined_allow).encode("ascii")),),
                )
                return

        if custom_allowed:
            await _send_status(
                effective_send,
                405,
                extra_headers=((b"allow", ", ".join(custom_allowed).encode("ascii")),),
            )
            return

        not_found_info = HTTPRequestInfo(
            method=method,
            path=path,
            raw_path=raw_path_bytes,
            query_string=query_string_bytes,
            headers=headers,
            scope=scope,
            route_kind="not_found",
        )
        await _send_http_error(
            effective_send,
            not_found(f"Not found: {path}"),
            not_found_info,
            error_handler,
        )

    wrapped: ASGIApp = core_app
    for mw in reversed(middleware):
        wrapped = mw(wrapped)
    return wrapped


async def _serve_lifespan(receive, send, lifespan: LifespanFactory | None) -> None:
    cm: Any = None
    while True:
        msg = await receive()
        if msg["type"] == "lifespan.startup":
            if lifespan is not None:
                try:
                    cm = lifespan()
                    await cm.__aenter__()
                except Exception as exc:
                    await send({"type": "lifespan.startup.failed", "message": str(exc)})
                    return
            await send({"type": "lifespan.startup.complete"})
        elif msg["type"] == "lifespan.shutdown":
            if cm is not None:
                try:
                    await cm.__aexit__(None, None, None)
                except Exception as exc:
                    await send({"type": "lifespan.shutdown.failed", "message": str(exc)})
                    return
            await send({"type": "lifespan.shutdown.complete"})
            return


def _wrap_default_headers(send, default_headers: SequenceHeader):
    async def wrapped_send(message: dict[str, Any]) -> None:
        if message["type"] == "http.response.start":
            existing = list(message.get("headers", []))
            present = {k.lower() for k, _ in existing}
            for key, value in default_headers:
                if key not in present:
                    existing.append((key, value))
                    present.add(key)
            message = {**message, "headers": existing}
        await send(message)

    return wrapped_send


def _mounted_path(scope: Mapping[str, Any]) -> str:
    path = str(scope.get("path") or "/")
    root_path = str(scope.get("root_path") or "")
    if root_path and path.startswith(root_path):
        trimmed = path[len(root_path) :]
        if not trimmed or trimmed.startswith("/"):
            return trimmed or "/"
    return path


def _match_path_for_scope(scope: Mapping[str, Any], mounted_path: str) -> tuple[str, bool]:
    raw_path = scope.get("raw_path")
    if isinstance(raw_path, bytes) and raw_path:
        raw_text = raw_path.decode("latin-1").split("?", 1)[0]
        root_path = str(scope.get("root_path") or "")
        if not root_path:
            return raw_text or "/", True
        if raw_text.startswith(root_path):
            trimmed = raw_text[len(root_path) :]
            if not trimmed or trimmed.startswith("/"):
                return trimmed or "/", True
        elif raw_text.startswith("/"):
            return raw_text, True
    return mounted_path, False


def _mount_matches(path: str, prefix: str) -> bool:
    if prefix == "/":
        return True
    return path == prefix or path.startswith(f"{prefix}/")


def _mount_scope(scope: dict[str, Any], path: str, mount: ASGIMount) -> dict[str, Any]:
    if mount.prefix == "/":
        return scope
    new_scope = dict(scope)
    existing_root = str(scope.get("root_path") or "").rstrip("/")
    new_scope["root_path"] = f"{existing_root}{mount.prefix}"
    stripped = path[len(mount.prefix) :] or "/"
    new_scope["path"] = stripped
    raw_path = scope.get("raw_path")
    if isinstance(raw_path, bytes):
        prefix_bytes = mount.prefix.encode("latin-1")
        if raw_path == prefix_bytes:
            new_scope["raw_path"] = b"/"
        elif raw_path.startswith(prefix_bytes + b"/"):
            new_scope["raw_path"] = raw_path[len(prefix_bytes) :]
    return new_scope


def _strip_rpc_prefix(path: str, prefixes: tuple[str, ...]) -> tuple[str, bool]:
    for prefix in prefixes:
        if path == prefix:
            return "/", True
        if path.startswith(f"{prefix}/"):
            return path[len(prefix) :], True
    return path, False


async def _resolve_app_context(
    context_factory: HTTPContextFactory | None,
    request_info: HTTPRequestInfo,
    projection_context: ProjectionContext,
) -> Any:
    if context_factory is None:
        return projection_context
    result = context_factory(request_info, projection_context)
    if inspect.isawaitable(result):
        result = await result
    return projection_context if result is None else result


async def _authorize_metadata_route(
    send,
    server: Server,
    request_info: HTTPRequestInfo,
    context_factory: HTTPContextFactory | None,
    error_handler: HTTPErrorHandler | None,
) -> bool:
    if context_factory is None:
        return True
    projection_context = _http_projection_context(server, request_info.scope, request_info.headers, None)
    try:
        await _resolve_app_context(context_factory, request_info, projection_context)
        return True
    except Exception as exc:
        await _send_http_error(
            send,
            exc,
            request_info,
            error_handler,
            extra_headers=_context_response_headers(projection_context),
            max_bytes=server._http_max_unary_response,
        )
        return False
    finally:
        projection_context.finish(cancelled=projection_context.cancelled())


async def _serve_connect_unary(
    send,
    receive,
    server: Server,
    route: _HTTPRoute,
    headers: HTTPHeaders,
    scope: dict[str, Any],
    *,
    path: str,
    raw_path: bytes,
    query_string: bytes,
    preserve_proto_field_names: bool,
    context_factory: HTTPContextFactory | None,
    error_handler: HTTPErrorHandler | None,
) -> None:
    tool = route.tool
    request_info = HTTPRequestInfo(
        method="POST",
        path=path,
        raw_path=raw_path,
        query_string=query_string,
        headers=headers,
        scope=scope,
        route_kind="connect",
        service_full_name=tool.service_full_name,
        method_name=tool.method_name,
        tool_name=tool.name,
    )
    projection_context: ProjectionContext | None = None
    try:
        timeout, deadline = _http_deadline(headers)
        content_type = headers.get("content-type", "")
        json_request = _match_content_type(content_type, "application/json")
        proto_request = _is_proto(content_type)
        if not json_request and not proto_request:
            await _send_unsupported_media_type(
                send,
                "unary tools require Content-Type: application/json or application/proto",
                max_bytes=route.max_unary_response,
            )
            return
        content_encoding = headers.get("content-encoding", "").strip().lower()
        if content_encoding not in ("", "identity"):
            raise InvariantError(
                grpc.StatusCode.UNIMPLEMENTED,
                f"Content-Encoding {content_encoding!r} is not supported",
            )

        projection_context = _http_projection_context(server, scope, headers, deadline)
        app_context = await _resolve_app_context(context_factory, request_info, projection_context)
        if isinstance(app_context, ProjectionContext):
            projection_context = app_context

        async def invoke():
            body_bytes = await _read_body(receive, max_bytes=route.max_unary_request)
            request = tool.new_request()

            if proto_request:
                try:
                    request.ParseFromString(body_bytes)
                except Exception as e:
                    raise invalid_argument_from_json_error(e) from None
            elif body_bytes.strip():
                try:
                    json_format.Parse(body_bytes, request)
                except Exception as e:
                    raise invalid_argument_from_json_error(e) from None

            _raise_if_deadline_expired(projection_context, timeout)
            return await _run_until_disconnect(
                server._invoke(tool, request, app_context),
                receive,
                projection_context,
            )

        response = await _run_with_deadline(invoke(), projection_context, timeout)

        # Connect unary responses use the request's codec. Accept does not
        # negotiate a different response codec.
        if proto_request:
            payload = response.SerializeToString() if response is not None else b""
            await _send_bytes(
                send,
                200,
                PROTO_CONTENT_TYPE,
                payload,
                extra_headers=_context_response_headers(projection_context),
                max_bytes=route.max_unary_response,
            )
            return

        resp_dict = (
            json_format.MessageToDict(response, preserving_proto_field_name=preserve_proto_field_names)
            if response is not None
            else {}
        )
        await _send_json(
            send,
            200,
            resp_dict,
            extra_headers=_context_response_headers(projection_context),
            max_bytes=route.max_unary_response,
        )
    except _HTTPDisconnectedError:
        return
    except Exception as e:
        await _send_http_error(
            send,
            e,
            request_info,
            error_handler,
            extra_headers=_context_response_headers(projection_context) if projection_context is not None else (),
            max_bytes=route.max_unary_response,
        )
    finally:
        if projection_context is not None:
            projection_context.finish(cancelled=projection_context.cancelled())


def _has_connect_get_encoding(query_string: bytes) -> bool:
    if not query_string:
        return False
    params = dict(urllib.parse.parse_qsl(query_string.decode("latin-1"), keep_blank_values=True))
    return "encoding" in params


async def _serve_connect_get(
    send,
    receive,
    server: Server,
    route: _HTTPRoute,
    headers: HTTPHeaders,
    scope: dict[str, Any],
    *,
    path: str,
    raw_path: bytes,
    query_string: bytes,
    preserve_proto_field_names: bool,
    context_factory: HTTPContextFactory | None,
    error_handler: HTTPErrorHandler | None,
) -> None:
    tool = route.tool
    request_info = HTTPRequestInfo(
        method="GET",
        path=path,
        raw_path=raw_path,
        query_string=query_string,
        headers=headers,
        scope=scope,
        route_kind="connect",
        service_full_name=tool.service_full_name,
        method_name=tool.method_name,
        tool_name=tool.name,
    )
    projection_context: ProjectionContext | None = None
    try:
        timeout, deadline = _http_deadline(headers)
        params = dict(urllib.parse.parse_qsl(query_string.decode("latin-1"), keep_blank_values=True))
        encoding = params.get("encoding", "").strip().lower()
        if encoding not in ("json", "proto"):
            raise invalid_argument(f"unsupported Connect GET encoding {encoding!r}")
        compression = params.get("compression", "").strip().lower()
        if compression not in ("", "identity"):
            raise InvariantError(grpc.StatusCode.UNIMPLEMENTED, f"compression {compression!r} is not supported")

        raw_message = params.get("message", "")
        if params.get("base64") == "1":
            padded = raw_message + "=" * (-len(raw_message) % 4)
            try:
                payload_bytes = base64.urlsafe_b64decode(padded.encode("ascii"))
            except ValueError, binascii.Error:
                raise invalid_argument("invalid base64 message in Connect GET query") from None
        else:
            payload_bytes = raw_message.encode("utf-8")
        if len(payload_bytes) > route.max_unary_request:
            raise InvariantError(
                grpc.StatusCode.RESOURCE_EXHAUSTED,
                f"request body exceeds {route.max_unary_request} byte limit",
            )

        projection_context = _http_projection_context(server, scope, headers, deadline)
        app_context = await _resolve_app_context(context_factory, request_info, projection_context)
        if isinstance(app_context, ProjectionContext):
            projection_context = app_context

        async def invoke():
            request = tool.new_request()
            if encoding == "proto":
                try:
                    request.ParseFromString(payload_bytes)
                except Exception as exc:
                    raise invalid_argument_from_json_error(exc) from None
            elif payload_bytes.strip():
                try:
                    json_format.Parse(payload_bytes, request)
                except Exception as exc:
                    raise invalid_argument_from_json_error(exc) from None
            _raise_if_deadline_expired(projection_context, timeout)
            return await _run_until_disconnect(
                server._invoke(tool, request, app_context),
                receive,
                projection_context,
            )

        response = await _run_with_deadline(invoke(), projection_context, timeout)
        if encoding == "proto":
            payload = response.SerializeToString() if response is not None else b""
            await _send_bytes(
                send,
                200,
                PROTO_CONTENT_TYPE,
                payload,
                extra_headers=_context_response_headers(projection_context),
                max_bytes=route.max_unary_response,
            )
            return
        resp_dict = (
            json_format.MessageToDict(response, preserving_proto_field_name=preserve_proto_field_names)
            if response is not None
            else {}
        )
        await _send_json(
            send,
            200,
            resp_dict,
            extra_headers=_context_response_headers(projection_context),
            max_bytes=route.max_unary_response,
        )
    except _HTTPDisconnectedError:
        return
    except Exception as exc:
        await _send_http_error(
            send,
            exc,
            request_info,
            error_handler,
            extra_headers=_context_response_headers(projection_context) if projection_context is not None else (),
            max_bytes=route.max_unary_response,
        )
    finally:
        if projection_context is not None:
            projection_context.finish(cancelled=projection_context.cancelled())


async def _serve_transcoded_rest(
    send,
    receive,
    server: Server,
    matched: MatchedHTTPRoute,
    route_limits: _HTTPRoute,
    headers: HTTPHeaders,
    scope: dict[str, Any],
    *,
    path: str,
    raw_path: bytes,
    query_string: bytes,
    preserve_proto_field_names: bool,
    ignore_unknown_query_params: bool,
    context_factory: HTTPContextFactory | None,
    error_handler: HTTPErrorHandler | None,
) -> None:
    tool = matched.tool
    rule = matched.rule
    request_info = HTTPRequestInfo(
        method=rule.method,
        path=path,
        raw_path=raw_path,
        query_string=query_string,
        headers=headers,
        scope=scope,
        route_kind="rest",
        service_full_name=rule.service_full_name,
        method_name=rule.method_name,
        tool_name=rule.tool_name,
        path_params=MappingProxyType(dict(matched.path_params)),
    )
    projection_context: ProjectionContext | None = None
    try:
        timeout, deadline = _http_deadline(headers)
        content_encoding = headers.get("content-encoding", "").strip().lower()
        if content_encoding not in ("", "identity"):
            raise InvariantError(
                grpc.StatusCode.UNIMPLEMENTED,
                f"Content-Encoding {content_encoding!r} is not supported",
            )

        projection_context = _http_projection_context(server, scope, headers, deadline)
        app_context = await _resolve_app_context(context_factory, request_info, projection_context)
        if isinstance(app_context, ProjectionContext):
            projection_context = app_context

        if tool.server_streaming:
            await _serve_transcoded_rest_stream(
                send,
                receive,
                server,
                matched,
                route_limits,
                headers,
                projection_context,
                app_context,
                query_string=query_string,
                timeout=timeout,
                preserve_proto_field_names=preserve_proto_field_names,
                ignore_unknown_query_params=ignore_unknown_query_params,
                request_info=request_info,
                error_handler=error_handler,
            )
            return

        async def invoke():
            body_bytes = await _read_body(receive, max_bytes=route_limits.max_unary_request) if rule.body else b""
            request = decode_transcoded_request(
                rule,
                tool,
                matched.path_params,
                query_string,
                body_bytes,
                headers.get("content-type", ""),
                ignore_unknown_query_params=ignore_unknown_query_params,
            )
            _raise_if_deadline_expired(projection_context, timeout)
            return await _run_until_disconnect(
                server._invoke(tool, request, app_context),
                receive,
                projection_context,
            )

        response = await _run_with_deadline(invoke(), projection_context, timeout)
        kind, encoded = encode_transcoded_response(
            rule,
            response,
            preserve_proto_field_names=preserve_proto_field_names,
        )
        response_headers = _context_response_headers(projection_context)
        if kind == "http_body":
            resp_ct, resp_bytes = encoded
            await _send_bytes(
                send,
                200,
                resp_ct,
                resp_bytes,
                extra_headers=response_headers,
                max_bytes=route_limits.max_unary_response,
            )
            return
        await _send_json(
            send,
            200,
            encoded,
            extra_headers=response_headers,
            max_bytes=route_limits.max_unary_response,
        )
    except _HTTPDisconnectedError:
        return
    except _UnsupportedMediaTypeError as exc:
        await _send_unsupported_media_type(send, str(exc), max_bytes=route_limits.max_unary_response)
    except Exception as exc:
        await _send_http_error(
            send,
            exc,
            request_info,
            error_handler,
            rest_format=True,
            extra_headers=_context_response_headers(projection_context) if projection_context is not None else (),
            max_bytes=route_limits.max_unary_response,
        )
    finally:
        if projection_context is not None:
            projection_context.finish(cancelled=projection_context.cancelled())


async def _serve_transcoded_rest_stream(
    send,
    receive,
    server: Server,
    matched: MatchedHTTPRoute,
    route_limits: _HTTPRoute,
    headers: HTTPHeaders,
    projection_context: ProjectionContext,
    app_context: Any,
    *,
    query_string: bytes,
    timeout: float | None,
    preserve_proto_field_names: bool,
    ignore_unknown_query_params: bool,
    request_info: HTTPRequestInfo,
    error_handler: HTTPErrorHandler | None,
) -> None:
    tool = matched.tool
    rule = matched.rule
    use_sse = "text/event-stream" in headers.get("accept", "").lower()
    resp_ct = "text/event-stream" if use_sse else "application/x-ndjson"
    started = False

    async def start_stream() -> None:
        nonlocal started
        if started:
            return
        started = True
        projection_context.mark_initial_sent()
        extra = list(_encode_response_metadata(projection_context.initial_metadata()))
        if use_sse:
            extra.extend(((b"cache-control", b"no-store"), (b"x-accel-buffering", b"no")))
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"content-type", resp_ct.encode("ascii")), *extra],
            }
        )

    projection_context.set_initial_sender(start_stream)

    async def execute() -> None:
        body_bytes = await _read_body(receive, max_bytes=route_limits.max_stream_request) if rule.body else b""
        request = decode_transcoded_request(
            rule,
            tool,
            matched.path_params,
            query_string,
            body_bytes,
            headers.get("content-type", ""),
            ignore_unknown_query_params=ignore_unknown_query_params,
        )
        _raise_if_deadline_expired(projection_context, timeout)

        async def drain() -> None:
            async for msg in server._invoke_stream(tool, request, app_context):
                _raise_if_deadline_expired(projection_context, timeout)
                _, encoded = encode_transcoded_response(
                    rule,
                    msg,
                    preserve_proto_field_names=preserve_proto_field_names,
                )
                line = json.dumps(encoded).encode("utf-8")
                if route_limits.max_stream_response > 0 and len(line) > route_limits.max_stream_response:
                    raise InvariantError(
                        grpc.StatusCode.RESOURCE_EXHAUSTED,
                        f"encoded stream response message exceeds {route_limits.max_stream_response} byte limit",
                    )
                await start_stream()
                chunk = (b"event: message\ndata: " + line + b"\n\n") if use_sse else (line + b"\n")
                await send({"type": "http.response.body", "body": chunk, "more_body": True})

        await _run_until_disconnect(drain(), receive, projection_context)

    try:
        await _run_with_deadline(execute(), projection_context, timeout)
    except _HTTPDisconnectedError:
        return
    except _UnsupportedMediaTypeError as exc:
        if not started:
            await _send_unsupported_media_type(send, str(exc), max_bytes=route_limits.max_unary_response)
        return
    except Exception as exc:
        if not started:
            await _send_http_error(
                send,
                exc,
                request_info,
                error_handler,
                rest_format=True,
                extra_headers=_context_response_headers(projection_context),
                max_bytes=route_limits.max_unary_response,
            )
            return
        err_payload = json.dumps({"error": as_invariant_error(exc).to_payload()}).encode("utf-8")
        err_chunk = (b"event: error\ndata: " + err_payload + b"\n\n") if use_sse else (err_payload + b"\n")
        await send({"type": "http.response.body", "body": err_chunk, "more_body": False})
        return

    await start_stream()
    await send({"type": "http.response.body", "body": b"", "more_body": False})


def _headers_dict(raw_headers: list) -> HTTPHeaders:
    out = HTTPHeaders()
    for k, v in raw_headers:
        try:
            key = k.decode("ascii").lower()
        except UnicodeDecodeError:
            continue
        if not key or any(not (character.isalnum() or character in "!#$%&'*+-.^_`|~") for character in key):
            continue
        out.add(key, v.decode("latin-1"))
    return out


def _inbound_http_metadata(server: Server, headers: Mapping[str, str]) -> Metadata:
    mapped = server._http_metadata_mapper(headers)
    out: list[tuple[str, str | bytes]] = []
    for raw_key, raw_value in mapped:
        key = str(raw_key).strip().lower()
        if not _valid_metadata_key(key) or _reserved_inbound_metadata(key):
            continue
        if key.endswith("-bin"):
            if isinstance(raw_value, bytes):
                out.append((key, raw_value))
                continue
            if isinstance(raw_value, str):
                try:
                    padding = "=" * (-len(raw_value) % 4)
                    out.append((key, base64.b64decode(raw_value + padding, validate=True)))
                except ValueError:
                    continue
            continue
        if isinstance(raw_value, str) and _valid_ascii_metadata_value(raw_value):
            out.append((key, raw_value))
    return Metadata(*out)


def _reserved_inbound_metadata(key: str) -> bool:
    if key.startswith(
        (
            "grpc-",
            "connect-",
            "invariant-internal-",
            "x-invariant-internal-",
            "x-tenant",
            "x-principal",
            "x-role",
            "x-user",
            "x-auth",
            "x-internal-",
            "internal-",
            "tenant-",
            "principal-",
            "role-",
            "user-",
            "auth-",
            "subject-",
            "identity-",
        )
    ):
        return True
    reserved = {
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "authentication",
        "api-key",
        "x-api-key",
        "tenant",
        "principal",
        "role",
        "user",
        "subject",
        "identity",
        "te",
        "host",
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
        "content-length",
        "content-type",
        "trailer",
    }
    return key in reserved or (key.endswith("-bin") and key[:-4] in reserved)


def _http_projection_context(
    server: Server,
    scope: dict[str, Any],
    headers: dict[str, str],
    deadline: float | None,
) -> ProjectionContext:
    metadata = _inbound_http_metadata(server, headers)
    client = scope.get("client")
    peer = f"invariant:http:{client[0]}:{client[1]}" if client else "invariant:http"
    return ProjectionContext(peer=peer, invocation_metadata=metadata, deadline=deadline)


def _context_response_headers(context: ProjectionContext) -> SequenceHeader:
    return (
        *_encode_response_metadata(context.initial_metadata()),
        *_encode_response_metadata(context.trailing_metadata(), trailer=True),
    )


def _encode_response_metadata(metadata: Metadata, *, trailer: bool = False) -> SequenceHeader:
    encoded: list[tuple[bytes, bytes]] = []
    for key, value in metadata:
        key = key.lower()
        if _reserved_response_metadata(key) or not _valid_metadata_key(key):
            continue
        name = f"trailer-{key}" if trailer else key
        if key.endswith("-bin"):
            if not isinstance(value, bytes):
                continue
            wire_value = base64.b64encode(value).rstrip(b"=")
        else:
            if not isinstance(value, str) or not _valid_ascii_metadata_value(value):
                continue
            wire_value = value.encode("ascii")
        encoded.append((name.encode("ascii"), wire_value))
    return tuple(encoded)


def _connect_end_metadata(metadata: Metadata) -> dict[str, list[str]]:
    encoded: dict[str, list[str]] = {}
    for key, value in metadata:
        key = key.lower()
        if _reserved_response_metadata(key) or not _valid_metadata_key(key):
            continue
        if key.endswith("-bin"):
            if not isinstance(value, bytes):
                continue
            wire_value = base64.b64encode(value).rstrip(b"=").decode("ascii")
        else:
            if not isinstance(value, str) or not _valid_ascii_metadata_value(value):
                continue
            wire_value = value
        encoded.setdefault(key, []).append(wire_value)
    return encoded


def _reserved_response_metadata(key: str) -> bool:
    if key.startswith(("grpc-", "connect-", "trailer-", "invariant-internal-", "x-invariant-internal-")):
        return True
    return key in {
        "content-length",
        "content-type",
        "content-encoding",
        "transfer-encoding",
        "accept-encoding",
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "upgrade",
        "host",
    }


def _valid_metadata_key(key: str) -> bool:
    return bool(key) and all(character.isascii() and (character.isalnum() or character in "-_.") for character in key)


def _valid_ascii_metadata_value(value: str) -> bool:
    return all(0x20 <= ord(character) <= 0x7E for character in value)


def _is_proto(value: str) -> bool:
    """Check whether a header value asks for binary proto."""
    if not value:
        return False
    for part in value.split(","):
        mt = part.split(";", 1)[0].strip().lower()
        if mt == PROTO_CONTENT_TYPE:
            return True
    return False


def _connect_timeout_seconds(headers: dict[str, str]) -> float | None:
    """Parse Connect-Timeout-Ms according to the Connect wire grammar."""
    if "connect-timeout-ms" not in headers:
        return None
    raw = headers["connect-timeout-ms"]
    if len(raw) == 0 or len(raw) > 10 or any(character < "0" or character > "9" for character in raw):
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "Connect-Timeout-Ms must be a positive integer of at most 10 ASCII digits",
        )
    ms = int(raw)
    if ms <= 0:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "Connect-Timeout-Ms must be a positive integer of at most 10 ASCII digits",
        )
    return ms / 1000.0


def _http_deadline(headers: dict[str, str]) -> tuple[float | None, float | None]:
    timeout = _connect_timeout_seconds(headers)
    deadline = time.monotonic() + timeout if timeout is not None else None
    return timeout, deadline


def _deadline_error(timeout: float) -> InvariantError:
    return InvariantError(
        grpc.StatusCode.DEADLINE_EXCEEDED,
        f"deadline exceeded after {timeout * 1000:.0f}ms",
    )


def _raise_if_deadline_expired(context: ProjectionContext, timeout: float | None) -> None:
    if timeout is None:
        return
    remaining = context.time_remaining()
    if remaining is not None and remaining <= 0:
        context.mark_cancelled()
        raise _deadline_error(timeout)


async def _run_with_deadline(awaitable, context: ProjectionContext, timeout: float | None):
    """Run one HTTP operation against the absolute deadline in its context."""
    if timeout is None:
        try:
            return await awaitable
        except asyncio.CancelledError:
            context.mark_cancelled()
            raise

    work = asyncio.create_task(awaitable)
    remaining = context.time_remaining()
    timer = asyncio.create_task(asyncio.sleep(max(0.0, remaining or 0.0)))
    try:
        done, _ = await asyncio.wait((work, timer), return_when=asyncio.FIRST_COMPLETED)
        remaining = context.time_remaining()
        if timer in done or remaining is None or remaining <= 0:
            context.mark_cancelled()
            if not work.done():
                work.cancel()
            await asyncio.gather(work, return_exceptions=True)
            raise _deadline_error(timeout)
        return await work
    except asyncio.CancelledError:
        context.mark_cancelled()
        work.cancel()
        raise
    finally:
        timer.cancel()
        if not work.done():
            work.cancel()
        await asyncio.gather(work, timer, return_exceptions=True)


async def _read_body(receive, max_bytes: int = HTTP_MAX_UNARY_REQUEST) -> bytes:
    """Read the full request body, raising InvariantError if it exceeds max_bytes.

    A hostile or buggy client could otherwise stream an unbounded body and
    exhaust the server's memory.
    """
    chunks: list[bytes] = []
    total = 0
    more_body = True
    while more_body:
        msg = await receive()
        if msg["type"] == "http.disconnect":
            raise _HTTPDisconnectedError
        chunk = msg.get("body", b"")
        total += len(chunk)
        if total > max_bytes:
            raise InvariantError(
                grpc.StatusCode.RESOURCE_EXHAUSTED,
                f"request body exceeds {max_bytes} byte limit",
            )
        chunks.append(chunk)
        more_body = msg.get("more_body", False)
    return b"".join(chunks)


async def _send_json(
    send,
    status: int,
    payload: Any,
    *,
    extra_headers: SequenceHeader = (),
    max_bytes: int = 0,
) -> None:
    data = json.dumps(payload).encode()
    if max_bytes > 0 and len(data) > max_bytes:
        raise InvariantError(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            f"encoded response exceeds {max_bytes} byte limit",
        )
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(data)).encode()),
                *extra_headers,
            ],
        }
    )
    await send({"type": "http.response.body", "body": data})


async def _send_status(send, status: int, *, extra_headers: SequenceHeader = ()) -> None:
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [(b"content-length", b"0"), *extra_headers],
        }
    )
    await send({"type": "http.response.body", "body": b""})


async def _send_bytes(
    send,
    status: int,
    content_type: str,
    payload: bytes,
    *,
    extra_headers: SequenceHeader = (),
    max_bytes: int = 0,
) -> None:
    if max_bytes > 0 and len(payload) > max_bytes:
        raise InvariantError(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            f"encoded response exceeds {max_bytes} byte limit",
        )
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [
                (b"content-type", content_type.encode()),
                (b"content-length", str(len(payload)).encode()),
                *extra_headers,
            ],
        }
    )
    await send({"type": "http.response.body", "body": payload})


async def _send_error(
    send,
    e: Exception,
    *,
    rest_format: bool = False,
    extra_headers: SequenceHeader = (),
    max_bytes: int = 0,
) -> None:
    """Connect/REST error envelope: {"code": "invalid_argument", "message": "...", ...}"""
    err = as_invariant_error(e)
    payload = err.to_payload() if rest_format else err.to_connect_payload()
    data = json.dumps(payload).encode()
    if max_bytes > 0 and len(data) > max_bytes:
        err = InvariantError(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            "encoded error response exceeds configured byte limit",
        )
        data = json.dumps(err.to_payload() if rest_format else err.to_connect_payload()).encode()
        if len(data) > max_bytes:
            data = b""
    await send(
        {
            "type": "http.response.start",
            "status": http_status_for(err.code),
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(data)).encode()),
                *extra_headers,
            ],
        }
    )
    await send({"type": "http.response.body", "body": data})


async def _send_http_error(
    send,
    exc: Exception,
    request_info: HTTPRequestInfo,
    error_handler: HTTPErrorHandler | None,
    *,
    rest_format: bool = False,
    extra_headers: SequenceHeader = (),
    max_bytes: int = 0,
) -> None:
    if error_handler is not None:
        custom = error_handler(exc, request_info)
        if custom is not None:
            custom_headers = _encode_header_pairs(custom.headers)
            custom_keys = {k for k, _ in custom_headers}
            merged: SequenceHeader = (
                *((k, v) for k, v in extra_headers if k not in custom_keys),
                *custom_headers,
            )
            try:
                await _send_json(send, custom.status_code, custom.payload, extra_headers=merged, max_bytes=max_bytes)
            except InvariantError as limit_err:
                await _send_error(
                    send,
                    limit_err,
                    rest_format=rest_format,
                    extra_headers=merged,
                    max_bytes=max_bytes,
                )
            return
    await _send_error(send, exc, rest_format=rest_format, extra_headers=extra_headers, max_bytes=max_bytes)


async def _send_unsupported_media_type(
    send,
    message: str,
    *,
    max_bytes: int,
    extra_headers: SequenceHeader = (),
) -> None:
    err = InvariantError(grpc.StatusCode.INVALID_ARGUMENT, message)
    data = json.dumps(err.to_connect_payload()).encode()
    if max_bytes > 0 and len(data) > max_bytes:
        data = b""
    await send(
        {
            "type": "http.response.start",
            "status": 415,
            "headers": [
                (b"content-type", b"application/json"),
                (b"content-length", str(len(data)).encode()),
                *extra_headers,
            ],
        }
    )
    await send({"type": "http.response.body", "body": data})


async def _send_descriptor(send, server: Server) -> None:
    if server._fds is None:
        await _send_status(send, 404)
        return
    await _send_bytes(send, 200, PROTO_CONTENT_TYPE, server._fds.SerializeToString())


def _match_content_type(value: str, want: str) -> bool:
    if not value:
        return False
    return value.split(";", 1)[0].strip().lower() == want


def _pack_envelope(flags: int, payload: bytes) -> bytes:
    """Encode one Connect envelope frame: [flags:1B][len:uint32 BE][data]."""
    size = len(payload)
    return bytes([flags & 0xFF, (size >> 24) & 0xFF, (size >> 16) & 0xFF, (size >> 8) & 0xFF, size & 0xFF]) + payload


def _unpack_envelope(data: bytes, max_size: int = CONNECT_STREAM_MAX_REQUEST) -> tuple[int, bytes]:
    """Decode one envelope from data. Raises if too short or oversized."""
    if len(data) < 5:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "stream request body shorter than envelope header",
        )
    flags = data[0]
    if reserved := flags & ~0x03:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            f"request envelope has unsupported reserved flags 0x{reserved:02x}",
        )
    if flags & 0x01:
        raise InvariantError(
            grpc.StatusCode.UNIMPLEMENTED,
            "compressed request envelopes are not supported",
        )
    if flags & CONNECT_END_STREAM_FLAG:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "request envelope must not use the end-stream flag",
        )
    size = (data[1] << 24) | (data[2] << 16) | (data[3] << 8) | data[4]
    if size > max_size:
        raise InvariantError(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            f"request envelope size {size} exceeds {max_size} byte limit",
        )
    if len(data) < 5 + size:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "stream request body truncated",
        )
    if len(data) != 5 + size:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            "stream request body must contain exactly one envelope",
        )
    return flags, data[5 : 5 + size]


def _connect_control_payload(payload: dict[str, Any]) -> bytes:
    encoded = json.dumps(payload).encode()
    if len(encoded) <= CONNECT_CONTROL_MAX:
        return encoded
    fallback = InvariantError(
        grpc.StatusCode.RESOURCE_EXHAUSTED,
        "Connect control envelope exceeds configured byte limit",
    )
    return json.dumps({"error": fallback.to_connect_payload()}).encode()


async def _send_connect_stream_error(send, content_type: str, error: Exception) -> None:
    payload = _connect_control_payload({"error": as_invariant_error(error).to_connect_payload()})
    await send(
        {
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", content_type.encode())],
        }
    )
    await send(
        {
            "type": "http.response.body",
            "body": _pack_envelope(CONNECT_END_STREAM_FLAG, payload),
            "more_body": False,
        }
    )


async def _serve_stream(
    send,
    receive,
    server: Server,
    route: _HTTPRoute,
    headers: HTTPHeaders,
    scope: dict[str, Any],
    *,
    path: str = "",
    raw_path: bytes = b"",
    query_string: bytes = b"",
    context_factory: HTTPContextFactory | None = None,
) -> None:
    """Serve a server-streaming RPC over Connect's streaming wire format.

    Request body: a single envelope wrapping the request (JSON or binary proto).
    Response body: zero or more message envelopes, then one end-stream envelope
    (flags=0x02) carrying either ``{}`` (success) or ``{"error": {...}}`` (failure).
    The end-stream payload is always JSON regardless of the message content type.
    """
    tool = route.tool
    ct = headers.get("content-type", "")
    binary = _match_content_type(ct, CONNECT_STREAM_PROTO)
    if not binary and not _match_content_type(ct, CONNECT_STREAM_JSON):
        await _send_unsupported_media_type(
            send,
            f"streaming tools require Content-Type: {CONNECT_STREAM_JSON} or {CONNECT_STREAM_PROTO}",
            max_bytes=CONNECT_CONTROL_MAX,
        )
        return

    resp_ct = CONNECT_STREAM_PROTO if binary else CONNECT_STREAM_JSON
    try:
        timeout, deadline = _http_deadline(headers)
    except Exception as error:
        await _send_error(send, error, max_bytes=CONNECT_CONTROL_MAX)
        return
    try:
        context = _http_projection_context(server, scope, headers, deadline)
        request_info = HTTPRequestInfo(
            method="POST",
            path=path or _mounted_path(scope),
            raw_path=raw_path,
            query_string=query_string,
            headers=headers,
            scope=scope,
            route_kind="connect",
            service_full_name=tool.service_full_name,
            method_name=tool.method_name,
            tool_name=tool.name,
        )
        app_context = await _resolve_app_context(context_factory, request_info, context)
        if isinstance(app_context, ProjectionContext):
            context = app_context
    except Exception as error:
        await _send_connect_stream_error(send, resp_ct, error)
        return

    started = False

    async def start_response() -> None:
        nonlocal started
        if started:
            return
        started = True
        context.mark_initial_sent()
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [
                    (b"content-type", resp_ct.encode()),
                    *_encode_response_metadata(context.initial_metadata()),
                ],
            }
        )

    context.set_initial_sender(start_response)
    try:
        stream_error: InvariantError | None = None
        try:

            async def execute():
                body = await _read_body(receive, max_bytes=route.max_stream_request + 5)
                request = tool.new_request()
                try:
                    _, payload = _unpack_envelope(body, max_size=route.max_stream_request)
                    if binary:
                        if payload:
                            request.ParseFromString(payload)
                    elif payload.strip():
                        json_format.Parse(payload, request)
                except InvariantError:
                    raise
                except Exception as error:
                    raise invalid_argument_from_json_error(error) from None

                _raise_if_deadline_expired(context, timeout)
                await _run_until_disconnect(
                    _drain_stream(
                        server,
                        tool,
                        request,
                        binary,
                        send,
                        context,
                        app_context,
                        start_response,
                        route.max_stream_response,
                        timeout,
                    ),
                    receive,
                    context,
                )

            await _run_with_deadline(execute(), context, timeout)
        except _HTTPDisconnectedError:
            return
        except Exception as error:
            stream_error = as_invariant_error(error)

        await start_response()
        end: dict[str, Any] = {}
        if stream_error is not None:
            end["error"] = stream_error.to_connect_payload()
        if trailer := _connect_end_metadata(context.trailing_metadata()):
            end["metadata"] = trailer
        control_payload = _connect_control_payload(end)
        await send(
            {
                "type": "http.response.body",
                "body": _pack_envelope(CONNECT_END_STREAM_FLAG, control_payload),
                "more_body": False,
            }
        )
    finally:
        context.finish(cancelled=context.cancelled())


async def _drain_stream(
    server: Server,
    tool,
    request,
    binary: bool,
    send,
    context: ProjectionContext,
    app_context: Any,
    start_response,
    max_response_bytes: int,
    timeout: float | None,
) -> None:
    """Iterate the stream handler and pack each message into an envelope."""
    async for msg in server._invoke_stream(tool, request, app_context):
        _raise_if_deadline_expired(context, timeout)
        payload = msg.SerializeToString() if binary else json_format.MessageToJson(msg, indent=None).encode()
        if max_response_bytes > 0 and len(payload) > max_response_bytes:
            raise InvariantError(
                grpc.StatusCode.RESOURCE_EXHAUSTED,
                f"encoded stream response message exceeds {max_response_bytes} byte limit",
            )
        await start_response()
        await send(
            {
                "type": "http.response.body",
                "body": _pack_envelope(0, payload),
                "more_body": True,
            }
        )


async def _serve_mcp_http(
    send,
    receive,
    server: Server,
    headers: HTTPHeaders,
    scope: dict[str, Any],
    *,
    path: str = "/mcp",
    raw_path: bytes = b"",
    query_string: bytes = b"",
    context_factory: HTTPContextFactory | None = None,
    error_handler: HTTPErrorHandler | None = None,
) -> None:
    """Serve one MCP JSON-RPC request over POST /mcp.

    Reads one JSON-RPC envelope, dispatches through the shared mcp_dispatch,
    and returns JSON or a request-scoped stream. Accepted notifications and
    client responses get a 202 with an empty body.
    """
    # Local import avoids a module-load cycle with the shared dispatcher.
    from invariant.projections.mcp import (
        _error_result,
        _invalid_request_response,
        _is_client_response,
        _parse_json,
        mcp_dispatch,
    )
    from invariant.projections.mcp_http_modern import (
        is_modern_request,
        modern_immediate_reply,
        modern_result_fields,
        modern_result_overhead,
    )

    mcp_cfg = server._mcp_config
    mcp_extra_headers = _encode_header_pairs(mcp_cfg.response_headers)
    method = str(scope["method"]).upper()
    request_info = HTTPRequestInfo(
        method=method,
        path=path,
        raw_path=raw_path,
        query_string=query_string,
        headers=headers,
        scope=scope,
        route_kind="mcp",
    )

    if "origin" in headers:
        await _send_json(
            send,
            403,
            {
                "code": "permission_denied",
                "message": "Origin header is not allowed on /mcp.",
            },
            extra_headers=mcp_extra_headers,
        )
        return

    pre_context: ProjectionContext | None = None
    app_context: Any = None
    if context_factory is not None:
        try:
            timeout_pre, deadline_pre = _http_deadline(headers)
        except Exception as error:
            await _send_http_error(
                send,
                error,
                request_info,
                error_handler,
                extra_headers=mcp_extra_headers,
                max_bytes=server._http_max_unary_response,
            )
            return
        pre_context = _http_projection_context(server, scope, headers, deadline_pre)
        try:
            app_context = await _resolve_app_context(context_factory, request_info, pre_context)
            if isinstance(app_context, ProjectionContext):
                pre_context = app_context
        except Exception as error:
            await _send_http_error(
                send,
                error,
                request_info,
                error_handler,
                extra_headers=(*mcp_extra_headers, *_context_response_headers(pre_context)),
                max_bytes=server._http_max_unary_response,
            )
            pre_context.finish(cancelled=pre_context.cancelled())
            return
        del timeout_pre

    if method != "POST":
        if pre_context is not None:
            pre_context.finish(cancelled=pre_context.cancelled())
        await _send_status(send, 405, extra_headers=(*mcp_extra_headers, (b"allow", b"POST")))
        return

    accept_header = ",".join(headers.values_for("accept"))
    accept_ok = (
        _accepts_mcp_response_types(accept_header)
        if mcp_cfg.require_event_stream_accept
        else _accepts_mcp_json(accept_header)
    )
    if not accept_ok:
        if pre_context is not None:
            pre_context.finish(cancelled=pre_context.cancelled())
        accept_msg = (
            "Accept header must include both application/json and text/event-stream."
            if mcp_cfg.require_event_stream_accept
            else "Accept header must permit application/json."
        )
        await _send_json(
            send,
            406,
            {"code": "failed_precondition", "message": accept_msg},
            extra_headers=mcp_extra_headers,
        )
        return
    content_types = headers.values_for("content-type")
    if len(content_types) != 1 or not _match_content_type(content_types[0], "application/json"):
        if pre_context is not None:
            pre_context.finish(cancelled=pre_context.cancelled())
        await _send_json(
            send,
            415,
            {
                "code": "invalid_argument",
                "message": "Content-Type header must be application/json.",
            },
            extra_headers=mcp_extra_headers,
        )
        return
    content_encoding = headers.get("content-encoding", "").strip().lower()
    if content_encoding not in ("", "identity"):
        if pre_context is not None:
            pre_context.finish(cancelled=pre_context.cancelled())
        await _send_http_error(
            send,
            InvariantError(
                grpc.StatusCode.UNIMPLEMENTED,
                f"Content-Encoding {content_encoding!r} is not supported",
            ),
            request_info,
            error_handler,
            extra_headers=mcp_extra_headers,
            max_bytes=server._http_max_unary_response,
        )
        return

    context: ProjectionContext | None = pre_context
    stream: _MCPHTTPStream | None = None
    result_fields: dict = {}
    try:
        timeout, deadline = _http_deadline(headers)
        if context is None:
            context = _http_projection_context(server, scope, headers, deadline)
            app_context = context

        async def execute():
            nonlocal stream, result_fields
            body = await _read_body(receive, max_bytes=server._http_max_unary_request)
            _raise_if_deadline_expired(context, timeout)
            try:
                msg = _parse_json(body)
            except ValueError:
                return (
                    "json",
                    {
                        "jsonrpc": "2.0",
                        "id": None,
                        "error": {"code": -32700, "message": "Parse error"},
                    },
                )

            if invalid := _invalid_request_response(msg):
                return "json", invalid
            if not isinstance(msg, dict):
                return "status", 202

            response_limit = server._http_max_unary_response
            if is_modern_request(msg, headers):
                result_fields = modern_result_fields(server, msg.get("method", ""))
                if immediate := modern_immediate_reply(msg, headers):
                    return "modern_reply", immediate
                response_limit = max(1, response_limit - modern_result_overhead(result_fields))
            else:
                versions = headers.values_for("mcp-protocol-version")
                supported = mcp_cfg.supported_protocol_versions
                allow_missing = not mcp_cfg.require_protocol_version_header or msg.get("method") == "initialize"
                missing_disallowed = not versions and not allow_missing
                invalid_provided = bool(versions) and (len(versions) != 1 or versions[0] not in supported)
                if missing_disallowed or invalid_provided:
                    expected_str = ", ".join(supported)
                    return (
                        "json_status",
                        (
                            400,
                            {
                                "jsonrpc": "2.0",
                                "id": msg.get("id"),
                                "error": {
                                    "code": -32020,
                                    "message": f"MCP-Protocol-Version header must be {expected_str}.",
                                },
                            },
                        ),
                    )

                if _is_client_response(msg) or "id" not in msg:
                    return "status", 202

            _raise_if_deadline_expired(context, timeout)
            stream = _MCPHTTPStream.for_call(msg, send, context, server._http_max_unary_response)
            response = await _run_until_disconnect(
                mcp_dispatch(
                    server,
                    msg,
                    context=app_context,
                    max_response_bytes=response_limit,
                    progress=stream.progress if stream is not None else None,
                ),
                receive,
                context,
            )
            return "response", response

        outcome, value = await _run_with_deadline(execute(), context, timeout)
    except _HTTPDisconnectedError:
        return
    except Exception as error:
        if stream is not None and stream.started:
            response = _error_result(stream.request_id, as_invariant_error(error))
            response["result"].update(result_fields)
            await stream.finish(response)
            return
        await _send_http_error(
            send,
            error,
            request_info,
            error_handler,
            extra_headers=(
                *mcp_extra_headers,
                *(_context_response_headers(context) if context is not None else ()),
            ),
            max_bytes=server._http_max_unary_response,
        )
        return
    finally:
        if context is not None:
            context.finish(cancelled=context.cancelled())

    if outcome == "status":
        await _send_status(send, value, extra_headers=mcp_extra_headers)
        return
    status = 200
    if outcome in ("modern_reply", "json_status"):
        status, value = value
    if result_fields and value and "result" in value:
        value["result"].update(result_fields)
    if stream is not None and stream.started:
        await stream.finish(value)
        return
    response_headers = (
        *mcp_extra_headers,
        *(_context_response_headers(context) if context is not None else ()),
    )
    if outcome == "response" and value is None:
        await _send_status(send, 202, extra_headers=response_headers)
        return
    try:
        await _send_json(
            send,
            status,
            value,
            extra_headers=response_headers if outcome == "response" else mcp_extra_headers,
            max_bytes=server._http_max_unary_response,
        )
    except InvariantError as error:
        await _send_http_error(
            send,
            error,
            request_info,
            error_handler,
            extra_headers=response_headers,
            max_bytes=server._http_max_unary_response,
        )


class _MCPHTTPStream:
    _MAX_PROGRESS_TOKEN_BYTES = 1024
    _PROGRESS_INTERVAL_SECONDS = 0.1

    def __init__(self, send, context: ProjectionContext, request_id, token, max_bytes: int, fallback: bytes):
        self._send = send
        self._context = context
        self.request_id = request_id
        self._token = token
        self._max_bytes = max_bytes
        self._fallback = fallback
        self._last_event: float | None = None
        self.started = False
        self._disconnected = False

    @classmethod
    def for_call(cls, msg: dict, send, context: ProjectionContext, max_bytes: int) -> _MCPHTTPStream | None:
        from invariant.projections.mcp import _err, _valid_jsonrpc_id

        params = msg.get("params")
        if msg.get("method") != "tools/call" or not isinstance(params, dict):
            return None
        meta = params.get("_meta")
        token = meta.get("progressToken") if isinstance(meta, dict) else None
        fallback = json.dumps(_err(msg["id"], -32603, "MCP response failed")).encode()
        if (
            not _valid_jsonrpc_id(token)
            or len(json.dumps(token).encode()) > cls._MAX_PROGRESS_TOKEN_BYTES
            or len(fallback) > max_bytes
        ):
            return None
        return cls(send, context, msg["id"], token, max_bytes, fallback)

    async def progress(self, count: int) -> None:
        if self._disconnected:
            raise _HTTPDisconnectedError
        now = time.monotonic()
        if self._last_event is not None and now - self._last_event < self._PROGRESS_INTERVAL_SECONDS:
            return
        payload = json.dumps(
            {
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": self._token, "progress": count},
            }
        ).encode()
        if len(payload) > self._max_bytes:
            return
        try:
            if not self.started:
                self.started = True
                self._context.mark_initial_sent()
                metadata = _encode_response_metadata(self._context.initial_metadata())
                await self._send(
                    {
                        "type": "http.response.start",
                        "status": 200,
                        "headers": [
                            (b"content-type", b"text/event-stream"),
                            (b"cache-control", b"no-store"),
                            (b"x-accel-buffering", b"no"),
                            *(
                                (name, value)
                                for name, value in metadata
                                if name not in {b"cache-control", b"x-accel-buffering"}
                            ),
                        ],
                    }
                )
            self._last_event = now
            await self._write(payload, more_body=True)
        except OSError:
            self._disconnected = True
            self._context.mark_cancelled()
            raise _HTTPDisconnectedError from None

    async def finish(self, response: dict | None) -> None:
        if self._disconnected:
            return
        try:
            payload = json.dumps(response).encode() if response is not None else self._fallback
        except ValueError, TypeError:
            payload = self._fallback
        try:
            await self._write(payload if len(payload) <= self._max_bytes else self._fallback, more_body=False)
        except OSError:
            self._disconnected = True

    async def _write(self, payload: bytes, *, more_body: bool) -> None:
        await self._send(
            {
                "type": "http.response.body",
                "body": b"event: message\ndata: " + payload + b"\n\n",
                "more_body": more_body,
            }
        )


def _accepts_mcp_response_types(value: str) -> bool:
    accepted: set[str] = set()
    for raw_part in value.split(","):
        parts = [part.strip() for part in raw_part.split(";")]
        media_type = parts[0].lower()
        if not media_type:
            continue
        parameters = {
            key.strip().lower(): val.strip() for part in parts[1:] if "=" in part for key, val in [part.split("=", 1)]
        }
        if "q" in parameters:
            try:
                if not 0 < float(parameters["q"]) <= 1:
                    continue
            except ValueError:
                continue
        accepted.add(media_type)
    return {"application/json", "text/event-stream"}.issubset(accepted)


def _accepts_mcp_json(value: str) -> bool:
    if not value.strip():
        return True
    for raw_part in value.split(","):
        parts = [part.strip() for part in raw_part.split(";")]
        media_type = parts[0].lower()
        if not media_type:
            continue
        parameters = {
            key.strip().lower(): val.strip() for part in parts[1:] if "=" in part for key, val in [part.split("=", 1)]
        }
        if "q" in parameters:
            try:
                if not 0 < float(parameters["q"]) <= 1:
                    continue
            except ValueError:
                continue
        if media_type in {"application/json", "application/*", "*/*"}:
            return True
    return False


async def _run_until_disconnect(awaitable, receive, context: ProjectionContext):
    """Run application work while monitoring the ASGI connection lifecycle."""
    work = asyncio.create_task(awaitable)
    disconnect = asyncio.create_task(_wait_for_disconnect(receive))
    try:
        done, _ = await asyncio.wait((work, disconnect), return_when=asyncio.FIRST_COMPLETED)
        if disconnect in done:
            context.mark_cancelled()
            work.cancel()
            await asyncio.gather(work, return_exceptions=True)
            raise _HTTPDisconnectedError
        return await work
    except asyncio.CancelledError:
        context.mark_cancelled()
        work.cancel()
        raise
    finally:
        disconnect.cancel()
        if not work.done():
            work.cancel()
        await asyncio.gather(work, disconnect, return_exceptions=True)


async def _wait_for_disconnect(receive) -> None:
    while True:
        message = await receive()
        if message["type"] == "http.disconnect":
            return
