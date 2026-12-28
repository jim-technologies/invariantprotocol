"""HTTP projection — async ASGI app serving registered tools over Connect.

Routes:
  - POST /{package.Service}/{Method}      — invoke a tool (Connect protocol)
  - POST /mcp                            — MCP Streamable HTTP request
  - GET  /                                — tool catalog (same shape as MCP tools/list)
  - GET  /__invariant/tools               — tool catalog
  - GET  /__invariant/descriptor.binpb    — raw FileDescriptorSet bytes
  - GET  /healthz                         — liveness probe
  - GET  /readyz                          — readiness probe

Content types:
  - application/json and application/proto for unary calls
  - application/connect+json and application/connect+proto for streaming calls

Headers honored:
  - Connect-Timeout-Ms: server cancels the call after the requested deadline.

Errors are emitted in Connect format:
  {"code": "invalid_argument", "message": "...", "details": [...]}
"""

from __future__ import annotations

import asyncio
import base64
import json
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

import grpc
from google.protobuf import json_format

from invariant.errors import (
    InvariantError,
    as_invariant_error,
    http_status_for,
    invalid_argument_from_json_error,
    not_found,
)
from invariant.http_types import DEFAULT_HTTP_MESSAGE_BYTES
from invariant.projection_context import Metadata, ProjectionContext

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


class _HTTPDisconnectedError(Exception):
    pass


@dataclass(frozen=True, slots=True)
class _HTTPRoute:
    tool: Any
    max_unary_request: int
    max_unary_response: int
    max_stream_request: int
    max_stream_response: int


def build_asgi_app(server: Server):
    """Build an ASGI application for the registered tools.

    Per-tool generated request factories were captured at service registration,
    so request dispatch does not depend on the process-global descriptor pool.
    """
    server._freeze()
    routes: dict[str, _HTTPRoute] = {}
    for tool in server._tools.values():
        routes[f"/{tool.service_full_name}/{tool.method_name}"] = _HTTPRoute(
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

    async def app(scope, receive, send):
        if scope["type"] != "http":
            if scope["type"] == "lifespan":
                while True:
                    msg = await receive()
                    if msg["type"] == "lifespan.startup":
                        await send({"type": "lifespan.startup.complete"})
                    elif msg["type"] == "lifespan.shutdown":
                        await send({"type": "lifespan.shutdown.complete"})
                        return
            return

        method = scope["method"]
        path = scope["path"]
        headers = _headers_dict(scope.get("headers", []))

        # Catalog endpoints.
        if method == "GET" and path in ("/", "/__invariant/tools"):
            await _send_tool_catalog(send, server)
            return
        if method == "GET" and path in ("/healthz", "/readyz"):
            await _send_json(send, 200, {"status": "ok"})
            return
        if method == "GET" and path == "/__invariant/descriptor.binpb":
            await _send_descriptor(send, server)
            return

        # MCP Streamable HTTP transport.
        if method == "POST" and path == "/mcp":
            await _serve_mcp_http(send, receive, server, headers, scope)
            return
        if path == "/mcp":
            if "origin" in headers:
                await _send_json(
                    send,
                    403,
                    {
                        "code": "permission_denied",
                        "message": "Origin header is not allowed on /mcp.",
                    },
                )
                return
            # The optional SSE receive stream is not offered.
            await _send_status(send, 405, extra_headers=((b"allow", b"POST"),))
            return

        route = routes.get(path)
        if route is None:
            await _send_error(send, not_found(f"Not found: {path}"))
            return
        if method != "POST":
            await _send_status(send, 405)
            return

        tool = route.tool

        # Server-streaming tools speak Connect's streaming protocol (envelope
        # frames). Distinct content type from unary, intentional split.
        if tool.server_streaming:
            await _serve_stream(send, receive, server, route, headers, scope)
            return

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
                    server._invoke(tool, request, projection_context),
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

            resp_dict = json_format.MessageToDict(response) if response is not None else {}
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
            await _send_error(
                send,
                e,
                extra_headers=_context_response_headers(projection_context) if projection_context is not None else (),
                max_bytes=route.max_unary_response,
            )
        finally:
            if projection_context is not None:
                projection_context.finish(cancelled=projection_context.cancelled())

    return app


class _HTTPHeaders(dict[str, str]):
    """Case-normalized HTTP headers that retain repeated wire values."""

    __slots__ = ("_all_values",)

    def __init__(self) -> None:
        super().__init__()
        self._all_values: dict[str, list[str]] = {}

    def add(self, key: str, value: str) -> None:
        self[key] = value
        self._all_values.setdefault(key, []).append(value)

    def values_for(self, key: str) -> Sequence[str]:
        return self._all_values.get(key, ())


def _headers_dict(raw_headers: list) -> _HTTPHeaders:
    out = _HTTPHeaders()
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
    payload: dict[str, Any],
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
    extra_headers: SequenceHeader = (),
    max_bytes: int = 0,
) -> None:
    """Connect-style error envelope: {"code": "invalid_argument", "message": "...", ...}"""
    err = as_invariant_error(e)
    data = json.dumps(err.to_connect_payload()).encode()
    if max_bytes > 0 and len(data) > max_bytes:
        err = InvariantError(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            "encoded error response exceeds configured byte limit",
        )
        data = json.dumps(err.to_connect_payload()).encode()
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


