"""Invariant Protocol server — register generated gRPC services and project them.

Async-native end-to-end. All handlers and interceptors are async. Sync handlers
are rejected when the generated ``add_*_Servicer_to_server`` helper runs.
"""

from __future__ import annotations

import asyncio
import copy
import fnmatch
import inspect
import os
import sys
from collections.abc import AsyncIterator, Callable, Coroutine, Mapping, Sequence
from concurrent.futures import Executor
from dataclasses import dataclass
from types import MappingProxyType
from typing import TYPE_CHECKING, Any, Protocol, cast

import grpc
from google.protobuf import descriptor_pb2, descriptor_pool, message_factory
from google.protobuf.message import Message

from invariant.descriptor import ParsedDescriptor
from invariant.http_types import (
    DEFAULT_HTTP_MESSAGE_BYTES,
    ASGIApp,
    ASGIMiddleware,
    ASGIMount,
    ASGIRoute,
    ChannelOptions,
    HTTPAuth,
    HTTPContextFactory,
    HTTPErrorHandler,
    HTTPHeaderProvider,
    HTTPMetadataMapper,
    HTTPResponseObserver,
    LifespanFactory,
    default_http_metadata_mapper,
)
from invariant.projection_context import ProjectionContext
from invariant.projections.mcp_discovery import (
    LazyMcpConfig,
    LazyToolIndex,
    MCPConfig,
    McpDiscoveryMode,
    MCPTool,
    lazy_tool_catalog,
)
from invariant.schema import SchemaGenerator
from invariant.version import package_version

if TYPE_CHECKING:
    from invariant.projections.http_transcoding import HTTPTranscodingRule


class _RpcMethodHandler(Protocol):
    """Typed surface grpcio exposes on concrete RpcMethodHandler values."""

    request_streaming: bool
    response_streaming: bool
    request_deserializer: Callable[[bytes], Any] | None
    response_serializer: Callable[[Any], bytes] | None
    unary_unary: Callable | None
    unary_stream: Callable | None
    stream_unary: Callable | None
    stream_stream: Callable | None


@dataclass
class _HandlerCallDetails:
    """Concrete structural implementation of grpc.HandlerCallDetails."""

    method: str
    invocation_metadata: Any


@dataclass(frozen=True, slots=True)
class MethodConfig:
    """Per-method HTTP wire limits; zero values inherit server defaults."""

    max_unary_request_bytes: int = 0
    max_unary_response_bytes: int = 0
    max_stream_request_bytes: int = 0
    max_stream_response_bytes: int = 0


@dataclass(frozen=True, slots=True)
class Tool:
    """Immutable public metadata for one projected RPC method."""

    name: str
    description: str
    input_schema: dict
    input_type: str
    output_type: str
    service_full_name: str
    method_name: str
    server_streaming: bool = False


@dataclass(frozen=True, slots=True, kw_only=True)
class _Tool(Tool):
    """Internal execution state captured from generated gRPC registration."""

    handler: Callable
    request_class: type[Message]
    response_class: type[Message]
    rpc_handler: _RpcMethodHandler | None = None

    def new_request(self) -> Message:
        """Create the concrete request type captured during registration."""
        return self.request_class()

    def public_metadata(self) -> Tool:
        return Tool(
            name=self.name,
            description=self.description,
            input_schema=copy.deepcopy(self.input_schema),
            input_type=self.input_type,
            output_type=self.output_type,
            service_full_name=self.service_full_name,
            method_name=self.method_name,
            server_streaming=self.server_streaming,
        )


def _is_async_callable(fn: Any) -> bool:
    """Return True if calling fn(...) returns an awaitable."""
    if inspect.iscoroutinefunction(fn):
        return True
    if not callable(fn):
        return False
    return inspect.iscoroutinefunction(fn.__call__)


_SERVER_NAME = "invariant-protocol"
_SERVER_VERSION = package_version()


