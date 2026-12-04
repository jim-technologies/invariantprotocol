package invariant

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	greetpb "github.com/jim-technologies/invariantprotocol/go/tests/gen"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc"
)

type mcpSSEServicer struct {
	greetpb.UnimplementedGreetServiceServer
	proceed  chan struct{}
	finished chan error
}

func (s *mcpSSEServicer) StreamGreet(
	_ *greetpb.StreamGreetRequest,
	stream grpc.ServerStreamingServer[greetpb.GreetResponse],
) error {
	if err := stream.Send(&greetpb.GreetResponse{Message: "first\nvalue"}); err != nil {
		return err
	}
	select {
	case <-stream.Context().Done():
		err := stream.Context().Err()
		s.finished <- err
		return err
	case <-s.proceed:
		return stream.Send(&greetpb.GreetResponse{Message: "second"})
	}
}

func postMCPWithProgress(ctx context.Context, t *testing.T, url, timeout string, token any) *http.Response {
	t.Helper()
	body, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0", "id": "stream-1", "method": "tools/call",
		"params": map[string]any{
			"name":  "greet.v1.GreetService.StreamGreet",
			"_meta": map[string]any{"progressToken": token},
		},
	})
	require.NoError(t, err)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url+"/mcp", bytes.NewReader(body))
	require.NoError(t, err)
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	req.Header.Set("MCP-Protocol-Version", mcpProtocolVersion)
	if timeout != "" {
		req.Header.Set("Connect-Timeout-Ms", timeout)
	}
	resp, err := http.DefaultClient.Do(req)
	require.NoError(t, err)
	return resp
}

func readMCPEvent(t *testing.T, reader *bufio.Reader) map[string]any {
	t.Helper()
	event, err := reader.ReadString('\n')
	require.NoError(t, err)
	require.Equal(t, "event: message\n", event)
	line, err := reader.ReadString('\n')
	require.NoError(t, err)
	payload, ok := strings.CutPrefix(line, "data: ")
	require.True(t, ok)
	var result map[string]any
	require.NoError(t, json.Unmarshal([]byte(payload), &result))
	end, err := reader.ReadString('\n')
	require.NoError(t, err)
	require.Equal(t, "\n", end)
	return result
}

func TestMCPHTTPStreamsProgressBeforeToolCompletes(t *testing.T) {
	service := &mcpSSEServicer{proceed: make(chan struct{}), finished: make(chan error, 1)}
	ts := httptest.NewServer(streamServer(t, service).HTTPHandler())
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	const token = "progress\nwith newline"
	resp := postMCPWithProgress(ctx, t, ts.URL, "", token)
	defer func() { _ = resp.Body.Close() }()
	require.Equal(t, http.StatusOK, resp.StatusCode)
	require.Equal(t, "text/event-stream", resp.Header.Get("Content-Type"))
	assert.Equal(t, "no-store", resp.Header.Get("Cache-Control"))
	assert.Empty(t, resp.Header.Get("Mcp-Session-Id"))
	reader := bufio.NewReader(resp.Body)
	assert.Equal(t, map[string]any{
		"jsonrpc": "2.0", "method": "notifications/progress",
		"params": map[string]any{"progressToken": token, "progress": float64(1)},
	}, readMCPEvent(t, reader))
	close(service.proceed)

	terminal := readMCPEvent(t, reader)
	// Scheduling can let the progress rate limit expire before the second chunk.
	if terminal["method"] == "notifications/progress" {
		assert.InDelta(t, 2, terminal["params"].(map[string]any)["progress"], 0)
		terminal = readMCPEvent(t, reader)
	}
	assert.Equal(t, "stream-1", terminal["id"])
	result := terminal["result"].(map[string]any)
	assert.Empty(t, result["isError"])
	content := result["content"].([]any)
	require.Len(t, content, 2)
	assert.JSONEq(t, `{"message":"first\nvalue"}`, content[0].(map[string]any)["text"].(string))
	assert.JSONEq(t, `{"message":"second"}`, content[1].(map[string]any)["text"].(string))
	_, err := reader.ReadByte()
	require.ErrorIs(t, err, io.EOF)
}

