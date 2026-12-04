# Agents Guide

Notes for AI agents working on this codebase.

## What this project does

One protobuf definition → all protocols. Write a `.proto` file with comments, and Invariant projects your services into:

- **MCP** (Model Context Protocol) — AI agents discover and call your RPCs as tools
- **CLI** — humans and shell-based agents call RPCs from the terminal
- **HTTP** — Connect endpoints over the canonical gRPC method paths
- **gRPC** — native generated-service registration and language-standard serving
- **Data schemas** — annotated dataset roots compile once into a versioned
  logical bundle rendered as Arrow, Parquet, Iceberg, PostgreSQL, or
  ClickHouse; Lance/LanceDB consumes the Arrow projection directly, and
  explicit `--message` selection is the controlled-build override

The core idea: proto comments become tool descriptions, field comments become JSON Schema descriptions, enums become constrained choices. Zero glue code.

## Architecture

```
.proto (authored source)
  └─ buf build → descriptor.binpb
       ├─ buf generate → standard protobuf/gRPC bindings → application service
       │                                                    │
       ├─ invariant.Server ←──── generated registration ────┘
       │    └─ native gRPC / HTTP / MCP / CLI
       └─ invariant-schema → SchemaBundle
                              ├─ Arrow → Lance/LanceDB SDK
                              └─ Parquet / Iceberg / PostgreSQL / ClickHouse
```

The descriptor image is a compiled artifact, not a second authored contract.
Run normal code generation at build time from that exact image. Runtime
descriptor interpretation is for discovery, validation, reflection, dynamic
remote proxies, and optional projections; never generate application code at
runtime and never generate bespoke MCP/CLI/HTTP stubs.

Application repositories may generate `descriptor.binpb` in CI and leave it
untracked, but deployments must still embed or package the exact image used for
code generation. This Git-only framework repository intentionally commits its
reproducible descriptor fixtures and generated release artifacts, so building
the framework packages from Git does not itself require Buf or every generator;
`make verify-generate` enforces freshness.
`schema.binpb` is different again: it is committed evolution state carrying
stable identities and tombstones, not a disposable descriptor artifact.

Go, Python, Rust, and TypeScript implementations follow the same flow where
their runtime surface exists:

1. **Descriptor parsing** (`descriptor.go` / `descriptor.py`) — extract services, methods, messages, enums, and source comments from `FileDescriptorSet`
2. **Schema generation** (`schema.go` / `schema.py`) — convert proto message types to JSON Schema
3. **Service registration** — generated `Register<Service>Server` functions in
   Go, `add_<Service>Servicer_to_server` helpers in Python, generated Tonic
   registration helpers in Rust, and Protobuf-ES `DescService` registration in
   TypeScript are the local APIs. Idiomatic `connect_grpc` / `connectGrpc` and
   `connect_http` / `connectHttp` APIs register remote unary projections.
4. **Invoke dispatch** (`mcp.go:invoke` / `server.py:_invoke`) — proto-in/proto-out core with interceptor chain
5. **Projections** — boundary converters that translate each protocol's wire format to/from proto messages

Public discovery catalogs expose metadata snapshots only. Executable handlers,
generated descriptors, and mutable registration records remain server-owned;
clone caller-supplied descriptor bytes before retaining them. Every adapter
must resolve through the internal registry and shared dispatch chain rather
than accepting caller-fabricated tool records.

### Shape mirror, not literal mirror

Go, Python, Rust, and TypeScript share the same dispatch pipeline, but the
implementations are **idiomatic per language**. Python and TypeScript are async
end-to-end; Go is sync (goroutines + sync function signatures). Don't try to
keep them literally identical when the language idiom differs. Prefer
language-native patterns over forced symmetry.

`conformance/feature-parity.json` is the release contract. Every portable Core
feature needs idiomatic APIs and behavioral test evidence in Go, Python, Rust,
and TypeScript before a repository tag may ship. Use `make validate` for cached Go race tests and `make validate-full` for
uncached race tests. CI and `make release` run the full gate. Run `make parity` while
developing and `make parity-release` before tagging. Do not mark a row supported
merely because similarly named methods exist; metadata, statuses, deadlines,
cancellation, limits, lifecycle, locally generated message types, and method
identities are part of the behavior. Descriptor-only remote adapters may use
dynamic protobuf messages at their boundary.

Build-tool and ecosystem capabilities are different. The descriptor-to-
SchemaBundle compiler is implemented once and is available to every language;
duplicating it would create competing canonical mappings. A bridge such as
protobuf messages to `pyarrow.Table` or `pyarrow.RecordBatchReader` is
explicitly a Python ecosystem adapter, not a missing Rust or TypeScript server
feature.

### TypeScript

The TypeScript package in `typescript/` is a descriptor-driven Node runtime.
Its HTTP/RPC projection uses Connect-ES with generated Protobuf-ES descriptors.
`Server.register(service, implementation)` accepts the generated `DescService`
and its typed `ServiceImpl<T>`. Shared middleware uses Connect-ES `Interceptor`;
native gRPC uses grpc-js. Do not add parallel custom handler or interceptor
types.

