//! The agent's context window: probing, setting, deriving and forgetting it.

use super::*;

impl Agent {
    pub async fn probe_context_window(&self) -> Option<u32> {
        if self.resolved.is_acp() {
            return None;
        }
        // The plan's window is its model list's: no endpoint or models.dev
        // figure describes it.
        if self.resolved.is_chatgpt_plan() {
            return self.resolved.context_window();
        }
        if let Some(n) = self.client.context_window().await {
            return Some(n);
        }
        // ChatGPT's `/v1/models` 401s (the client returned `None` above), so resolve
        // per-model from the account catalog cache — NOT models.dev, whose
        // cross-provider fallback would return the same-id API model's (different)
        // window. Mirrors `context_window_for`; keeps every probe path consistent.
        if self.client.base_url() == CHATGPT_CODEX_BASE_URL {
            return self.resolved.context_window();
        }
        hrdr_llm::catalog::context_window(
            catalog_provider_key(Some(self.provider_name())).as_deref(),
            &self.client.model,
        )
        .await
    }

    /// Tell the agent its context window — e.g. a frontend that probed the
    /// endpoint for its status bar can hand the figure over instead of making the
    /// agent probe again. The agent discovers it on its own if nobody does.
    pub fn set_context_window(&mut self, window: Option<u32>) {
        self.context_window = window;
        self.context_window_probed = window.is_some();
        self.publish_chrome();
    }

    /// The context window in force, if known.
    pub fn context_window(&self) -> Option<u32> {
        self.context_window
    }

    /// Learn this agent's context window if the config did not supply one, using
    /// the **local model catalog only**.
    ///
    /// The agent has always been *able* to ask the endpoint
    /// ([`Agent::probe_context_window`]) but never did so for itself — only
    /// frontends probed, and they kept the answer in frontend state. So a headless
    /// run, and every delegated sub-agent, had `context_window: None` and could
    /// never work out that it was full.
    ///
    /// Deliberately no HTTP here: this runs inside a turn, and firing an
    /// out-of-band request at the endpoint mid-turn is a surprise nobody asked for
    /// (it also interleaves with the very stream we are about to open). Endpoint
    /// probing stays where it belongs — at the edges, in `Agent::new`'s caller and
    /// on a provider switch — and whoever does it hands the figure over with
    /// [`Agent::set_context_window`]. Consulted until it answers, once per model:
    /// a catalog that was not cached yet when the model was adopted (it is warmed
    /// in the background at startup) is picked up the next time this runs.
    pub(crate) fn ensure_context_window(&mut self) {
        if self.context_window_probed {
            return;
        }
        // The window the identity resolves to — `(endpoint, model)`, network-free.
        let Some(window) = self.resolved.context_window() else {
            return;
        };
        self.context_window = Some(window);
        self.context_window_probed = true;
        self.publish_chrome();
    }

    /// Test hook: run the network-free window derivation a turn runs before it
    /// judges whether to compact ([`Self::ensure_context_window`]), so an
    /// integration test can watch a catalog that lands later reach the agent.
    /// Production code never calls this.
    #[doc(hidden)]
    pub fn ensure_context_window_for_test(&mut self) {
        self.ensure_context_window();
    }

    /// Forget what we knew about the window — the model or endpoint changed, so
    /// the old figure describes a different model. It is re-learned on demand.
    pub(super) fn invalidate_context_window(&mut self) {
        self.context_window = None;
        self.context_window_probed = false;
        self.self_compact_failed_at = None;
    }
}
