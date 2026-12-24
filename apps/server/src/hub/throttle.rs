//! Brute-force and resource limits of the hub's password handling:
//!
//! * [`AuthThrottle`]: failed sign-ins back off per account (normalized email) and per peer IP
//!   address, independent of the TCP connection (reconnecting does not reset it): after
//!   [`FREE_FAILURES`] failures each further one blocks the key for [`BACKOFF_BASE`] doubling per
//!   failure up to [`BACKOFF_MAX`]; a key without failures for [`FORGET_AFTER`] starts over.
//!   Registrations are limited per IP ([`REGISTRATIONS_PER_IP`] per [`REGISTRATION_WINDOW`]).
//! * [`HashGate`]: a counting semaphore around Argon2 work (~19 MiB and tens of ms of CPU each).
//!
//! Time comes from a [`Clock`] so tests can move it ([`FakeClock`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::lock;

/// Failures of one key that are free (no delay).
pub const FREE_FAILURES: u32 = 5;
/// Block after the first failure beyond [`FREE_FAILURES`]; doubles with each further failure.
pub const BACKOFF_BASE: Duration = Duration::from_secs(1);
/// Longest block.
pub const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
/// A key with no failure for this long is forgotten.
pub const FORGET_AFTER: Duration = Duration::from_secs(60 * 60);
/// `Register` requests one IP address may make per [`REGISTRATION_WINDOW`].
pub const REGISTRATIONS_PER_IP: u32 = 10;
pub const REGISTRATION_WINDOW: Duration = Duration::from_secs(60 * 60);
/// Tracked keys before stale ones are pruned (memory bound under a spraying attack).
const MAX_KEYS: usize = 100_000;

/// Source of time for the limits.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The real clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A clock that only moves when told to (tests).
pub struct FakeClock {
    base: Instant,
    offset: Mutex<Duration>,
}

impl FakeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { base: Instant::now(), offset: Mutex::new(Duration::ZERO) })
    }

    pub fn advance(&self, by: Duration) {
        *lock(&self.offset) += by;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.base + *lock(&self.offset)
    }
}

/// What a failed attempt is counted against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ThrottleKey {
    /// Normalized email of the account.
    Account(String),
    /// Peer address (never loopback: see [`auth_keys`]).
    Ip(IpAddr),
}

/// Keys of a sign-in attempt: the account (when known) and the peer IP unless it is loopback
/// (the web gateway signs every browser in from 127.0.0.1; its users must not share one budget:
/// the gateway backs off per browser address itself, `remote_clients::AccountHost`).
pub fn auth_keys(email: Option<&str>, ip: Option<IpAddr>) -> Vec<ThrottleKey> {
    let mut keys = Vec::with_capacity(2);
    if let Some(e) = email {
        keys.push(ThrottleKey::Account(inventia_vault::auth::normalize_email(e)));
    }
    if let Some(ip) = ip.filter(|a| !a.is_loopback()) {
        keys.push(ThrottleKey::Ip(ip));
    }
    keys
}

struct Failures {
    count: u32,
    last: Instant,
    blocked_until: Option<Instant>,
}

/// Per-account / per-IP sign-in backoff and per-IP registration rate (see the module docs).
pub struct AuthThrottle {
    clock: Arc<dyn Clock>,
    failures: Mutex<HashMap<ThrottleKey, Failures>>,
    /// IP -> (window start, registrations in it).
    registrations: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

/// Block for the `count`-th failure of a key (`None` while still free).
pub fn backoff_for(count: u32) -> Option<Duration> {
    if count < FREE_FAILURES {
        return None;
    }
    let doublings = (count - FREE_FAILURES).min(20);
    Some(BACKOFF_BASE.saturating_mul(1u32 << doublings).min(BACKOFF_MAX))
}

impl AuthThrottle {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self { clock, failures: Mutex::new(HashMap::new()), registrations: Mutex::new(HashMap::new()) }
    }