`httpHandler()` (Node `IncomingMessage`/`ServerResponse`) and `fetchHandler()`
(WHATWG `Request`/`Response`) are thin hosts over one internal HTTP core built
only on Connect-ES public universal types and connect-node's public response
writer. Routing, limits, deadlines, MCP framing, cancellation, and error
envelopes live in that core; never duplicate them in a host. Both hosts take
the optional `contextValues` hook. It runs exactly once for every in-mount
request except `GET /healthz` and `GET /readyz`, before any body byte is read,
before the `/mcp` Origin, method, Accept, Content-Type, and protocol-version
checks, and before the `Connect-Timeout-Ms` deadline starts. Its failures are
HTTP status envelopes, never JSON-RPC errors, and the renderer never throws.
A hook's `InvariantError` goes through `ConnectError` like a handler's, so a
code outside `Code` becomes `unknown` and only Connect-shaped details remain.
Like Connect's own handlers, the renderer relays an application error's
metadata as headers, minus Connect's protocol headers and hop-by-hop headers,
and relays none from an error a Connect client parsed from an upstream
response. The hook must return a new Connect `ContextValues` for every request:
the core rejects a reused instance with `internal`, because sharing one leaks
principals and Invariant's private deadline key across requests. Neither
host cancels or destroys a request body it stops reading early, because the
response must still reach the client: the Node host resumes the request as soon
as the core stops reading, and the Fetch host stops draining after reaching a
256 KiB budget at a stream chunk boundary, like connect-node's limited
read-ahead, because a `request.clone()` tees the body and an
unbounded drain would buffer the whole upload into an unread clone; Next.js
closes a connection left with a longer remainder after its keep-alive timeout.
The Node host sends buffered replies before draining an unfinished upload.
If a streaming reply is ready while an HTTP/1.1 upload remains, it tells
connect-node to close the connection after writing. The Node host closes a
request target without an absolute path, which HTTP/2 admits and which would
otherwise extend `context.url`'s fixed origin, answers
`500` when Node rejects a response header that Fetch `Headers` accept, and sends
no body for `HEAD`. It settles on the response's `close` and never awaits
connect-node's response writer, whose promise does not settle; the Fetch host
keeps each in-flight `Request` referenced until cleanup, because undici links
`request.signal` through a weak reference. Both report a client disconnect as a
`canceled` `ConnectError`.

The Fetch host is a TypeScript host integration (the `fetch_http_host`
ecosystem row), not a Core feature. Next.js appears only as the documented
example in `docs/nextjs.md`: never add it as a dependency, peer dependency,
subpath export, or framework-specific option.

### Async-native Python (load-bearing)

Python is async-only; there is no sync-compat layer. Generated service
registration (`add_<Service>Servicer_to_server`) enforces the handler shape at
startup: a unary handler must be `async def` (or a callable whose `__call__`
is), checked with `inspect.iscoroutinefunction`; a server-streaming handler
must be an async generator function (`async def` with `yield`), checked with
`inspect.isasyncgenfunction`. A sync handler, or a coroutine-shaped streaming
handler, is rejected with `TypeError`. Dispatch checks the shape again on
every call, which also covers a terminal substituted by a shared interceptor:
the unary terminal must return an awaitable, and the stream terminal may
return an async iterator directly or an awaitable that resolves to one;
anything else fails that call with an `INTERNAL` `InvariantError` whose cause
is the `TypeError`. Interceptors must be standard async
`grpc.aio.ServerInterceptor` instances. All projections (HTTP/MCP/gRPC/CLI)
and remote clients (`connect_grpc`, `connect_http`) are async.

- HTTP projection is an ASGI app served by uvicorn. Users mount it on their own ASGI app via `Server.asgi_app()`.
- gRPC projection uses `grpc.aio.server`.
- MCP reads stdin via `asyncio.StreamReader`.
- HTTP client (`HTTPDynamicHandler`) uses `httpx.AsyncClient`.
- `Server.serve_projections(...)` runs optional HTTP/MCP/CLI tasks with a
  cancellation cascade. Native gRPC is built once with `grpc_server()`; callers
  add ports/credentials and start the returned `grpc.aio.Server`.
- Generated local handlers receive a `grpc.aio.ServicerContext`-compatible
  context on every projection. HTTP invocation metadata is an explicit
  tracing/request-ID allowlist; never pass arbitrary authorization, tenant,
  principal, or role headers through. Stdio MCP and CLI contexts carry no
  caller metadata.
- Build one isolated `DescriptorPool` from the supplied FileDescriptorSet for
  dynamic remote proxies. Do not reintroduce `descriptor_pool.Default()` or
  generated-module import-order coupling on those paths.

### Programmatic invocation

Every runtime exposes idiomatic `invoke` and `invoke_stream` forms for dispatch
without binding a projection. These are useful for in-process callers and
tests, but they still freeze registration and use the shared dispatch chain.

### Canonical identities and JSON

