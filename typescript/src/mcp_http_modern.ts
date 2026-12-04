import { isJsonRpcObject, MCP_PROTOCOL_VERSION, validJsonRpcId } from "./mcp.js";
import type { Server } from "./server.js";

export const MCP_MODERN_VERSION = "2026-07-28";
const SUPPORTED_VERSIONS = [MCP_MODERN_VERSION, MCP_PROTOCOL_VERSION];
const VERSION_META = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_META = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO_META = "io.modelcontextprotocol/clientInfo";

type JsonObject = Record<string, unknown>;
type ModernRequest = { status: number; response: JsonObject } | { resultFields: JsonObject };

export function mcpModernRequest(server: Server, message: JsonObject, headers: Headers): ModernRequest | undefined {
  const params = isJsonRpcObject(message.params) ? message.params : {};
  const meta = isJsonRpcObject(params._meta) ? params._meta : {};
  const { id, method } = message;
  const version = headers.get("mcp-protocol-version");
  if (
    !version?.split(",").some((value) => value.trim() === MCP_MODERN_VERSION) &&
    !(VERSION_META in meta) &&
    method !== "server/discover" &&
    (version === MCP_PROTOCOL_VERSION || !headers.has("mcp-method"))
  ) {
    return undefined;
  }

  const reject = (status: number, code: number, message: string, data?: JsonObject) => ({
    status,
    response: { jsonrpc: "2.0", id: validJsonRpcId(id) ? id : null, error: { code, message, data } },
  });
  if (!validJsonRpcId(id) || typeof method !== "string") return reject(400, -32600, "Expected an MCP request");
  if (!version || version.includes(",") || version !== meta[VERSION_META]) {
    return reject(400, -32020, "Invalid MCP-Protocol-Version header");
  }
  if (version !== MCP_MODERN_VERSION) {
    return reject(400, -32022, "Unsupported protocol version", { supported: SUPPORTED_VERSIONS, requested: version });
  }
  if (headers.get("mcp-method") !== method) return reject(400, -32020, "Invalid Mcp-Method header");

  const nameField = method === "resources/read" ? "uri" : "name";
  if (["tools/call", "resources/read", "prompts/get"].includes(method)) {
    const requiredName = params[nameField];
    if (typeof requiredName !== "string" || mcpNameHeader(headers) !== requiredName) {
      return reject(400, -32020, "Invalid Mcp-Name header");
    }
  }
  const client = meta[CLIENT_INFO_META];
  if (
    CLIENT_INFO_META in meta &&
    (!isJsonRpcObject(client) || typeof client.name !== "string" || typeof client.version !== "string")
  ) {
    return reject(400, -32602, "Invalid client metadata");
  }
  if (!isJsonRpcObject(meta[CAPABILITIES_META])) return reject(400, -32602, "Expected MCP client capabilities");

  const resultFields: JsonObject = {
    resultType: "complete",
    _meta: { "io.modelcontextprotocol/serverInfo": { name: server.name, version: server.version } },
  };
  if (method === "server/discover" || method === "tools/list") {
    Object.assign(resultFields, { ttlMs: 0, cacheScope: "private" });
  }
  if (method === "server/discover") {
    return {
      status: 200,
      response: {
        jsonrpc: "2.0",
        id,
        result: { ...resultFields, supportedVersions: SUPPORTED_VERSIONS, capabilities: { tools: {} } },
      },
    };
  }
  if (method !== "tools/list" && method !== "tools/call") return reject(404, -32601, "Method not found");
  return { resultFields };
}

function mcpNameHeader(headers: Headers): string | undefined {
  const value = headers.get("mcp-name");
  if (!value || value.includes(",")) return undefined;
  if (!value.startsWith("=?base64?") || !value.endsWith("?=")) return value;
  const encoded = value.slice(9, -2);
  const bytes = Buffer.from(encoded, "base64");
  if (bytes.toString("base64") !== encoded) return undefined;
  try {
    return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
  } catch {
    return undefined;
  }
}

export function mcpWithResultFields(response: JsonObject | undefined, fields: JsonObject | undefined) {
  if (fields && response && isJsonRpcObject(response.result)) {
    return { ...response, result: { ...response.result, ...fields } };
  }
  return response;
}
