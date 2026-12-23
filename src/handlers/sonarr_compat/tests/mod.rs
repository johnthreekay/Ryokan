//! Sonarr shim tests, by topic: `auth` (the key middleware), `system`
//! (snapshots of the endpoints Seerr's connection test reads), `series`
//! (lookup, list, update, command), `queue`, `indexer` (Prowlarr's sync)
//! and `helpers`.

mod auth;
mod helpers;
mod indexer;
mod queue;
mod series;
mod system;