Use `package.Service.Method` for projection tool names, CLI lookup, MCP
`tools/call`, and programmatic invocation. Never reintroduce short
`Service.Method` aliases: two protobuf packages may legitimately use the same
short service name. Native gRPC, Connect, interceptor, and context method paths
remain `/{package.Service}/{Method}`.

Every JSON boundary emits canonical ProtoJSON. Schema properties and response
objects use each field's descriptor `json_name`; 64-bit integer values use
decimal strings; non-finite floats use the standard string spellings; and
well-known types keep their ProtoJSON shapes. Parsers may retain protobuf's
standard acceptance of source field names, but emitted projection JSON and
tool schemas must not force snake_case source names.

### Graceful shutdown

Go's native lifecycle is `Server.Serve(net.Listener)` plus `GracefulStop()` or
`Stop()`. Python returns one caller-bound `grpc.aio.Server`; TypeScript returns
one caller-bound grpc-js `Server`; Rust exposes registered Tonic routes for the
caller's `tonic::transport::Server`. Optional projection runners must not own a
second native gRPC listener.

### Canonical data schemas

`proto/invariant/data/v1/schema.proto` is the language-neutral IR. There is one
descriptor compiler in `go/data`; Python, Rust, and TypeScript decode the same
generated bundle rather than reimplementing protobuf inference. Target
renderers live in isolated
`go/data/{arrow,parquet,iceberg,postgres,sqlite,clickhouse}` packages, and
`go/cmd/invariant-schema` is the build-time CLI.

Python's optional data surface maps a bundle dataset to `pyarrow.Schema` and
matching generated protobuf messages to either an eager `pyarrow.Table` or a
lazy, row-bounded `pyarrow.RecordBatchReader`; standard PyArrow owns Parquet
file writing. The SchemaBundle remains the mapping and evolution authority. Do
not infer a second schema independently from Python descriptors or arbitrary
dictionaries.

Protobuf is the only authored logical contract, not a physical storage format.
Messages marked `(invariant.data.v1.dataset)` are discovered when the compiler
is run without `--message`; explicit names remain a root-selection override.
Portable field annotations refine string carriers to decimal/UUID and bytes to
an exact width. `fixed_list` refines a non-map repeated `float` or `double` to
an exact cardinality from 1 through 2,147,483,647; it cannot be combined with
an element semantic refinement. Refined singular carriers require explicit or
oneof presence, repeated semantic refinements apply per element, and maps are
not refined. The existing output bundle is derived evolution state: while the
dataset full name remains stable, numeric protobuf paths retain active IDs and
field storage names. Every removed nested/list/map ID is tombstoned, and reuse
or a type/presence/refinement change on an active ID fails. A fixed-list
dimension is part of logical shape: change it only by reserving the old field
number/name and adding a new field. Never delete or hand-edit history to make a
schema change pass.

Annotations declare a logical value domain; they do not validate runtime
message values. Python's `arrow_table()` and
`arrow_record_batch_reader()` enforce canonical decimal/UUID text, fixed byte
width, and exact fixed-list length. Omitted and empty fixed lists are invalid;
never synthesize a zero vector. Every other writer must enforce the same
domain at its own boundary rather than assuming the option is a validation
interceptor. Conversion failures name the canonical dataset/field path.
Before reading values, both Python value APIs compare the generated message
descriptor's exact Invariant field refinements with SchemaBundle; a removed or
changed decimal, UUID, fixed-byte, or fixed-list option is schema drift, even
when the protobuf carrier type did not change. The reader is single-pass and
lazy: schema diagnostics are eager, while descriptor and value failures occur
when the affected batch is pulled. Its configurable size is a row bound, not a
byte or sink-transaction guarantee. Input resource ownership stays with the
caller rather than becoming a custom reader-lifecycle abstraction. Resolve
populated `Any` values through their message's descriptor pool so code
generated from an isolated `descriptor.binpb` remains self-contained. Arrow
tables and Arrow IPC preserve zero-field message row counts; PyArrow 26 Parquet
does not. Document that limitation rather than inventing a hidden physical
column or writer. Incremental Parquet row-group size and IPC batch framing
cannot exceed the emitted reader batch, so consumers may raise `batch_size`
for narrow schemas after measuring the memory/layout tradeoff.

Renderers emit a diagnostic per logical node. Do not silently collapse maps,
unsigned values, enum numbers, temporal precision/range, or recursive types.
Parquet schemas must be produced and tested through the official Arrow bridge,
with `PARQUET:field_id` metadata for real and synthetic fields. Iceberg IDs are
globally unique across struct fields, list elements, and map key/value fields.
Iceberg schemas target format v3: implicit scalar/enum and repeated/map fields
carry protobuf-compatible initial/write defaults, while protobuf `required`
fields are rejected because historical rows have no safe missing value.
PostgreSQL emits desired-state DDL directly for Atlas; do not introduce HCL as
an intermediate source. SQLite also emits desired-state DDL from the same
bundle; its exact value representations and diagnostic limits are recorded in
`docs/sqlite-schema.md`. This is a build tool, not four runtime implementations.

