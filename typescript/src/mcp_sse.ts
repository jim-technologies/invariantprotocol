import { TransformStream } from "node:stream/web";

import { isJsonRpcObject, mcpToolErrorResponse, validJsonRpcId } from "./mcp.js";
import { mcpWithResultFields } from "./mcp_http_modern.js";

type McpResult = Record<string, unknown> | undefined;

export const MCP_PROGRESS_STARTED = Symbol("MCP progress started");
const MAX_TOKEN_BYTES = 1024;
const PROGRESS_INTERVAL_MS = 100;

export function mcpProgressStream(
  request: Record<string, unknown>,
  maxBytes: number,
  resultFields?: Record<string, unknown>,
) {
  const id = request.id;
  if (request.method !== "tools/call" || !validJsonRpcId(id)) return;
  if (!isJsonRpcObject(request.params) || !isJsonRpcObject(request.params._meta)) return;
  const token = request.params._meta.progressToken;
  if (!validJsonRpcId(token) || Buffer.byteLength(JSON.stringify(token)) > MAX_TOKEN_BYTES) return;
  const fallback = JSON.stringify({
    jsonrpc: "2.0",
    id,
    error: { code: -32603, message: "MCP response failed" },
  });
  if (Buffer.byteLength(fallback) > maxBytes) return;

  const stream = new TransformStream<Uint8Array>();
  const writer = stream.writable.getWriter();
  let notifyStarted!: () => void;
  const started = new Promise<typeof MCP_PROGRESS_STARTED>((resolve) => {
    notifyStarted = () => resolve(MCP_PROGRESS_STARTED);
  });
  let nextProgressAt = -Infinity;
  const write = (payload: string) => writer.write(Buffer.from(`event: message\ndata: ${payload}\n\n`));

  return {
    started,

    async notify(count: number) {
      const now = performance.now();
      if (now < nextProgressAt) return;
      const payload = JSON.stringify({
        jsonrpc: "2.0",
        method: "notifications/progress",
        params: { progressToken: token, progress: count },
      });
      if (Buffer.byteLength(payload) > maxBytes) return;
      nextProgressAt = now + PROGRESS_INTERVAL_MS;
      notifyStarted();
      await write(payload);
    },

    body(
      result: Promise<McpResult>,
      signal: AbortSignal,
      abortRequest: () => void,
      cleanup: () => void,
    ): AsyncIterable<Uint8Array> {
      let disposed = false;
      const dispose = () => {
        if (disposed) return;
        disposed = true;
        signal.removeEventListener("abort", abort);
        cleanup();
      };
      const abort = () => {
        abortRequest();
        dispose();
        void writer.abort(signal.reason).catch(() => undefined);
      };
      if (signal.aborted) abort();
      else signal.addEventListener("abort", abort, { once: true });
      const finish = async () => {
        try {
          const answer = await result.catch((error: unknown) => mcpToolErrorResponse(id, error));
          if (disposed) return;
          const payload = JSON.stringify(mcpWithResultFields(answer, resultFields));
          await write(payload && Buffer.byteLength(payload) <= maxBytes ? payload : fallback);
        } catch {
          // Disconnects can reject queued writes after sending has started.
        } finally {
          await writer.close().catch(() => undefined);
          dispose();
        }
      };
      void finish();

      return {
        [Symbol.asyncIterator]() {
          const iterator = stream.readable.values();
          return {
            next: () => iterator.next(),
            return: async () => {
              if (!disposed) abort();
              return iterator.return?.() ?? { done: true as const, value: undefined };
            },
          };
        },
      };
    },
  };
}