class Server:
    """Holds parsed descriptors and registered tools, projects into MCP/CLI/HTTP/gRPC."""

    name = _SERVER_NAME
    version = _SERVER_VERSION

    def __init__(
        self,
        parsed: ParsedDescriptor,
        *,
        fds: descriptor_pb2.FileDescriptorSet | None = None,
    ):
        self._parsed = copy.deepcopy(parsed)
        self._schema_gen = SchemaGenerator(self._parsed)
        self._tools: dict[str, _Tool] = {}
        self._native_tools: dict[tuple[str, str], _Tool] = {}
        self._fds = fds
        self._descriptor_pool = _build_descriptor_pool(fds) if fds is not None else None
        self._registered_services: dict[str, dict[str, _RpcMethodHandler]] = {}
        self._http_connections: list[Any] = []
        self._shared_interceptors: list[grpc.aio.ServerInterceptor] = []
        self._http_max_unary_request = DEFAULT_HTTP_MESSAGE_BYTES
        self._http_max_unary_response = DEFAULT_HTTP_MESSAGE_BYTES
        self._connect_stream_max_request = DEFAULT_HTTP_MESSAGE_BYTES
        self._connect_stream_max_response = DEFAULT_HTTP_MESSAGE_BYTES
        self._method_configs: dict[str, MethodConfig] = {}
        self._http_metadata_mapper: HTTPMetadataMapper = default_http_metadata_mapper
        self._mcp_config: MCPConfig = MCPConfig()
        self._mcp_extra_tools_by_name: dict[str, MCPTool] = {}
        self._lazy_mcp_index: LazyToolIndex | None = None
        self._includes: list[str] = []
        self._excludes: list[str] = []
        self._registration_started = False
        self._frozen = False
        # Background server handles (test helpers / non-blocking serve).
        self._http_uvicorn: Any = None
        self._http_uvicorn_task: asyncio.Task | None = None
        self._grpc_aio_server: grpc.aio.Server | None = None
        self._grpc_server_built = False

    @property
    def parsed(self) -> ParsedDescriptor:
        """Return a detached snapshot of the parsed discovery metadata."""
        return copy.deepcopy(self._parsed)

    @property
    def schema_gen(self) -> SchemaGenerator:
        """Return a schema generator backed by detached discovery metadata."""
        return SchemaGenerator(self.parsed)

    @property
    def tools(self) -> Mapping[str, Tool]:
        """Return an immutable snapshot of projected tool metadata."""
        snapshot = {name: tool.public_metadata() for name, tool in self._tools.items()}
        return MappingProxyType(snapshot)

    def _freeze(self) -> None:
        self._frozen = True

    def _require_configuration_open(self, subject: str) -> None:
        if self._frozen:
            raise RuntimeError(f"invariant: {subject} cannot be changed after serving or invocation begins")

    def _require_registration_open(self, subject: str) -> None:
        if self._frozen:
            raise RuntimeError(f"invariant: service registration is frozen; cannot register {subject}")

    def _require_projection_filters_open(self, subject: str) -> None:
        self._require_configuration_open(subject)
        if self._registration_started:
            raise RuntimeError(f"invariant: {subject} must be configured before service registration")

    # -- Public API: filtering --

    def include(self, *patterns: str) -> None:
        """Add glob patterns for methods to include. Only methods matching at
        least one include pattern are registered. Patterns match the fully
        qualified path: "service.full.Name.MethodName". "*" matches any chars.
        """
        self._require_projection_filters_open("include filters")
        self._includes.extend(patterns)

    def exclude(self, *patterns: str) -> None:
        """Add glob patterns for methods to exclude. Applied after include."""
        self._require_projection_filters_open("exclude filters")
        self._excludes.extend(patterns)

    def _should_include(self, service_full_name: str, method_name: str) -> bool:
        full_path = f"{service_full_name}.{method_name}"

        includes = list(self._includes)
        env_include = os.environ.get("INVARIANT_INCLUDE", "")
        if env_include:
            includes.extend(p.strip() for p in env_include.split(",") if p.strip())

        excludes = list(self._excludes)
        env_exclude = os.environ.get("INVARIANT_EXCLUDE", "")
        if env_exclude:
            excludes.extend(p.strip() for p in env_exclude.split(",") if p.strip())

        if includes and not any(_glob_match(p, full_path) for p in includes):
            return False

        return not any(_glob_match(p, full_path) for p in excludes)

    # -- Public API: middleware --

    def use(self, interceptor: grpc.aio.ServerInterceptor) -> None:
        """Register a standard grpc.aio interceptor across every projection.

        First registered is outermost. Constructor interceptors passed to
        :meth:`grpc_server` remain native-only; shared interceptors registered
        here execute inside the typed registered handler exactly once.
        """
        self._require_configuration_open("shared interceptors")
        if not isinstance(interceptor, grpc.aio.ServerInterceptor):
            raise ValueError(f"Interceptor must be grpc.aio.ServerInterceptor, found {interceptor!r}")
        self._shared_interceptors.append(interceptor)

    def set_max_unary_request_bytes(self, n: int) -> None:
        """Override the HTTP unary body-size cap. Pass 0 to reset to the
        16 MiB default. Mirrors Go's ``Server.SetMaxUnaryRequestBytes``.
        """
        self._require_configuration_open("HTTP unary request limit")
        if n < 0:
            raise ValueError("HTTP unary request limit must be non-negative")
        if n == 0:
            n = DEFAULT_HTTP_MESSAGE_BYTES
        self._http_max_unary_request = n

    def set_max_unary_response_bytes(self, n: int) -> None:
        """Override the encoded HTTP unary response cap."""
        self._require_configuration_open("HTTP unary response limit")
        if n < 0:
            raise ValueError("HTTP unary response limit must be non-negative")
        if n == 0:
            n = DEFAULT_HTTP_MESSAGE_BYTES
        self._http_max_unary_response = n

    def set_max_stream_request_bytes(self, n: int) -> None:
        """Override the Connect streaming request envelope cap. Pass 0 to
        reset to the 16 MiB default. Mirrors Go's
        ``Server.SetMaxStreamRequestBytes``.
        """
        self._require_configuration_open("HTTP stream request limit")
        if n < 0:
            raise ValueError("HTTP stream request limit must be non-negative")
        if n == 0:
            n = DEFAULT_HTTP_MESSAGE_BYTES
        self._connect_stream_max_request = n

    def set_max_stream_response_bytes(self, n: int) -> None:
        """Override the per-message encoded Connect response cap."""
        self._require_configuration_open("HTTP stream response limit")
        if n < 0:
            raise ValueError("HTTP stream response limit must be non-negative")
        if n == 0:
            n = DEFAULT_HTTP_MESSAGE_BYTES
        self._connect_stream_max_response = n

    def configure_method(self, method_path: str, config: MethodConfig) -> None:
        """Override HTTP wire limits for one canonical full gRPC method."""
        self._require_configuration_open("method configuration")
        if any(
            value < 0
            for value in (
                config.max_unary_request_bytes,
                config.max_unary_response_bytes,
                config.max_stream_request_bytes,
                config.max_stream_response_bytes,
            )
        ):
            raise ValueError("Method byte limits must be non-negative")
        self._method_configs[method_path] = MethodConfig(
            max_unary_request_bytes=config.max_unary_request_bytes,
            max_unary_response_bytes=config.max_unary_response_bytes,
            max_stream_request_bytes=config.max_stream_request_bytes,
            max_stream_response_bytes=config.max_stream_response_bytes,
        )

    def use_http_metadata_mapper(self, mapper: HTTPMetadataMapper | None) -> None:
        """Replace the reviewed inbound HTTP-to-gRPC metadata mapper."""
        self._require_configuration_open("HTTP metadata mapper")
        if mapper is None:
            mapper = default_http_metadata_mapper
        self._http_metadata_mapper = mapper

    def set_mcp_discovery_mode(
        self,
        mode: McpDiscoveryMode,
        config: LazyMcpConfig | None = None,
    ) -> None:
        """Configure how registered tools are surfaced through MCP ``tools/list``.

        Defaults to ``McpDiscoveryMode.FULL``. Selecting ``McpDiscoveryMode.LAZY``
        replaces the full tool list with three compact discovery meta-tools
        (``<prefix>_search``, ``<prefix>_describe``, ``<prefix>_invoke``) plus
        any configured ``pinned_tools`` and extra ``MCPTool`` registrations.
        """
        self._require_configuration_open("MCP discovery mode")
        current = self._mcp_config
        updated = MCPConfig(
            discovery_mode=mode,
            lazy=config if mode is McpDiscoveryMode.LAZY else (config if config is not None else None),
            server_name=current.server_name,
            server_version=current.server_version,
            instructions=current.instructions,
            supported_protocol_versions=current.supported_protocol_versions,
            extra_tools=current.extra_tools,
            tool_filter=current.tool_filter,
            tool_metadata=current.tool_metadata,
            before_invoke=current.before_invoke,
            result_formatter=current.result_formatter,
            error_formatter=current.error_formatter,
            require_event_stream_accept=current.require_event_stream_accept,
            require_protocol_version_header=current.require_protocol_version_header,
            response_headers=current.response_headers,
        ).validate_and_normalize()
        self._mcp_config = updated
        self._mcp_extra_tools_by_name = {tool.name: tool for tool in updated.extra_tools}
        self._lazy_mcp_index = None

    def configure_mcp(self, config: MCPConfig) -> None:
        """Configure MCP discovery mode, identity, extra tools, filters, and hooks."""
        self._require_configuration_open("MCP configuration")
        normalized = config.validate_and_normalize()
        self._mcp_config = normalized
        self._mcp_extra_tools_by_name = {tool.name: tool for tool in normalized.extra_tools}
        self._lazy_mcp_index = None

    def add_mcp_tool(self, tool: MCPTool) -> None:
        """Register an extra custom MCP tool alongside projected protobuf RPC tools."""
        self._require_configuration_open("extra MCP tools")
        current = self._mcp_config
        updated = MCPConfig(
            discovery_mode=current.discovery_mode,
            lazy=current.lazy,
            server_name=current.server_name,
            server_version=current.server_version,
            instructions=current.instructions,
            supported_protocol_versions=current.supported_protocol_versions,
            extra_tools=(*current.extra_tools, tool),
            tool_filter=current.tool_filter,
            tool_metadata=current.tool_metadata,
            before_invoke=current.before_invoke,
            result_formatter=current.result_formatter,
            error_formatter=current.error_formatter,
            require_event_stream_accept=current.require_event_stream_accept,
            require_protocol_version_header=current.require_protocol_version_header,
            response_headers=current.response_headers,
        ).validate_and_normalize()
        self._mcp_config = updated
        self._mcp_extra_tools_by_name = {entry.name: entry for entry in updated.extra_tools}

    @property
    def mcp_discovery_mode(self) -> McpDiscoveryMode:
        """Return the active MCP discovery mode."""
        return self._mcp_config.discovery_mode

    @property
    def lazy_mcp_config(self) -> LazyMcpConfig | None:
        """Return the active ``LazyMcpConfig`` when in ``McpDiscoveryMode.LAZY``, else None."""
        return self._mcp_config.lazy

    @property
    def mcp_config(self) -> MCPConfig:
        """Return the active immutable ``MCPConfig``."""
        return self._mcp_config

    def _mcp_server_name(self) -> str:
        return self._mcp_config.server_name or self.name

    def _mcp_server_version(self) -> str:
        return self._mcp_config.server_version or self.version

    def _mcp_extra_tool(self, name: str) -> MCPTool | None:
        return self._mcp_extra_tools_by_name.get(name)

    def _lazy_index(self) -> LazyToolIndex:
        if self._lazy_mcp_index is None or not self._frozen:
            index = LazyToolIndex.build(
                list(self._tools.values()),
                self._parsed,
                self._schema_gen,
                fds=self._fds,
                tool_metadata=self._mcp_config.tool_metadata,
            )
            if self._frozen:
                self._lazy_mcp_index = index
            return index
        return self._lazy_mcp_index

    def _method_limit(self, tool: _Tool, field: str, default: int) -> int:
        config = self._method_configs.get(f"/{tool.service_full_name}/{tool.method_name}")
        if config is not None:
            value = getattr(config, field)
            if value > 0:
                return value
        return default

    # -- Public API: invocation core --

    async def invoke(self, tool_name: str, request: Any, context: Any = None) -> Any:
        """Dispatch a unary request to a registered tool by name. Async.

        Returns the proto response. Useful for in-process callers (workflow
        runtimes, tests) that don't need to spin up a projection.

        Raises ``InvariantError(NOT_FOUND)`` if the tool is not registered or
        ``InvariantError(FAILED_PRECONDITION)`` if the tool is server-streaming
        (use ``invoke_stream`` for those). Both errors project to the right
        status code through every projection.
        """
        from invariant.errors import InvariantError

        self._freeze()
        tool = self._tools.get(tool_name)
        if tool is None:
            available = sorted(self._tools)
            raise InvariantError(grpc.StatusCode.NOT_FOUND, f"Unknown tool '{tool_name}'. Available: {available}")
        if tool.server_streaming:
            raise InvariantError(
                grpc.StatusCode.FAILED_PRECONDITION,
                f"Tool '{tool_name}' is server-streaming — use invoke_stream",
            )
        return await self._invoke(tool, _coerce_in_process_request(tool, request), context)

    async def invoke_stream(self, tool_name: str, request: Any, context: Any = None) -> AsyncIterator[Any]:
        """Dispatch a server-streaming tool by name. Yields each response message.

        Mirrors ``invoke`` for the streaming case. Same in-process entry point
        used by workflow runtimes and tests — no projection required.
        """
        from invariant.errors import InvariantError

        self._freeze()
        tool = self._tools.get(tool_name)
        if tool is None:
            available = sorted(self._tools)
            raise InvariantError(grpc.StatusCode.NOT_FOUND, f"Unknown tool '{tool_name}'. Available: {available}")
        if not tool.server_streaming:
            raise InvariantError(
                grpc.StatusCode.FAILED_PRECONDITION,
                f"Tool '{tool_name}' is unary — use invoke",
            )
        request = _coerce_in_process_request(tool, request)
        async for msg in self._invoke_stream(tool, request, context):
            yield msg

    async def _invoke(self, tool: _Tool, request: Any, context: Any) -> Any:
        """Core proto-in/proto-out dispatch. Runs the interceptor chain then
        awaits tool.handler.

        Each projection converts at its boundary:
          - MCP, HTTP: JSON → proto → _invoke → proto → JSON
          - CLI:       input → proto → _invoke → proto (JSON at terminal edge)
          - gRPC:      bytes → proto → _invoke → proto → bytes
        """
        owns_context = context is None
        if owns_context:
            context = ProjectionContext(peer="invariant:invoke")
        full_method = f"/{tool.service_full_name}/{tool.method_name}"
        try:
            try:
                terminal = tool.handler
                if self._shared_interceptors:
                    rpc_handler = await self._intercepted_rpc_handler(full_method, context)
                    if rpc_handler is None:
                        from invariant.errors import InvariantError

                        raise InvariantError(grpc.StatusCode.UNIMPLEMENTED, f"no handler for {full_method}")
                    if (
                        rpc_handler.request_streaming
                        or rpc_handler.response_streaming
                        or rpc_handler.unary_unary is None
                    ):
                        raise TypeError(f"shared interceptor returned no compatible unary handler for {full_method}")
                    terminal = rpc_handler.unary_unary
                response = terminal(request, context)
                if not inspect.isawaitable(response):
                    raise TypeError(f"shared unary handler for {full_method} must be async")
                response = await response
                response = _coerce_response(tool, response)
            except Exception as error:
                normalized = _normalize_handler_error(error, full_method)
                if normalized is error:
                    raise
                raise normalized from error
            if isinstance(context, ProjectionContext):
                context.raise_for_status()
            return response
        finally:
            if owns_context:
                context.finish(cancelled=isinstance(context, ProjectionContext) and context.cancelled())

    async def _invoke_stream(
        self,
        tool: _Tool,
        request: Any,
        context: Any,
    ) -> AsyncIterator[Any]:
        """Server-streaming dispatch — yields each response message in order.

        Resolves the registered handler through the shared standard gRPC
        interceptor chain and yields each emitted proto message. Errors raised
        inside the handler or any interceptor propagate to the caller; it is
        the caller's job to translate them to its wire format.
        """
        owns_context = context is None
        if owns_context:
            context = ProjectionContext(peer="invariant:invoke")
        full_method = f"/{tool.service_full_name}/{tool.method_name}"
        try:
            try:
                terminal = tool.handler
                if self._shared_interceptors:
                    rpc_handler = await self._intercepted_rpc_handler(full_method, context)
                    if rpc_handler is None:
                        from invariant.errors import InvariantError

                        raise InvariantError(grpc.StatusCode.UNIMPLEMENTED, f"no handler for {full_method}")
                    if (
                        rpc_handler.request_streaming
                        or not rpc_handler.response_streaming
                        or rpc_handler.unary_stream is None
                    ):
                        raise TypeError(f"shared interceptor returned no compatible stream handler for {full_method}")
                    terminal = rpc_handler.unary_stream
                responses = terminal(request, context)
                if inspect.isawaitable(responses):
                    responses = await responses
                if not hasattr(responses, "__aiter__"):
                    raise TypeError(f"shared stream handler for {full_method} must return an async iterator")
                async for msg in responses:
                    yield _coerce_response(tool, msg)
            except Exception as error:
                normalized = _normalize_handler_error(error, full_method)
                if normalized is error:
                    raise
                raise normalized from error
            if isinstance(context, ProjectionContext):
                context.raise_for_status()
        finally:
            if owns_context:
                context.finish(cancelled=isinstance(context, ProjectionContext) and context.cancelled())

    async def _intercepted_rpc_handler(self, full_method: str, context: Any) -> _RpcMethodHandler | None:
        invocation_metadata: grpc.aio.Metadata | Sequence[tuple[str, str | bytes]] = ()
        if isinstance(context, ProjectionContext):
            # HandlerCallDetails accepts the already-normalized metadata
            # sequence. Keep the public ServicerContext Metadata allocation
            # lazy unless application code actually requests it.
            invocation_metadata = context._invocation_metadata
        elif context is not None:
            metadata_fn = getattr(context, "invocation_metadata", None)
            if callable(metadata_fn):
                metadata = metadata_fn()
                if metadata:
                    invocation_metadata = metadata
        details = _HandlerCallDetails(full_method, invocation_metadata)

        async def dispatch(index: int, call_details: grpc.HandlerCallDetails) -> grpc.RpcMethodHandler | None:
            if index == len(self._shared_interceptors):
                # grpcio's annotation omits None even though its documented
                # interceptor contract permits a failed handler lookup.
                return cast(grpc.RpcMethodHandler, self._registered_rpc_handler(call_details.method))
            interceptor = self._shared_interceptors[index]

            async def continuation(next_details: grpc.HandlerCallDetails) -> grpc.RpcMethodHandler:
                return cast(grpc.RpcMethodHandler, await dispatch(index + 1, next_details))

            return await interceptor.intercept_service(continuation, call_details)

        return cast(_RpcMethodHandler | None, await dispatch(0, details))

    def _registered_rpc_handler(self, full_method: str) -> _RpcMethodHandler | None:
        if not isinstance(full_method, str) or not full_method.startswith("/"):
            return None
        service_name, separator, method_name = full_method[1:].partition("/")
        if not separator or not service_name or not method_name:
            return None
        registered = self._registered_services.get(service_name, {}).get(method_name)
        if registered is not None:
            return registered
        tool = self._native_tools.get((service_name, method_name))
        return tool.rpc_handler if tool is not None else None

    # -- Public API: construction --

    @classmethod
    def from_descriptor(cls, path: str) -> Server:
        """Read a descriptor file and return a configured Server."""
        with open(path, "rb") as f:
            data = f.read()
        return cls.from_bytes(data)

    @classmethod
    def from_bytes(cls, data: bytes) -> Server:
        """Create a Server from raw FileDescriptorSet bytes."""
        fds = descriptor_pb2.FileDescriptorSet()
        fds.ParseFromString(data)
        parsed = ParsedDescriptor(fds)
        return cls(parsed, fds=fds)

    # -- Public API: generated gRPC registration --

    def add_generic_rpc_handlers(self, _generic_rpc_handlers: Any) -> None:
        """Accept the first half of grpcio's generated registration helper.

        Current generated helpers immediately follow this call with
        :meth:`add_registered_method_handlers`, which exposes the typed method
        map without relying on grpcio's private generic-handler attributes.
        Registration happens only in that second callback, exactly once.
        """
        self._require_registration_open("generated service")

    def add_registered_method_handlers(
        self,
        service_name: str,
        method_handlers: dict[str, _RpcMethodHandler],
    ) -> None:
        """Capture a service from ``add_<Service>Servicer_to_server``.

        The descriptor set remains authoritative for identity and cardinality;
        generated handlers provide the concrete request classes and terminal
        callables used by every projection.
        """
        self._require_registration_open(f"service {service_name!r}")
        svc_info = self._parsed.services.get(service_name)
        if svc_info is None:
            available = sorted(self._parsed.services)
            raise ValueError(f"Service '{service_name}' not found in descriptor. Available: {available}")
        if service_name in self._registered_services:
            raise ValueError(f"Service '{service_name}' is already registered")

        if self._descriptor_pool is None:
            raise ValueError("Generated registration requires Server.from_descriptor() or Server.from_bytes().")
        _validate_generated_service_descriptor(self._descriptor_pool, service_name)
        generated_service = descriptor_pool.Default().FindServiceByName(service_name)

        expected_methods = set(svc_info.methods)
        actual_methods = set(method_handlers)
        if actual_methods != expected_methods:
            missing = sorted(expected_methods - actual_methods)
            extra = sorted(actual_methods - expected_methods)
            raise ValueError(
                f"Generated handlers for '{service_name}' do not match descriptor: missing={missing}, extra={extra}"
            )

        validated: dict[str, tuple[_RpcMethodHandler, type[Message], type[Message]]] = {}
        for method_name, method_info in svc_info.methods.items():
            rpc_handler = method_handlers[method_name]
            expected_cardinality = (method_info.client_streaming, method_info.server_streaming)
            actual_cardinality = (rpc_handler.request_streaming, rpc_handler.response_streaming)
            if actual_cardinality != expected_cardinality:
                raise ValueError(
                    f"/{service_name}/{method_name} cardinality does not match descriptor: "
                    f"expected={expected_cardinality}, actual={actual_cardinality}"
                )

            terminal = _rpc_terminal(rpc_handler)
            if method_info.server_streaming:
                if not inspect.isasyncgenfunction(terminal):
                    raise TypeError(
                        f"{service_name}.{method_name} is server-streaming and must be an "
                        "async generator (`async def` with `yield`)."
                    )
            elif not _is_async_callable(terminal):
                raise TypeError(
                    f"{service_name}.{method_name} must be `async def`; invariant-protocol is async-native."
                )

            deserializer = rpc_handler.request_deserializer
            if deserializer is None:
                raise TypeError(f"/{service_name}/{method_name} has no generated request deserializer")
            if rpc_handler.response_serializer is None:
                raise TypeError(f"/{service_name}/{method_name} has no generated response serializer")
            try:
                request = deserializer(b"")
            except Exception as exc:
                raise TypeError(
                    f"/{service_name}/{method_name} request deserializer rejected an empty protobuf message"
                ) from exc
            request_descriptor = getattr(request, "DESCRIPTOR", None)
            actual_input = getattr(request_descriptor, "full_name", None)
            if actual_input != method_info.input_type:
                raise ValueError(
                    f"/{service_name}/{method_name} input type does not match descriptor: "
                    f"expected={method_info.input_type!r}, actual={actual_input!r}"
                )
            request_class = type(request)
            generated_method = generated_service.methods_by_name[method_name]
            response_class = message_factory.GetMessageClass(generated_method.output_type)
            validated[method_name] = (rpc_handler, request_class, response_class)

        # Keep the complete generated service for native gRPC, including
        # client-streaming and bidi methods. Only unary and server-streaming
        # methods enter the optional projection catalog below.
        native_tools: list[_Tool] = []
        new_tools: list[_Tool] = []
        for method_name, method_info in svc_info.methods.items():
            if method_info.client_streaming:
                continue
            rpc_handler, request_class, response_class = validated[method_name]
            terminal = _rpc_terminal(rpc_handler)
            tool_name = f"{service_name}.{method_name}"
            tool = _Tool(
                name=tool_name,
                description=method_info.comment or tool_name,
                input_schema=self._schema_gen.message_to_schema(method_info.input_type),
                handler=terminal,
                input_type=method_info.input_type,
                output_type=method_info.output_type,
                service_full_name=service_name,
                method_name=method_name,
                server_streaming=method_info.server_streaming,
                request_class=request_class,
                response_class=response_class,
                rpc_handler=rpc_handler,
            )
            native_tools.append(tool)
            if self._should_include(service_name, method_name):
                new_tools.append(tool)
        for tool in new_tools:
            existing = self._tools.get(tool.name)
            if existing is not None:
                raise ValueError(
                    f"Tool {tool.name!r} is already registered by {existing.service_full_name!r}; "
                    f"cannot register {tool.service_full_name!r}."
                )
        self._registered_services[service_name] = dict(method_handlers)
        for tool in native_tools:
            self._native_tools[(tool.service_full_name, tool.method_name)] = tool
        for tool in new_tools:
            self._add_tool(tool)
        self._registration_started = True

    def _add_tool(self, tool: _Tool) -> None:
        """Register an internal tool, rejecting duplicate tool names."""
        existing = self._tools.get(tool.name)
        if existing is not None:
            raise ValueError(
                f"Tool {tool.name!r} is already registered by {existing.service_full_name!r}; "
                f"cannot register {tool.service_full_name!r}."
            )
        self._tools[tool.name] = tool

    def connect_grpc(self, channel: grpc.aio.Channel, service_name: str | None = None) -> None:
        """Register methods on a remote gRPC server as tools.

        Caller builds the channel — use ``grpc.aio.secure_channel`` for production
        with TLS/auth, or ``grpc.aio.insecure_channel`` for local testing. The
        caller owns the channel and closes it after this server has stopped.
        """
        self._require_registration_open("gRPC connection")

        pool = self._require_descriptor_pool("connect_grpc")

        if service_name:
            svc_info = self._parsed.services.get(service_name)
            if svc_info is None:
                available = list(self._parsed.services.keys())
                raise ValueError(f"Service '{service_name}' not found in descriptor. Available: {available}")
            services = {service_name: svc_info}
        else:
            services = self._parsed.services

        duplicate_services = sorted(set(services) & self._registered_services.keys())
        if duplicate_services:
            raise ValueError(f"Services are already registered: {duplicate_services}")

        staged_services: dict[str, dict[str, _RpcMethodHandler]] = {}
        staged_native_tools: list[_Tool] = []
        staged_tools: list[_Tool] = []
        for svc_full_name, svc_info in services.items():
            service_handlers: dict[str, _RpcMethodHandler] = {}
            for method_name, method_info in svc_info.methods.items():
                if method_info.client_streaming or method_info.server_streaming:
                    continue

                method_path = f"/{svc_full_name}/{method_name}"
                req_desc = pool.FindMessageTypeByName(method_info.input_type)
                req_class = message_factory.GetMessageClass(req_desc)
                resp_desc = pool.FindMessageTypeByName(method_info.output_type)
                resp_class = message_factory.GetMessageClass(resp_desc)

                stub: Any = channel.unary_unary(
                    method_path,
                    request_serializer=lambda msg: msg.SerializeToString(),
                    response_deserializer=resp_class.FromString,
                )

                def _make_handler(s, path):
                    async def remote_handler(request, context):
                        return await _call_remote_unary(s, request, context, path)

                    return remote_handler

                handler = _make_handler(stub, method_path)
                rpc_handler: _RpcMethodHandler = cast(
                    _RpcMethodHandler,
                    grpc.unary_unary_rpc_method_handler(
                        handler,
                        request_deserializer=req_class.FromString,
                        response_serializer=lambda msg: msg.SerializeToString(),
                    ),
                )
                service_handlers[method_name] = rpc_handler
                tool_name = f"{svc_full_name}.{method_name}"
                tool = _Tool(
                    name=tool_name,
                    description=method_info.comment or tool_name,
                    input_schema=self._schema_gen.message_to_schema(method_info.input_type),
                    handler=handler,
                    input_type=method_info.input_type,
                    output_type=method_info.output_type,
                    service_full_name=svc_full_name,
                    method_name=method_name,
                    request_class=req_class,
                    response_class=resp_class,
                    rpc_handler=rpc_handler,
                )
                staged_native_tools.append(tool)
                if self._should_include(svc_full_name, method_name):
                    staged_tools.append(tool)
            if service_handlers:
                staged_services[svc_full_name] = service_handlers

        staged_names: set[str] = set()
        for tool in staged_tools:
            if tool.name in staged_names:
                raise ValueError(f"Tool {tool.name!r} would be registered more than once")
            staged_names.add(tool.name)
            existing = self._tools.get(tool.name)
            if existing is not None:
                raise ValueError(
                    f"Tool {tool.name!r} is already registered by {existing.service_full_name!r}; "
                    f"cannot register {tool.service_full_name!r}."
                )

        self._registered_services.update(staged_services)
        for tool in staged_native_tools:
            self._native_tools[(tool.service_full_name, tool.method_name)] = tool
        for tool in staged_tools:
            self._tools[tool.name] = tool
        self._registration_started = True

    def connect_http(
        self,
        base_url: str,
        service_name: str | None = None,
        *,
        auth: HTTPAuth | HTTPHeaderProvider | None = None,
        service_config: dict[str, Any] | None = None,
        options: ChannelOptions | None = None,
        observer: HTTPResponseObserver | None = None,
    ) -> None:
        """Connect to a remote HTTP service and register its methods as tools.

        Routes are derived from google.api.http annotations when present, otherwise
        fallback to canonical RPC route: POST /{serviceFullName}/{method}.
        """
        self._require_registration_open("HTTP connection")
        if self._fds is None:
            raise ValueError("connect_http requires Server.from_descriptor() or Server.from_bytes().")

        from invariant.http_client import (
            HTTPConnection,
            HTTPDynamicHandler,
            client_binding_for_method,
            http_rules_by_method_path,
        )

        if service_name:
            svc_info = self._parsed.services.get(service_name)
            if svc_info is None:
                available = list(self._parsed.services.keys())
                raise ValueError(f"Service '{service_name}' not found in descriptor. Available: {available}")
            services = {service_name: svc_info}
        else:
            services = self._parsed.services
        duplicate_services = sorted(set(services) & self._registered_services.keys())
        if duplicate_services:
            raise ValueError(f"Services are already registered: {duplicate_services}")

        rules = http_rules_by_method_path(self._fds)
        pool = self._require_descriptor_pool("connect_http")
        staged_specs: list[tuple[Any, str, str, str, Any, Any, Any, bool]] = []
        staged_names: set[str] = set()
        for svc_full_name, svc_info in services.items():
            for method_name, method_info in svc_info.methods.items():
                if method_info.client_streaming or method_info.server_streaming:
                    continue

                method_path = f"/{svc_full_name}/{method_name}"
                req_desc = pool.FindMessageTypeByName(method_info.input_type)
                req_class = message_factory.GetMessageClass(req_desc)
                resp_desc = pool.FindMessageTypeByName(method_info.output_type)
                resp_class = message_factory.GetMessageClass(resp_desc)
                binding = client_binding_for_method(rules.get(method_path), svc_full_name, method_name)
                tool_name = f"{svc_full_name}.{method_name}"
                projected = self._should_include(svc_full_name, method_name)
                if projected:
                    if tool_name in staged_names:
                        raise ValueError(f"Tool {tool_name!r} would be registered more than once")
                    staged_names.add(tool_name)
                    existing = self._tools.get(tool_name)
                    if existing is not None:
                        raise ValueError(
                            f"Tool {tool_name!r} is already registered by {existing.service_full_name!r}; "
                            f"cannot register {svc_full_name!r}."
                        )
                staged_specs.append(
                    (method_info, svc_full_name, method_name, method_path, req_class, resp_class, binding, projected)
                )

        connection = HTTPConnection(
            base_url=base_url,
            auth=auth,
            service_config=service_config,
            options=options,
            observer=observer,
        )
        staged_services: dict[str, dict[str, _RpcMethodHandler]] = {}
        staged_native_tools: list[_Tool] = []
        staged_tools: list[_Tool] = []
        for (
            method_info,
            svc_full_name,
            method_name,
            method_path,
            req_class,
            resp_class,
            binding,
            projected,
        ) in staged_specs:
            handler = HTTPDynamicHandler(
                connection=connection,
                binding=binding,
                output_type=method_info.output_type,
                method_path=method_path,
                input_type=method_info.input_type,
                pool=pool,
            )
            rpc_handler: _RpcMethodHandler = cast(
                _RpcMethodHandler,
                grpc.unary_unary_rpc_method_handler(
                    handler,
                    request_deserializer=req_class.FromString,
                    response_serializer=lambda message: message.SerializeToString(),
                ),
            )
            staged_services.setdefault(svc_full_name, {})[method_name] = rpc_handler
            tool_name = f"{svc_full_name}.{method_name}"
            tool = _Tool(
                name=tool_name,
                description=method_info.comment or tool_name,
                input_schema=self._schema_gen.message_to_schema(method_info.input_type),
                handler=handler,
                input_type=method_info.input_type,
                output_type=method_info.output_type,
                service_full_name=svc_full_name,
                method_name=method_name,
                request_class=req_class,
                response_class=resp_class,
                rpc_handler=rpc_handler,
            )
            staged_native_tools.append(tool)
            if projected:
                staged_tools.append(tool)

        # Construct and validate the transport only after handler staging has
        # succeeded, so a registration failure cannot strand an AsyncClient.
        _ = connection.client
        self._http_connections.append(connection)
        self._registered_services.update(staged_services)
        for tool in staged_native_tools:
            self._native_tools[(tool.service_full_name, tool.method_name)] = tool
        for tool in staged_tools:
            self._tools[tool.name] = tool
        self._registration_started = True

    # -- Public API: tool catalog --

    def tool_catalog(self) -> list[dict]:
        """Return the canonical tool catalog (same shape as MCP `tools/list`).

        Used by both the HTTP `GET /` endpoint and MCP's `tools/list`.

        Streaming tools carry ``_meta.streaming: True`` so clients can render
        and consume them differently from unary tools. The MCP spec reserves
        ``_meta`` for exactly this kind of server-specific annotation.
        """
        out: list[dict] = []
        for t in sorted(self._tools.values(), key=lambda t: t.name):
            entry: dict = {
                "name": t.name,
                "description": t.description,
                "inputSchema": copy.deepcopy(t.input_schema),
            }
            if t.server_streaming:
                entry["_meta"] = {"streaming": True}
            out.append(entry)
        return out

    def mcp_tool_catalog(self, *, context: Any = None) -> list[dict[str, Any]]:
        """Return the MCP ``tools/list`` payload according to ``mcp_discovery_mode``."""
        if self._mcp_config.lazy is not None:
            return lazy_tool_catalog(self, self._mcp_config.lazy, context=context)

        tool_filter = self._mcp_config.tool_filter
        out: list[dict[str, Any]] = []
        for t in sorted(self._tools.values(), key=lambda item: item.name):
            if tool_filter is not None and not tool_filter(t.public_metadata(), context):
                continue
            entry: dict[str, Any] = {
                "name": t.name,
                "description": t.description,
                "inputSchema": copy.deepcopy(t.input_schema),
            }
            if t.server_streaming:
                entry["_meta"] = {"streaming": True}
            out.append(entry)
        for extra_tool in self._mcp_config.extra_tools:
            out.append(extra_tool.catalog_entry())
        return out

    def http_rules(self) -> tuple[HTTPTranscodingRule, ...]:
        """Return compiled ``google.api.http`` transcoding rules for projected tools."""
        from invariant.projections.http_transcoding import HTTPTranscoder

        return HTTPTranscoder.from_server(self._fds, self._tools).rules

    # -- Public API: ASGI mounting --

    def asgi_app(
        self,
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
        """Return a pure-ASGI 3.0 application serving Connect, ``google.api.http`` REST, and MCP.

        Mount directly on uvicorn/hypercorn or compose custom pure-ASGI routes,
        sub-app mounts, lifespan hooks, and middleware with zero FastAPI/Starlette
        dependency::

            app = server.asgi_app()
            app = server.asgi_app(
                routes=[ASGIRoute("/version", version_handler)],
                mounts=[ASGIMount("/sub", sub_asgi_app)],
                middleware=[security_headers_middleware],
                lifespan=app_lifespan,
            )
        """
        from invariant.projections.http import build_asgi_app

        self._freeze()
        return build_asgi_app(
            self,
            routes=routes,
            mounts=mounts,
            middleware=middleware,
            lifespan=lifespan,
            http_transcoding=http_transcoding,
            preserve_proto_field_names=preserve_proto_field_names,
            ignore_unknown_query_params=ignore_unknown_query_params,
            enable_mcp=enable_mcp,
            context_factory=context_factory,
            error_handler=error_handler,
            default_response_headers=default_response_headers,
            rpc_prefixes=rpc_prefixes,
        )

    def grpc_server(
        self,
        migration_thread_pool: Executor | None = None,
        *,
        interceptors: Sequence[grpc.aio.ServerInterceptor] | None = None,
        options: Sequence[tuple[str, Any]] | None = None,
        maximum_concurrent_rpcs: int | None = None,
        compression: grpc.Compression | None = None,
    ) -> grpc.aio.Server:
        """Build the one canonical native gRPC server.

        Constructor controls are passed directly to :func:`grpc.aio.server`.
        The caller chooses ports and credentials and starts/waits on the
        returned server. Invariant owns its shutdown through :meth:`stop`.
        """
        if self._grpc_server_built:
            raise RuntimeError("invariant: native gRPC server has already been built")

        from invariant.projections.grpc import _build_grpc_server

        grpc_server = _build_grpc_server(
            self,
            migration_thread_pool=migration_thread_pool,
            interceptors=interceptors,
            options=options,
            maximum_concurrent_rpcs=maximum_concurrent_rpcs,
            compression=compression,
        )
        self._grpc_aio_server = grpc_server
        self._grpc_server_built = True
        return grpc_server

    # -- Public API: optional projections --

    async def serve_projections(
        self,
        *,
        mcp: bool = False,
        cli: bool = False,
        http: int | None = None,
    ) -> None:
        """Run optional HTTP, MCP, and CLI projections until one completes.

        The first projection to finish cancels the others. Native gRPC has an
        independent caller-controlled lifecycle through :meth:`grpc_server`.

        Examples::

            asyncio.run(server.serve_projections(mcp=True))
            asyncio.run(server.serve_projections(http=8080, mcp=True))
        """
        coros: list[Coroutine[Any, Any, None]] = []
        if mcp:
            coros.append(self._serve_mcp())
        if cli:
            coros.append(self._serve_cli())
        if http is not None:
            coros.append(self._serve_http(http))

        if not coros:
            raise ValueError(
                "No projections specified. Use serve_projections(mcp=True) or serve_projections(http=8080)."
            )

        self._freeze()

        if len(coros) == 1:
            await coros[0]
            return

        tasks = [asyncio.create_task(c) for c in coros]
        try:
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)
            for task in tasks:
                if task in done:
                    await task
        finally:
            for task in tasks:
                if not task.done():
                    task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    # -- Per-projection serve coroutines --

    async def _serve_mcp(self) -> None:
        from invariant.projections.mcp import serve_mcp

        await serve_mcp(self)

    async def _serve_cli(self) -> None:
        from invariant.projections.cli import stream_cli

        def write(piece: str) -> None:
            # flush=True so streamed chunks reach the consumer immediately —
            # without it Python buffers stdout when piped, defeating streaming.
            print(piece, flush=True)

        await stream_cli(self, sys.argv[1:], write)

    async def _serve_http(self, port: int) -> None:
        import uvicorn

        config = uvicorn.Config(
            self.asgi_app(),
            host="0.0.0.0",  # noqa: S104
            port=port,
            log_level="warning",
        )
        server = uvicorn.Server(config)
        self._http_uvicorn = server
        try:
            await server.serve()
        finally:
            self._http_uvicorn = None

    # -- Test helpers (non-blocking start/stop) --

    async def _start_http(self, port: int = 0) -> int:
        """Start an HTTP server in the background and return the bound port."""
        import uvicorn

        config = uvicorn.Config(
            self.asgi_app(),
            host="127.0.0.1",
            port=port,
            log_level="warning",
        )
        server = uvicorn.Server(config)
        self._http_uvicorn = server
        self._http_uvicorn_task = asyncio.create_task(server.serve())

        # Wait for uvicorn to bind. server.servers is populated after bind.
        for _ in range(200):
            if server.started and server.servers:
                socket = server.servers[0].sockets[0]
                return socket.getsockname()[1]
            await asyncio.sleep(0.01)
        raise RuntimeError("HTTP server failed to bind within 2 seconds")

    async def _stop_http(self) -> None:
        if self._http_uvicorn is None:
            return
        self._http_uvicorn.should_exit = True
        if self._http_uvicorn_task is not None:
            await asyncio.gather(self._http_uvicorn_task, return_exceptions=True)
            self._http_uvicorn_task = None
        self._http_uvicorn = None

    async def _start_grpc(
        self,
        port: int = 0,
        *,
        options: Sequence[tuple[str, Any]] | None = None,
    ) -> int:
        """Start a gRPC server in the background and return the bound port."""
        grpc_server = self.grpc_server(options=options)
        actual_port = grpc_server.add_insecure_port(f"[::]:{port}")
        await grpc_server.start()
        return actual_port

    async def _stop_grpc(self, grace: float | None = 0) -> None:
        grpc_server = self._grpc_aio_server
        if grpc_server is None:
            return
        await grpc_server.stop(grace=grace)
        self._grpc_aio_server = None

    async def _cli(self, args: list[str]) -> dict | str:
        """Run CLI and convert proto result to dict at the boundary (for tests)."""
        from invariant.projections.cli import run_cli

        result = await run_cli(self, args)
        if isinstance(result, str):
            return result
        from google.protobuf import json_format as _jf

        return _jf.MessageToDict(result)

    async def stop(self, grace: float | None = 5.0) -> None:
        """Gracefully stop owned servers and close owned HTTP clients.

        Remote gRPC channels passed to :meth:`connect_grpc` remain caller-owned.
        """
        await self._stop_grpc(grace=grace)
        await self._stop_http()
        for conn in self._http_connections:
            await conn.aclose()
        self._http_connections.clear()

    def _require_descriptor_pool(self, operation: str) -> descriptor_pool.DescriptorPool:
        if self._descriptor_pool is None:
            raise ValueError(f"{operation} requires Server.from_descriptor() or Server.from_bytes().")
        return self._descriptor_pool


