"""Tests for native 3-tier lazy MCP discovery over stdio and Streamable HTTP."""

from __future__ import annotations

import base64
import json
import os
import subprocess
import sys

import grpc
import httpx
import pytest
from conftest import DESCRIPTOR_PATH, GreetServicer, register_greet

from invariant import (
    DEFAULT_LAZY_META_TOOL_PREFIX,
    MAX_LAZY_DESCRIBE_BATCH,
    MAX_LAZY_SEARCH_LIMIT,
    InvariantError,
    LazyMcpConfig,
    MCPConfig,
    McpDiscoveryMode,
    MCPInvokeRequest,
    MCPTool,
    Server,
    mcp_dispatch,
    validation,
)
from invariant.projections.mcp_discovery import (
    MAX_LAZY_QUERY_TERMS,
    MAX_LAZY_SUMMARY_CHARS,
    capped_query_terms,
    first_sentence_summary,
    tokenize,
)

_MCP_HEADERS = {
    "Accept": "application/json, text/event-stream",
    "MCP-Protocol-Version": "2025-11-25",
}


def test_tokenizer_summary_and_lazy_config_validation():
    assert tokenize("acme.graph.v1.EntityService.CreateGraphEntity") == [
        "acme",
        "graph",
        "v1",
        "entity",
        "service",
        "create",
        "graph",
        "entity",
    ]
    assert tokenize("GetHTTPResponse") == ["get", "http", "response"]
    assert tokenize("order_v2_status") == ["order", "v2", "status"]

    many = " ".join(f"t{i:02d}" for i in range(100))
    capped = capped_query_terms(many)
    assert len(capped) == MAX_LAZY_QUERY_TERMS
    assert capped[0] == "t00"
    assert capped[-1] == f"t{MAX_LAZY_QUERY_TERMS - 1:02d}"

    assert first_sentence_summary("Create an entity.\nSecond sentence.", 200) == "Create an entity."
    assert first_sentence_summary("Supports v1.0 payloads. More detail.", 200) == "Supports v1.0 payloads."
    long_unicode = "\u03b1" * 250
    summary = first_sentence_summary(long_unicode, MAX_LAZY_SUMMARY_CHARS)
    assert len(summary) <= MAX_LAZY_SUMMARY_CHARS
    assert summary.endswith("...")

    for bad_prefix in ("", "Upper", "1abc", "has-dash", "has.dot", "a" * 33):
        with pytest.raises(ValueError, match="meta_tool_prefix"):
            LazyMcpConfig(meta_tool_prefix=bad_prefix).validate_and_normalize()

    with pytest.raises(ValueError, match="conflicts"):
        LazyMcpConfig(pinned_tools=(f"{DEFAULT_LAZY_META_TOOL_PREFIX}_search",)).validate_and_normalize()

    normalized = LazyMcpConfig(
        pinned_tools=("a.Svc.Op", "a.Svc.Op"),
        default_search_limit=99,
        max_search_limit=25,
        max_describe_batch=99,
        meta_tool_prefix="acme_v1",
    ).validate_and_normalize()
    assert normalized.default_search_limit == MAX_LAZY_SEARCH_LIMIT
    assert normalized.max_describe_batch == MAX_LAZY_DESCRIBE_BATCH
    assert normalized.pinned_tools == ("a.Svc.Op",)


