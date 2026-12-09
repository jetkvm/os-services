//! Chromium and Electron applications build the tree of their pages only
//! while a reader asks for it. The tree costs them memory, and time at each
//! change of a page. The reader switches such an application on when it
//! reads the application, and off again after `IDLE` without a read. While
//! no application is on, nothing of this runs.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{LazyLock, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

/// How long an application stays on after its last read. An agent reads
/// again after each step, and the first read after a switch on must wait
/// for the tree.
pub const IDLE: Duration = Duration::from_secs(60);

/// Switches an application off.
pub type Off = Box<dyn FnOnce() + Send>;

/// What the switch on of an application did.
pub enum On {
    /// This program switched the application on.
    Switched(Off),
    /// The application has no switch, or a screen reader already has it
    /// on. It stays as it is.
    Untouched,
}

struct Entry {
    last_read: Instant,
    off: Option<Off>,
}

/// The applications that a read switched on, or found without a switch.
/// An application without a switch is kept too, so that it is not asked
/// again at each read.
struct Applications<K> {
    entries: HashMap<K, Entry>,
}

impl<K: Eq + Hash> Applications<K> {
    /// Notes a read of `key` at `now`. The first read switches the
    /// application on with `on`. True when the switch on happened now: the
    /// tree of the application appears some time later.
    fn read(&mut self, key: K, now: Instant, on: impl FnOnce() -> On) -> bool {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_read = now;
            return false;
        }
        let off = match on() {
            On::Switched(off) => Some(off),
            On::Untouched => None,
        };
        let switched = off.is_some();
        self.entries.insert(
            key,
            Entry {
                last_read: now,
                off,
            },
        );
        switched
    }

    /// Removes the applications that had no read for `IDLE` at `now`, and
    /// returns how to switch them off.
    fn idle(&mut self, now: Instant) -> Vec<Off> {
        let mut offs = Vec::new();
        self.entries.retain(|_, entry| {
            let keep = now < entry.last_read + IDLE;
            if !keep {
                offs.extend(entry.off.take());
            }
            keep
        });
        offs
    }

    /// Removes all applications, and returns how to switch them off.
    fn all(&mut self) -> Vec<Off> {
        self.entries
            .drain()
            .filter_map(|(_, entry)| entry.off)
            .collect()
    }

    /// When the next application becomes idle. None without applications.
    fn next_idle(&self) -> Option<Instant> {
        self.entries
            .values()
            .map(|entry| entry.last_read + IDLE)
            .min()
    }
}

struct State<K> {
    applications: Applications<K>,
    /// A thread waits for the next application to become idle.
    watching: bool,
}

/// The applications of this program that are on, with the thread that
/// switches them off. The thread runs only while an application is listed.
pub struct Switch<K> {
    state: LazyLock<Mutex<State<K>>>,
}

