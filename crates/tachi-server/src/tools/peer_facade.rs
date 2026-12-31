use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router};

use crate::MemoryServer;
use tachi_params::PeerQueryParams;

#[tool_router(router = peer_tool_router, vis = "pub(crate)")]
impl MemoryServer {
    #[tool(
        description = "Read a peer publication (#1016). 'presence' reads the same-host claims board. Untargeted reads may also include signed remote_presence for a locally claimed project. 'run' requires target_session_client, resolves exactly one active locally admitted AgentIdentity plus dispatch, and returns status.json plus a safe progress tail. Other nouns are denied. Missing, conflicting, stale, or unavailable identity returns recipient_unresolved without fallback. Successful run includes a stable peer_publication_id and teaches only tachi_a2a(action='respond', recipient_agent_identity_id=..., subject_ref='peer_publication:...'). Current admitted recipient identity is required before a callback is exposed. Advisory only. No peer interruption, work authority, or execution grant. Returns peer-publication/v1."
    )]
    pub(crate) async fn peer_query(
        &self,
        Parameters(params): Parameters<PeerQueryParams>,
    ) -> Result<String, String> {
        #[cfg(unix)]
        let advisory = if params.target_session_client.is_none()
            && params.noun.trim().eq_ignore_ascii_case("presence")
        {
            crate::remote_a2a::observation(self, None).await
        } else {
            None
        };
        #[cfg(not(unix))]
        let advisory = None;
        crate::peer_ops::render_peer_query(self, params, advisory)
    }
}
