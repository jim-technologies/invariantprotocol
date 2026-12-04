# Cross-language feature parity

Invariant releases one Git revision for Go, Python, Rust, and TypeScript.
The release contract records API names, support status, and behavioral tests.
[Machine-readable parity matrix](../conformance/feature-parity.json)

## Release rule

Each portable feature needs an idiomatic API and equivalent observable
behavior in all four runtimes. Tests cover applicable generated types,
method identity, error details, metadata, limits, deadlines, cancellation,
registration freeze, and lifecycle. Run `make parity` during development.
`make parity-release` requires stable Core maturity and every Core row
marked `supported`.

## Idiomatic shape mirror

| Concept | Go | Python | Rust | TypeScript |
| --- | --- | --- | --- | --- |
| Load descriptor | `ServerFromDescriptor` | `Server.from_descriptor` | `Server::from_descriptor` | `Server.fromDescriptor` |
| Register generated service | `RegisterXServer(server, impl)` | `add_XServicer_to_server(impl, server)` | generated `register_x_server(server, impl)` | `server.register(XService, impl)` |
| Native gRPC | `Serve(listener)` | `grpc_server()` | `grpc_routes()` + Tonic host | `grpcServer()` + grpc-js host |
| Remote gRPC | `ConnectGRPC` | `connect_grpc` | `connect_grpc` | `connectGrpc` |
| Remote HTTP | `ConnectHTTP` | `connect_http` | `connect_http` | `connectHttp` |
| Shared middleware | `Use` / `UseStream` | `use` with `grpc.aio.ServerInterceptor` | `use_shared_unary` / `use_shared_stream` | `use` with Connect-ES `Interceptor` |
| In-process call | `Invoke` / `InvokeStream` | `invoke` / `invoke_stream` | `invoke` / `invoke_stream` | `invoke` / `invokeStream` |
| HTTP host adapter | `HTTPHandler` | `asgi_app` | `http_router` | `httpHandler` (Node) / `fetchHandler` (Fetch, ecosystem) |
| Per-method limits | `ConfigureMethod` | `configure_method` | `configure_method` | `configureMethod` |
| Data bundle read/migrate | `data.ParseSchemaBundle` / `data.MigrateSchemaBundle` | `parse_schema_bundle` / `migrate_schema_bundle` | `parse_schema_bundle` / `migrate_schema_bundle` | `parseSchemaBundle` / `migrateSchemaBundle` |

Keep generated registration and middleware types idiomatic. Go uses
separate unary and stream interceptors. Python and TypeScript use one
standard interceptor abstraction for both. [Runtime stacks](runtime-stacks.md)

## Capability classes

| Class | Release boundary | Examples |
| --- | --- | --- |
| Core | Behavior shared by all four runtimes | Generated service registration, native gRPC, Connect, MCP tools, CLI, SchemaBundle reading and migration |
| Build tool | One shared tool produces artifacts for every runtime | Protobuf-to-SchemaBundle compiler and renderers, OpenAPI-to-proto bootstrap |
| Ecosystem | Availability follows a runtime, host, or library | Python PyArrow and LanceDB, TypeScript Fetch host, runtime-specific Protovalidate adapters |

## Compare behavior

- **Serving.** The common boundary is unary and server-streaming Connect
  on canonical method paths, with four independent encoded message
  limits and reviewed metadata mapping. Native gRPC retains all declared
  cardinalities and its own limits. Go and Rust runners expose configurable
  HTTP drain timeouts. Other hosts own their drain policy. [Serving guide](serving.md)
- **MCP.** HTTP serves the modern `2026-07-28` tool profile and the
  `2025-11-25` handshake profile, including request-scoped SSE for eligible
  server-streaming calls. Connect per-method limits remain on Connect
  routes. MCP uses the server-wide unary response limit for the
  accumulated result. Stdio uses `2025-11-25`.
  [MCP profiles and examples](serving.md#mcp-streamable-http)
- **Outbound HTTP.** Full Connect method paths are portable. Go, Python,
  and TypeScript also consume the primary `google.api.http` binding.
  [Remote clients](serving.md#call-a-remote-service)
- **Data.** One compiler infers the logical schema. All four SDKs can
  read and migrate the versioned SchemaBundle, including generated
  refinements. LanceDB consumes the Python Arrow projection and can
  create or append from a bounded `RecordBatchReader`.
  [Data schemas](data-schemas.md)