def _normalize_handler_error(error: Exception, full_method: str) -> Exception:
    """Preserve declared RPC errors and classify unexpected app failures."""
    from invariant.errors import InvariantError, as_invariant_error

    if isinstance(error, InvariantError | grpc.RpcError):
        return as_invariant_error(error)
    return InvariantError(
        grpc.StatusCode.INTERNAL,
        f"handler failed for {full_method}: {error}",
    )


def _coerce_in_process_request(tool: _Tool, request: Any) -> Any:
    """Require the registered protobuf identity and restore its generated class."""
    from invariant.errors import InvariantError

    if not isinstance(request, Message):
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            f"{tool.name} requires protobuf request type {tool.input_type!r}, "
            f"got non-protobuf {type(request).__name__!r}",
        )
    actual_type = getattr(getattr(request, "DESCRIPTOR", None), "full_name", None)
    if actual_type != tool.input_type:
        actual = actual_type or type(request).__name__
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            f"{tool.name} requires request type {tool.input_type!r}, got {actual!r}",
        )

    if type(request) is tool.request_class:
        return request
    generated = tool.request_class()
    try:
        generated.ParseFromString(request.SerializeToString())
    except Exception as error:
        raise InvariantError(
            grpc.StatusCode.INVALID_ARGUMENT,
            f"{tool.name} could not convert request type {tool.input_type!r}: {error}",
        ) from error
    return generated


