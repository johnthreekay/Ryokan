//! Webhook receivers. `POST /api/webhook/autobrr` takes autobrr's pushes
//! of IRC-announced releases, keyed by the API key on Settings →
//! Indexers. A new receiver goes here beside it.

pub mod autobrr;

#[cfg(test)]
mod tests;
