# Invariant Protocol documentation

| Task | Start here |
| --- | --- |
| Install an SDK from Git | [Install](../README.md#install) |
| Register a protobuf service and mount a host | [Serving](serving.md) |
| Use MCP SSE or Connect streaming | [MCP Streamable HTTP](serving.md#mcp-streamable-http), [runtime stacks](runtime-stacks.md) |
| Serve through a Next.js route | [Next.js](nextjs.md) |
| Check behavior across the four SDKs | [Feature parity](feature-parity.md), [release matrix](../conformance/feature-parity.json) |
| Compile or evolve a data schema | [SchemaBundle](data-schemas.md), [SQLite mapping](sqlite-schema.md) |
| Translate change records | [CDC](cdc.md) |
| Import an OpenAPI contract into protobuf | [OpenAPI importer](openapi-import.md) |
| Contribute or validate a change | [Agent instructions](../AGENTS.md), [Makefile contract](../MAKEFILE-CONTRACT.md) |

The authored contracts live in [protobuf](../proto/). The checked-in
descriptor and generated bindings come from those sources.
