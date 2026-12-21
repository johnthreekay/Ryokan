//! Sonarr shim tests, by topic: `auth` (the key middleware), `system`
//! (snapshots of the endpoints Seerr's connection test reads), `series`
//! (lookup, list, update, command), `queue`, and `helpers`.

mod auth;
mod helpers;
mod queue;
mod series;
mod system;