func TestMCPHTTPStreamDisconnectCancelsTool(t *testing.T) {
	service := &mcpSSEServicer{proceed: make(chan struct{}), finished: make(chan error, 1)}
	ts := httptest.NewServer(streamServer(t, service).HTTPHandler())
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	resp := postMCPWithProgress(ctx, t, ts.URL, "", 7)
	defer func() { _ = resp.Body.Close() }()
	assert.Equal(t, "notifications/progress", readMCPEvent(t, bufio.NewReader(resp.Body))["method"])
	cancel()
	require.NoError(t, resp.Body.Close())
	select {
	case err := <-service.finished:
		require.ErrorIs(t, err, context.Canceled)
	case <-time.After(5 * time.Second):
		t.Fatal("tool did not observe client disconnect")
	}
}

type mcpFlushFailureWriter struct {
	*httptest.ResponseRecorder
	flushes int
}

func (w *mcpFlushFailureWriter) FlushError() error {
	w.flushes++
	return io.ErrClosedPipe
}

func TestMCPHTTPStreamStopsAfterFailedFlush(t *testing.T) {
	writer := &mcpFlushFailureWriter{ResponseRecorder: httptest.NewRecorder()}
	stream := newMCPHTTPStream(writer, &jsonRPCRequest{
		ID:     json.RawMessage("1"),
		Method: "tools/call",
		Params: json.RawMessage(`{"_meta":{"progressToken":7}}`),
	}, 1024)
	require.NotNil(t, stream)

	require.ErrorIs(t, stream.progress(1), io.ErrClosedPipe)
	require.ErrorIs(t, stream.progress(2), io.ErrClosedPipe)
	stream.finish(mcpOK(json.RawMessage("1"), map[string]any{}))
	require.Equal(t, 1, writer.flushes)
	require.Equal(t, 1, strings.Count(writer.Body.String(), "event: message"))
}

func TestMCPHTTPStreamDeadlineFinishesWithToolError(t *testing.T) {
	service := &mcpSSEServicer{proceed: make(chan struct{}), finished: make(chan error, 1)}
	ts := httptest.NewServer(streamServer(t, service).HTTPHandler())
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	resp := postMCPWithProgress(ctx, t, ts.URL, "250", 7)
	defer func() { _ = resp.Body.Close() }()
	reader := bufio.NewReader(resp.Body)
	assert.Equal(t, http.StatusOK, resp.StatusCode)
	assert.Equal(t, "notifications/progress", readMCPEvent(t, reader)["method"])
	terminal := readMCPEvent(t, reader)
	assert.Equal(t, "stream-1", terminal["id"])
	result := terminal["result"].(map[string]any)
	assert.Equal(t, true, result["isError"])
	assert.Equal(t, "deadline_exceeded", result["error"].(map[string]any)["code"])
	_, err := reader.ReadByte()
	require.ErrorIs(t, err, io.EOF)
}

func TestMCPHTTPStreamLimitFinishesWithToolError(t *testing.T) {
	service := &boundedMCPStreamServicer{}
	server := streamServer(t, service)
	server.SetMaxUnaryResponseBytes(256)
	ts := httptest.NewServer(server.HTTPHandler())
	defer ts.Close()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	resp := postMCPWithProgress(ctx, t, ts.URL, "", 7)
	defer func() { _ = resp.Body.Close() }()
	reader := bufio.NewReader(resp.Body)
	require.Equal(t, http.StatusOK, resp.StatusCode)
	assert.Equal(t, "notifications/progress", readMCPEvent(t, reader)["method"])
	terminal := readMCPEvent(t, reader)
	assert.Equal(t, "stream-1", terminal["id"])
	assert.Equal(t, "resource_exhausted", terminal["result"].(map[string]any)["error"].(map[string]any)["code"])
	assert.Less(t, service.sends.Load(), int32(1000))
}
