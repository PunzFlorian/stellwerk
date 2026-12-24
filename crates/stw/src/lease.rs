//! Keep a lease alive while a long-running command uses it.

use std::time::Duration;

use crate::client::{self, Client};

/// TTL of a lease a command keeps alive. Short, so a crashed client frees the board soon.
pub const TTL_SECS: u64 = 60;
/// How often [`keep`] renews: well below the TTL, so a renew the daemon answers late
/// still counts.
pub const EVERY: Duration = Duration::from_secs(20);

/// Renew the lease to [`TTL_SECS`] now and every [`EVERY`], until a renew fails; returns
/// that error. Renew only extends, so a longer lease is left as it is.
pub async fn keep(c: &Client, id: &str, token: &str) -> client::Error {
    let mut tick = tokio::time::interval(EVERY);
    loop {
        tick.tick().await;
        if let Err(e) = c.renew(id, token, TTL_SECS).await {
            return e;
        }
    }
}
