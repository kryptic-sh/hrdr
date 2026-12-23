# Hub transcript logic that belongs elsewhere

Raised 2026-12-20.

**Open:** the hub is only a network stack (plan 24): `HubEvent` is its own
transcript schema; `bound_hub_event` truncates per field so hub history differs
from the transcript; `HubServerState::record_event` injects a made-up
`HubEvent::Notice` ("N event(s) did not reach the hub") beside the SSE `Gap`
control frame; the replay ring doubles as history (`push_event`,
`catch_up_from_state`, `summary`'s `event_count`); child metadata
(`HubChildRegistration` label/provider/model/state, `HubSessionRecord`
`child_label`/`children`, `derive_child_hub_session_id`) duplicates the session
store.

**What it takes:** move durable transcript/history, child metadata and
missed-event notices out of the hub network stack per plan 24 Slice 5 and plan
28 Slice 5; re-plan with the transcript core.
