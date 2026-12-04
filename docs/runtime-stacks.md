# Runtime stack policy

Invariant uses maintained, language-native stacks that preserve one
protobuf/gRPC programming model. Prefer supported public APIs that fit its
generated-service architecture.

## Architecture boundary

- Authored protobuf and generated service interfaces define the service contract.
- Typed dispatch owns shared middleware, status, metadata, deadlines, and cancellation.
- Native gRPC, HTTP/Connect, MCP, and CLI reach the service through typed dispatch.
- Remote clients project upstream contracts. Callers own native gRPC connections.
  HTTP transport ownership follows each language's client API.
- The `SchemaBundle` model is shared by the compiler and Arrow, Parquet,
  Iceberg, PostgreSQL, SQLite, and ClickHouse renderers.

`Server` composes the adapters. Application business rules and domain models
live behind the generated service implementations.

## Selected stacks

| Runtime | Canonical RPC stack | Projection host | Policy |
| --- | --- | --- | --- |
| Go | grpc-go + protobuf-go | `net/http` | Generated `Register<Service>Server` and `grpc.ServiceRegistrar` are the public model. Ordinary `grpc.ServerOption` and interceptor types remain native. |
| Python | grpcio AsyncIO + Google Protobuf | ASGI + Uvicorn, HTTPX client | Generated `add_<Service>Servicer_to_server` is the public model. The runtime is async-only; shared middleware uses `grpc.aio.ServerInterceptor`, and callers configure the returned aio server normally. |
| Rust | Tonic + Prost + Tokio/Tower | Axum, Reqwest client | Generated Tonic traits, clients, and servers are canonical. The code generator adds only the registration bridge needed to retain projection metadata; callers host extracted routes on Tonic. |
| TypeScript | grpc-js + Protobuf-ES + Connect-ES | Connect-Node + Node HTTP; WHATWG Fetch `Request`/`Response` | A generated `DescService`, Connect-ES `ServiceImpl<T>`, and standard Connect `Interceptor` form the typed model; grpc-js remains the native gRPC transport. |

Toolchains track supported stable releases. Prefer an LTS line for production
where the ecosystem provides one. The Flox manifest pins the development and
CI toolchains. The TypeScript package manifest declares its supported Node
baseline. Flox installs the exact Go release declared in `go.mod` and the
version check keeps the two equal.

## Why some protocol boundaries remain local

HTTP/Connect, MCP, and CLI must call the already registered typed service
directly. They must not require an application to implement a second service
interface, and they must not use a hidden in-memory gRPC transport.

- TypeScript uses Connect-ES because its generated Protobuf-ES service
  descriptors and handler context are the normal Node service model and can be
  shared with the grpc-js adapter. Its Node and WHATWG Fetch HTTP hosts share
  one core built only on Connect-ES's public universal request and response
  types and connect-node's public response writer. Connect-ES ships no App
  Router host. Its public Fetch converter keeps the request body locked once
  reading stops early and passes host abort reasons through unchanged, and
  connect-node's request converter requires a `Host` header and destroys a
  body it stops reading, so each host keeps a small converter of its own.
- connect-go is stable, but its generated handler interface is separate from a
  generated grpc-go server interface. Invariant keeps its narrow Connect wire
  adapter so the application implements only the grpc-go service.
- Connect for Python generates its own ASGI service interface. The Invariant
  adapter uses the generated grpcio servicer for unary and server streaming.
- Connect for Rust generates Buffa messages and service traits. The Invariant
  Axum adapter uses the generated Prost messages and Tonic traits. Revisit
  this decision if the official implementation gains a stable Prost/Tonic adapter.
- MCP projects the same registered tools on the `2026-07-28` stateless HTTP
  profile and the `2025-11-25` handshake profile. A server-streaming tool can
  send request-scoped SSE progress and a final bounded JSON-RPC result.
  Stdio supports the handshake profile and in-flight cancellation by
  notification. HTTP cancellation follows the originating response stream
  and deadline. A second SDK-owned tool registry would duplicate Invariant's
  dispatcher. Re-evaluate official SDKs when adding new protocol capabilities.
  [Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)

Behavioral tests cover method identity, locally generated message types,
status and details, metadata, deadlines, cancellation, limits, and wire
requirements. Descriptor-only remote adapters may use dynamic protobuf
messages at their boundary.

`make connect-interop` complements those runtime tests with one black-box
official-client check. Connect-ES calls the Go, Python, and Rust HTTP
projections over ephemeral HTTP/1.1 listeners using both JSON and binary
encoding, covering unary success, server streaming, and a canonical error.

## Host invariants

The TypeScript Node and Fetch adapters share routing and dispatch. For every
in-mount request except GET health probes, the host resolves `contextValues`
once before body parsing and MCP policy checks. The callback returns fresh
context and can derive trusted identity and metadata for that request.

On Node, the host resumes an incomplete upload after a buffered response and
closes the HTTP/1.1 connection after a streamed response if the upload is
incomplete. The Fetch host bounds request-body drain and retains the request
through cleanup. Both hosts map disconnect to cancellation. Keep these
lifetime rules when changing routing or body handling. See the
[Next.js host guide](nextjs.md) for App Router mounting.

## Dependency rules

1. Prefer the official project and public stable APIs. Depending on exports
   marked internal or outside semantic-versioning guarantees is not allowed.
2. Keep caller ownership of listeners, credentials, client connections, and
   transport policy wherever the native framework normally does.
3. Add a dependency only when it removes meaningful protocol or security risk;
   do not add a framework to replace a small standard-library adapter.
4. Lock every development graph and verify it in CI. Registry signatures or
   ecosystem checksums are validated where the package manager supports them.
5. Run secret scanning and vulnerability audits independently from unit tests.
6. Upgrade intentionally with `make deps`, review generated lockfile changes,
   then run `make validate`, `make security`, and `make integration`.

The cross-language semantic release gate is documented in
[feature parity](feature-parity.md).

## Outbound HTTP response policy

Python response observers receive sanitized original and final URLs. On a
successful response they can read the exact ETag via the Latin-1 mapping of
`response.metadata["etag"]` (also in `response.headers["etag"]`). A
`google.api.HttpBody` additionally carries the original ETag bytes in the
generated `invariant.v1.HttpEntityTag` extension. Reuse those bytes as the
next `If-None-Match` value. A 304 response is visible with an empty body.

Set `ChannelOptions(classify_response_refusal=...)` for a provider whose HTTP
error body signals a terminal refusal. The synchronous predicate receives the
method path, HTTP status, and complete body up to 4096 bytes. A match stops
retries and returns the fixed `HTTP_PROVIDER_REFUSAL` reason. The body stays
inside the predicate. Connect clients can allow exact `(domain, reason)`
pairs via `connect_error_reasons` for recovery decisions. Remote ErrorInfo
messages and metadata stay private. Bare HTTP 5xx maps to `UNAVAILABLE` by
default. `gateway_only_http_fallback=True` restricts that fallback to 502–504
and 520–524.