async def test_lazy_mcp_3_tier_discovery_search_describe_invoke_and_protovalidate():
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    srv.use(validation())
    srv.set_mcp_discovery_mode(
        McpDiscoveryMode.LAZY,
        LazyMcpConfig(
            meta_tool_prefix="acme_tools",
            pinned_tools=("greet.v1.GreetService.Greet",),
            allow_short_method_names=True,
        ),
    )
    register_greet(srv, GreetServicer())

    assert srv.mcp_discovery_mode is McpDiscoveryMode.LAZY
    assert srv.lazy_mcp_config is not None

    # 1. tools/list emits the 3 discovery meta-tools + pinned tool
    listed = await mcp_dispatch(srv, {"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
    assert listed is not None
    names = [tool["name"] for tool in listed["result"]["tools"]]
    assert names == [
        "acme_tools_search",
        "acme_tools_describe",
        "acme_tools_invoke",
        "greet.v1.GreetService.Greet",
    ]

    # 2. Tier 1: _search (BM25 + service filter + empty alphabetical listing)
    search_resp = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "acme_tools_search", "arguments": {"query": "multiple people"}},
        },
    )
    assert search_resp is not None
    search_data = json.loads(search_resp["result"]["content"][0]["text"])
    assert search_data["total_registered"] == 3
    assert search_data["matches"][0]["name"] == "greet.v1.GreetService.GreetGroup"
    assert search_data["matches"][0]["score"] > 0

    # Empty query lists alphabetically with service filter
    all_resp = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "acme_tools_search", "arguments": {"query": "", "service": "GreetService", "limit": 2}},
        },
    )
    assert all_resp is not None
    all_data = json.loads(all_resp["result"]["content"][0]["text"])
    assert len(all_data["matches"]) == 2
    assert all_data["truncated"] is True

    # 3. Tier 2: _describe returns inputSchema (enriched with protovalidate!), outputSchema, and not_found
    desc_resp = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "acme_tools_describe",
                "arguments": {
                    "tool_names": [
                        "Greet",  # short method name
                        "greet.v1.GreetService.GreetGroup",
                        "acme_tools_search",  # meta-tool cannot be described
                        "missing.Tool",
                    ]
                },
            },
        },
    )
    assert desc_resp is not None
    desc_data = json.loads(desc_resp["result"]["content"][0]["text"])
    assert len(desc_data["tools"]) == 2
    assert desc_data["not_found"] == ["acme_tools_search", "missing.Tool"]
    greet_desc = desc_data["tools"][0]
    assert greet_desc["name"] == "greet.v1.GreetService.Greet"
    assert greet_desc["inputSchema"]["properties"]["name"]["minLength"] == 1
    assert "message" in greet_desc["outputSchema"]["properties"]

    # 4. Tier 3: _invoke executes RPC and runs protovalidate
    ok_invoke = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "acme_tools_invoke",
                "arguments": {"tool_name": "Greet", "arguments": {"name": "LazyWorld"}},
            },
        },
    )
    assert ok_invoke is not None
    assert json.loads(ok_invoke["result"]["content"][0]["text"])["message"] == "Hi LazyWorld"

    # protovalidate rejects invalid payload via _invoke
    bad_invoke = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "acme_tools_invoke",
                "arguments": {"tool_name": "greet.v1.GreetService.Greet", "arguments": {"name": ""}},
            },
        },
    )
    assert bad_invoke is not None
    assert bad_invoke["result"]["isError"] is True
    assert bad_invoke["result"]["error"]["code"] == "invalid_argument"

    # Recursive meta-tool invocation is rejected
    recursive = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "acme_tools_invoke",
                "arguments": {"tool_name": "acme_tools_search", "arguments": {}},
            },
        },
    )
    assert recursive is not None
    assert recursive["result"]["isError"] is True
    assert recursive["result"]["error"]["code"] == "invalid_argument"

    await srv.stop()


