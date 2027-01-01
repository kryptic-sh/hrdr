//! Messaging between agents and sessions: the cross-session handles, the relays
//! to the main agent and to siblings, and the peer-access grant.

use std::sync::Arc;

use super::{
    AgentRegistry,
    MAIN_KEY,
};
#[cfg(doc)]
use crate::Mailbox;
use crate::messaging::SendStatus;
use crate::router::{
    Destination,
    EMPTY_MESSAGE,
    Message,
    Receipt,
    Refused,
    over_limit_message,
};
use crate::{
    AgentId,
    Origin,
    PeerKind,
    Steer,
};

/// What a same-session relay answers when the sending key names no entry.
const SENDER_UNREGISTERED: &str = "calling sub-agent is no longer registered";

/// A live sibling sub-agent in the same session, as returned by
/// [`AgentRegistry::sibling_peers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiblingPeer {
    /// Frontend registry key for this sibling.
    pub key: u64,
    /// Model-facing background task id (`task#<bg_id>`).
    pub bg_id: u64,
    /// Human-readable task label.
    pub label: String,
    /// Whether a turn is currently in flight on this sibling.
    pub running: bool,
}

/// Remote peer delivery handles shared by the main agent's cross-session
/// messaging tools (`session_list`/`session_message`).
#[derive(Clone)]
pub struct RemotePeerContext {
    pub transport: Arc<crate::messaging::NetworkTransport>,
    pub peers: Arc<Vec<crate::messaging::PeerConfig>>,
    pub outbox: Arc<crate::messaging::Outbox>,
}

/// Live cross-session messaging handles attached to an [`AgentRegistry`] for
/// the main agent's role-aware messaging tools. Sub-agents have no
/// cross-session route; they only reach their own main and siblings in-process.
#[derive(Clone)]
pub struct CrossSessionPeerContext {
    pub messaging: tokio::sync::watch::Receiver<Option<Arc<crate::messaging::Messaging>>>,
    pub peer_discovery: Option<Arc<crate::messaging::PeerDiscovery>>,
    pub remote: Option<RemotePeerContext>,
}

impl AgentRegistry {
    /// Attach or clear the session's live cross-session messaging handles so
    /// granted sub-agents can discover and message other sessions.
    pub fn set_cross_session_messaging(&self, ctx: Option<CrossSessionPeerContext>) {
        *self
            .cross_session_messaging
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ctx;
    }

