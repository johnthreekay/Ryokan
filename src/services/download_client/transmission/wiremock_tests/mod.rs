//! Transmission wiremock tests, split by RPC method. `fixture.rs` holds the
//! mock server with Transmission's 409 session-id handshake pre-installed.

mod add;
mod control;
mod files;
mod fixture;
mod labels;
mod list;
mod seed_rules;
mod session_handshake;
