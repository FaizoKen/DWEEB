//! The servers DWEEB's bot is in, kept warm so a request never waits on the walk.
//!
//! Every server list the builder loads (`GET /api/guilds`) marks which of the
//! user's servers already have the bot, and that set comes from walking the
//! bot's own `/users/@me/guilds`, 200 servers a page. The walk is several
//! requests to a route Discord limits tightly (four at 459 servers, December
//! 2026), so a walk takes about a second even when paced, and the shared cache
//! only keeps its answer for a minute. Before this module, a server-list load
//! that found that minute over waited for a whole walk: 940 `/api/guilds`
//! requests between 2026-11-20 and 12-02 each spent ~1 s behind a 429 retry.
//!
//! So the last good answer is kept here, in process, for [`SERVE_STALE_FOR`].
//! A read that misses the short cache but holds a recent snapshot is answered
//! from it at once and starts one background walk (never more than one at a
//! time), and the next read gets the fresh set. Only a cold process, a snapshot
//! older than that, or an explicit refresh (`?fresh=true`, sent after a bot
//! add) still waits for the walk.
//!
//! A stale answer is only ever an annotation: "the bot is in this server" for
//! the picker, and whether the posted-message check asks the bot. Neither
//! grants anything; a call that needs the bot is refused by Discord when it
//! isn't there.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How old a snapshot may be and still answer a read without waiting. The
/// Top.gg poster walks every 30 minutes in production, so with it enabled the
/// snapshot never gets this old.
pub const SERVE_STALE_FOR: Duration = Duration::from_secs(60 * 60);

/// How old a snapshot may be and still stand in for a walk that *failed*. The
/// alternative is an empty set, which tells every user the bot is in none of
/// their servers, so an older but real answer is better, up to a point.
pub const FALLBACK_FOR: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
pub struct BotGuilds {
    last: Mutex<Option<(Instant, Arc<HashSet<String>>)>>,
    refreshing: Arc<AtomicBool>,
}

impl BotGuilds {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a walk's answer.
    pub fn store(&self, ids: Arc<HashSet<String>>, now: Instant) {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some((now, ids));
    }

    /// The last answer, if it is at most `max_age` old.
    pub fn recent(&self, now: Instant, max_age: Duration) -> Option<Arc<HashSet<String>>> {
        let last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        last.as_ref()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= max_age)
            .map(|(_, ids)| Arc::clone(ids))
    }

    /// Claim the one background refresh. `None` while another is running; the
    /// claim is released when the returned guard drops, panic included.
    pub fn begin_refresh(&self) -> Option<RefreshClaim> {
        self.refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| RefreshClaim(Arc::clone(&self.refreshing)))
    }
}

/// Held by the background refresh for as long as it runs.
pub struct RefreshClaim(Arc<AtomicBool>);

impl Drop for RefreshClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> Arc<HashSet<String>> {
        Arc::new(ids.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn nothing_is_served_before_the_first_walk() {
        let g = BotGuilds::new();
        assert!(g.recent(Instant::now(), SERVE_STALE_FOR).is_none());
    }

    #[test]
    fn a_snapshot_serves_until_it_is_too_old() {
        let g = BotGuilds::new();
        let t0 = Instant::now();
        g.store(set(&["1", "2"]), t0);
        let at = |d: Duration| g.recent(t0 + d, SERVE_STALE_FOR);
        assert_eq!(at(Duration::ZERO).map(|s| s.len()), Some(2));
        assert!(
            at(SERVE_STALE_FOR).is_some(),
            "the limit itself still serves"
        );
        assert!(at(SERVE_STALE_FOR + Duration::from_secs(1)).is_none());
        // A failed walk may still lean on it for longer.
        assert!(g.recent(t0 + SERVE_STALE_FOR * 2, FALLBACK_FOR).is_some());
    }

    #[test]
    fn a_newer_walk_replaces_the_snapshot() {
        let g = BotGuilds::new();
        let t0 = Instant::now();
        g.store(set(&["1"]), t0);
        g.store(set(&["1", "2", "3"]), t0 + Duration::from_secs(5));
        let now = t0 + Duration::from_secs(6);
        assert_eq!(g.recent(now, SERVE_STALE_FOR).map(|s| s.len()), Some(3));
    }

    #[test]
    fn only_one_background_refresh_runs_at_a_time() {
        let g = BotGuilds::new();
        let first = g.begin_refresh();
        assert!(first.is_some());
        assert!(
            g.begin_refresh().is_none(),
            "a second is refused while one runs"
        );
        drop(first);
        assert!(g.begin_refresh().is_some(), "and allowed once it finished");
    }

    #[test]
    fn a_refresh_that_panics_still_releases_its_claim() {
        let g = Arc::new(BotGuilds::new());
        let g2 = Arc::clone(&g);
        let joined = std::thread::spawn(move || {
            let _claim = g2.begin_refresh().expect("free");
            panic!("walk blew up");
        })
        .join();
        assert!(joined.is_err());
        assert!(g.begin_refresh().is_some());
    }
}
