//! Projections — wire surfaces that all sit on the same `Server` core.

pub mod cli;
pub mod grpc;
pub mod http;
pub(crate) mod http_client;
pub mod http_transcoding;
pub mod mcp;
pub mod mcp_discovery;
mod mcp_http_modern;
pub mod openapi;
pub mod serve;

pub use cli::cli_write;
pub use http::{
    HttpErrorSanitizer, HttpRouterOptions, http_router, http_router_with_options, serve_http,
};
pub use http_transcoding::{
    CustomHttpPattern, HttpRule, HttpTranscoder, HttpTranscodingRule, MatchedHTTPRoute,
    PathTemplate,
};
pub use mcp::{
    LazyMcpConfig, MCP_PROTOCOL_VERSION, McpDiscoveryMode, mcp_dispatch, serve_mcp_stdio,
};
pub use mcp_discovery::{
    McpBeforeInvokeHook, McpCallContext, McpConfig, McpErrorFormatter, McpInvokeRequest,
    McpResultFormatter, McpTool, McpToolFilter, McpToolHandler, McpToolMetadataProvider,
};
pub use openapi::{OpenApiConfig, llms_txt, openapi_spec};
pub use serve::{Projection, ServeError, serve};
