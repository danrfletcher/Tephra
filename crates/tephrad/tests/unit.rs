//! Aggregates `tests/unit/*.rs` into one test binary via `#[path]`
//! includes, the same convention `tephra-graph`'s `tests/unit.rs`
//! uses.

#[path = "rpc_fixtures/mod.rs"]
mod rpc_fixtures;

#[path = "unit/docs_locate.rs"]
mod docs_locate;
#[path = "unit/docs_requests.rs"]
mod docs_requests;
#[path = "unit/qualify_ambiguous.rs"]
mod qualify_ambiguous;
#[path = "unit/rename_event_state.rs"]
mod rename_event_state;
#[path = "unit/rpc_auth.rs"]
mod rpc_auth;
#[path = "unit/rpc_envelope.rs"]
mod rpc_envelope;
#[path = "unit/search_in_file.rs"]
mod search_in_file;
