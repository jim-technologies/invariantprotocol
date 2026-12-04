# Serve a protobuf service

Build one descriptor image and generate bindings from it. Register the
generated service once and mount it through the host you need.
[Build the contract](../README.md#serve-a-contract)

## Register the implementation

These examples assume an application-defined `greet.v1.GreetService`.
The generated service wraps the application's business logic.

| Language | Constructor and registration | Native serving |
| --- | --- | --- |
| Go | `invariant.ServerFromDescriptor` and generated `RegisterGreetServiceServer` | `Serve(listener)` |
| Python | `Server.from_descriptor` and generated `add_GreetServiceServicer_to_server` | `grpc_server()`, then bind the aio server |
| Rust | `Server::from_descriptor` and generated `register_greet_service_server` | `grpc_routes()`, then add to Tonic |
| TypeScript | `Server.fromDescriptor` and `register(GreetService, implementation)` | `grpcServer()`, then bind grpc-js |

### Go

```go
server, err := invariant.ServerFromDescriptor("descriptor.binpb")
if err != nil {
    return err
}
greetpb.RegisterGreetServiceServer(server, greeter)
return server.Serve(listener)
```

### Python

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

### Rust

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

### TypeScript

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

Register generated Protobuf-ES descriptors with Connect-ES
`ServiceImpl<T>` implementations. Use `httpHandler()` for Node HTTP and
`fetchHandler()` for WHATWG Request and Response hosts on Node.
[Next.js App Router](nextjs.md)

## Choose the host

| Surface | Boundary |
| --- | --- |
| Native gRPC | The language-native server owns listeners, credentials, and gRPC options. |
| Connect | `POST /{package.Service}/{Method}`. Unary uses `application/json` or `application/proto`. Server streams use `application/connect+json` or `application/connect+proto`. |
| MCP | JSON-RPC tools over stdio or `POST /mcp`. |
| CLI | Unary ProtoJSON and newline-delimited ProtoJSON streams. |
| Discovery | `GET /` and `GET /__invariant/tools` return the catalog. `GET /__invariant/descriptor.binpb` returns the descriptor. |
| Probes | `GET /healthz` and `GET /readyz` show that the projection host is responding. |

Set projection filters before registration. Configure middleware and limits
before creating or using the host. Native gRPC retains every cardinality of
the registered service. The HTTP adapters follow the enclosing host's
shutdown policy. Go and Rust also provide projection runners with
configurable HTTP drain timeouts.

Use the in-process invocation APIs when a caller needs shared validation
or interceptors without a network hop. [Runtime API matrix](feature-parity.md#idiomatic-shape-mirror)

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
Handle both response types.

| Profile | How to start a call |
| --- | --- |
| `2026-07-28` HTTP | Use `server/discover`, `tools/list`, or `tools/call`. Send `MCP-Protocol-Version` in the header and the matching version and client capabilities in `params._meta`. Mirror the method in `Mcp-Method` and the called tool name in `Mcp-Name`. |
| `2025-11-25` HTTP or stdio | Negotiate with `initialize`. Send `MCP-Protocol-Version: 2025-11-25` on subsequent HTTP requests. |

Both HTTP profiles are stateless and accept POST on `/mcp`.
[MCP Streamable HTTP specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)

This example assumes a registered `StreamGreet` method with a string
`name` and an integer `count`. Use a string or JavaScript-safe integer as
the progress token.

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

An eligible call starts SSE when the tool yields its first message. Unary
calls and errors before SSE starts use JSON. SSE sends
`notifications/progress` counts and one final JSON-RPC reply with the
call ID. The final reply carries the accumulated tool output under the
same byte limit as buffered MCP. A client disconnect cancels outstanding
work. Stdio uses cancellation notifications for in-flight calls.

The MCP endpoint rejects requests with an `Origin` header. Authenticate
in the enclosing host before admitting discovery or tool calls. Use a
streaming-capable host and proxy for SSE. Connect server streaming uses
its own message and end-stream envelopes.
[Connect protocol](https://connectrpc.com/docs/protocol/)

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

Canonical HTTP calls use the full Connect path, including a content type and
a body for empty requests. Go, Python, and TypeScript use the primary
`google.api.http` binding when one is present. Rust uses canonical Connect
paths. Configure outbound credentials and redirects in the client.
