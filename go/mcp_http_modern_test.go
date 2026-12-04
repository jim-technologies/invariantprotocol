package invariant

import (
	"bufio"
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func modernMCPTestHeaders(method, name, version string) http.Header {
	headers := make(http.Header)
	headers.Set("Content-Type", "application/json")
	headers.Add("Accept", "application/json")
	headers.Add("Accept", "text/event-stream")
	headers.Set(mcpVersionHeader, version)
	headers.Set(mcpMethodHeader, method)
	if name != "" {
		headers.Set(mcpNameHeader, name)
	}
	return headers
}

func modernMCPTestBody(t *testing.T, method, version string, params map[string]any) []byte {
	t.Helper()
	if _, exists := params["_meta"]; !exists {
		params["_meta"] = map[string]any{mcpVersionMeta: version, mcpClientCapabilityMeta: map[string]any{}}
	}
	body, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": "modern-1", "method": method, "params": params})
	require.NoError(t, err)
	return body
}

func postModernMCP(ctx context.Context, t *testing.T, url string, headers http.Header, body []byte) *http.Response {
	t.Helper()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url+"/mcp", bytes.NewReader(body))
	require.NoError(t, err)
	req.Header = headers
	response, err := http.DefaultClient.Do(req)
	require.NoError(t, err)
	return response
}

func TestMCPModernHTTPDiscoveryAndHeaderValidation(t *testing.T) {
	ts := mcpHTTPServer(t)
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	post := func(headers http.Header, body []byte, wantCode int) map[string]any {
		t.Helper()
		response := postModernMCP(ctx, t, ts.URL, headers, body)
		defer func() { _ = response.Body.Close() }()
		require.Equal(t, wantCode, response.StatusCode)
		var parsed map[string]any
		require.NoError(t, json.NewDecoder(response.Body).Decode(&parsed))
		return parsed
	}

	discover := modernMCPTestBody(t, "server/discover", mcpModernVersion, map[string]any{})
	discovery := post(modernMCPTestHeaders("server/discover", "", mcpModernVersion), discover, http.StatusOK)
	discovered := discovery["result"].(map[string]any)
	assert.Equal(t, []any{mcpModernVersion, mcpProtocolVersion}, discovered["supportedVersions"])
	assert.Equal(t, "complete", discovered["resultType"])
	assert.Equal(t, "private", discovered["cacheScope"])
	assert.InDelta(t, 0, discovered["ttlMs"], 0)
	assert.Equal(t, serverName, discovered["_meta"].(map[string]any)["io.modelcontextprotocol/serverInfo"].(map[string]any)["name"])

	const method, tool = "tools/call", "greet.v1.GreetService.Greet"
	encoded := "=?base64?" + base64.StdEncoding.EncodeToString([]byte(tool)) + "?="
	call := modernMCPTestBody(t, method, mcpModernVersion, map[string]any{
		"name": tool, "arguments": map[string]any{"name": "Ada"},
	})
	good := post(modernMCPTestHeaders(method, encoded, mcpModernVersion), call, http.StatusOK)
	assert.Contains(t, good["result"].(map[string]any)["content"].([]any)[0].(map[string]any)["text"], "Hello Ada")

	for _, headers := range []http.Header{
		modernMCPTestHeaders("tools/list", encoded, mcpModernVersion),
		modernMCPTestHeaders(method, "", mcpModernVersion),
		modernMCPTestHeaders(method, "=?base64?%?=", mcpModernVersion),
		modernMCPTestHeaders(method, tool, mcpProtocolVersion),
	} {
		failure := post(headers, call, http.StatusBadRequest)
		assert.InDelta(t, -32020, failure["error"].(map[string]any)["code"], 0)
	}
	duplicate := modernMCPTestHeaders(method, encoded, mcpModernVersion)
	duplicate.Add(mcpNameHeader, tool)
	failure := post(duplicate, call, http.StatusBadRequest)
	assert.InDelta(t, -32020, failure["error"].(map[string]any)["code"], 0)

	aliased := bytes.TrimSuffix(call, []byte("}"))
	aliased = append(aliased, []byte(`,"ID":99,"Method":"ping","Params":{"name":"other"}}`)...)
	aliased = bytes.Replace(aliased, []byte(`"name":"`+tool+`"`), []byte(`"name":"`+tool+`","Name":"other","Arguments":{"name":"Eve"}`), 1)
	canonical := post(modernMCPTestHeaders(method, tool, mcpModernVersion), aliased, http.StatusOK)
	assert.Equal(t, good, canonical)

	missingCapability := modernMCPTestBody(t, "tools/list", mcpModernVersion, map[string]any{
		"_meta": map[string]any{mcpVersionMeta: mcpModernVersion},
	})
	failure = post(modernMCPTestHeaders("tools/list", "", mcpModernVersion), missingCapability, http.StatusBadRequest)
	assert.InDelta(t, -32602, failure["error"].(map[string]any)["code"], 0)

	const futureVersion = "2099-01-01"
	unsupported := modernMCPTestBody(t, "server/discover", futureVersion, map[string]any{})
	failure = post(modernMCPTestHeaders("server/discover", "", futureVersion), unsupported, http.StatusBadRequest)
	assert.InDelta(t, -32022, failure["error"].(map[string]any)["code"], 0)
	assert.Equal(t, discovered["supportedVersions"], failure["error"].(map[string]any)["data"].(map[string]any)["supported"])

	unknown := modernMCPTestBody(t, "ping", mcpModernVersion, map[string]any{})
	failure = post(modernMCPTestHeaders("ping", "", mcpModernVersion), unknown, http.StatusNotFound)
	assert.InDelta(t, -32601, failure["error"].(map[string]any)["code"], 0)
}

func TestMCPModernHTTPStreamsProgressAndStampedResult(t *testing.T) {
	service := &mcpSSEServicer{proceed: make(chan struct{}), finished: make(chan error, 1)}
	ts := httptest.NewServer(streamServer(t, service).HTTPHandler())
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	const method, name = "tools/call", "greet.v1.GreetService.StreamGreet"
	call := modernMCPTestBody(t, method, mcpModernVersion, map[string]any{
		"name": name,
		"_meta": map[string]any{
			mcpVersionMeta: mcpModernVersion, mcpClientCapabilityMeta: map[string]any{}, "progressToken": 8,
		},
	})
	response := postModernMCP(ctx, t, ts.URL, modernMCPTestHeaders(method, name, mcpModernVersion), call)
	defer func() { _ = response.Body.Close() }()
	require.Equal(t, http.StatusOK, response.StatusCode)
	require.Equal(t, "text/event-stream", response.Header.Get("Content-Type"))
	reader := bufio.NewReader(response.Body)
	assert.Equal(t, "notifications/progress", readMCPEvent(t, reader)["method"])
	close(service.proceed)
	terminal := readMCPEvent(t, reader)
	if terminal["method"] == "notifications/progress" {
		terminal = readMCPEvent(t, reader)
	}
	assert.Equal(t, "modern-1", terminal["id"])
	result := terminal["result"].(map[string]any)
	assert.Equal(t, "complete", result["resultType"])
	assert.Len(t, result["content"], 2)
}