def _coerce_response(tool: _Tool, response: Any) -> Any:
    if not isinstance(response, Message):
        raise TypeError(f"{tool.name} returned non-protobuf {type(response).__name__!r}, expected {tool.output_type!r}")
    actual_type = getattr(getattr(response, "DESCRIPTOR", None), "full_name", None)
    if actual_type != tool.output_type:
        actual = actual_type or type(response).__name__
        raise TypeError(f"{tool.name} returned {actual!r}, expected {tool.output_type!r}")

    if type(response) is tool.response_class:
        return response
    registered = tool.response_class()
    try:
        registered.ParseFromString(response.SerializeToString())
    except Exception as error:
        raise TypeError(f"{tool.name} could not convert response type {tool.output_type!r}: {error}") from error
    return registered


async def _call_remote_unary(stub: Any, request: Any, context: Any, full_method: str) -> Any:
    """Forward one unary call without losing standard gRPC call semantics."""
    kwargs: dict[str, Any] = {}
    if context is not None:
        invocation_metadata = context.invocation_metadata()
        if invocation_metadata:
            kwargs["metadata"] = tuple(invocation_metadata)
        remaining = context.time_remaining()
        if remaining is not None:
            kwargs["timeout"] = max(0.0, remaining)

    call = stub(request, **kwargs)
    try:
        initial_metadata = await call.initial_metadata()
        await _send_initial_metadata(context, initial_metadata)
        response = await call
        trailing_metadata = await call.trailing_metadata()
        _set_trailing_metadata(context, trailing_metadata)
        return response
    except asyncio.CancelledError:
        call.cancel()
        raise
    except grpc.aio.AioRpcError as error:
        await _send_initial_metadata(context, error.initial_metadata())
        _set_trailing_metadata(context, error.trailing_metadata())
        from invariant.errors import as_invariant_error

        raise as_invariant_error(error) from None
    except Exception as error:
        from invariant.errors import InvariantError

        raise InvariantError(
            grpc.StatusCode.UNAVAILABLE,
            f"gRPC proxy call {full_method} failed: {error}",
        ) from error


