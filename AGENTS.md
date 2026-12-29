# Invariant Protocol contributor instructions

| Change | Read first |
| --- | --- |
| RPC dispatch, HTTP, MCP, or CLI | [Serving](docs/serving.md), [runtime stacks](docs/runtime-stacks.md) |
| Portable SDK behavior | [Feature parity](conformance/feature-parity.json), [parity rules](docs/feature-parity.md) |
| Data types, evolution, or rendering | [Data contracts](docs/data-schemas.md), [CDC](docs/cdc.md) |
| Dependencies, validation, or release | [Flox manifest](.flox/env/manifest.toml), [Makefile contract](docs/MAKEFILE-CONTRACT.md) |

## Contract and dispatch

- Author protobuf once. Build one descriptor image with source comments and
  generate standard bindings from it. Ship the image with those bindings.
- Resolve every call through the server-owned registry. Preserve generated
  message types, method identity, interceptors, deadlines, cancellation, and
  status details. Discovery returns immutable metadata snapshots.
- Tool and in-process identifiers are `package.Service.Method`. RPC routes
  use `/{package.Service}/{Method}`. The CLI takes service and method as
  separate arguments. Use canonical ProtoJSON on application JSON boundaries.
- Freeze registration and options at first use. Projection filters affect
  discovery and projected dispatch. Retain the complete native service.
- Keep hosts thin and use native registration and interceptor APIs. Python
  handlers are coroutines for unary calls and async generators for streams.
  Use an isolated descriptor pool for dynamic Python clients.
  Rust hosts generated Tonic routes. TypeScript's Node and Fetch hosts share
  the HTTP core. Business code belongs in the application's typed service.

## Transport and security

- Authenticate before reading a body. Carry verified identity in host-owned
  context and allowlist transported metadata. TypeScript supplies fresh
  `ContextValues` per request.
- Enforce independent encoded unary and streaming byte limits. Check frame
  sizes before allocating. Use one HTTP deadline across parsing and execution.
- MCP uses the same registry. Accept one JSON-RPC message per HTTP request.
  Keep SSE progress, final-result bounds, and cancellation scoped to the
  originating response. Validate Origin, request metadata, and routing
  headers at the host boundary.
- Native gRPC retains every cardinality. Project unary and server-streaming
  methods. Remote proxies register unary methods. Keep status mapping and
  failure recovery at the boundary, and sanitize upstream metadata.

## Wire & Protocol Standards

- Follow RFC 6648: do not add `X-` prefixes to new custom HTTP headers. The
  only exceptions are mandatory OpenAPI Specification §4.9 `x-*` extension
  fields and upstream protocol-defined headers required for interoperability.
- Emit OpenAPI `3.1.0` documents declaring
  `"jsonSchemaDialect": "https://json-schema.org/draft/2020-12/schema"` and
  complete ConnectRPC error status mappings matching `errors.rs`.
- Follow ConnectRPC v1 (`Connect-Protocol-Version: 1`) on HTTP projections,
  documentation, and generated `llms.txt` call patterns.
- Follow RFC 9110 and RFC 9111 for HTTP status, content-negotiation, and
  caching semantics (`Cache-Control`, `Content-Type`, and error status codes).
- Propagate W3C Trace Context (`traceparent` and `tracestate`) for distributed
  tracing across transport boundaries.

## Data contracts

- Compile annotated dataset descriptors in `go/data` into the SchemaBundle
  defined in `proto/invariant/data/v1/schema.proto`. Renderers and language
  bridges consume that bundle.
- Commit the bundle as evolution state. Preserve field IDs, storage names,
  tombstones, precision, presence, and exact migrations. Diagnose target
  limits and validate annotated values at the writer boundary.
- Keep deployment, file layout, and CDC source policy in consumers. LanceDB
  uses Arrow. Keep PyArrow optional for Python RPC consumers.

## Verification

- Run `flox activate -- make validate`. CI and releases run
  `flox activate -- make validate-full`. Preserve the trusted test floors.
- Rebuild generated artifacts with `make generate`. Prove portable behavior in
  Go, Python, Rust, and TypeScript. Run `make parity-release` before tagging.
- Run `make audit` for dependency, Git-install, and integration checks. Keep
  ecosystem locks current and the Go directive aligned with Flox.
- Use one `VERSION` and one Git tag per release. A deliberate 0.x protobuf
  break requires an unreleased `### Breaking` entry and
  `INVARIANT_ALLOW_PROTO_BREAK=1` through its release.
