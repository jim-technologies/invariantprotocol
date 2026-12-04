# Invariant Protocol contributor instructions

Start with the authored `.proto`, the registered service, and the
[parity contract](conformance/feature-parity.json). Read the
[serving guide](docs/serving.md) when changing a wire boundary and
[runtime stack policy](docs/runtime-stacks.md) when changing dependencies.

## Boundaries

- **Contract** lives in protobuf. Compile one descriptor image with source
  comments, then generate standard language bindings from that image.
  Ship the image with its bindings. Runtime descriptor use is for
  discovery, validation, reflection, and remote adapters.
- **Core** is typed dispatch through the registration catalog. Resolve
  each call through the internal catalog. Preserve generated local message
  types, full method identity, interceptors, deadlines, cancellation, and
  status details. Discovery exposes immutable metadata snapshots only.
- **Inbound adapters** translate native gRPC, Connect, MCP, and CLI calls
  into shared dispatch. **Outbound adapters** use generated or
  descriptor-driven clients. Native hosts own listeners, TLS, and transport
  options. Keep application business logic in the caller's typed service.
- Use `package.Service.Method` to identify tools and in-process calls, and
  `/{package.Service}/{Method}` for RPC routes. The CLI takes the fully
  qualified service and method as separate arguments. Emit canonical
  ProtoJSON, including each field's `json_name` and string-encoded
  64-bit integers. Keep Connect routing on canonical method paths.
- Freeze configuration and generated registration at the first serving or
  invocation boundary. Apply projection filters during registration.
  Preserve every registered native gRPC method.
- Keep idiomatic native registration and middleware APIs. Python is
  async-only. Check coroutine or async-generator shape at registration
  and dispatch. Rust extracts generated Tonic routes. TypeScript registers
  Protobuf-ES `DescService` and shares one HTTP core across Node and Fetch.
  Use an isolated descriptor pool for dynamic Python clients.

## Serving and security

- Authenticate before the projection reads a body. Treat HTTP headers as
  untrusted. Map reviewed metadata only, and carry verified identity in
  host-owned context. The TypeScript hook returns fresh `ContextValues`
  for each request. Keep its error handling and body-lifecycle tests on both
  hosts. See [host invariants](docs/runtime-stacks.md#host-invariants).
- Apply independent encoded byte limits to unary and streaming Connect
  inputs and outputs. Bound stream allocation before reading a payload.
  Keep one absolute HTTP deadline across parsing and execution. Propagate
  cancellation into handlers.
- MCP uses the shared tool catalog. HTTP accepts one JSON-RPC message per
  request. Return request-scoped SSE progress and a bounded terminal
  result through Streamable HTTP. Scope cancellation to the originating
  response and deadline. Keep host authentication, strict request
  metadata, Origin handling, and buffering tests at the boundary.
- Native gRPC retains every cardinality. Connect, MCP, and CLI project
  unary and server-streaming methods. Remote proxies register unary
  methods. Keep native reflection and lifecycle under the language's
  standard runtime.
- Use the public interceptor and protobuf APIs. Recover unexpected
  handler failures at the transport boundary. Keep cancellation distinct
  from application failure. Avoid leaking untrusted upstream metadata.

## Data contracts

- `proto/invariant/data/v1/schema.proto` is the shared logical IR. The
  compiler in `go/data` owns descriptor inference. Every language reads
  the same SchemaBundle. Target renderers and ecosystem value bridges
  consume that bundle.
- A committed bundle is the evolution registry. Preserve numeric field
  identities and storage names. Tombstone retired fields. Keep exact
  migrations for supported historical versions. Refuse incompatible
  presence, type, or refinement changes.
- Preserve logical precision, presence, cardinality, and field IDs in
  renderers. Diagnose representation limits. Validate annotated values at
  the writer boundary. Deployment, keys, indexes, file layout, and
  catalog operations belong to consumers. Lance uses the Arrow bridge.
- CDC uses the typed CloudEvents envelope and exact value model defined
  in [the CDC contract](docs/cdc.md). Keep connectors, offsets, and source
  operation policy outside that model.
- Consult the [data-schema reference](docs/data-schemas.md) before touching
  refinements, evolution, or target mapping.

## Verification and release

- Run `flox activate -- make validate` for the everyday gate. CI and releases use
  `flox activate -- make validate-full` with uncached Go tests. Run
  `make generate` refreshes committed generated output. Use
  `make security` and `make integration` for the supply-chain and live
  interoperability checks listed by `make help`.
- Test behavior and observable boundaries. A portable feature needs
  evidence in Go, Python, Rust, and TypeScript. Check `make parity`
  while changing the matrix and `make parity-release` before tagging.
  Keep language-specific host bridges and single build tools explicit.
- Keep dependencies in ecosystem manifests and locks. Keep toolchains in
  Flox. Bump the exact Go toolchain and `go.mod` together. Keep Arrow,
  Parquet, and Iceberg dependencies behind the data boundary. Keep
  PyArrow optional for Python RPC consumers.
- Preserve the protobuf breaking gate. A deliberate 0.x wire break
  requires an unreleased `### Breaking` entry and
  `INVARIANT_ALLOW_PROTO_BREAK=1` through its release. Use the
  [Makefile contract](MAKEFILE-CONTRACT.md) for tag guards.
- Distribute Invariant packages from Git. Maintain one root `VERSION`
  and one tag per release, including Rust codegen and TypeScript.
  Keep the registry publication guards and clean Git install tests.
  Validation floors and cache rules are defined in
  [the Makefile contract](MAKEFILE-CONTRACT.md#the-gate).
