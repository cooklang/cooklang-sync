use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::models::SyncStatus;
use crate::syncer::STORAGE_FULL;

/// Trait for receiving sync status updates
/// Implementations of this trait in foreign languages (Swift, etc.) will receive
/// real-time status updates during sync operations
#[cfg_attr(feature = "ffi", uniffi::export(with_foreign))]
pub trait SyncStatusListener: Send + Sync {
    fn on_status_changed(&self, status: SyncStatus);
    fn on_complete(&self, success: bool, message: Option<String>);
}

/// Passes on what the syncer or the indexer reports. The indexer is idle after
/// every scan, which must not hide that the account's storage is full: only
/// the syncer knows, and says so whenever it rests.
pub(crate) struct StatusRelay {
    listener: Arc<dyn SyncStatusListener>,
    storage_full: Arc<AtomicBool>,
    from_syncer: bool,
}

impl StatusRelay {
    /// The listeners for the indexer and for the syncer.
    pub(crate) fn pair(
        listener: Arc<dyn SyncStatusListener>,
    ) -> (Arc<dyn SyncStatusListener>, Arc<dyn SyncStatusListener>) {
        let storage_full = Arc::new(AtomicBool::new(false));
        let relay = |from_syncer| {
            Arc::new(StatusRelay {
                listener: Arc::clone(&listener),
                storage_full: Arc::clone(&storage_full),
                from_syncer,
            })
        };
        (relay(false), relay(true))
    }
}

impl SyncStatusListener for StatusRelay {
    fn on_status_changed(&self, status: SyncStatus) {
        let full = match &status {
            SyncStatus::Error { message } => message == STORAGE_FULL,
            SyncStatus::Idle => false,
            _ => return self.listener.on_status_changed(status),
        };
        if self.from_syncer {
            self.storage_full.store(full, Ordering::Relaxed);
        } else if self.storage_full.load(Ordering::Relaxed) {
            return self.listener.on_status_changed(SyncStatus::Error {
                message: STORAGE_FULL.into(),
            });
        }
        self.listener.on_status_changed(status)
    }

    fn on_complete(&self, success: bool, message: Option<String>) {
        self.listener.on_complete(success, message)
    }
}

/// Context for managing sync lifecycle, cancellation, and status updates
#[cfg_attr(feature = "ffi", derive(uniffi::Object))]
pub struct SyncContext {
    cancellation_token: CancellationToken,
    status_listener: std::sync::Mutex<Option<Arc<dyn SyncStatusListener>>>,
}

#[cfg_attr(feature = "ffi", uniffi::export)]
impl SyncContext {
    /// Creates a new sync context
    #[cfg_attr(feature = "ffi", uniffi::constructor)]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancellation_token: CancellationToken::new(),
            status_listener: std::sync::Mutex::new(None),
        })
    }

    /// Sets the status listener for this context
    pub fn set_listener(&self, listener: Arc<dyn SyncStatusListener>) {
        // Handle poisoned mutex by recovering the guard
        let mut listener_lock = self
            .status_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *listener_lock = Some(listener);
    }

    /// Cancels the sync operation
    pub fn cancel(&self) {
        self.cancellation_token.cancel();
    }
}

impl SyncContext {
    /// Notifies the status listener if one is set (internal use only)
    pub fn notify_status(&self, status: SyncStatus) {
        // Handle poisoned mutex by recovering the guard
        let listener_lock = self
            .status_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(listener) = listener_lock.as_ref() {
            listener.on_status_changed(status);
        }
    }

    /// Returns a child token for passing to async tasks (internal use only)
    ///
    /// This uses `child_token()` rather than `clone()` to enable hierarchical cancellation:
    /// - When the parent context is cancelled, all child tokens are automatically cancelled
    /// - This allows the sync operation to spawn multiple tasks that all respect cancellation
    /// - Cancelling a child token does NOT cancel the parent or sibling tasks
    ///
    /// This pattern is recommended by tokio-util for managing cancellation across task hierarchies.
    pub fn token(&self) -> CancellationToken {
        self.cancellation_token.child_token()
    }

    /// Returns a clone of the status listener (internal use only)
    pub fn listener(&self) -> Option<Arc<dyn SyncStatusListener>> {
        // Handle poisoned mutex by recovering the guard
        let listener_lock = self
            .status_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        listener_lock.clone()
    }
}

#[cfg(test)]
mod status_relay_tests {
    use super::*;

    #[derive(Default)]
    struct Seen(std::sync::Mutex<Vec<String>>);

    impl SyncStatusListener for Seen {
        fn on_status_changed(&self, status: SyncStatus) {
            self.0.lock().unwrap().push(format!("{status:?}"));
        }
        fn on_complete(&self, _success: bool, _message: Option<String>) {}
    }

    #[test]
    fn an_idle_indexer_does_not_hide_that_storage_is_full() {
        let seen = Arc::new(Seen::default());
        let (indexer, syncer) = StatusRelay::pair(seen.clone());
        let full = SyncStatus::Error {
            message: STORAGE_FULL.into(),
        };

        indexer.on_status_changed(SyncStatus::Idle);
        syncer.on_status_changed(full.clone());
        indexer.on_status_changed(SyncStatus::Indexing);
        indexer.on_status_changed(SyncStatus::Idle);
        syncer.on_status_changed(SyncStatus::Idle);
        indexer.on_status_changed(SyncStatus::Idle);

        let full = format!("{full:?}");
        assert_eq!(
            *seen.0.lock().unwrap(),
            ["Idle", &full, "Indexing", &full, "Idle", "Idle"]
        );
    }
}
