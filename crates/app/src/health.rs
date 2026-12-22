use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use pagermaid_services::StatusSnapshot;
use serde_json::{json, Value};

pub struct Health {
    started: Instant,
    connected: AtomicBool,
    seen: AtomicU64,
    finished: AtomicU64,
    failed: AtomicU64,
    active: AtomicU64,
    last_update: AtomicU64,
    reloads: AtomicU64,
    recovered_workers: AtomicU64,
}

impl Health {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            connected: AtomicBool::new(false),
            seen: AtomicU64::new(0),
            finished: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            active: AtomicU64::new(0),
            last_update: AtomicU64::new(0),
            reloads: AtomicU64::new(0),
            recovered_workers: AtomicU64::new(0),
        }
    }

    pub fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Relaxed);
    }

    pub fn begin(&self) -> Update<'_> {
        self.seen.fetch_add(1, Ordering::Relaxed);
        self.active.fetch_add(1, Ordering::Relaxed);
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.last_update.store(seconds, Ordering::Relaxed);
        Update {
            owner: self,
            succeeded: false,
        }
    }

    pub fn reloaded(&self) {
        self.reloads.fetch_add(1, Ordering::Relaxed);
    }

    pub fn recovered_worker(&self) {
        self.recovered_workers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn status_snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            connected: self.connected.load(Ordering::Relaxed),
            uptime_seconds: pagermaid_services::PROCESS_STARTED.elapsed().as_secs(),
            telegram_tl_layer: pagermaid_telegram::TL_LAYER,
        }
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "connected": self.connected.load(Ordering::Relaxed),
            "uptime_seconds": self.started.elapsed().as_secs(),
            "updates_received": self.seen.load(Ordering::Relaxed),
            "updates_completed": self.finished.load(Ordering::Relaxed),
            "updates_failed": self.failed.load(Ordering::Relaxed),
            "active_updates": self.active.load(Ordering::Relaxed),
            "last_update_unix": self.last_update.load(Ordering::Relaxed),
            "reloads": self.reloads.load(Ordering::Relaxed),
            "legacy_worker_restarts": self.recovered_workers.load(Ordering::Relaxed),
        })
    }
}

pub struct Update<'a> {
    owner: &'a Health,
    succeeded: bool,
}

impl Update<'_> {
    pub fn complete(mut self) {
        self.succeeded = true;
    }
}

impl Drop for Update<'_> {
    fn drop(&mut self) {
        let counter = if self.succeeded {
            &self.owner.finished
        } else {
            &self.owner.failed
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.owner.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_and_successful_dispatch_release_their_slots() {
        let health = Health::new();
        let first = health.begin();
        {
            let _cancelled = health.begin();
        }
        first.complete();
        let value = health.snapshot();
        assert_eq!(value["updates_received"], 2);
        assert_eq!(value["updates_failed"], 1);
        assert_eq!(value["updates_completed"], 1);
        assert_eq!(value["active_updates"], 0);
    }
}
