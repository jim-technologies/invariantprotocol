# Invariant Protocol

Register a generated protobuf service once. Invariant exposes the same typed
implementation through native gRPC, Connect, MCP, and the CLI in Go, Python,
Rust, and TypeScript.

## Install

Invariant packages are distributed only from Git. Use one revision across
languages. These examples use the latest tagged release, `v0.17.1`.

**Go**

```sh
go get github.com/jim-technologies/invariantprotocol/go@v0.17.1
```

**Python**

```sh
pip install "invariant-protocol @ git+https://github.com/jim-technologies/invariantprotocol.git@v0.17.1#subdirectory=python"
```

**TypeScript**

```sh
npm install --allow-git=root "github:jim-technologies/invariantprotocol#v0.17.1"
```

**Rust**

```toml
[dependencies]
invariant-protocol = { git = "https://github.com/jim-technologies/invariantprotocol.git", tag = "v0.17.1" }

[build-dependencies]
invariant-protocol-codegen = { git = "https://github.com/jim-technologies/invariantprotocol.git", tag = "v0.17.1" }
```

## Serve a contract

Author one `.proto` contract and ship its descriptor image with the generated
bindings. Keep source comments in the image so discovery can use them. Run
these commands from your application's configured Buf workspace.

```sh
buf build -o descriptor.binpb
buf generate descriptor.binpb
```

| Surface | Behavior |
| --- | --- |
| Native gRPC | All declared RPC cardinalities |
| Connect | Unary and server-streaming RPCs on `/{package.Service}/{Method}` |
| MCP | Tool discovery and calls over stdio or Streamable HTTP |
| CLI | Unary ProtoJSON and newline-delimited ProtoJSON for server streams |
| Remote proxies | Unary calls through gRPC or HTTP |

The [serving guide](docs/serving.md) shows registration in all four languages.
It also documents the unreleased MCP HTTP profile and request-scoped SSE.
See the [changelog](CHANGELOG.md) for tagged availability.

## Learn more

- [Data contracts](docs/data-schemas.md) cover versioned SchemaBundle artifacts,
  evolution, target schemas, and the optional PyArrow bridge for LanceDB.
- [Change data capture](docs/cdc.md) defines full and delta records in a
  typed CloudEvents envelope.
- [Documentation](docs/README.md) covers build tools, hosts, and SDK parity.

## Develop

```sh
flox activate -- make validate
```

CI and releases run `make validate-full`. Use `make generate` after protobuf
changes and `make audit` for dependency, Git-install, and integration checks.
See the [contributor instructions](AGENTS.md) and
[Makefile contract](MAKEFILE-CONTRACT.md).

[Apache-2.0](LICENSE)
