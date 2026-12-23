//! Sonarr shim tests, by topic: `auth` (the key middleware), `system`
//! (snapshots of the endpoints Seerr's connection test reads), `series`
//! (lookup, list, update, command), `queue`, `episode` (Bazarr),
//! `dashboards`, `indexer` (Prowlarr's sync) and `helpers`.

mod auth;
mod dashboards;
mod episode;
mod helpers;
mod indexer;
mod queue;
mod series;
mod system;