async def _send_initial_metadata(context: Any, metadata: Any) -> None:
    if context is None or not metadata:
        return
    try:
        result = context.send_initial_metadata(tuple(metadata))
        if inspect.isawaitable(result):
            await result
    except RuntimeError, grpc.RpcError:
        # An outer interceptor may already have committed headers. gRPC cannot
        # append upstream headers after that point, but the RPC itself remains
        # valid and trailers/status must still propagate.
        return


def _set_trailing_metadata(context: Any, metadata: Any) -> None:
    if context is None or not metadata:
        return
    context.set_trailing_metadata(tuple(metadata))


def _glob_match(pattern: str, s: str) -> bool:
    """Match pattern against string where '*' matches any chars including dots."""
    return fnmatch.fnmatch(s, pattern)


def _rpc_terminal(handler: _RpcMethodHandler) -> Callable:
    """Return the one callable selected by an RPC handler's cardinality."""
    if handler.request_streaming:
        terminal = handler.stream_stream if handler.response_streaming else handler.stream_unary
    else:
        terminal = handler.unary_stream if handler.response_streaming else handler.unary_unary
    if terminal is None:
        raise TypeError(
            "Generated RpcMethodHandler has no terminal for cardinality "
            f"request_streaming={handler.request_streaming}, response_streaming={handler.response_streaming}"
        )
    return terminal


