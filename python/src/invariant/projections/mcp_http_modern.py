"""Validation and result encoding for modern MCP Streamable HTTP tools."""

from __future__ import annotations

import base64
import json
from typing import TYPE_CHECKING

from invariant.projections.mcp import _PROTOCOL_VERSION, _err

if TYPE_CHECKING:
    from invariant.http_types import HTTPHeaders
    from invariant.server import Server

_VERSION = "2026-07-28"
_SUPPORTED_VERSIONS = (_VERSION, _PROTOCOL_VERSION)
_VERSION_HEADER = "mcp-protocol-version"
_VERSION_META = "io.modelcontextprotocol/protocolVersion"
_METHOD_HEADER = "mcp-method"
_NAME_HEADER = "mcp-name"
_NAME_PARAM = {"tools/call": "name", "prompts/get": "name", "resources/read": "uri"}
_BASE64_PREFIX = "=?base64?"


def _meta(message: dict) -> dict:
    params = message.get("params")
    meta = params.get("_meta") if isinstance(params, dict) else None
    return meta if isinstance(meta, dict) else {}


def is_modern_request(message: dict, headers: HTTPHeaders) -> bool:
    return (
        _VERSION in headers.values_for(_VERSION_HEADER)
        or _VERSION_META in _meta(message)
        or message.get("method") == "server/discover"
        or (headers.get(_VERSION_HEADER) != _PROTOCOL_VERSION and _METHOD_HEADER in headers)
    )


def _single_header(headers: HTTPHeaders, name: str) -> str | None:
    values = headers.values_for(name)
    if len(values) != 1:
        return None
    value = values[0]
    if value != value.strip() or not all(character == "\t" or 0x20 <= ord(character) <= 0x7E for character in value):
        return None
    return value or None


def _name_header(headers: HTTPHeaders) -> str | None:
    value = _single_header(headers, _NAME_HEADER)
    if value and value.startswith(_BASE64_PREFIX) and value.endswith("?="):
        try:
            payload = value.removeprefix(_BASE64_PREFIX).removesuffix("?=")
            return base64.b64decode(payload, validate=True).decode("utf-8")
        except ValueError:
            return None
    return value


def modern_immediate_reply(message: dict, headers: HTTPHeaders) -> tuple[int, dict] | None:
    """Validate routing metadata and identify responses that need no tool dispatch."""
    if "method" not in message or "id" not in message:
        return 400, _err(message.get("id"), -32600, "Expected an MCP request")

    request_id = message["id"]
    method = message["method"]
    version = _single_header(headers, _VERSION_HEADER)
    meta = _meta(message)
    if version is None or version != meta.get(_VERSION_META):
        return 400, _err(request_id, -32020, "Invalid MCP-Protocol-Version header")
    if version != _VERSION:
        response = _err(request_id, -32022, "Unsupported protocol version")
        response["error"]["data"] = {"supported": list(_SUPPORTED_VERSIONS), "requested": version}
        return 400, response
    if _single_header(headers, _METHOD_HEADER) != method:
        return 400, _err(request_id, -32020, "Invalid Mcp-Method header")
    if name_field := _NAME_PARAM.get(method):
        name = message["params"].get(name_field)
        if not isinstance(name, str) or _name_header(headers) != name:
            return 400, _err(request_id, -32020, "Invalid Mcp-Name header")

    client = meta.get("io.modelcontextprotocol/clientInfo")
    if "io.modelcontextprotocol/clientInfo" in meta and (
        not isinstance(client, dict) or not all(isinstance(client.get(key), str) for key in ("name", "version"))
    ):
        return 400, _err(request_id, -32602, "Invalid client metadata")
    if not isinstance(meta.get("io.modelcontextprotocol/clientCapabilities"), dict):
        return 400, _err(request_id, -32602, "Expected MCP client capabilities")

    if method == "server/discover":
        return 200, {
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"supportedVersions": list(_SUPPORTED_VERSIONS), "capabilities": {"tools": {}}},
        }
    if method not in {"tools/list", "tools/call"}:
        return 404, _err(request_id, -32601, "Method not found")
    return None


def modern_result_fields(server: Server, method: str) -> dict[str, object]:
    server_name = server._mcp_server_name() if hasattr(server, "_mcp_server_name") else server.name
    server_version = server._mcp_server_version() if hasattr(server, "_mcp_server_version") else server.version
    fields: dict[str, object] = {
        "resultType": "complete",
        "_meta": {"io.modelcontextprotocol/serverInfo": {"name": server_name, "version": server_version}},
    }
    if method in {"server/discover", "tools/list"}:
        fields.update(ttlMs=0, cacheScope="private")
    return fields


def modern_result_overhead(fields: dict[str, object]) -> int:
    # Existing tool results have at least one other result field. Adding these
    # fields replaces the surrounding braces with an equally long delimiter.
    return len(json.dumps(fields).encode())