Arrow maps fixed lists to native `FixedSizeList`. Parquet's physical LIST and
Iceberg's list do not enforce cardinality, so both emit explicit widening
diagnostics and require writer-side bundle validation; Iceberg uses an optional
list with no invented default. PostgreSQL adds an exact length check only for a
top-level JSONB fixed list and diagnoses nested non-enforcement. ClickHouse
uses `Array(T)` with an exact length check and no empty default.

ClickHouse emits only column and constraint declarations, never a table engine
or physical layout. Optional scalar-like fields use `Nullable(T)`. Optional
composites use `Tuple(present Bool, value T)` because stable ClickHouse does not
support nullable arrays/maps and nullable tuples remain beta. Required fields
use the same wrapper plus a presence check. Oneofs use an explicit
`__invariant_oneof_<oneof>_case Int32` discriminator containing `0` or the
selected protobuf field number. Every member also uses
`Tuple(present Bool, value T)`, with checks requiring both representations to
agree, so the synthetic discriminator is not the sole source of presence. The
`__invariant_` prefix is renderer-owned. Quote committed storage names without
normalizing them.

The ClickHouse-to-Iceberg model is a structural publishing plan over the
existing sibling schemas, not an ingestion runtime or direct catalog bridge.
Keep presence separate from values so optional composite rows never require
beta `Nullable(Tuple)`. The UInt64/fixed64 boundary must remain the checked,
exact `accurateCast(value, 'Decimal(20, 0)')`; never pass through Float64 or
Int64. Carry fixed-list length in the plan so a publisher can enforce the
canonical shape before projecting into Iceberg's unconstrained list.

Lance/LanceDB is an Arrow ecosystem consumer, not another renderer or CLI
target. The Python bridge must hand its native `FixedSizeList` schema and
arrays directly to LanceDB without application-side casts. Large inputs use
the standard `RecordBatchReader` with schema-first table creation followed by
one `add(reader)` call rather than an Invariant-specific ingestion abstraction
or one insert per Arrow batch. The Lance SDK owns
Lance manifests, fragments, data files, indexes, primary keys, MemWAL/LSM
policy, compaction, object-store credentials, and namespace/catalog behavior.
Do not add any of those to SchemaBundle or implement a Lance file writer.
Repository qualification pins LanceDB 0.41.0 and PyArrow 26.0.1. LanceDB
exposes `RTEWriteSpec` publicly. RTE and MemWAL lifecycle qualification requires
separate coverage through stable public SDK APIs. The release widens a
persisted `FixedSizeList` value child to
nullable and drops its custom metadata while retaining the dimension,
top-level nullability, and top-level field metadata. The Python Arrow value
APIs must enforce the canonical non-null child domain before writes, and
SchemaBundle, never a reopened Lance schema, remains the identity and tombstone
registry.
Arrow maps require application-owned Lance data storage format 2.2 instead of
the 2.1 new-table default. LanceDB also rejects NaN vector values by default;
retain that fail-closed policy rather than silently choosing drop/fill/null
behavior.

The committed SchemaBundle—not an Arrow IPC projection—is the evolution
registry. Arrow-Go v18 preserves the map shape but does not round-trip custom
metadata attached specifically to map key/value children through IPC. Direct
bundle-to-Parquet rendering retains those child IDs and is covered end to end;
do not chain Parquet generation through the emitted Arrow IPC artifact.

Invariant repository policy assigns `51974` from Protobuf's
organization-internal range to its aggregate data options; it is not globally
registered. MessageOptions and FieldOptions have separate number spaces; do not
allocate additional numbers for new portable semantics. The compiler must
reject foreign reuse visible on either extendee within a supplied descriptor
image. Dataset roots become append-only after the first bundle is committed;
reachable extension ranges and normalized storage-name collisions must fail
compilation. Keys, indexes, partitions, table placement, migrations, file
writes, and catalog commits remain downstream policy.

Go, Python, Rust, and TypeScript bundle readers reject unknown IR or mapping
versions by default. Raw generated messages remain wire types, not permission
to interpret a newer mapping with older code.

SchemaBundle IR v4/mapping v3 carries fixed-list cardinality in addition to
v3's compiler-owned storage-name provenance. All readers automatically migrate
the exact v3/mapping-v2 pair while rejecting unknown fields and every other
version pair; `invariant-schema migrate` rewrites it deterministically. Once a
released bundle carries real identities or tombstones for consumers, do not
bump its accepted version and abandon that history; ship an explicit artifact
migration before changing the compiler's required version.

## Convention over configuration

- We do NOT support extensive configurability. Support common use cases well.
- Don't add feature flags, options structs, or builder patterns for hypothetical needs.
- If something works for 95% of cases, ship it. Don't add a knob for the other 5%.
- **Cut before you add.** When a feature path doesn't pull its weight, drop it. The framework should always be getting smaller relative to its capability surface.

## Stack stance