    /// `Err(wait)` while one of `keys` is blocked. Call before any password hashing.
    pub fn check(&self, keys: &[ThrottleKey]) -> Result<(), Duration> {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        let mut wait = Duration::ZERO;
        for k in keys {
            let Some(f) = map.get(k) else { continue };
            if now.saturating_duration_since(f.last) >= FORGET_AFTER {
                map.remove(k);
                continue;
            }
            if let Some(until) = f.blocked_until {
                wait = wait.max(until.saturating_duration_since(now));
            }
        }
        if wait.is_zero() { Ok(()) } else { Err(wait) }
    }

    /// Counts a failed attempt against every key.
    pub fn record_failure(&self, keys: &[ThrottleKey]) {
        let now = self.clock.now();
        let mut map = lock(&self.failures);
        if map.len() >= MAX_KEYS {
            map.retain(|_, f| now.saturating_duration_since(f.last) < FORGET_AFTER);
            if map.len() >= MAX_KEYS {
                log::warn!("Hub: sign-in throttle tracks {} keys; forgetting all", map.len());
                map.clear();
            }
        }
        for k in keys {
            let f = map.entry(k.clone()).or_insert(Failures { count: 0, last: now, blocked_until: None });
            if now.saturating_duration_since(f.last) >= FORGET_AFTER {
                f.count = 0;
            }
            f.count = f.count.saturating_add(1);
            f.last = now;
            f.blocked_until = backoff_for(f.count).map(|d| now + d);
        }
    }

    /// A successful sign-in clears the key (only the account's; an address keeps its record).
    pub fn record_success(&self, key: &ThrottleKey) {
        lock(&self.failures).remove(key);
    }

    /// Counts one registration from `ip`; `Err(wait)` when the address used up its window.
    pub fn check_registration(&self, ip: IpAddr) -> Result<(), Duration> {
        let now = self.clock.now();
        let mut map = lock(&self.registrations);
        if map.len() >= MAX_KEYS {
            map.retain(|_, (start, _)| now.saturating_duration_since(*start) < REGISTRATION_WINDOW);
        }
        let (start, count) = map.entry(ip).or_insert((now, 0));
        if now.saturating_duration_since(*start) >= REGISTRATION_WINDOW {
            *start = now;
            *count = 0;
        }
        if *count >= REGISTRATIONS_PER_IP {
            return Err((*start + REGISTRATION_WINDOW).saturating_duration_since(now));
        }
        *count += 1;
        Ok(())
    }
}

/// Counting semaphore bounding concurrent password hashes.
pub struct HashGate {
    max: usize,
    busy: Mutex<usize>,
    freed: Condvar,
}

/// One running hash; dropping it frees the slot.
pub struct HashPermit<'a>(&'a HashGate);

/// How long a request waits for a free hashing slot before it is answered `RateLimited`.
pub const HASH_WAIT: Duration = Duration::from_secs(5);

impl HashGate {
    pub fn new(max: usize) -> Self {
        Self { max: max.max(1), busy: Mutex::new(0), freed: Condvar::new() }
    }

    /// `min(available CPUs, 8)`, at least 2: about 150 MiB of Argon2 memory at most.
    pub fn default_permits() -> usize {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 8)
    }

    /// A slot, waiting up to `wait` for one; `None` when the hub stays busy.
    pub fn acquire(&self, wait: Duration) -> Option<HashPermit<'_>> {
        let deadline = Instant::now() + wait;
        let mut busy = lock(&self.busy);
        while *busy >= self.max {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            busy = self.freed.wait_timeout(busy, left).unwrap_or_else(|p| p.into_inner()).0;
        }
        *busy += 1;
        Some(HashPermit(self))
    }

    /// Hashes running now.
    pub fn busy(&self) -> usize {
        *lock(&self.busy)
    }
}

impl Drop for HashPermit<'_> {
    fn drop(&mut self) {
        let mut busy = lock(&self.0.busy);
        *busy = busy.saturating_sub(1);
        self.0.freed.notify_one();
    }
}
