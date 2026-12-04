package invariant

import (
	"encoding/json"
	"fmt"
	"net/http"
	"time"
)

const (
	mcpMaxProgressTokenBytes = 1024
	mcpProgressInterval      = 100 * time.Millisecond
)

type mcpHTTPStream struct {
	writer    http.ResponseWriter
	control   *http.ResponseController
	token     json.RawMessage
	fallback  []byte
	maxBytes  int64
	started   bool
	lastEvent time.Time
	writeErr  error
}

func newMCPHTTPStream(w http.ResponseWriter, req *jsonRPCRequest, maxBytes int64) *mcpHTTPStream {
	if req.ID == nil || req.Method != "tools/call" {
		return nil
	}
	if _, ok := w.(http.Flusher); !ok {
		return nil
	}
	var params struct {
		Meta struct {
			Token json.RawMessage `json:"progressToken"`
		} `json:"_meta"`
	}
	if json.Unmarshal(req.Params, &params) != nil || len(params.Meta.Token) > mcpMaxProgressTokenBytes {
		return nil
	}
	if !validMCPID(params.Meta.Token) {
		return nil
	}
	fallback, err := json.Marshal(mcpErr(req.ID, -32603, "MCP response failed"))
	if err != nil || int64(len(fallback)) > maxBytes {
		return nil
	}
	return &mcpHTTPStream{
		writer:   w,
		control:  http.NewResponseController(w),
		token:    params.Meta.Token,
		fallback: fallback,
		maxBytes: maxBytes,
	}
}

func (s *mcpHTTPStream) progress(count int) error {
	if s.writeErr != nil {
		return s.writeErr
	}
	now := time.Now()
	if !s.lastEvent.IsZero() && now.Sub(s.lastEvent) < mcpProgressInterval {
		return nil
	}
	payload, err := json.Marshal(map[string]any{
		"jsonrpc": "2.0",
		"method":  "notifications/progress",
		"params":  map[string]any{"progressToken": s.token, "progress": count},
	})
	if err != nil {
		return err
	}
	if int64(len(payload)) > s.maxBytes {
		return nil
	}
	if !s.started {
		s.writer.Header().Set("Content-Type", "text/event-stream")
		s.writer.Header().Set("Cache-Control", "no-store")
		s.writer.Header().Set("X-Accel-Buffering", "no")
		s.started = true
	}
	s.lastEvent = now
	return s.write(payload)
}

func (s *mcpHTTPStream) finish(response *jsonRPCResponse) {
	if s.writeErr != nil {
		return
	}
	payload, err := json.Marshal(response)
	if response == nil || err != nil || int64(len(payload)) > s.maxBytes {
		payload = s.fallback
	}
	_ = s.write(payload)
}

func (s *mcpHTTPStream) write(payload []byte) error {
	// Marshal compact JSON before framing so no embedded newlines become
	// additional SSE fields.
	_, s.writeErr = fmt.Fprintf(s.writer, "event: message\ndata: %s\n\n", payload)
	if s.writeErr == nil {
		s.writeErr = s.control.Flush()
	}
	return s.writeErr
}