- **gRPC-driven, protobuf-driven.** This is the design center. Connect-Web for browser clients, gRPC for service-to-service, MCP for AI agents, CLI for shell. There is no first-class REST surface — REST routes are only consumed (via `connect_http` proxying) and never served.
- **Modern-forward.** Pick one format and update tests with it: Connect-style
  errors are lowercase and unwrapped, protobuf HTTP bodies use
  `application/proto`, and Python is async-only.

## Code style

- **No micro-optimizations.** Generated registration and proxy setup cache typed
  request/response factories. A binary marshal/unmarshal conversion is justified
  only where concrete generated and dynamic message types must cross; don't add
  similar optimizations without a measured need.
- **No unnecessary abstractions.** Three similar lines of code is better than a premature helper function.
- **Tests should test behavior, not properties.** Consolidate granular property-check tests into comprehensive behavior tests. A single `TestParseServices` that checks name, comment, methods, and types is better than 5 separate tests each checking one field.
- **Error handling should be practical.** Don't add validation for things that can't happen. Trust internal code paths.

## Things to know

### Go native and projected serving
`Server.Serve(listener)` owns the canonical native gRPC lifecycle. Pass ordinary
`grpc.ServerOption` values to `ServerFromDescriptor` or `ServerFromBytes`.
`ServeProjections(ctx, ...)`
runs optional projections in parallel; the first completion cancels the others
and waits for their shutdown. The HTTP projection drains in-flight requests for
up to `SetHTTPShutdownTimeout` (5 s by default), with a context derived from
`ctx` minus its cancellation, then closes what is still open. Rust's runner has
the same bound through `Server::set_http_shutdown_timeout` (unbounded by
default) and aborts, rather than detaches, the connection tasks still open.

Generated service registration and configuration freeze when native serving or
projection execution begins. Because `grpc.ServiceRegistrar` cannot return an
error, a late generated registration panics deterministically. Register services,
filters, shared interceptors, HTTP limits, and metadata mappers before serving.

Use generated `Register<Service>Server` functions, `Serve(listener)`,
`ConnectGRPC`, and grpc-go's `grpc.UnaryServerInterceptor` and
`grpc.StreamServerInterceptor` types directly. `HTTPHandler()` returns one
`http.Handler`. Do not reintroduce reflection-based Go registration, port-owning
gRPC projections, alternate lifecycle spellings, or Invariant-specific stream
and interceptor aliases.

Constructor `grpc.ServerOption` interceptors apply only to native gRPC. Explicit
`Use` / `UseStream` grpc-go interceptors apply once to every projection, including
native gRPC; registering the same function in both places intentionally runs it
twice.

### MCP protocol compliance
MCP uses JSON-RPC 2.0 with `2025-11-25` on stdio and both `2025-11-25`
and `2026-07-28` on HTTP. Key rules:
- Requests without `id` are notifications — no response
- Parse errors return a response with `null` id and error code `-32700`
- Method not found returns error code `-32601`
- Initialize requests require string `protocolVersion`, object `capabilities`,
  and `clientInfo` with string `name` and `version`; unsupported requested
  versions negotiate to `2025-11-25` for the initialize handshake.
- Portable numeric request IDs are integers in the JavaScript-safe range
  `-(2^53-1)` through `2^53-1`; use strings for larger identifiers.
- Stdio sessions track in-flight calls for `notifications/cancelled`.
- `POST /mcp` is stateless: cancellation and deadlines are scoped to that
  request, and a separate cancellation POST cannot target an earlier POST.

### Include/Exclude filtering
All four runtimes support idiomatic include/exclude globs for optional
projection catalogs: `Include` / `Exclude` in Go, `include` / `exclude` in
Python and Rust, and `include` / `exclude` in TypeScript. Go, Python, and
TypeScript accept multiple patterns; Rust accepts one pattern per call and
returns a `Result` because configuration may already be frozen.
- Environment variables: `INVARIANT_INCLUDE`, `INVARIANT_EXCLUDE` (comma-separated)
- `*` matches any characters including dots
- Exclude is applied after include
- Configure filters before generated or proxy registration; they
  determine which methods enter the projection catalog at registration time.
- The complete generated native service remains registered. Filters never make
  native methods uncallable.

### HTTP is Connect-only
The HTTP projection serves only the canonical Connect route:
`POST /{package.Service}/{Method}`. Unary bodies use `application/json` or
`application/proto`; streaming uses the Connect streaming content types. There
is no server-side `google.api.http` REST routing. Go, Python, and TypeScript
remote HTTP clients may consume the primary annotation; the portable remote
HTTP contract is the canonical Connect method path. A remote client on that
path always sends its codec `Content-Type` and a body (`{}`, or zero protobuf
bytes with `Content-Length: 0`), even for an empty message: Connect servers,
Invariant's own included, answer 415 to a unary request without one.

