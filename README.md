# Invariant Protocol

Register a generated protobuf service once and serve it through native gRPC,
HTTP/Connect, MCP, or the shell. The same typed implementation handles each
call. Go, Python, Rust, and TypeScript use their native RPC types and share
one tested protocol contract.

| Surface | What it exposes |
| --- | --- |
| Native gRPC | All declared RPC cardinalities. |
| HTTP/Connect | Unary and server-streaming calls on `/{package.Service}/{Method}`. |
| MCP | Tool discovery and calls over stdio or Streamable HTTP. |
| CLI | Unary ProtoJSON and newline-delimited ProtoJSON for streams. |
| Remote proxies | Unary calls through native gRPC clients or HTTP adapters. |

Proto comments supply discovery text, tool descriptions, and field help.
Projection identities use `package.Service.Method`, and every JSON boundary
uses ProtoJSON. The [parity matrix](docs/feature-parity.md) records portable
behavior and ecosystem-specific adapters.

## Install

Invariant packages are distributed only from Git. All four SDKs and their protocol artifacts
share one repository tag per release. Use the same Git revision across
languages. The current tagged release is `v0.17.1`. For the Streamable HTTP
features described below, use a Git commit that includes the new MCP transport.

```sh
go get github.com/jim-technologies/invariantprotocol/go@v0.17.1
pip install "invariant-protocol @ git+https://github.com/jim-technologies/invariantprotocol.git@v0.17.1#subdirectory=python"
npm install --allow-git=root "github:jim-technologies/invariantprotocol#v0.17.1"
```

```toml
[dependencies]
invariant-protocol = { git = "https://github.com/jim-technologies/invariantprotocol.git", tag = "v0.17.1" }

[build-dependencies]
invariant-protocol-codegen = { git = "https://github.com/jim-technologies/invariantprotocol.git", tag = "v0.17.1" }
```

The Go module is the repository root. The public Go runtime import ends in
`/go`. Python users can install `invariant-protocol[data]` from the same
Git URL for the optional PyArrow bridge.

## Build contract

Author the contract in protobuf. Build one descriptor image and generate
language bindings from that image.

```sh
buf build -o descriptor.binpb
buf generate descriptor.binpb
```

Keep source information so comments reach discovery. Ship the exact
descriptor image with the generated bindings. Registration validates local
bindings against that image where the native registration API exposes type
information. The [serving guide](docs/serving.md) shows how to register the
service and mount the desired hosts. The
[OpenAPI importer](docs/openapi-import.md) bootstraps protobuf from an
existing contract.

### MCP Streamable HTTP

Use `POST /mcp` for the supported MCP tool profiles. A server-streaming
tool call can return request-scoped SSE progress and a final bounded
JSON-RPC result. Connect streaming on the canonical RPC route keeps its
normal Connect framing. See the [request and response example](docs/serving.md#mcp-streamable-http).

## Data contracts

- [SchemaBundle](docs/data-schemas.md) compiles annotated protobuf dataset
  messages to one versioned logical schema. The compiler renders Arrow,
  Parquet, Iceberg, PostgreSQL, SQLite, and ClickHouse. LanceDB consumes the
  Arrow projection.
- [Change data capture](docs/cdc.md) defines full and delta records in a
  stable CloudEvents envelope. It preserves typed values, presence, and
  source order across transports.

Commit and review SchemaBundle evolution artifacts. They retain storage
identities and tombstones. Catalog policy, deployment, and file writes
belong to consumers.

## Develop

```sh
flox activate -- make help
flox activate -- make validate
```

CI and releases run `flox activate -- make validate-full` with uncached Go tests.
Use `make generate` after protobuf changes. `make security` and
`make integration` run the supply-chain and ecosystem checks.
`make parity-release` checks the cross-language release contract. See
[AGENTS.md](AGENTS.md) for repository rules and
[MAKEFILE-CONTRACT.md](MAKEFILE-CONTRACT.md) for the Git release process.

[Apache-2.0](LICENSE)
