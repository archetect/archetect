use archetect_core::errors::ArchetectError;
use archetect_core::Archetect;

pub fn handle_mcp_subcommand(archetect: Archetect) -> Result<(), ArchetectError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");

    let served = runtime.block_on(async { archetect_mcp::serve_stdio(archetect).await });
    // The client is gone: a catalog index build still blocked on a source that never answers is
    // left to end with the process, never waited on, as dropping the runtime would.
    runtime.shutdown_background();
    served.map_err(|err| ArchetectError::GeneralError(format!("MCP server error: {}", err)))
}