HTTP request headers are untrusted. The default mapper forwards only tracing and
correlation values; a custom `HTTPMetadataMapper` still cannot assert authorization,
tenant, principal, role, user, protocol, or `invariant-internal-*` metadata.
Authenticate in enclosing HTTP middleware. Do not turn a caller-controlled
header into trusted identity metadata. TypeScript's `contextValues` hook is that
enclosing middleware: it verifies credentials from the raw host request and
returns the `ContextValues` that handlers read as `context.values`. Never feed
it from `HttpMetadataMapper` output, and never copy its values into headers or
metadata.

### HTTP error format
Connect-style envelope only: `{"code": "invalid_argument", "message": "...", "details": [...]}`. Lowercase code, no wrapper, no toggle. The `connect_http` client parses the same canonical format.

### Tool catalog and descriptor endpoints
- `GET /` and `GET /__invariant/tools` → `{"tools": [...]}` (same shape as MCP `tools/list`).
- `GET /__invariant/descriptor.binpb` → raw FileDescriptorSet bytes for tooling.

### Health probes
- `GET /healthz` and `GET /readyz` → `{"status":"ok"}`. Always 200 once the
  HTTP handler is built — registration is synchronous, so by the time we
  answer requests we are ready. Don't gate on app-level health (no liveness
  signal hooks); users wanting that can register their own service.
- No gRPC `grpc.health.v1.Health` service is synthesized. Register the
  ecosystem's generated health service when needed; include it in the runtime
  descriptor image in runtimes that require descriptor agreement. Go's
  `grpc.ServiceRegistrar` also accepts infrastructure services absent from the
  projected descriptor.

### Panic / exception recovery
- Go: the shared unary and stream interceptor terminals install a `defer recover()` that
  converts panics into `codes.Internal` status errors so a single goroutine
  bug can't crash the server. The wrapped error names the method path for
  triage.
- Python: every projection wraps dispatch exceptions and normalizes them
  through `as_invariant_error`. HTTP/Connect emits the canonical Connect error
  envelope, native gRPC emits a gRPC status, and MCP and CLI map the normalized
  error at their own transport boundaries. Mid-stream HTTP raises land in the
  Connect end-stream envelope with the original code preserved.
  `asyncio.CancelledError` intentionally **propagates** from `mcp_call_tool`
  instead of being swallowed into a "cancelled" response — that lets the stdio
  task scheduler clean up cancelled requests without a response (MCP spec) and
  lets `asyncio.timeout` in the HTTP path convert cancellation to
  `deadline_exceeded`.
- Rust: the typed shared terminal wraps the entire chain in
  `AssertUnwindSafe(...).catch_unwind()` — panics become `Code::Internal`
  status errors with the panic message and method path.

### Rust native gRPC
Generated Tonic clients, traits, codecs, requests, responses, and status
trailers are the native surface. `Server::grpc_routes()` freezes and extracts
the registered routes, including reflection from the exact descriptor image,
for a caller-owned `tonic::transport::Server`. Do not restore a hand-written
gRPC frame parser or a port-owning native projection.

### Resource limits
- Every runtime gives HTTP unary request, encoded unary response, streaming
  request message, and encoded streaming response message independent 16 MiB
  defaults. Exceeded → `resource_exhausted`. The idiomatic per-method config
  overrides each limit for one full gRPC method. Zero resets a server-wide
  limit to the default and makes a per-method value inherit; negative values
  are rejected where the host integer type permits them.
- Connect streaming request framing is inspected before payload allocation, so
  a forged size won't allocate a giant buffer. Streaming response limits apply
  per message, not to the lifetime of a stream.
- Native receive/send limits remain ordinary grpc-go, grpcio, Tonic, or
  grpc-js controls. They do not govern standalone HTTP JSON bytes.
- `POST /mcp` is one buffered JSON-RPC response and uses the server-wide HTTP
  unary response limit. Streamed tool chunks are counted while they are
  collected so an unbounded source cannot grow memory indefinitely. Per-method
  overrides apply to canonical Connect routes, not to this aggregate MCP route.
- `Connect-Timeout-Ms` is honored on every HTTP path: unary, streaming, and
  the `/mcp` JSON-RPC transport. The header is a positive integer of at most
  ten ASCII digits; malformed values return `invalid_argument`. The one
  absolute deadline covers body reading, decoding, and application work. On
  streaming, a deadline that expires after the response starts is delivered in
  the end-stream envelope rather than changing the HTTP status.

### gRPC reflection
Go, Python, and TypeScript register reflection on their one native server.
Rust's `grpc_routes()` includes the conventional Tonic reflection service.
Keep reflection enabled in documented native deployments.

### Validation
Go `Validation` / `ValidationStream`, Python `validation`, and TypeScript
`validation` are opt-in maintained Protovalidate adapters. Python uses one
standard `grpc.aio.ServerInterceptor`; TypeScript uses one Connect-ES
`Interceptor`; both cover unary and streaming. Failures short-circuit with
`invalid_argument` plus field-level `BadRequest` details. Rust remains
explicitly unavailable until there is a maintained ecosystem adapter.

