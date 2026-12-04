# Next.js App Router

Mount Invariant's TypeScript `fetchHandler()` in a Node.js Route Handler.
The app owns route files, credentials, and authorization. Both Connect and
MCP call the same generated service. The host behavior in this guide was
verified against Next.js 16.4.6. [Next.js Route Handlers](https://nextjs.org/docs/app/api-reference/file-conventions/route)

## Install and generate

[Install from Git](../README.md#install) at the revision your app targets.
`fetchHandler()` is available from `v0.17.0`. Choose a revision that includes
the [MCP profile](serving.md#mcp-streamable-http) your clients use.

The app imports `@connectrpc/connect` directly. Align its range with
Invariant's package manifest. Use Buf and `protoc-gen-es` to generate
TypeScript from the same descriptor image the app serves. The paths below
assume a Buf module at `proto/` and the `@/*` alias for `src/*`.

```yaml
# buf.gen.yaml
version: v2
plugins:
  - local: protoc-gen-es
    out: src/gen
    opt: target=ts
    include_imports: true
```

```sh
buf build -o descriptor.binpb
buf generate descriptor.binpb
```

Keep `protoc-gen-es`'s default import extension for Turbopack and generate
before `next dev` or `next build`. Imported definitions such as
`google/api/annotations.proto` also need bindings. `include_imports` lets
the generator produce them. [Build the contract](../README.md#serve-a-contract)

## Register once

This example uses a generated `greet.v1.GreetService` with unary
`Greet(GreetRequest) returns (GreetResponse)`. The request has a string
`name` and the response has a string `message`. Define both messages in
`proto/greet/v1/greet.proto` with source comments for discovery.

```ts
// src/lib/invariant.ts
import "server-only";
import { readFileSync } from "node:fs";
import path from "node:path";
import { Code, ConnectError, createContextKey, createContextValues } from "@connectrpc/connect";
import { Server } from "@jim-technologies/invariant-protocol";
import { GreetService } from "@/gen/greet/v1/greet_pb";
import { verifyBearer } from "./auth";

type Principal = { subject: string; scopes: string[] };
const principal = createContextKey<Principal | undefined>(undefined);

function authenticate(audience: string, challenge: string) {
  return async (request: Request) => {
    const caller = await verifyBearer(request.headers.get("authorization"), audience);
    if (!caller) {
      throw new ConnectError("a valid bearer token is required", Code.Unauthenticated, {
        "www-authenticate": challenge,
      });
    }
    return createContextValues().set(principal, caller);
  };
}

const descriptor = readFileSync(path.join(process.cwd(), "descriptor.binpb"));
const server = Server.fromBytes(descriptor);
server.use((next) => async (request) => {
  if (!request.contextValues.get(principal)?.scopes.includes("greet")) {
    throw new ConnectError("missing the greet scope", Code.PermissionDenied);
  }
  return next(request);
});
server.register(GreetService, {
  greet(request) {
    return { message: `Hello, ${request.name}` };
  },
});

export const mcp = server.fetchHandler({
  contextValues: authenticate(
    "https://app.example.com/mcp",
    'Bearer resource_metadata="https://app.example.com/.well-known/oauth-protected-resource/mcp"',
  ),
});
export const rpc = server.fetchHandler({
  requestPathPrefix: "/api/rpc",
  contextValues: authenticate("https://app.example.com/api/rpc", "Bearer"),
});
```

Implement `verifyBearer(authorization, audience)` with the app's verifier.
For JWTs, verify signature, issuer, audience, and expiration, then return
the verified subject and scopes. Return `null` for missing or invalid
credentials. Use configured public URLs for audiences and discovery. Read
secrets at request time because Next.js evaluates route modules at build
time. Register all services, filters, limits, and interceptors before
creating the first Fetch handler.

## Mount the routes

```ts
// src/app/mcp/route.ts
import { mcp } from "@/lib/invariant";

export { mcp as DELETE, mcp as GET, mcp as POST };
```

```ts
// src/app/api/rpc/[...path]/route.ts
import { rpc } from "@/lib/invariant";

export { rpc as GET, rpc as POST };
```

Authenticated GET and DELETE requests to `/mcp` reach Invariant and
receive `405` with `Allow: POST`. Next.js answers an unexported
`OPTIONS` itself. Its automatic HEAD reaches the GET handler, so use
GET for the health probes. [Route Handler methods](https://nextjs.org/docs/app/api-reference/file-conventions/route#http-methods)

| Request | Result |
| --- | --- |
| `POST /api/rpc/greet.v1.GreetService/Greet` | Invoke the unary Connect method |
| `GET /api/rpc/__invariant/tools` | Read the tool catalog |
| `GET /api/rpc/__invariant/descriptor.binpb` | Download the descriptor |
| `GET /api/rpc/healthz`, `GET /api/rpc/readyz` | Probe the host without the auth hook |
| `POST /mcp` | Call MCP with the MCP audience |

The catch-all forwards every Invariant route under `/api/rpc`, including
`/api/rpc/mcp` under the API audience. Use an explicit route allowlist
before the adapter if that mount should serve Connect only. A required
catch-all matches paths below `/api/rpc`. Use an optional catch-all to
mount the catalog at the bare prefix too.

Use a literal `requestPathPrefix` with no trailing slash. Next.js strips
its configured `basePath` before calling the handler. Keep the default
`trailingSlash: false` so method paths and health probes reach Invariant
without redirects. Serve native gRPC from a separate Node process because
Turbopack bundles the reflection package's runtime descriptor lookup.
[Serving options](serving.md#choose-the-host)

## Authenticate in the `contextValues` hook

The hook applies to every in-mount request except GET health probes. It
runs before the body is read, before MCP transport checks, and before the
Connect deadline starts. Return a fresh `ContextValues` and leave the body
unread. Handlers read verified identity through `context.values`. Shared
interceptors read `request.contextValues` when an RPC or MCP tool runs.

Discovery calls and catalog requests skip service interceptors. Gate access
to discovery in the hook and keep operation-specific authorization in an
interceptor. A `ConnectError` from the hook becomes an HTTP status, including
MCP requests. A denial during `tools/call` becomes a tool error result.

For OAuth discovery, serve protected-resource metadata for the public MCP
URL, including its `resource`, `authorization_servers`, and supported
scopes. The value in the challenge must point to the actual metadata URL,
including the public base path where configured. If deployment configuration
is read by a standalone GET route, keep the metadata response request-time
with `await connection()` from `next/server`. [OAuth protected-resource metadata](https://www.rfc-editor.org/rfc/rfc9728) · [MCP authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization)

## Deploy and connect clients

- **Deploy.** Package `descriptor.binpb` with the generated bindings. Keep
  these routes outside Next's body-buffering proxy matcher. Allow response
  streaming through the reverse proxy and size any platform execution
  limit for the longest call. [Next.js proxy body limits](https://nextjs.org/docs/app/api-reference/config/next-config-js/proxyClientMaxBodySize) · [Next.js self-hosting](https://nextjs.org/docs/app/guides/self-hosting#streaming-and-suspense)
- **Connect.** Target `/api/rpc` with a generated client and the API audience.
  A legacy REST route can retain its URL and response shape while mapping to
  a generated request and invoking the same registered implementation.
  [Remote HTTP](serving.md#call-a-remote-service)
- **MCP.** Target `/mcp` with the MCP audience and a client matching the
  deployed profile. Register a server-streaming method to use
  request-scoped SSE progress. The browser's `Origin` header is rejected by
  the MCP adapter. [MCP examples](serving.md#mcp-streamable-http)
- **Shell and stdio.** Use the same service registration in a local Node
  process. For a deployed service, a descriptor-backed `connectHttp`
  bridge can expose its unary methods through `runCli` and
  `serveMcpStdio`. Pass that process its own credentials and service filters.
  [CLI syntax](serving.md#call-from-the-shell)
