# Runtime stacks

Generated protobuf interfaces define the application boundary. The shared
dispatcher carries typed messages, status, metadata, deadlines, and
cancellation into the registered service. Application code owns business
rules. Hosts own lifecycle, listeners, credentials, and connection policy.

| Runtime | Generated service and native middleware | HTTP host |
| --- | --- | --- |
| Go | grpc-go, protobuf-go, unary and stream interceptors | `net/http` |
| Python | grpcio AsyncIO, Google Protobuf, `grpc.aio.ServerInterceptor` | ASGI, typically Uvicorn |
| Rust | Tonic, Prost, Tokio and Tower | Axum |
| TypeScript | Protobuf-ES, Connect-ES `ServiceImpl<T>` and `Interceptor`, grpc-js native transport | Node HTTP or WHATWG Fetch |

Go, Python, and Rust adapt the Connect wire protocol to their native generated
service interfaces. TypeScript uses Connect-ES's public universal handler types
across both hosts. The projection uses direct dispatch to the registered
implementation. Remote proxies use caller-owned native gRPC clients or the
runtime's HTTP client. [Serving and registration](serving.md)

Use Invariant's checked-in Flox toolchain for development and CI. Flox pins
the Go version from `go.mod`. The root package manifest defines the Node
runtime floor, independently of the development toolchain.

## Host invariants

TypeScript runs `contextValues` once per in-mount request, except GET
health probes. It resolves a fresh trusted context before body reads, MCP
policy checks, and the Connect deadline. The hook's errors use HTTP status
and the Connect error envelope. Verify credentials in the hook before
passing trusted identity to the dispatcher.

The Node host drains unread uploads after buffered replies and closes an
HTTP/1.1 connection after a streamed reply with an incomplete upload. The
Fetch host bounds its drain and retains the request through cleanup. Both
hosts cancel work when the client disconnects. [Next.js host integration](nextjs.md)

## Outbound HTTP response policy

Python response observers receive sanitized original and final URLs. On a
successful response, an ETag is available through `response.metadata["etag"]`
and `response.headers["etag"]`, using Latin-1 so each byte round-trips.
For `google.api.HttpBody` responses, the
`invariant.v1.HttpEntityTag` extension carries the original bytes.
Reuse them as the value of `If-None-Match`. A 304 response has an empty body.

| Python `ChannelOptions` field | Effect |
| --- | --- |
| `classify_response_refusal` | Synchronous predicate on the method path, HTTP status, and complete error body up to 4096 bytes. A match stops retrying and adds the fixed `HTTP_PROVIDER_REFUSAL` reason. Failed response bodies stay out of errors and observers. |
| `connect_error_reasons` | Preserve explicitly allowed Connect ErrorInfo `(domain, reason)` pairs. Only the pair crosses the boundary. |
| `gateway_only_http_fallback` | Restrict the bare HTTP 5xx to `UNAVAILABLE` fallback to 502–504 and 520–524. The default applies the mapping to all bare 5xx responses. |

## Evaluate dependency changes

Use maintained public APIs. Keep native types and shared contract artifacts at
the boundary when comparing libraries. Review lockfile changes and run
`flox activate -- make validate-full`. Use `make security` for dependency
and secret checks, and `make integration` for interoperability checks
against live test targets. `make connect-interop` uses Connect-ES as a
black-box client against Go, Python, and Rust, with unary calls, streams,
and error cases in both JSON and binary encoding. [Release parity](feature-parity.md)