### Performance targets
Use `go/benchmarks_test.go` and `python/bench/bench.py` as the current reference.
Go generated registration precomputes typed request factories, so the HTTP
request path must not rebuild descriptor registries or discover handler types
per call. Never call `protodesc.NewFiles` on a request path.

### Proto descriptor requirement
`buf build -o descriptor.binpb` — Buf 1.72 includes source info by default. Do
not pass `--exclude-source-info`, or comments won't be available for tool
descriptions. Then run `buf generate descriptor.binpb` so generated bindings
and runtime projections are derived from the exact same compiled graph.

## Running

```bash
flox activate
make generate        # regenerate proto stubs and descriptor artifacts
make build           # build every language package and command
make validate        # everyday gate with cached Go coverage and race tests
make validate-full   # same checks with uncached Go tests
make security        # secrets, integrity, and vulnerability checks
make integration     # Local LanceDB plus Git/Connect and Docker-backed PostgreSQL/ClickHouse
make parity-release  # strict portable-feature gate before one root tag
make release         # maintainers: create and push the vX.Y.Z tag after CI passes on main
```

## Dependency boundaries

The root `VERSION` is the release version for every language package. CI checks
that package metadata and runtime version constants stay synchronized.
Releases use one repository tag, `vX.Y.Z`; do not create new language-prefixed
tags.
The release commit sets `VERSION` and renames the unreleased `CHANGELOG.md`
section to `## vX.Y.Z`. Push it to `main`, wait for its CI gate, then run
`make release`: after its guards (clean tree, `HEAD` on `origin/main`, the
first changelog heading equal to `VERSION`, tag absent) and the release-only
checks it creates the annotated tag and pushes it. Do not tag by hand. Tag
pushes rerun the same gate; the scheduled audit workflow verifies clean Git
installs and can be dispatched on demand.
A deliberate 0.x protobuf break needs both a `### Breaking` entry in the
unreleased `CHANGELOG.md` section and `INVARIANT_ALLOW_PROTO_BREAK=1` (the
repository variable in CI) until its release is tagged; remove the variable
afterwards, or the next gate refuses it. Never weaken
`scripts/check_breaking.sh` to let a break through.

Invariant-owned packages are distributed only from Git. Do not publish them to,
or document installation from, PyPI, the npm registry, crates.io, or another
language registry. Release documentation may use the shared root tag;
production installations may use each tool's full-commit revision syntax. Keep
registry guards enabled where the ecosystem supports them (`private: true` for
npm and `publish = false` for Cargo, plus the `Private :: Do Not Upload`
Python classifier). Repository policy and the absence of publication
automation remain additional guardrails. Keep the clean Git-install check for
all four language packages in the scheduled audit workflow.

Dependency roots and lockfiles:

- **`.flox/env/manifest.toml`** — language toolchains and CLI tools:
  `python3`, `uv`, `go`, `nodejs`, `buf`, `protoc`, `protoc-gen-go`,
  `protoc-gen-go-grpc`, the Rust toolchain group (`rustc`, `cargo`, `clippy`,
  `rustfmt`) with `cargo-llvm-cov`, `llvm` (matching rustc's LLVM for
  coverage), and `rust-analyzer`, `gcc` (libstdc++ for native Python wheels),
  the linters `golangci-lint`, `ruff`, `actionlint`, and `shellcheck`, the
  audit tools `gitleaks`, `cargo-audit`, and `govulncheck`, and `atlas`. Flox
  installs the exact Go release `go.mod` declares (`go_1_27` 1.27.4), and
  `make validate` fails when the two differ or when the manifest sets
  `GOTOOLCHAIN`, so no toolchain is downloaded at run time. Bump both together
  once the Flox catalog carries a new Go patch. The manifest pins Python
  at 3.14.10, `buf` at 1.75.0, `nodejs` at 26.13.1, `uv` at 0.13.10, and the
  Rust toolchain group at 1.98.1 (the crates declare `rust-version = "1.97"`);
  `.flox/env/manifest.lock` records the resolved build of every tool.
- **`python/pyproject.toml` + `python/uv.lock`** — every Python runtime and dev
  dep, including pytest-cov. `uv run` resolves against this, and every `uv run`
  in the Makefile and `scripts/` passes `--locked`, so a lock that no longer
  matches `pyproject.toml` fails the gate instead of being rewritten by it.
  PyArrow belongs in the optional `data` extra and the dev test group;
  importing the core RPC package must not import PyArrow. LanceDB is a pinned
  development qualification dependency, not an Invariant runtime dependency.
- **`go.mod` + `go.sum`** — every Go dep. The root module keeps Go packages in
  `go/` while allowing one repository-wide `vX.Y.Z` release tag. Consumers run
  `go get github.com/jim-technologies/invariantprotocol/go@vX.Y.Z` and import
  that package path; their `go.mod` records the root module
  `github.com/jim-technologies/invariantprotocol`. Never recreate a nested Go
  module or new `go/vX.Y.Z` tags. Apache Arrow/Parquet and Iceberg dependencies
  belong only to the isolated data-renderer packages; the ClickHouse renderer
  uses the standard library and the existing Iceberg model. Do not pull data
  dependencies into the RPC runtime package.
