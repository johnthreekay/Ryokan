//! Deluge wiremock tests. Every RPC goes to `/json` and is told apart by
//! the body's `method`, so [`fixture`]'s `install_rpc` mounts a response
//! per method.

mod add;
mod connect;
mod control;
mod files;
mod fixture;
mod list;
mod remove;
mod restart;
mod seed_rules;