def _build_descriptor_pool(fds: descriptor_pb2.FileDescriptorSet) -> descriptor_pool.DescriptorPool:
    """Build an isolated descriptor registry without relying on pb2 import order."""
    pool = descriptor_pool.DescriptorPool()
    pending: dict[str, descriptor_pb2.FileDescriptorProto] = {}
    for file_proto in fds.file:
        if not file_proto.name:
            raise ValueError("FileDescriptorSet contains a file with no name")
        if file_proto.name in pending:
            raise ValueError(f"FileDescriptorSet contains duplicate file {file_proto.name!r}")
        pending[file_proto.name] = file_proto

    errors: dict[str, Exception] = {}
    while pending:
        progressed = False
        for name, file_proto in list(pending.items()):
            try:
                pool.Add(file_proto)
            except (TypeError, ValueError) as error:
                errors[name] = error
                continue
            del pending[name]
            errors.pop(name, None)
            progressed = True
        if not progressed:
            unresolved = ", ".join(f"{name}: {errors[name]}" for name in sorted(pending))
            raise ValueError(f"FileDescriptorSet has unresolved file dependencies: {unresolved}")
    return pool


def _validate_generated_service_descriptor(
    runtime_pool: descriptor_pool.DescriptorPool,
    service_name: str,
) -> None:
    """Reject generated Python bindings compiled from a different graph."""
    generated_pool = descriptor_pool.Default()
    try:
        runtime_service = runtime_pool.FindServiceByName(service_name)
    except KeyError as error:  # pragma: no cover - parsed services already prove this exists
        raise ValueError(f"Service {service_name!r} is absent from descriptor.binpb") from error
    try:
        generated_service = generated_pool.FindServiceByName(service_name)
    except KeyError as error:
        raise ValueError(
            f"Generated protobuf service descriptor {service_name!r} is not linked; "
            "import the generated pb2 module before registration"
        ) from error

    runtime_methods = {method.name: method for method in runtime_service.methods}
    generated_methods = {method.name: method for method in generated_service.methods}
    if runtime_methods.keys() != generated_methods.keys():
        missing = sorted(runtime_methods.keys() - generated_methods.keys())
        extra = sorted(generated_methods.keys() - runtime_methods.keys())
        raise ValueError(
            f"Generated service descriptor for {service_name!r} does not match descriptor.binpb: "
            f"missing={missing}, extra={extra}"
        )
    for method_name, runtime_method in runtime_methods.items():
        generated_method = generated_methods[method_name]
        runtime_cardinality = (runtime_method.client_streaming, runtime_method.server_streaming)
        generated_cardinality = (generated_method.client_streaming, generated_method.server_streaming)
        if generated_cardinality != runtime_cardinality:
            raise ValueError(
                f"/{service_name}/{method_name} generated cardinality does not match descriptor.binpb: "
                f"expected={runtime_cardinality}, actual={generated_cardinality}"
            )
        if generated_method.input_type.full_name != runtime_method.input_type.full_name:
            raise ValueError(
                f"/{service_name}/{method_name} generated input type does not match descriptor.binpb: "
                f"expected={runtime_method.input_type.full_name!r}, actual={generated_method.input_type.full_name!r}"
            )
        if generated_method.output_type.full_name != runtime_method.output_type.full_name:
            raise ValueError(
                f"/{service_name}/{method_name} generated output type does not match descriptor.binpb: "
                f"expected={runtime_method.output_type.full_name!r}, actual={generated_method.output_type.full_name!r}"
            )

    mismatch = _descriptor_graph_mismatch(
        _reachable_service_files(generated_service),
        _reachable_service_files(runtime_service),
    )
    if mismatch:
        raise ValueError(
            f"Generated service descriptor for {service_name!r} protobuf file {mismatch!r} "
            "does not match descriptor.binpb"
        )


