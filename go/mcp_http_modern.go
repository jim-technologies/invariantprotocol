package invariant

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"maps"
	"net/http"
	"slices"
	"strings"
	"unicode/utf8"
)

const (
	mcpModernVersion        = "2026-07-28"
	mcpVersionHeader        = "Mcp-Protocol-Version"
	mcpMethodHeader         = "Mcp-Method"
	mcpNameHeader           = "Mcp-Name"
	mcpVersionMeta          = "io.modelcontextprotocol/protocolVersion"
	mcpClientInfoMeta       = "io.modelcontextprotocol/clientInfo"
	mcpClientCapabilityMeta = "io.modelcontextprotocol/clientCapabilities"
)

type mcpModernHTTP struct {
	params map[string]json.RawMessage
	meta   map[string]json.RawMessage
}

func modernMCPHTTP(headers http.Header, req *jsonRPCRequest) *mcpModernHTTP {
	var projection mcpModernHTTP
	method := ""
	if req != nil {
		method = req.Method
		_ = json.Unmarshal(req.Params, &projection.params)
		_ = json.Unmarshal(projection.params["_meta"], &projection.meta)
	}
	_, hasModernMeta := projection.meta[mcpVersionMeta]
	if slices.Contains(headers.Values(mcpVersionHeader), mcpModernVersion) || hasModernMeta ||
		method == "server/discover" || (headers.Get(mcpVersionHeader) != mcpProtocolVersion && headers.Get(mcpMethodHeader) != "") {
		return &projection
	}
	return nil
}

func (p *mcpModernHTTP) immediateReply(headers http.Header, raw []byte, req *jsonRPCRequest) (int, *jsonRPCResponse) {
	if req == nil || req.ID == nil {
		return http.StatusBadRequest, mcpErr(nil, -32600, "Expected an MCP request")
	}
	version, ok := singleMCPRequestHeader(headers, mcpVersionHeader)
	bodyVersion, validVersion := mcpJSONString(p.meta[mcpVersionMeta])
	if !ok || !validVersion || bodyVersion != version {
		return http.StatusBadRequest, mcpErr(req.ID, -32020, "Invalid MCP-Protocol-Version header")
	}
	if version != mcpModernVersion {
		response := mcpErr(req.ID, -32022, "Unsupported protocol version")
		response.Error.Data = map[string]any{"supported": mcpHTTPVersions(), "requested": version}
		return http.StatusBadRequest, response
	}

	// The portable JSON-RPC decoder predates mirrored routing and Go accepts
	// case aliases when decoding structs. Validate exact body field names and
	// ensure that the dispatch path resolved the same method, params and name.
	var body map[string]json.RawMessage
	_ = json.Unmarshal(raw, &body)
	bodyMethod, validMethod := mcpJSONString(body["method"])
	method, ok := singleMCPRequestHeader(headers, mcpMethodHeader)
	if !ok || !validMethod || method != bodyMethod || method != req.Method || !bytes.Equal(body["params"], req.Params) {
		return http.StatusBadRequest, mcpErr(req.ID, -32020, "Invalid Mcp-Method header")
	}
	var nameField string
	switch method {
	case "tools/call", "prompts/get":
		nameField = "name"
	case "resources/read":
		nameField = "uri"
	}
	if nameField != "" && !p.validName(headers, req, nameField) {
		return http.StatusBadRequest, mcpErr(req.ID, -32020, "Invalid Mcp-Name header")
	}

	if rawInfo, exists := p.meta[mcpClientInfoMeta]; exists && !validMCPClientInfo(rawInfo) {
		return http.StatusBadRequest, mcpErr(req.ID, -32602, "Invalid client metadata")
	}
	if !mcpJSONObject(p.meta[mcpClientCapabilityMeta]) {
		return http.StatusBadRequest, mcpErr(req.ID, -32602, "Expected MCP client capabilities")
	}
	switch method {
	case "server/discover":
		return http.StatusOK, mcpOK(req.ID, map[string]any{
			"supportedVersions": mcpHTTPVersions(),
			"capabilities":      map[string]any{"tools": map[string]any{}},
		})
	case "tools/list", "tools/call":
		return 0, nil
	default:
		return http.StatusNotFound, mcpErr(req.ID, -32601, "Method not found")
	}
}

func (p *mcpModernHTTP) validName(headers http.Header, req *jsonRPCRequest, field string) bool {
	name, ok := singleMCPRequestHeader(headers, mcpNameHeader)
	if !ok {
		return false
	}
	const prefix, suffix = "=?base64?", "?="
	if strings.HasPrefix(name, prefix) && strings.HasSuffix(name, suffix) {
		decoded, err := base64.StdEncoding.Strict().DecodeString(name[len(prefix) : len(name)-len(suffix)])
		if err != nil || !utf8.Valid(decoded) {
			return false
		}
		name = string(decoded)
	}
	bodyName, ok := mcpJSONString(p.params[field])
	if !ok || bodyName != name {
		return false
	}
	if req.Method == "tools/call" {
		var toolCall struct {
			Name string `json:"name"`
		}
		return json.Unmarshal(req.Params, &toolCall) == nil && toolCall.Name == name
	}
	return true
}

func singleMCPRequestHeader(headers http.Header, key string) (string, bool) {
	values := headers.Values(key)
	if len(values) != 1 || values[0] == "" || strings.TrimSpace(values[0]) != values[0] {
		return "", false
	}
	for _, character := range values[0] {
		if character != '\t' && (character < ' ' || character > '~') {
			return "", false
		}
	}
	return values[0], true
}

func mcpJSONString(raw json.RawMessage) (string, bool) {
	if len(raw) == 0 || raw[0] != '"' {
		return "", false
	}
	var value string
	err := json.Unmarshal(raw, &value)
	return value, err == nil
}

func validMCPClientInfo(raw json.RawMessage) bool {
	var fields map[string]json.RawMessage
	if json.Unmarshal(raw, &fields) != nil {
		return false
	}
	_, validName := mcpJSONString(fields["name"])
	_, validVersion := mcpJSONString(fields["version"])
	return validName && validVersion
}

func mcpHTTPVersions() []string { return []string{mcpModernVersion, mcpProtocolVersion} }

func modernMCPResultFields(method string) map[string]any {
	fields := map[string]any{
		"resultType": "complete",
		"_meta": map[string]any{
			"io.modelcontextprotocol/serverInfo": map[string]string{"name": serverName, "version": serverVersion},
		},
	}
	if method == "server/discover" || method == "tools/list" {
		fields["ttlMs"] = 0
		fields["cacheScope"] = "private"
	}
	return fields
}

func addMCPResultFields(response *jsonRPCResponse, fields map[string]any) {
	if response == nil {
		return
	}
	if result, ok := response.Result.(map[string]any); ok {
		maps.Copy(result, fields)
	}
}