    /// Snapshot the session's cross-session messaging handles, if attached.
    pub fn cross_session_messaging(&self) -> Option<CrossSessionPeerContext> {
        self.cross_session_messaging
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Wake a frontend waiting on the main agent's mailbox. Fired when
    /// same-session ingress is accepted onto it, so an idle main agent wakes
    /// even when cross-session messaging is disabled.
    pub fn main_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.main_wake)
    }

    /// Relay a direct verified peer message from live background sub-agent
    /// `from_key` to the session's main agent, without ending the sub-agent's
    /// run.
    ///
    /// Sends an `Origin::Peer(.., SubagentToMain)` message through the
    /// session's router, which records the [`crate::AgentEvent::PeerRelayed`]
    /// acceptance entry on [`MAIN_KEY`] and wakes an idle main agent through
    /// [`Self::main_wake`]. Returns [`SendStatus::Unavailable`] when no
    /// [`MAIN_KEY`] entry is registered. The sub-agent needs no `peer_access`
    /// grant for this route; only sibling DMs and cross-session main traffic
    /// are gated.
    pub fn relay_subagent_to_main(
        &self,
        from_key: u64,
        body: String,
    ) -> Result<SendStatus, String> {
        let router = self.router();
        let delivered = router.sender(from_key).and_then(|sender| {
            router.send(
                Destination::Agent(AgentId::Main),
                Message::new(
                    Origin::Peer(sender, PeerKind::SubagentToMain),
                    Steer::plain(body),
                ),
            )
        });
        match delivered {
            Ok(receipt) => Ok(receipt.delivered()),
            Err(Refused::EmptyBody) => Err(EMPTY_MESSAGE.to_string()),
            Err(Refused::OverLimit | Refused::TooLarge) => Err(over_limit_message()),
            Err(Refused::SenderUnregistered) => Err(SENDER_UNREGISTERED.to_string()),
            Err(Refused::SenderNotSubagent) => {
                Err("only live background sub-agents can message their main agent".to_string())
            }
            Err(Refused::MismatchedAttachments) => {
                Err("cross-session attachment frames cannot ride an in-session message".to_string())
            }
            Err(
                Refused::Unregistered
                | Refused::ViewOnly
                | Refused::Retired
                | Refused::NoPeerAccess
                | Refused::SelfMessage,
            ) => Ok(SendStatus::Unavailable),
        }
    }

    /// Grant or revoke same-session sibling peer DM access for live background
    /// sub-agent `key`.
    ///
    /// Returns `false` if `key` is not found, names [`MAIN_KEY`], is not a
    /// background sub-agent (`bg_id.is_none()`), is a view-only restored row,
    /// or (when granting) is confined to [`hrdr_tools::SandboxMode::Jail`] or
    /// is no longer live (neither running nor retained).
    pub fn set_peer_access(&self, key: u64, enabled: bool) -> bool {
        if key == MAIN_KEY {
            return false;
        }
        self.with(|v| {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return false;
            };
            if e.owns_session()
                || e.bg_id.is_none()
                || e.is_view_only_restored()
                || e.agent.is_none()
            {
                return false;
            }
            if enabled
                && (e.sandbox == hrdr_tools::SandboxMode::Jail
                    || (!e.running && e.retention.linger.is_none()))
            {
                return false;
            }
            e.peer_access = enabled;
            true
        })
    }

    /// Whether background sub-agent `key` currently holds same-session sibling
    /// peer DM access.
    pub fn has_peer_access(&self, key: u64) -> bool {
        if key == MAIN_KEY {
            return false;
        }
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .is_some_and(|e| !e.owns_session() && !e.is_view_only_restored() && e.peer_access)
        })
    }

    /// Live sibling background sub-agents in the same session, excluding
    /// [`MAIN_KEY`], `caller_key`, view-only restored rows, and finished runs
    /// that are no longer retained.
    pub fn sibling_peers(&self, caller_key: u64) -> Vec<SiblingPeer> {
        self.with(|v| {
            v.iter()
                .filter_map(|e| {
                    if e.owns_session()
                        || e.key == caller_key
                        || e.is_view_only_restored()
                        || e.agent.is_none()
                        || (!e.running && e.retention.linger.is_none())
                    {
                        return None;
                    }
                    let bg_id = e.bg_id?;
                    Some(SiblingPeer {
                        key: e.key,
                        bg_id,
                        label: e.label.clone(),
                        running: e.running,
                    })
                })
                .collect()
        })
    }

    /// Relay a direct peer message from granted sub-agent `from_key` to live
    /// sibling sub-agent `task#<to_bg_id>`.
    ///
    /// Sends an `Origin::Peer(.., SiblingToSibling)` message through the
    /// session's router, which checks `from_key` holds `peer_access`, delivers
    /// onto the addressed sibling's [`Mailbox`] (waking its retention `linger`,
    /// as [`Self::send_prompt`] does) and records one
    /// [`crate::AgentEvent::PeerRelayed`] entry on [`MAIN_KEY`] without
    /// pushing anything into [`MAIN_KEY`]'s mailbox.
    pub fn relay_sibling_dm(
        &self,
        from_key: u64,
        to_bg_id: u64,
        body: String,
    ) -> Result<SendStatus, String> {
        let router = self.router();
        let delivered = router.sender(from_key).and_then(|sender| {
            router.send(
                Destination::Agent(AgentId::Task(to_bg_id)),
                Message::new(
                    Origin::Peer(sender, PeerKind::SiblingToSibling),
                    Steer::plain(body),
                ),
            )
        });
        delivered
            .map(Receipt::delivered)
            .map_err(|refused| match refused {
                Refused::EmptyBody => EMPTY_MESSAGE.to_string(),
                Refused::OverLimit | Refused::TooLarge => over_limit_message(),
                Refused::SenderUnregistered => SENDER_UNREGISTERED.to_string(),
                Refused::SenderNotSubagent => {
                    "only live background sub-agents can send sibling peer DMs".to_string()
                }
                Refused::NoPeerAccess => "peer access is not granted for this sub-agent; ask the \
                                          main agent to grant it with `agent_peer_access`"
                    .to_string(),
                Refused::Unregistered | Refused::ViewOnly => format!(
                    "no live sibling sub-agent task#{to_bg_id}; call `session_list` for the \
                     current list"
                ),
                Refused::SelfMessage => "cannot send a peer DM to yourself".to_string(),
                Refused::Retired => {
                    format!("sibling sub-agent task#{to_bg_id} is no longer accepting messages")
                }
                Refused::MismatchedAttachments => {
                    "cross-session attachment frames cannot ride an in-session message".to_string()
                }
            })
    }
}