- **`rust/Cargo.toml` + `rust/Cargo.lock`** — the Rust runtime and codegen
  workspace. Commit the lockfile and use `--locked` in integrity checks.
- **`package.json` + `package-lock.json`** — every TypeScript runtime and dev
  dep, including Biome and Vitest V8 coverage. TypeScript source remains in
  `typescript/`; `npm ci` resolves from the repository root.

The data integration includes an unconditional local LanceDB lifecycle plus
pinned PostgreSQL 18.4 and ClickHouse Docker images. It verifies native Arrow
fixed-list handoff through standard row-bounded readers, representative
canonical and refined Arrow value round trips,
create/append/reopen/index/search/merge/optimize behavior, generated
desired state, ClickHouse declarations, constraints, and the exact UInt64 and
UInt32/timestamp conversion expressions; it is not a production file writer,
DDL application, or publishing API. Run the Lance-only boundary with
`flox activate -- make lance-integration`.

CI (`.github/workflows/ci.yml`) runs everything inside `flox activate`, so contributors and CI hit the same toolchain by construction.

## Streaming

Unary and server-streaming RPCs are projected across all four surfaces.
Client-streaming and bidi methods remain fully available on native generated
gRPC services, but are intentionally omitted from HTTP, MCP, CLI, and remote
proxy projection catalogs.

- **Handler shape (Go)**: implement the generated server interface, including
  `func(*Req, grpc.ServerStreamingServer[Resp]) error`, and register it with
  the generated `Register<Service>Server` function.
- **Handler shape (Python)**: `async def Method(self, request, context)` declared
  as an async generator (`yield response`). Implement the complete generated
  servicer and register it with `add_<Service>Servicer_to_server`. Registration
  rejects a coroutine function (`async def` without `yield`) and any sync
  handler with a `TypeError` so the mismatch is caught at startup.
- **Wire formats**:
  - gRPC: native server-streaming (`grpc.StreamDesc`).
  - HTTP: Connect streaming envelopes (`application/connect+json` for
    text, `application/connect+proto` for binary). Plain `application/json`
    on a streaming endpoint is rejected — Connect splits unary and streaming
    content types intentionally. End-stream envelope is always JSON (Connect
    spec) regardless of the message content type.
  - MCP: each emitted message becomes a text block in the `content` array.
    Errors mid-stream surface as `isError` with the chunks already emitted
    plus a trailing error text block.
  - CLI: chunks use newline-delimited JSON. Host-facing writers may flush each
    chunk; string-returning test helpers buffer by contract.
- **Shared middleware**: Go uses the separate standard `Use` / `UseStream`
  grpc-go types; Python uses one standard `grpc.aio.ServerInterceptor` through
  `use`; Rust uses `use_shared_unary` / `use_shared_stream`; TypeScript uses one
  Connect-ES `Interceptor` through `use`. First registered is outermost.
- **Proxying**: remote gRPC and HTTP registration skips streaming methods.

## MCP Streamable HTTP transport

The HTTP projection also serves the MCP `2025-11-25` tool-server subset at
`POST /mcp`. Clients must advertise both JSON and SSE in `Accept`. Initialization
may omit `MCP-Protocol-Version`. Subsequent requests send the exact supported
version. Notifications and client responses return an empty `202 Accepted`.
`GET /mcp` returns `405`, and an `Origin` header is rejected with `403`. Use the
same tool registry and dispatch helper for HTTP and stdio.
All runtimes can respond with request-scoped SSE progress and one terminal
JSON-RPC response. The caller opts in with `params._meta.progressToken` on a
server-streaming tool call. Calls without a progress token use buffered JSON.
The `2026-07-28` HTTP profile validates the protocol version, method, and tool
name headers against the request body before dispatch. It serves
`server/discover`, `tools/list`, and `tools/call` with per-request metadata.

## Intentional scope boundaries

- Full `connect_http` client path-template grammar beyond `{field}`, `{field=*}`, `{field=**}`
- `connect_http` client selection among `additional_bindings`
- Client-streaming and bidi projections (native generated gRPC supports them)
- Rust `google.api.http` transcoding for the remote HTTP client; its portable
  path currently uses canonical Connect routes
- Go-native protobuf-record to Arrow conversion and framework-owned data-file writing
- Lance manifests/fragments/files, vector-index policy, primary-key policy,
  MemWAL/LSM configuration, compaction, credentials, and namespace operations
- Iceberg catalog commits, partition policies, and table migration/application
- ClickHouse engines, sorting/partition keys, TTLs, codecs, indexes,
  projections, storage policies, ingestion, and direct Iceberg publication
- Relational keys, indexes, normalization, and SQL dialects beyond PostgreSQL,
  SQLite, and ClickHouse
- Framework packages or subpath exports for the TypeScript Fetch host, and
  Edge, Deno, Bun, or Workers qualification; it targets the Node.js runtime
- Per-caller tool visibility in `tools/list` and the tool catalog
