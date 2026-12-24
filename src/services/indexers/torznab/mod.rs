//! Torznab/newznab `Indexer` impl.
//!
//! The wire format is RSS 2.0 with `<torznab:attr name="X" value="Y"/>`
//! on each `<item>`, the same for both kinds (they differ in what the
//! download URL points at, and one item can offer both a torrent and an
//! NZB, so the parser is told the row's kind). It is regex-based, like
//! [`crate::services::rss::feed`], with no XML crate: the shape is
//! regular enough, and `quick-xml` is the way out if an indexer ever
//! sends something it can't read.
//!
//! A failed search can be an HTTP 200 with an `<error code="N"/>` body
//! or a non-200 (Prowlarr's 401 for a bad key); both are failures. A 429
//! starts the indexer's [`cooldown`](super::cooldown).

pub mod client;
pub mod parser;

pub use client::TorznabIndexer;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wiremock_tests;
