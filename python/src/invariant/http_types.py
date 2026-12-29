"""Small shared type boundary for Invariant's HTTP projections and clients."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Collection, Mapping, Sequence
from contextlib import AbstractAsyncContextManager
from dataclasses import dataclass, field
from types import MappingProxyType
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from invariant.projection_context import ProjectionContext

DEFAULT_HTTP_MESSAGE_BYTES = 16 * 1024 * 1024

ASGIScope = dict[str, Any]
ASGIReceive = Callable[[], Awaitable[dict[str, Any]]]
ASGISend = Callable[[dict[str, Any]], Awaitable[None]]
ASGIApp = Callable[[ASGIScope, ASGIReceive, ASGISend], Awaitable[None]]
ASGIMiddleware = Callable[[ASGIApp], ASGIApp]
LifespanFactory = Callable[[], AbstractAsyncContextManager[Any]]


class HTTPHeaders(dict[str, str]):
    """Case-normalized HTTP headers that retain repeated wire values."""

    __slots__ = ("_all_values",)

    def __init__(self, initial: Mapping[str, str] | Sequence[tuple[str, str]] = ()) -> None:
        super().__init__()
        self._all_values: dict[str, list[str]] = {}
        items = initial.items() if isinstance(initial, Mapping) else initial
        for raw_key, value in items:
            self.add(raw_key.lower(), value)

    def add(self, key: str, value: str) -> None:
        normalized = key.lower()
        self[normalized] = value
        self._all_values.setdefault(normalized, []).append(value)

    def values_for(self, key: str) -> Sequence[str]:
        return self._all_values.get(key.lower(), ())

    def getlist(self, key: str) -> list[str]:
        return list(self._all_values.get(key.lower(), ()))


@dataclass(frozen=True, slots=True)
class ASGIRoute:
    """Custom pure-ASGI HTTP route mounted on ``Server.asgi_app``.

    ``path`` may be an exact path (``"/version"``) or an AIP-127 / brace path
    template (``"/v1/items/{item_id}"``, ``"/v1/items/{item_id}:upload"``).
    Matched path variables are exposed in ``scope["path_params"]``.
    """

    path: str
    handler: ASGIApp
    methods: tuple[str, ...] = ("GET",)

    def __post_init__(self) -> None:
        if not self.path.startswith("/"):
            raise ValueError(f"ASGI route path must start with '/': {self.path!r}")
        raw_methods: Sequence[str] = (self.methods,) if isinstance(self.methods, str) else self.methods
        normalized: list[str] = []
        for method in raw_methods:
            upper = method.strip().upper()
            if not upper:
                continue
            if upper not in normalized:
                normalized.append(upper)
        if not normalized:
            raise ValueError(f"ASGI route {self.path!r} must specify at least one HTTP method")
        object.__setattr__(self, "methods", tuple(normalized))


@dataclass(frozen=True, slots=True)
class ASGIMount:
    """Pure-ASGI sub-application mounted at a path prefix on ``Server.asgi_app``.

    When ``strip_prefix`` is True (default), the prefix is moved from
    ``scope["path"]`` into ``scope["root_path"]``. Set ``strip_prefix=False``
    for sub-applications that route on the full unstripped wire path (such as
    mounted RPC sub-applications).
    """

    prefix: str
    app: ASGIApp
    strip_prefix: bool = True

    def __post_init__(self) -> None:
        if not self.prefix.startswith("/"):
            raise ValueError(f"ASGI mount prefix must start with '/': {self.prefix!r}")
        if self.prefix != "/" and self.prefix.endswith("/"):
            object.__setattr__(self, "prefix", self.prefix.rstrip("/"))


@dataclass(frozen=True, slots=True)
class HTTPRequestInfo:
    """Immutable inbound HTTP request metadata passed to ASGI composition hooks."""

    method: str
    path: str
    raw_path: bytes
    query_string: bytes
    headers: HTTPHeaders
    scope: ASGIScope
    route_kind: str
    service_full_name: str | None = None
    method_name: str | None = None
    tool_name: str | None = None
    path_params: Mapping[str, str] = field(default_factory=lambda: MappingProxyType({}))


@dataclass(frozen=True, slots=True)
class HTTPErrorResponse:
    """Custom JSON HTTP error payload returned by an ASGI ``error_handler``."""

    status_code: int
    payload: dict[str, Any]
    headers: tuple[tuple[str, str], ...] = ()


HTTPContextFactory = Callable[[HTTPRequestInfo, "ProjectionContext"], Any]
HTTPErrorHandler = Callable[[Exception, HTTPRequestInfo], HTTPErrorResponse | None]


@dataclass
class OutboundHTTPRequest:
    """Outbound HTTP request metadata for dynamic auth providers."""

    method_path: str
    method: str
    url: str = field(repr=False)
    body: bytes = field(repr=False)


HTTPHeaderProvider = Callable[[OutboundHTTPRequest], Mapping[str, str | bytes] | None]
HTTPQueryProvider = Callable[[OutboundHTTPRequest], dict[str, str] | None]


@dataclass
class OutboundHTTPResponse:
    """Response observation with credential-free URLs and normalized protocol metadata.

    ``request.url`` retains the original outbound request URL. An empty
    ``url`` means a caller constructed metadata without a response URL.
    """

    method_path: str
    status_code: int
    headers: dict[str, str] = field(repr=False)
    body: bytes = field(repr=False)
    duration_ms: float
    success: bool
    request: OutboundHTTPRequest
    url: str = field(default="", repr=False)
    metadata: dict[str, str] = field(default_factory=dict, repr=False)


HTTPResponseObserver = Callable[[OutboundHTTPResponse], None]


@dataclass(slots=True)
class HTTPAuth:
    """Per-connection outbound HTTP credentials.

    A header provider may add any header except ``Accept`` and
    ``Content-Type``, which belong to the JSON codec and are ignored.
    """

    header_provider: HTTPHeaderProvider | None = None
    query_provider: HTTPQueryProvider | None = None


@dataclass(slots=True)
class ChannelOptions:
    """Transport options for ``Server.connect_http``.

    ``trust_env`` controls outbound ``INVARIANT_HTTP_HEADER_*`` headers and
    HTTPX environment discovery, including proxy and TLS certificate settings.
    Explicit auth providers and explicit ``proxy`` remain authoritative options.

    ``follow_redirects=None`` follows redirects for ``google.api.HttpBody``
    responses and refuses them for other response types. An explicit boolean
    overrides that policy for every method on the connection. Off-origin
    hops also require ``allow_cross_origin_redirects=True`` and are only
    supported for GET/HEAD. They retain the destination query except for echoed
    source-auth parameters, and omit client auth, hooks and cookies.
    """

    max_receive_message_size: int = DEFAULT_HTTP_MESSAGE_BYTES
    connect_timeout: float = 10.0
    read_timeout: float = 10.0
    write_timeout: float = 10.0
    pool_timeout: float = 10.0
    max_connections: int = 100
    max_keepalive_connections: int = 20
    keepalive_expiry: float = 5.0
    proxy: str | None = None
    http2: bool = False
    trust_env: bool = True
    identity_response_only: bool = False
    """Request identity encoding and refuse compressed bodies before reading.

    Raw identity bytes are capped before retention, including errors and
    redirects. This profile disables ambient header and HTTPX environment
    discovery, regardless of trust_env; explicit auth/proxy remain available.
    False preserves ordinary response decoding and configuration.
    """
    before_http_attempt: Callable[[], float | None] | None = None
    """Admit each physical send, including retries and redirect hops.

    A callback may refuse before network IO. A positive return bounds that
    send's elapsed seconds; None retains the ordinary phase timeouts.
    Admission is not refunded on failure or cancellation. The caller owns
    shared counters/deadlines; the callback runs synchronously before each
    send without an intervening await.
    """
    follow_redirects: bool | None = None
    # A cross-origin GET/HEAD hop is rebuilt without source headers,
    # userinfo, cookies or echoed source-auth query parameters.
    allow_cross_origin_redirects: bool = False
    gateway_only_http_fallback: bool = False
    """Only gateway overload HTTP statuses map to UNAVAILABLE for bare 5xx."""
    connect_error_reasons: frozenset[tuple[str, str]] = frozenset()
    """Exact (domain, reason) pairs to preserve from Connect ErrorInfo.

    Only pairs configured by the application are returned. Remote metadata
    and human-readable messages are always omitted.
    """
    classify_response_refusal: Callable[[str, int, bytes], bool] | None = None
    """Recognize a terminal provider refusal using method path, status and body.

    Runs only for complete HTTP error bodies up to 4096 bytes. True prevents
    retries and adds the fixed HTTP_PROVIDER_REFUSAL ErrorInfo reason. The
    body is never included in the error or response observer.
    """
    observer_headers: Collection[str] = frozenset()
    """Additional numeric response headers forwarded to response observers.

    Header names are matched case-insensitively and normalized to lowercase.
    Only ASCII decimal values up to 32 characters are forwarded; sensitive
    credential headers are rejected.
    """


HTTPMetadataMapper = Callable[[Mapping[str, str]], Sequence[tuple[str, str | bytes]]]


def default_http_metadata_mapper(headers: Mapping[str, str]) -> Sequence[tuple[str, str | bytes]]:
    """Forward only common tracing and correlation headers by default."""
    mapped: list[tuple[str, str]] = []
    values_for = getattr(headers, "values_for", None)
    for key in ("traceparent", "tracestate", "baggage", "x-request-id"):
        if callable(values_for):
            mapped.extend((key, value) for value in values_for(key))
        elif key in headers:
            mapped.append((key, headers[key]))
    return tuple(mapped)
