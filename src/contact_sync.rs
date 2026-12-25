use std::{future, pin::Pin, time::Duration};

use chrono::{DateTime, Utc};
use tokio::time::{Instant, sleep_until, timeout};
use tracing::warn;

use crate::signal::SignalManager;

const CONTACT_SYNC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const CONTACT_SYNC_RETRY: Duration = Duration::from_secs(15 * 60);
/// Retries of incomplete syncs before falling back to the regular interval
const MAX_INCOMPLETE_RETRIES: u32 = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub struct ContactSync {
    due: Instant,
    queue_drained: bool,
    incomplete_retries: u32,
    request: Option<Pin<Box<dyn Future<Output = anyhow::Result<()>>>>>,
}

impl ContactSync {
    pub fn new(last_request: Option<DateTime<Utc>>) -> Self {
        let elapsed = last_request
            .and_then(|at| (Utc::now() - at).to_std().ok())
            .unwrap_or(CONTACT_SYNC_INTERVAL);
        Self {
            due: Instant::now() + CONTACT_SYNC_INTERVAL.saturating_sub(elapsed),
            queue_drained: false,
            incomplete_retries: 0,
            request: None,
        }
    }

    pub fn on_connected(&mut self) {
        self.queue_drained = false;
        self.request = None;
    }

    pub fn on_queue_drained(&mut self) {
        self.queue_drained = true;
    }

    /// Returns whether a retry was scheduled.
    pub fn on_received(&mut self, complete: bool) -> bool {
        if complete {
            self.incomplete_retries = 0;
            return false;
        }
        let retry_at = Instant::now() + CONTACT_SYNC_RETRY;
        if self.request.is_some() || self.due <= retry_at {
            warn!("incomplete contact sync; next request is already pending");
            return false;
        }
        if self.incomplete_retries >= MAX_INCOMPLETE_RETRIES {
            warn!("incomplete contact sync; too many retries");
            return false;
        }
        warn!("incomplete contact sync; scheduling retry");
        self.incomplete_retries += 1;
        self.due = retry_at;
        true
    }

