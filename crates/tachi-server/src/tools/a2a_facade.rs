use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};
use tachi_params::TachiA2aParams;

use crate::MemoryServer;

#[tool_router(router = a2a_tool_router, vis = "pub(crate)")]
impl MemoryServer {
    #[tool(
        description = "Same-host, advisory only. Private mail: respond, send to an admitted peer, status for headers, receive to consume. Asynchronous discussions: post, reply, feed (non-consuming). Project only unless shared=true explicitly selects the host commons. Identity and project come from this connection. No work or execution authority."
    )]
    pub(crate) async fn tachi_a2a(
        &self,
        Parameters(params): Parameters<TachiA2aParams>,
    ) -> Result<String, String> {
        crate::a2a_ops::handle_tachi_a2a(self, params)
    }
}
