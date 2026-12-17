use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Clients drop a request after 60 seconds, and so does nginx by default. A
/// poll has to end before that: one that nobody listens to any more would
/// take the next wake-up for itself.
const MAX_POLL_SECONDS: u64 = 55;

/// How long a device that stopped polling is remembered, so that a change
/// made while it was downloading or offline ends its next poll at once.
const FORGET_AFTER: Duration = Duration::from_secs(60 * 60);

/// The devices that poll for changes, by user.
pub(crate) struct ActiveClients {
    users: HashMap<i32, HashMap<String, Device>>,
}

struct Device {
    changes: watch::Sender<()>,
    /// Has seen the changes this device was told about. Polls wait on a copy.
    told: watch::Receiver<()>,
    last_poll: Instant,
}

impl Device {
    fn new(now: Instant) -> Self {
        let (changes, told) = watch::channel(());
        Device {
            changes,
            told,
            last_poll: now,
        }
    }

    fn is_polling(&self) -> bool {
        self.changes.receiver_count() > 1 // `told` is one
    }
}

pub(crate) fn init() -> Mutex<ActiveClients> {
    Mutex::new(ActiveClients {
        users: HashMap::new(),
    })
}

impl ActiveClients {
    /// Starts a poll. The receiver changes when there is something the device
    /// was not told about, which may be the case already. Every poll gets its
    /// own, so two polls of one device can't take each other's wake-up.
    pub(crate) fn register(
        &mut self,
        user_id: i32,
        uuid: &str,
        now: Instant,
    ) -> watch::Receiver<()> {
        self.forget_idle(now);

        let device = self
            .users
            .entry(user_id)
            .or_default()
            .entry(uuid.to_string())
            .or_insert_with(|| Device::new(now));
        device.last_poll = now;
        device.told.clone()
    }

    /// Records that a poll of this device is returning because of a change.
    /// The device lists the changes next, so it gets all made until now.
    pub(crate) fn told(&mut self, user_id: i32, uuid: &str) {
        if let Some(device) = self.users.get_mut(&user_id).and_then(|d| d.get_mut(uuid)) {
            device.told.borrow_and_update();
        }
    }

    /// Wakes the user's devices, except the one that made the change.
    pub(crate) fn notify(&self, user_id: i32, uuid: &str) {
        for (device_uuid, device) in self.users.get(&user_id).into_iter().flatten() {
            if device_uuid != uuid {
                device.changes.send_replace(());
            }
        }
    }

    fn forget_idle(&mut self, now: Instant) {
        self.users.retain(|_, devices| {
            devices.retain(|_, device| {
                device.is_polling() || now.duration_since(device.last_poll) < FORGET_AFTER
            });
            !devices.is_empty()
        });
    }
}

pub(crate) fn clamp_poll_seconds(seconds: u64) -> u64 {
    seconds.min(MAX_POLL_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_woken(poll: &watch::Receiver<()>) -> bool {
        poll.has_changed().unwrap()
    }

    #[test]
    fn notify_wakes_every_poll_of_the_users_other_devices() {
        let mutex = init();
        let mut clients = mutex.lock().unwrap();
        let now = Instant::now();
        let sender = clients.register(1, "sender", now);
        let receiver = clients.register(1, "receiver", now);
        let receiver_again = clients.register(1, "receiver", now);

        clients.notify(1, "sender");

        assert!(!is_woken(&sender));
        assert!(is_woken(&receiver));
        assert!(is_woken(&receiver_again));
    }

    #[test]
    fn the_same_uuid_under_two_users_is_two_devices() {
        let mutex = init();
        let mut clients = mutex.lock().unwrap();
        let now = Instant::now();
        let mine = clients.register(1, "abc", now);
        let theirs = clients.register(2, "abc", now);

        clients.notify(1, "sender");

        assert!(is_woken(&mine));
        assert!(!is_woken(&theirs));
    }

    #[test]
    fn a_change_is_kept_until_the_device_is_told() {
        let mutex = init();
        let mut clients = mutex.lock().unwrap();
        let now = Instant::now();
        drop(clients.register(1, "abc", now));

        clients.notify(1, "sender");
        assert!(is_woken(&clients.register(1, "abc", now)));

        clients.told(1, "abc");
        assert!(!is_woken(&clients.register(1, "abc", now)));
    }

    #[test]
    fn an_idle_device_is_forgotten_but_never_a_polling_one() {
        let mutex = init();
        let mut clients = mutex.lock().unwrap();
        let start = Instant::now();
        drop(clients.register(1, "idle", start));
        let polling = clients.register(2, "polling", start);

        clients.register(3, "other", start + FORGET_AFTER);

        assert!(!clients.users.contains_key(&1));
        clients.notify(2, "sender");
        assert!(is_woken(&polling));
    }

    #[test]
    fn a_poll_ends_before_the_client_gives_up_on_it() {
        assert_eq!(clamp_poll_seconds(70), 55); // what the client asks for
        assert_eq!(clamp_poll_seconds(10), 10);
        assert_eq!(clamp_poll_seconds(0), 0);
    }
}