def _reachable_service_files(service: Any) -> dict[str, Any]:
    """Return files reached through the service's protobuf value graph.

    Imports used only by compiler options are deliberately excluded. Their
    installed descriptor versions may differ without changing an RPC's values.
    """
    files = {service.file.name: service.file}
    seen_messages: set[str] = set()
    for method in service.methods:
        _add_reachable_message_files(files, seen_messages, method.input_type)
        _add_reachable_message_files(files, seen_messages, method.output_type)
    return files


def _add_reachable_message_files(
    files: dict[str, Any],
    seen_messages: set[str],
    message: Any,
) -> None:
    if message.full_name in seen_messages:
        return
    seen_messages.add(message.full_name)
    files[message.file.name] = message.file
    for field in message.fields:
        if field.message_type is not None:
            _add_reachable_message_files(files, seen_messages, field.message_type)
        elif field.enum_type is not None:
            files[field.enum_type.file.name] = field.enum_type.file


def _descriptor_graph_mismatch(generated: dict[str, Any], runtime: dict[str, Any]) -> str:
    """Return the first differing reachable file, ignoring source comments."""
    if generated.keys() != runtime.keys():
        return "<reachable graph>"
    for path in sorted(generated):
        generated_proto = descriptor_pb2.FileDescriptorProto()
        runtime_proto = descriptor_pb2.FileDescriptorProto()
        generated[path].CopyToProto(generated_proto)
        runtime[path].CopyToProto(runtime_proto)
        generated_proto.ClearField("source_code_info")
        runtime_proto.ClearField("source_code_info")
        if generated_proto != runtime_proto:
            return path
    return ""