impl<K: Eq + Hash + Send + 'static> Switch<K> {
    pub const fn new() -> Self {
        Self {
            state: LazyLock::new(|| {
                Mutex::new(State {
                    applications: Applications {
                        entries: HashMap::new(),
                    },
                    watching: false,
                })
            }),
        }
    }

    /// Notes a read of the application `key`, and switches it on with `on`
    /// at its first read. True when the switch on happened now.
    pub fn read(&'static self, key: K, on: impl FnOnce() -> On) -> bool {
        let mut state = self.lock();
        let switched = state.applications.read(key, Instant::now(), on);
        if !state.watching {
            let spawned = thread::Builder::new()
                .name("accessibility switch".into())
                .spawn(move || self.watch());
            match spawned {
                Ok(_) => state.watching = true,
                Err(error) => eprintln!("ipkvm-os-services: accessibility switch: {error}"),
            }
        }
        switched
    }

    /// Switches off all applications, as when the KVM withdraws the service.
    pub fn release_all(&self) {
        // The lock stays held, so that a read does not switch an
        // application on before its switch off ran.
        let mut state = self.lock();
        state.applications.all().into_iter().for_each(|off| off());
    }

    fn watch(&self) {
        loop {
            let next = {
                let mut state = self.lock();
                let offs = state.applications.idle(Instant::now());
                offs.into_iter().for_each(|off| off());
                let next = state.applications.next_idle();
                state.watching = next.is_some();
                next
            };
            match next {
                Some(at) => thread::sleep(at.saturating_duration_since(Instant::now())),
                None => return,
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<K>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// An application that counts its switches on and off.
    #[derive(Default, Clone)]
    struct Counted {
        on: Arc<AtomicUsize>,
        off: Arc<AtomicUsize>,
    }

    impl Counted {
        fn switch(&self) -> On {
            self.on.fetch_add(1, Ordering::Relaxed);
            let off = self.off.clone();
            On::Switched(Box::new(move || {
                off.fetch_add(1, Ordering::Relaxed);
            }))
        }

        fn counts(&self) -> (usize, usize) {
            (
                self.on.load(Ordering::Relaxed),
                self.off.load(Ordering::Relaxed),
            )
        }
    }

    fn applications() -> Applications<i32> {
        Applications {
            entries: HashMap::new(),
        }
    }

    #[test]
    fn reads_closer_than_the_idle_time_keep_an_application_on_with_one_switch() {
        let mut applications = applications();
        let chrome = Counted::default();
        let start = Instant::now();
        assert!(applications.read(7, start, || chrome.switch()));
        for step in 1..10 {
            let now = start + IDLE / 2 * step;
            assert!(!applications.read(7, now, || chrome.switch()));
            assert!(applications.idle(now).is_empty());
        }
        assert_eq!(chrome.counts(), (1, 0));
    }

    #[test]
    fn an_application_without_reads_is_switched_off_once_after_the_idle_time() {
        let mut applications = applications();
        let chrome = Counted::default();
        let start = Instant::now();
        applications.read(7, start, || chrome.switch());
        assert!(applications
            .idle(start + IDLE - Duration::from_millis(1))
            .is_empty());
        applications
            .idle(start + IDLE)
            .into_iter()
            .for_each(|off| off());
        assert!(applications.idle(start + IDLE * 3).is_empty());
        assert_eq!(chrome.counts(), (1, 1));
        assert_eq!(applications.next_idle(), None);
        // The next read switches it on again.
        assert!(applications.read(7, start + IDLE * 4, || chrome.switch()));
        assert_eq!(chrome.counts(), (2, 1));
    }

    #[test]
    fn an_application_that_was_on_before_is_never_switched_off() {
        let mut applications = applications();
        let asked = AtomicUsize::new(0);
        let untouched = || {
            asked.fetch_add(1, Ordering::Relaxed);
            On::Untouched
        };
        let start = Instant::now();
        assert!(!applications.read(3, start, untouched));
        assert!(!applications.read(3, start + IDLE / 2, untouched));
        assert!(applications.idle(start + IDLE * 2).is_empty());
        assert!(applications.all().is_empty());
        // Asked once per stay in the list, not at each read.
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn only_the_idle_application_is_switched_off() {
        let mut applications = applications();
        let (chrome, slack) = (Counted::default(), Counted::default());
        let start = Instant::now();
        applications.read(1, start, || chrome.switch());
        applications.read(2, start + IDLE / 2, || slack.switch());
        assert_eq!(applications.next_idle(), Some(start + IDLE));
        applications
            .idle(start + IDLE)
            .into_iter()
            .for_each(|off| off());
        assert_eq!((chrome.counts(), slack.counts()), ((1, 1), (1, 0)));
        assert_eq!(applications.next_idle(), Some(start + IDLE / 2 + IDLE));
    }

    #[test]
    fn a_withdrawal_switches_off_every_application() {
        static SWITCH: Switch<i32> = Switch::new();
        let (chrome, slack) = (Counted::default(), Counted::default());
        SWITCH.read(1, || chrome.switch());
        SWITCH.read(2, || slack.switch());
        SWITCH.release_all();
        assert_eq!((chrome.counts(), slack.counts()), ((1, 1), (1, 1)));
        // The thread ends at its next wake-up: no application is left.
        assert!(SWITCH.read(1, || chrome.switch()));
        SWITCH.release_all();
        assert_eq!(chrome.counts(), (2, 2));
    }
}