async def _send_unsupported_media_type(send, message: str, *, max_bytes: int) -> None:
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
            ],
        }
    )
    await send({"type": "http.response.body", "body": data})


async def _send_tool_catalog(send, server: Server) -> None:
    await _send_json(send, 200, {"tools": server.tool_catalog()})


async def _send_descriptor(send, server: Server) -> None:
    if server._fds is None:
        await _send_status(send, 404)
        return
    await _send_bytes(send, 200, PROTO_CONTENT_TYPE, server._fds.SerializeToString())


def _is_connect_stream_json(value: str) -> bool:
    return _match_content_type(value, CONNECT_STREAM_JSON)


def _is_connect_stream_proto(value: str) -> bool:
    return _match_content_type(value, CONNECT_STREAM_PROTO)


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
    headers: dict[str, str],
    scope: dict[str, Any],
) -> None:
    """Serve a server-streaming RPC over Connect's streaming wire format.

    Request body: a single envelope wrapping the request (JSON or binary proto).
    Response body: zero or more message envelopes, then one end-stream envelope
    (flags=0x02) carrying either ``{}`` (success) or ``{"error": {...}}`` (failure).
    The end-stream payload is always JSON regardless of the message content type.
    """
    tool = route.tool
    ct = headers.get("content-type", "")
    binary = _is_connect_stream_proto(ct)
    if not binary and not _is_connect_stream_json(ct):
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
    start_response,
    max_response_bytes: int,
    timeout: float | None,
) -> None:
    """Iterate the stream handler and pack each message into an envelope."""
    async for msg in server._invoke_stream(tool, request, context):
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
    headers: _HTTPHeaders,
    scope: dict[str, Any],
) -> None:
    """Serve one MCP JSON-RPC request over POST /mcp.

    Reads one JSON-RPC envelope, dispatches through the shared mcp_dispatch,
    and returns JSON or a request-scoped stream. Accepted notifications and
    client responses get a 202 with an empty body.
    """
    # Local import avoids a module-load cycle with the shared dispatcher.
    from invariant.projections.mcp import (
        _PROTOCOL_VERSION,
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

    if "origin" in headers:
        await _send_json(
            send,
            403,
            {
                "code": "permission_denied",
                "message": "Origin header is not allowed on /mcp.",
            },
        )
        return
    if not _accepts_mcp_response_types(",".join(headers.values_for("accept"))):
        await _send_json(
            send,
            406,
            {
                "code": "failed_precondition",
                "message": "Accept header must include both application/json and text/event-stream.",
            },
        )
        return
    content_types = headers.values_for("content-type")
    if len(content_types) != 1 or not _match_content_type(content_types[0], "application/json"):
        await _send_json(
            send,
            415,
            {
                "code": "invalid_argument",
                "message": "Content-Type header must be application/json.",
            },
        )
        return

    context: ProjectionContext | None = None
    stream: _MCPHTTPStream | None = None
    result_fields: dict = {}
    try:
        timeout, deadline = _http_deadline(headers)
        context = _http_projection_context(server, scope, headers, deadline)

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
                initial_without_version = msg.get("method") == "initialize" and not versions
                if not initial_without_version and (len(versions) != 1 or versions[0] != _PROTOCOL_VERSION):
                    return (
                        "json_status",
                        (
                            400,
                            {
                                "jsonrpc": "2.0",
                                "id": msg.get("id"),
                                "error": {
                                    "code": -32020,
                                    "message": f"MCP-Protocol-Version header must be {_PROTOCOL_VERSION}.",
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
                    context=context,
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
        await _send_error(
            send,
            error,
            extra_headers=_context_response_headers(context) if context is not None else (),
            max_bytes=server._http_max_unary_response,
        )
        return
    finally:
        if context is not None:
            context.finish(cancelled=context.cancelled())

    if outcome == "status":
        await _send_status(send, value)
        return
    status = 200
    if outcome in ("modern_reply", "json_status"):
        status, value = value
    if result_fields and value and "result" in value:
        value["result"].update(result_fields)
    if stream is not None and stream.started:
        await stream.finish(value)
        return
    response_headers = _context_response_headers(context) if context is not None else ()
    if outcome == "response" and value is None:
        await _send_status(send, 202, extra_headers=response_headers)
        return
    try:
        await _send_json(
            send,
            status,
            value,
            extra_headers=response_headers if outcome == "response" else (),
            max_bytes=server._http_max_unary_response,
        )
    except InvariantError as error:
        await _send_error(
            send,
            error,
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
