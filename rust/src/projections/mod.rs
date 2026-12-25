//! Projections — wire surfaces that all sit on the same `Server` core.

pub mod cli;
pub mod grpc;
pub mod http;
pub(crate) mod http_client;
pub mod mcp;
pub(crate) mod mcp_discovery;
mod mcp_http_modern;
pub mod openapi;
pub mod serve;

pub use cli::cli_write;
pub use http::{HttpRouterOptions, http_router, http_router_with_options, serve_http};
pub use mcp::{
    LazyMcpConfig, MCP_PROTOCOL_VERSION, McpDiscoveryMode, mcp_dispatch, serve_mcp_stdio,
};
pub use openapi::{OpenApiConfig, llms_txt, openapi_spec};
pub use serve::{Projection, ServeError, serve};