async def test_lazy_mcp_hooks_extra_tools_filtering_metadata_and_streamable_http():
    """Verify extra_tools, tool_filter, tool_metadata, before_invoke, and auth context propagation over POST /mcp."""
    observed_calls: list[tuple[str, str]] = []

    class AuthGreetServicer(GreetServicer):
        async def Greet(self, request, context):
            observed_calls.append(("Greet", context.state["caller"]))
            return await super().Greet(request, context)

    async def inspect_overview(arguments: dict, context):
        return {"caller": context.state["caller"], "limit": arguments.get("limit", 10)}

    async def policy_before_invoke(req: MCPInvokeRequest):
        if req.tool.method_name == "GreetGroup" and req.extra_params.get("dry_run"):
            return {"status": "approval_required", "tool": req.tool.name, "caller": req.context.state["caller"]}
        if req.tool.method_name == "StreamGreet":
            raise InvariantError(grpc.StatusCode.PERMISSION_DENIED, "streaming disabled by policy")
        return None

    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    srv.use(validation())
    srv.configure_mcp(
        MCPConfig(
            discovery_mode=McpDiscoveryMode.LAZY,
            lazy=LazyMcpConfig(
                meta_tool_prefix="app_tools",
                extra_search_filters={"tier": {"type": "string", "enum": ["read", "write"]}},
                extra_invoke_properties={"dry_run": {"type": "boolean"}},
            ),
            server_name="example-service",
            server_version="2.0.0",
            instructions="Use app_tools_search before calling tools.",
            supported_protocol_versions=("2025-11-25", "2025-06-18"),
            extra_tools=(
                MCPTool(
                    name="inspect_overview",
                    description="Compact workspace summary.",
                    input_schema={"type": "object", "properties": {"limit": {"type": "integer"}}},
                    handler=inspect_overview,
                ),
            ),
            tool_filter=lambda tool, ctx: (
                tool.method_name != "StreamGreet" or getattr(ctx, "state", {}).get("role") == "admin"
            ),
            tool_metadata=lambda tool: {"tier": "read" if tool.method_name == "Greet" else "write"},
            before_invoke=policy_before_invoke,
            require_event_stream_accept=False,
            require_protocol_version_header=False,
            response_headers=(("cache-control", "no-store"), ("x-content-type-options", "nosniff")),
        )
    )
    register_greet(srv, AuthGreetServicer())

    async def auth_context(req_info, proj_ctx):
        token = req_info.headers.get("authorization", "")
        if not token.startswith("Bearer "):
            raise InvariantError(grpc.StatusCode.UNAUTHENTICATED, "missing bearer token")
        caller = token.removeprefix("Bearer ").strip()
        proj_ctx.state["caller"] = caller
        proj_ctx.state["role"] = "admin" if caller == "admin" else "member"
        return proj_ctx

    app = srv.asgi_app(context_factory=auth_context)
    transport = httpx.ASGITransport(app=app)

    async with httpx.AsyncClient(transport=transport, base_url="http://test") as client:
        # Unauthenticated request is rejected before MCP dispatch
        r_unauth = await client.post("/mcp", json={"jsonrpc": "2.0", "id": 1, "method": "ping"})
        assert r_unauth.status_code == 401
        assert r_unauth.headers["cache-control"] == "no-store"
        assert r_unauth.headers["x-content-type-options"] == "nosniff"

        auth_hdr = {"Authorization": "Bearer alice", "Accept": "application/json"}

        # initialize returns custom serverInfo, instructions, negotiated version
        r_init = await client.post(
            "/mcp",
            headers=auth_hdr,
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "cli", "version": "1.0"},
                },
            },
        )
        assert r_init.status_code == 200
        init_res = r_init.json()["result"]
        assert init_res["protocolVersion"] == "2025-06-18"
        assert init_res["serverInfo"] == {"name": "example-service", "version": "2.0.0"}
        assert init_res["instructions"] == "Use app_tools_search before calling tools."

        # tools/list includes 3 meta-tools + custom extra MCPTool
        r_list = await client.post("/mcp", headers=auth_hdr, json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        assert [t["name"] for t in r_list.json()["result"]["tools"]] == [
            "app_tools_search",
            "app_tools_describe",
            "app_tools_invoke",
            "inspect_overview",
        ]

        # Calling extra MCPTool receives authenticated context
        r_extra = await client.post(
            "/mcp",
            headers=auth_hdr,
            json={
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "inspect_overview", "arguments": {"limit": 5}},
            },
        )
        assert json.loads(r_extra.json()["result"]["content"][0]["text"]) == {"caller": "alice", "limit": 5}

        # Search filters by metadata tier and hides StreamGreet for non-admin
        r_search = await client.post(
            "/mcp",
            headers=auth_hdr,
            json={
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "app_tools_search", "arguments": {"query": "", "tier": "read"}},
            },
        )
        search_payload = json.loads(r_search.json()["result"]["content"][0]["text"])
        assert search_payload["total_registered"] == 2  # StreamGreet hidden for member
        assert [m["name"] for m in search_payload["matches"]] == ["greet.v1.GreetService.Greet"]
        assert search_payload["matches"][0]["tier"] == "read"

        # Invoke propagates auth context through server._invoke and protovalidate
        r_inv = await client.post(
            "/mcp",
            headers=auth_hdr,
            json={
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "app_tools_invoke",
                    "arguments": {"tool_name": "greet.v1.GreetService.Greet", "arguments": {"name": "HTTP"}},
                },
            },
        )
        assert json.loads(r_inv.json()["result"]["content"][0]["text"])["message"] == "Hi HTTP"
        assert observed_calls == [("Greet", "alice")]

        # before_invoke dry_run short-circuits without executing RPC
        r_dry = await client.post(
            "/mcp",
            headers=auth_hdr,
            json={
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "app_tools_invoke",
                    "arguments": {
                        "tool_name": "greet.v1.GreetService.GreetGroup",
                        "arguments": {"people": [{"name": "Bob"}]},
                        "dry_run": True,
                    },
                },
            },
        )
        assert json.loads(r_dry.json()["result"]["content"][0]["text"]) == {
            "status": "approval_required",
            "tool": "greet.v1.GreetService.GreetGroup",
            "caller": "alice",
        }

        # Modern MCP (2026-07-28) works with lazy discovery meta-tools too
        encoded_search = base64.b64encode(b"app_tools_search").decode()
        r_modern = await client.post(
            "/mcp",
            headers={
                "Authorization": "Bearer admin",
                "Accept": "application/json, text/event-stream",
                "MCP-Protocol-Version": "2026-07-28",
                "Mcp-Method": "tools/call",
                "Mcp-Name": f"=?base64?{encoded_search}?=",
            },
            json={
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                    },
                    "name": "app_tools_search",
                    "arguments": {"query": ""},
                },
            },
        )
        assert r_modern.status_code == 200
        modern_res = r_modern.json()["result"]
        assert modern_res["resultType"] == "complete"
        assert modern_res["_meta"]["io.modelcontextprotocol/serverInfo"] == {
            "name": "example-service",
            "version": "2.0.0",
        }
        assert json.loads(modern_res["content"][0]["text"])["total_registered"] == 3  # admin sees StreamGreet

    await srv.stop()


