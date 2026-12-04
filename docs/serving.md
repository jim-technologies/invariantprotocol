# Serve a protobuf service

[Build one descriptor image](../README.md#build-contract) and generate
bindings from it. Implement the generated service, register it with Invariant,
then mount the host you need.

## Register the implementation

These examples use the generated bindings for a `greet.v1.GreetService`
defined by the application. The application owns its business logic and
supplies the service implementation.

| Language | Constructor and registration | Native serving |
| --- | --- | --- |
| Go | `invariant.ServerFromDescriptor` and generated `RegisterGreetServiceServer` | `Serve(listener)` |
| Python | `Server.from_descriptor` and generated `add_GreetServiceServicer_to_server` | `grpc_server()`, then bind the aio server |
| Rust | `Server::from_descriptor` and generated `register_greet_service_server` | `grpc_routes()`, then add to Tonic |
| TypeScript | `Server.fromDescriptor` and `register(GreetService, implementation)` | `grpcServer()`, then bind grpc-js |

Go:

```go
server, err := invariant.ServerFromDescriptor("descriptor.binpb")
if err != nil {
    return err
}
greetpb.RegisterGreetServiceServer(server, greeter)
return server.Serve(listener)
```

Python:

```python
from invariant import Server
from greet_pb2_grpc import add_GreetServiceServicer_to_server

server = Server.from_descriptor("descriptor.binpb")
add_GreetServiceServicer_to_server(greeter, server)
app = server.asgi_app()
```

Use `async def` for unary Python methods and async generator methods for
server-streaming. For native gRPC, configure TLS, ports, and options on the
`grpc.aio.Server` returned by `grpc_server()`.

Rust:

```rust
let server = std::sync::Arc::new(
    invariant::Server::from_descriptor("descriptor.binpb")?
);
greet::register_greet_service_server(&server, greeter)?;
tonic::transport::Server::builder()
    .add_routes(server.grpc_routes())
    .serve("127.0.0.1:50051".parse()?)
    .await?;
```

Use the `invariant-protocol-codegen` build dependency to generate the Tonic
registration bridge. The [interoperability server](../rust/examples/connect_interop_server.rs)
shows a full implementation.

TypeScript:

```ts
import { Server } from "@jim-technologies/invariant-protocol";
import { GreetService } from "./gen/greet_pb.js";

const server = Server.fromDescriptor("descriptor.binpb");
server.register(GreetService, {
  greet(request) {
    return { message: `Hi ${request.name}` };
  },
});
const handler = server.fetchHandler();
```

Use generated Protobuf-ES descriptors with Connect-ES `ServiceImpl<T>`
implementations. `httpHandler()` fits Node HTTP. `fetchHandler()` fits
request/response hosts running on Node, including the
[Next.js adoption example](nextjs.md).

## Choose the host

| Surface | Boundary |
| --- | --- |
| Native gRPC | The language-native server owns listeners, credentials, and gRPC options. |
| Connect | `POST /{package.Service}/{Method}`. Unary accepts JSON or protobuf. Streaming uses `application/connect+json` or `application/connect+proto`. |
| MCP | JSON-RPC tools over stdio and `POST /mcp`. |
| CLI | Unary JSON and newline-delimited streaming responses. |
| Discovery | `GET /`, `GET /__invariant/tools`, and `GET /__invariant/descriptor.binpb`. |
| Probes | `GET /healthz` and `GET /readyz` report host readiness once built. |

Go exposes `HTTPHandler()`, Python exposes `asgi_app()`, Rust exposes
`projections::http::http_router`, and TypeScript offers the two hosts above.
Use your host's own drain and shutdown policy when mounting an adapter. Go
and Rust supply projection runners with configurable HTTP drain timeouts.
Python delegates HTTP shutdown to its ASGI host.

Configure shared interceptors, projection filters, and method limits before
registration or serving. Filters select optional projection entries. The
registered native service retains its own complete gRPC surface. The
[parity matrix](feature-parity.md#idiomatic-shape-mirror) lists exact API names.

Co-located application components can share a typed port and call its
implementation directly. Programs that need Invariant's validation or
interceptors can use the in-process `invoke` and `invoke_stream` equivalents
without opening a network connection.

## Call from the shell

After wiring the CLI projection into your executable, pass the fully qualified
service and method as separate arguments. `-r` accepts inline ProtoJSON or a
request file with a `.json`, `.binpb`, or `.pb` extension.

~~~sh
./greeter greet.v1.GreetService Greet -r '{"name":"Ada"}'
~~~

Use `--help` to list registered commands. Go, Python, and Rust provide CLI
writers that flush each stream message. TypeScript's `runCli` returns the
complete output string.

## MCP Streamable HTTP

Send one JSON-RPC message to `POST /mcp`. Set `Content-Type: application/json`
and advertise both `application/json` and `text/event-stream` in `Accept`.
Clients handle both response types. The supported modern `2026-07-28` tool
profile provides `server/discover`, `tools/list`, and `tools/call`.
Send the protocol version in the header and request metadata. `Mcp-Method`
and tool-call `Mcp-Name` must match the body. The supported handshake profile
`2025-11-25` remains available over HTTP and stdio. Its version is negotiated
with `initialize`. See the
[MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http).

The following call requests progress from a registered server-streaming tool
with `params._meta.progressToken`. Use a string or JavaScript-safe integer.

```sh
curl --no-buffer http://127.0.0.1:8080/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' \
  -H 'Mcp-Name: greet.v1.GreetService.StreamGreet' \
  --data-binary '{
    "jsonrpc": "2.0",
    "id": "call-1",
    "method": "tools/call",
    "params": {
      "name": "greet.v1.GreetService.StreamGreet",
      "arguments": {"name": "Ada", "count": 2},
      "_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "progressToken": "call-1"
      }
    }
  }'
```

SSE starts when a server-streaming tool with a progress token yields its
first message. Unary calls and failures before the stream starts return JSON.
SSE sends request-scoped `notifications/progress` counts and one final
JSON-RPC reply with the call ID. Its accumulated result uses the same limit
as buffered MCP. Closing the originating response cancels the work. Stdio
supports in-flight cancellation notifications. `/mcp` accepts only POST
and uses no session ID or replay cursor.

The MCP endpoint rejects requests with an `Origin` header by default.
Use host authentication and authorization before exposing discovery or
execution. Authenticated calls still traverse shared interceptors. See the
[Connect protocol reference](https://connectrpc.com/docs/protocol/) for
Connect stream envelopes.

## Protect the boundary

- Treat incoming HTTP metadata as untrusted. The default mapping allows
  tracing and request IDs. An explicit mapper cannot assign trusted
  authorization, tenant, principal, role, user, or internal metadata.
- Authenticate at the host boundary and pass verified identity through the
  native request context. For TypeScript's `contextValues` hook, return a
  fresh Connect `ContextValues` per request. The hook runs before body reads
  and before the Connect deadline begins.
- Configure independent encoded request and response limits for unary and
  streaming Connect calls. Each defaults to 16 MiB. A streaming limit is
  per message. MCP applies the server-wide encoded unary response limit to
  its accumulated result. Native gRPC has its own language-standard limits.
- The HTTP deadline uses one absolute `Connect-Timeout-Ms` budget across
  body parsing and dispatch. Once Connect streaming begins, terminal
  application errors use its end-stream envelope.
- Shared interceptors apply once on each projection, including native gRPC.
  Native-only gRPC interceptors apply to native serving. The optional
  Protovalidate adapters for Go, Python, and TypeScript report invalid
  inputs with field-specific `BadRequest` details.

## Call a remote service

Supply a caller-owned native gRPC client or channel for remote gRPC. Remote
HTTP ownership follows the language stack, as described in the
[runtime stack policy](runtime-stacks.md). Both adapters register unary
methods.

Canonical HTTP calls use the full Connect path, including content type and an
explicit body even for an empty request. Go, Python, and TypeScript can also
consume the primary `google.api.http` mapping. Application hosts own
outbound credentials and redirect policy.
