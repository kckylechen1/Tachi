use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};

use crate::dlq_ops::handle_dlq_list;
use crate::tool_params::DlqListParams;
use crate::MemoryServer;

#[tool_router(router = handoff_tool_router, vis = "pub(crate)")]
impl MemoryServer {
    #[tool(
        description = "List dead letter queue entries (failed tool calls). Filter by status: pending, retrying, resolved, abandoned."
    )]
    pub(crate) async fn dlq_list(
        &self,
        Parameters(params): Parameters<DlqListParams>,
    ) -> Result<String, String> {
        handle_dlq_list(self, params).await
    }
}
