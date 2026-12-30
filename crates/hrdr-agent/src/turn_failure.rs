//! Why a turn failed, as far as it decides whether the same turn can succeed
//! later.

use crate::{
    BudgetCapReached,
    UnpricedBudgetRefusal,
    UserPromptHookBlocked,
};

/// What has to change before the same turn can succeed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnFailure {
    /// Nothing about the request: the provider is down, unreachable or over its
    /// limit, or the account has no balance or quota left. Time can fix it.
    Provider,
    /// The key or login was refused (401). Only another one helps: a fixed key is
    /// sent again as it is.
    Credentials,
    /// The request, a limit the user set or a hook, or a cause nobody knows.
    #[default]
    Other,
}

impl TurnFailure {
    /// Classify a failed turn as the session seam reports it, keeping the
    /// retry distinction between a refused credential and a provider outage.
    ///
    /// `acp` marks an ACP-backed agent, whose conversation it keeps itself: a
    /// failure there is never retried by running the turn again.
    pub fn from_seam(kind: crate::FailureKind, message: &str, acp: bool) -> Self {
        if acp {
            return Self::Other;
        }
        match kind {
            crate::FailureKind::Provider => {
                if let Some(status) = chat_status(message) {
                    if status == 401 {
                        Self::Credentials
                    } else if matches!(status, 402 | 500..=599) {
                        Self::Provider
                    } else if matches!(status, 408 | 429) {
                        // Transient HTTP statuses (`ChatErrorKind::Transient`).
                        Self::Provider
                    } else {
                        Self::Other
                    }
                } else if hrdr_llm::is_transient(&anyhow::anyhow!(message.to_string())) {
                    Self::Provider
                } else {
                    Self::Other
                }
            }
            crate::FailureKind::MaxCost | crate::FailureKind::Config | crate::FailureKind::Hook => {
                Self::Other
            }
        }
    }

    /// Classify the error a turn of the built-in agent ended with.
    pub(crate) fn of(error: &anyhow::Error) -> Self {
        // hrdr's own refusals come first: a connection that was refused has no
        // type, so `is_transient` reads its text, and a hook's reason for a block
        // can say "timed out" too.
        if error.is::<UserPromptHookBlocked>()
            || error.is::<BudgetCapReached>()
            || error.is::<UnpricedBudgetRefusal>()
        {
            return Self::Other;
        }
        if let Some(refusal) = error.downcast_ref::<hrdr_llm::ChatError>() {
            if refusal.status == Some(401) {
                return Self::Credentials;
            }
            // A gateway's own codes included, which `is_transient` does not all
            // know (Cloudflare's 520 and 521).
            let provider_status = matches!(refusal.status, Some(402 | 500..=599));
            if provider_status || refusal.kind == hrdr_llm::ChatErrorKind::UsageLimit {
                return Self::Provider;
            }
        }
        // Too long a request stays too long. When compacting could not help, the
        // error has no type and quotes the provider, whose words can say anything.
        if hrdr_llm::is_context_overflow(error) {
            return Self::Other;
        }
        if hrdr_llm::is_transient(error) {
            Self::Provider
        } else {
            Self::Other
        }
    }
}

/// The HTTP status a chat-endpoint failure message names, when it came from
/// the typed provider error path.
fn chat_status(message: &str) -> Option<u16> {
    let start =
        message.find(hrdr_llm::CHAT_ENDPOINT_PHRASE)? + hrdr_llm::CHAT_ENDPOINT_PHRASE.len();
    let digits: String = message[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use hrdr_llm::{
        ChatError,
        ChatErrorKind,
    };

    use super::*;

    fn refused(status: Option<u16>, kind: ChatErrorKind) -> anyhow::Error {
        anyhow::Error::new(ChatError {
            status,
            retry_after: None,
            kind,
            message: "the endpoint said no".to_string(),
        })
    }

    #[test]
    fn a_failure_is_the_providers_the_keys_or_neither() {
        use ChatErrorKind::{
            Other,
            Overflow,
            Timeout,
            Transient,
            UsageLimit,
        };
        for (error, expected) in [
            (refused(Some(401), Other), TurnFailure::Credentials),
            (refused(Some(402), Other), TurnFailure::Provider),
            (refused(Some(429), Transient), TurnFailure::Provider),
            (refused(Some(429), UsageLimit), TurnFailure::Provider),
            // How some providers refuse an empty balance.
            (refused(Some(400), UsageLimit), TurnFailure::Provider),
            (refused(Some(503), Transient), TurnFailure::Provider),
            (refused(Some(500), Other), TurnFailure::Provider),
            (refused(Some(521), Other), TurnFailure::Provider),
            (refused(None, Timeout), TurnFailure::Provider),
            // Refused for what the request holds.
            (refused(Some(400), Other), TurnFailure::Other),
            (refused(Some(403), Other), TurnFailure::Other),
            (refused(Some(413), Overflow), TurnFailure::Other),
            (
                anyhow::anyhow!(
                    "context window exceeded and the current turn is too large to compact \
                     (3 messages, nothing left to shrink) — chat endpoint returned 400: \
                     prompt is too long, connection closed"
                ),
                TurnFailure::Other,
            ),
            // No connection: the client adds its context to an untyped error.
            (
                anyhow::anyhow!("connection refused").context("chat stream request failed"),
                TurnFailure::Provider,
            ),
            // The caller's context hides no type.
            (
                refused(Some(402), Other).context("running the turn"),
                TurnFailure::Provider,
            ),
            (anyhow::anyhow!("no such tool"), TurnFailure::Other),
        ] {
            assert_eq!(TurnFailure::of(&error), expected, "{error:#}");
        }
    }

    #[test]
    fn hrdrs_own_refusals_are_not_the_providers_whatever_they_say() {
        for error in [
            anyhow::Error::new(UserPromptHookBlocked {
                reason: "policy check timed out: connection reset".to_string(),
            }),
            anyhow::Error::new(BudgetCapReached {
                spent_usd: 5.0,
                cap_usd: 5.0,
            }),
            anyhow::Error::new(UnpricedBudgetRefusal {
                model: "local://connection".to_string(),
            }),
        ] {
            assert_eq!(TurnFailure::of(&error), TurnFailure::Other, "{error:#}");
        }
    }
}