def test_lazy_mcp_over_stdio_subprocess():
    """Verify 3-tier lazy MCP works end-to-end over stdio JSON-RPC."""
    test_dir = os.path.dirname(os.path.abspath(__file__))
    src_dir = os.path.join(test_dir, "..", "src")
    gen_dir = os.path.join(test_dir, "proto", "gen")
    descriptor = os.path.join(test_dir, "proto", "descriptor.binpb")

    script = f"""
import asyncio
import sys
sys.path.insert(0, {src_dir!r})
sys.path.insert(0, {gen_dir!r})
import greet_pb2
import greet_pb2_grpc
from invariant import LazyMcpConfig, McpDiscoveryMode, Server, validation

class Svc:
    async def Greet(self, request, context):
        return greet_pb2.GreetResponse(message=f"Hello {{request.name}}")
    async def GreetGroup(self, request, context):
        return greet_pb2.GreetGroupResponse(messages=[p.name for p in request.people], count=len(request.people))
    async def StreamGreet(self, request, context):
        if False:
            yield greet_pb2.GreetResponse()

async def main():
    srv = Server.from_descriptor({descriptor!r})
    srv.use(validation())
    srv.set_mcp_discovery_mode(McpDiscoveryMode.LAZY, LazyMcpConfig())
    greet_pb2_grpc.add_GreetServiceServicer_to_server(Svc(), srv)
    await srv.serve_projections(mcp=True)

asyncio.run(main())
"""
    messages = [
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "stdio-test", "version": "1.0"},
                },
            }
        ),
        json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "invariant_tools_search", "arguments": {"query": "greet person"}},
            }
        ),
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "invariant_tools_describe",
                    "arguments": {"tool_names": ["greet.v1.GreetService.Greet"]},
                },
            }
        ),
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "invariant_tools_invoke",
                    "arguments": {
                        "tool_name": "greet.v1.GreetService.Greet",
                        "arguments": {"name": "Stdio"},
                    },
                },
            }
        ),
    ]
    proc = subprocess.run(
        [sys.executable, "-c", script],
        input="\n".join(messages) + "\n",
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert proc.returncode == 0, proc.stderr
    responses = [json.loads(line) for line in proc.stdout.strip().splitlines() if line.strip()]
    assert [t["name"] for t in responses[1]["result"]["tools"]] == [
        "invariant_tools_search",
        "invariant_tools_describe",
        "invariant_tools_invoke",
    ]
    assert json.loads(responses[2]["result"]["content"][0]["text"])["matches"][0]["name"] == (
        "greet.v1.GreetService.Greet"
    )
    described = json.loads(responses[3]["result"]["content"][0]["text"])["tools"][0]
    assert described["inputSchema"]["properties"]["name"]["minLength"] == 1
    assert json.loads(responses[4]["result"]["content"][0]["text"]) == {"message": "Hello Stdio"}


async def test_lazy_mcp_protovalidate_schema_enrichment_and_error_edge_cases():
    """Verify protovalidate schema enrichment (numeric, repeated, map, format, CEL) and meta-tool validation."""
    from google.protobuf import descriptor_pb2

    from buf.validate import validate_pb2
    from invariant.projections.mcp_discovery import _index_message_protos, enrich_schema_with_protovalidate

    fds = descriptor_pb2.FileDescriptorSet()
    file_proto = fds.file.add(name="acme/enrich/v1/enrich.proto", package="acme.enrich.v1", syntax="proto3")
    msg = file_proto.message_type.add(name="ComplexRequest")
    msg_rules = validate_pb2.MessageRules(cel=[validate_pb2.Rule(id="msg_rule", message="bad", expression="true")])
    msg.options.Extensions[validate_pb2.message].CopyFrom(msg_rules)

    email_f = msg.field.add(name="email", number=1, label=1, type=9, json_name="email")
    email_rules = validate_pb2.FieldRules()
    email_rules.string.min_len = 5
    email_rules.string.max_len = 64
    email_rules.string.pattern = "^[^@]+@[^@]+$"
    email_rules.string.email = True
    email_f.options.Extensions[validate_pb2.field].CopyFrom(email_rules)

    count_f = msg.field.add(name="count", number=2, label=1, type=5, json_name="count")
    count_rules = validate_pb2.FieldRules()
    count_rules.int32.gte = 1
    count_rules.int32.lte = 100
    count_f.options.Extensions[validate_pb2.field].CopyFrom(count_rules)

    tags_f = msg.field.add(name="tags", number=3, label=3, type=9, json_name="tags")
    tags_rules = validate_pb2.FieldRules()
    tags_rules.repeated.min_items = 1
    tags_rules.repeated.max_items = 5
    tags_rules.repeated.unique = True
    tags_rules.repeated.items.string.min_len = 2
    tags_f.options.Extensions[validate_pb2.field].CopyFrom(tags_rules)

    meta_entry = msg.nested_type.add(name="MetaEntry")
    meta_entry.options.map_entry = True
    meta_entry.field.add(name="key", number=1, label=1, type=9)
    meta_entry.field.add(name="value", number=2, label=1, type=9)
    meta_f = msg.field.add(
        name="meta", number=4, label=3, type=11, type_name=".acme.enrich.v1.ComplexRequest.MetaEntry", json_name="meta"
    )
    meta_rules = validate_pb2.FieldRules()
    meta_rules.map.min_pairs = 1
    meta_rules.map.max_pairs = 4
    meta_f.options.Extensions[validate_pb2.field].CopyFrom(meta_rules)

    schema: dict = {
        "type": "object",
        "properties": {
            "email": {"type": "string"},
            "count": {"type": "integer"},
            "tags": {"type": "array", "items": {"type": "string"}},
            "meta": {"type": "object", "additionalProperties": {"type": "string"}},
        },
    }
    protos = _index_message_protos(fds)
    enrich_schema_with_protovalidate(protos, "acme.enrich.v1.ComplexRequest", schema)
    assert schema["x-protovalidate-cel"] == [{"id": "msg_rule", "message": "bad", "expression": "true"}]
    assert schema["properties"]["email"]["format"] == "email"
    assert schema["properties"]["email"]["minLength"] == 5
    assert schema["properties"]["email"]["maxLength"] == 64
    assert schema["properties"]["count"]["minimum"] == 1
    assert schema["properties"]["count"]["maximum"] == 100
    assert schema["properties"]["tags"]["minItems"] == 1
    assert schema["properties"]["tags"]["maxItems"] == 5
    assert schema["properties"]["tags"]["uniqueItems"] is True
    assert schema["properties"]["tags"]["items"]["minLength"] == 2
    assert schema["properties"]["meta"]["minProperties"] == 1
    assert schema["properties"]["meta"]["maxProperties"] == 4

    # Exercise error_formatter, result_formatter, add_mcp_tool, and meta-tool input validation errors
    srv = Server.from_descriptor(DESCRIPTOR_PATH)
    srv.configure_mcp(
        MCPConfig(
            discovery_mode=McpDiscoveryMode.LAZY,
            lazy=LazyMcpConfig(),
            result_formatter=lambda tool, data, ctx: {"tool": tool.method_name, "data": data},
            error_formatter=lambda exc, ctx: InvariantError(
                exc.code if isinstance(exc, InvariantError) else grpc.StatusCode.INTERNAL,
                f"sanitized:{exc}",
            ),
        )
    )

    async def ping_extra(args, ctx):
        del args, ctx
        return "pong"

    srv.add_mcp_tool(
        MCPTool(name="extra_ping", description="Ping.", input_schema={"type": "object"}, handler=ping_extra)
    )
    register_greet(srv, GreetServicer())

    # Invalid search/describe/invoke inputs return sanitized isError responses
    bad_search = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "invariant_tools_search", "arguments": {"unknown": 1}},
        },
    )
    assert bad_search is not None
    assert bad_search["result"]["isError"] is True
    assert bad_search["result"]["error"]["message"].startswith("sanitized:")

    bad_desc = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "invariant_tools_describe", "arguments": {"tool_names": []}},
        },
    )
    assert bad_desc is not None
    assert bad_desc["result"]["isError"] is True

    # result_formatter wraps RPC output
    ok_call = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "invariant_tools_invoke",
                "arguments": {"tool_name": "greet.v1.GreetService.Greet", "arguments": {"name": "Fmt"}},
            },
        },
    )
    assert ok_call is not None
    assert json.loads(ok_call["result"]["content"][0]["text"]) == {
        "tool": "Greet",
        "data": {"message": "Hi Fmt"},
    }

    # Extra MCPTool returning str works cleanly
    extra_call = await mcp_dispatch(
        srv,
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "extra_ping", "arguments": {}},
        },
    )
    assert extra_call is not None
    assert extra_call["result"]["content"][0]["text"] == "pong"

    await srv.stop()