    /// Waits until contacts were requested.
    ///
    /// Cancel-safe
    pub async fn next(&mut self, manager: &dyn SignalManager) -> DateTime<Utc> {
        loop {
            if let Some(request) = &mut self.request {
                let result = request.await;
                self.request = None;
                match result {
                    Ok(()) => {
                        self.due = Instant::now() + CONTACT_SYNC_INTERVAL;
                        return Utc::now();
                    }
                    Err(error) => {
                        warn!(%error, "failed to sync contacts; scheduling retry");
                        self.due = Instant::now() + CONTACT_SYNC_RETRY;
                    }
                }
            }
            if !self.queue_drained {
                future::pending::<()>().await;
            }
            sleep_until(self.due).await;
            self.due = Instant::now() + CONTACT_SYNC_RETRY;
            let mut manager = manager.clone_boxed();
            self.request = Some(Box::pin(async move {
                timeout(REQUEST_TIMEOUT, manager.request_contacts()).await?
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::timeout;

    use crate::signal::test::SignalManagerMock;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    /// Connected, with the offline queue processed and a request due
    fn due_sync() -> ContactSync {
        let mut sync = ContactSync::new(None);
        sync.on_connected();
        sync.on_queue_drained();
        sync
    }

    /// Polls `next` for the given time and then cancels it
    async fn poll_for(sync: &mut ContactSync, manager: &SignalManagerMock, duration: Duration) {
        assert!(
            timeout(duration, sync.next(manager)).await.is_err(),
            "unexpected contact request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn new_without_last_request_is_due() {
        assert_eq!(ContactSync::new(None).due, Instant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn new_waits_for_rest_of_interval() {
        let sync = ContactSync::new(Some(Utc::now() - 23 * HOUR));
        let remaining = sync.due - Instant::now();
        // the wall clock is not paused
        assert!(remaining <= HOUR && remaining > HOUR - 60 * SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn new_with_old_or_future_last_request_is_due() {
        for at in [Utc::now() - 48 * HOUR, Utc::now() + HOUR] {
            assert_eq!(ContactSync::new(Some(at)).due, Instant::now());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn next_waits_for_drained_queue() {
        let manager = SignalManagerMock::new();
        let mut sync = ContactSync::new(None);
        sync.on_connected();

        poll_for(&mut sync, &manager, 48 * HOUR).await;
        assert_eq!(manager.contact_requests.get(), 0);

        sync.on_queue_drained();
        sync.next(&manager).await;
        assert_eq!(manager.contact_requests.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn next_requests_once_per_interval() {
        let manager = SignalManagerMock::new();
        let mut sync = due_sync();

        let start = Instant::now();
        sync.next(&manager).await;
        assert_eq!(start.elapsed().as_secs(), 0);

        sync.next(&manager).await;
        assert_eq!(start.elapsed().as_secs(), CONTACT_SYNC_INTERVAL.as_secs());
        assert_eq!(manager.contact_requests.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_request_is_retried() {
        let manager = SignalManagerMock::new();
        manager.contact_request_fails.set(true);
        let mut sync = due_sync();

        let start = Instant::now();
        poll_for(&mut sync, &manager, CONTACT_SYNC_RETRY - SECOND).await;
        assert_eq!(manager.contact_requests.get(), 1);

        manager.contact_request_fails.set(false);
        sync.next(&manager).await;
        assert_eq!(start.elapsed().as_secs(), CONTACT_SYNC_RETRY.as_secs());
        assert_eq!(manager.contact_requests.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_request_is_retried() {
        let manager = SignalManagerMock::new();
        manager.contact_request_delay.set(48 * HOUR);
        let mut sync = due_sync();

        poll_for(&mut sync, &manager, 60 * SECOND).await;
        assert_eq!(manager.contact_requests.get(), 1);

        manager.contact_request_delay.set(Duration::ZERO);
        timeout(CONTACT_SYNC_RETRY, sync.next(&manager))
            .await
            .expect("request did not time out");
        assert_eq!(manager.contact_requests.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn canceled_next_keeps_request() {
        let manager = SignalManagerMock::new();
        manager.contact_request_delay.set(10 * SECOND);
        let mut sync = due_sync();

        let start = Instant::now();
        poll_for(&mut sync, &manager, 5 * SECOND).await;
        sync.next(&manager).await;
        assert_eq!(start.elapsed().as_secs(), 10);
        assert_eq!(manager.contact_requests.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_drops_request_but_keeps_cooldown() {
        let manager = SignalManagerMock::new();
        manager.contact_request_delay.set(10 * SECOND);
        let mut sync = due_sync();

        let start = Instant::now();
        poll_for(&mut sync, &manager, 5 * SECOND).await;
        manager.contact_request_delay.set(Duration::ZERO);

        sync.on_connected();
        assert!(!sync.queue_drained);
        sync.on_queue_drained();
        sync.next(&manager).await;
        assert_eq!(start.elapsed().as_secs(), CONTACT_SYNC_RETRY.as_secs());
        assert_eq!(manager.contact_requests.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_sync_is_retried() {
        let manager = SignalManagerMock::new();
        let mut sync = due_sync();
        sync.next(&manager).await;

        sync.on_received(false);
        assert_eq!(sync.due, Instant::now() + CONTACT_SYNC_RETRY);
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_sync_does_not_delay_due_request() {
        let mut sync = ContactSync::new(None);
        sync.on_connected();

        sync.on_received(false);
        assert_eq!(sync.due, Instant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_sync_does_not_affect_request_in_flight() {
        let manager = SignalManagerMock::new();
        manager.contact_request_delay.set(10 * SECOND);
        let mut sync = due_sync();

        poll_for(&mut sync, &manager, 5 * SECOND).await;
        sync.on_received(false);
        sync.next(&manager).await;
        assert_eq!(sync.due, Instant::now() + CONTACT_SYNC_INTERVAL);
        assert_eq!(manager.contact_requests.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_sync_retries_are_limited() {
        let manager = SignalManagerMock::new();
        let mut sync = due_sync();

        for _ in 0..MAX_INCOMPLETE_RETRIES {
            sync.next(&manager).await;
            assert!(sync.on_received(false));
        }

        // back to the regular interval, also for the following syncs
        for _ in 0..2 {
            sync.next(&manager).await;
            assert!(!sync.on_received(false));
            assert_eq!(sync.due, Instant::now() + CONTACT_SYNC_INTERVAL);
        }

        // a complete sync allows retries again
        assert!(!sync.on_received(true));
        assert!(sync.on_received(false));
        assert_eq!(sync.due, Instant::now() + CONTACT_SYNC_RETRY);
    }
}
