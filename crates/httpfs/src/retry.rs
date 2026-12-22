//! When a failed request is sent again: the retries one operation may make, the wait before
//! each, and the quota that stops retries against a host that keeps failing
//! (`HTTPRetryBudget` and `HTTPRetryQuota`).
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use roastedduck_common::Result;
use roastedduck_function::random::RandomEngine;

/// What an attempt asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Stop: the operation has its answer, or cannot be sent again.
    Finish,
    /// Send again after a server error.
    Retry,
    /// Send again after a failure without an answer: a connection error, a timeout, a
    /// body that ended early.
    Transient,
    /// Send again after the server asked for fewer requests, not before its `Retry-After`.
    Throttled(Option<String>),
}

/// The retry settings an operation starts with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Policy {
    /// `http_retries`.
    pub retries: u64,
    /// `http_retry_wait_ms`.
    pub wait_ms: u64,
    /// `http_retry_backoff`.
    pub backoff: f32,
    /// `http_retry_quota_throttled`: whether a spent quota refuses throttled retries too.
    pub quota_throttled: bool,
    /// `http_retry_throttled_wait_ms`: the least base wait of a throttled retry.
    pub throttled_wait_ms: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            retries: 3,
            wait_ms: 100,
            backoff: 4.0,
            quota_throttled: true,
            throttled_wait_ms: 0,
        }
    }
}

/// Tokens that all operations against one host share. Retries take them and successes give
/// them back, so a host that keeps failing is no longer retried. A host that nobody used for
/// [`Quota::IDLE_RESET`] starts over.
#[derive(Debug)]
pub(crate) struct Quota(Mutex<Tokens>);

#[derive(Debug)]
struct Tokens {
    available: u32,
    last_used: Instant,
}

impl Tokens {
    fn touch(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_used) >= Quota::IDLE_RESET {
            self.available = Quota::CAPACITY;
        }
        self.last_used = now;
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self(Mutex::new(Tokens {
            available: Self::CAPACITY,
            last_used: Instant::now(),
        }))
    }
}

impl Quota {
    const CAPACITY: u32 = 500;
    const RETRY_COST: u32 = 5;
    /// A failure without an answer says nothing about the server, so its retry costs more.
    const TRANSIENT_COST: u32 = 10;
    /// What a success without retries gives back.
    const SUCCESS_REFUND: u32 = 1;
    const IDLE_RESET: Duration = Duration::from_secs(60);

    fn tokens(&self) -> std::sync::MutexGuard<'_, Tokens> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes `cost` tokens; `false`, and nothing taken, when fewer are left.
    fn try_acquire(&self, cost: u32, now: Instant) -> bool {
        let mut tokens = self.tokens();
        tokens.touch(now);
        let Some(left) = tokens.available.checked_sub(cost) else {
            return false;
        };
        tokens.available = left;
        true
    }

    /// Takes `cost` tokens or all that are left, and returns how many.
    fn acquire_up_to(&self, cost: u32, now: Instant) -> u32 {
        let mut tokens = self.tokens();
        tokens.touch(now);
        let taken = cost.min(tokens.available);
        tokens.available -= taken;
        taken
    }

    fn release(&self, amount: u32, now: Instant) {
        let mut tokens = self.tokens();
        tokens.touch(now);
        tokens.available = (tokens.available + amount).min(Self::CAPACITY);
    }
}

/// The quotas of a database, by scheme, host and port.
#[derive(Debug, Default)]
pub(crate) struct Quotas(Mutex<HashMap<String, Arc<Quota>>>);

impl Quotas {
    const MOST_HOSTS: usize = 1024;

    /// The quota of `origin` in the current database, or one of its own without a database.
    pub(crate) fn of(origin: &str) -> Arc<Quota> {
        let quotas = roastedduck_function::file_system::opener()
            .and_then(|client| client.object_cache())
            .map(|cache| cache.get_or_insert_with("httpfs.retry_quotas", Self::default));
        quotas.map_or_else(Arc::default, |quotas| quotas.get(origin))
    }

    fn get(&self, origin: &str) -> Arc<Quota> {
        let mut quotas = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(quota) = quotas.get(origin) {
            return Arc::clone(quota);
        }
        if quotas.len() >= Self::MOST_HOSTS {
            // The host that was quiet for longest; its quota is the closest to a reset.
            let quietest = quotas
                .iter()
                .min_by_key(|(_, quota)| quota.tokens().last_used)
                .map(|(origin, _)| origin.clone());
            if let Some(quietest) = quietest {
                quotas.remove(&quietest);
            }
        }
        let quota = Arc::<Quota>::default();
        quotas.insert(origin.to_owned(), Arc::clone(&quota));
        quota
    }
}

/// Tokens a retry took, given back when the operation succeeds.
#[derive(Debug)]
struct Charge {
    quota: Arc<Quota>,
    cost: u32,
    throttled: bool,
}

/// The retries of one operation. A loop inside another one, such as the request loop inside
/// the loop that renews S3 credentials, shares the budget of the outer loop.
#[derive(Debug)]
pub(crate) struct Budget {
    policy: Policy,
    retries_used: u64,
    throttled_retries: u64,
    /// How many loops run inside each other.
    depth: u32,
    /// Whether the last answer was a success; settled when the outermost loop stops.
    succeeded: Option<bool>,
    quota: Option<Arc<Quota>>,
    /// The last retry, and the throttled ones before it: a host that asks for fewer requests
    /// and then answers is not failing.
    charges: Vec<Charge>,
    quota_exhausted: bool,
}

impl Budget {
    const LONGEST_WAIT_MS: u64 = 20_000;
    /// Retries beyond `http_retries` when the server asks for fewer requests: it wants them
    /// later, not never.
    const EXTRA_THROTTLED_RETRIES: u64 = 5;

    pub(crate) fn new(policy: Policy) -> Self {
        Self {
            policy,
            retries_used: 0,
            throttled_retries: 0,
            depth: 0,
            succeeded: None,
            quota: None,
            charges: Vec::new(),
            quota_exhausted: false,
        }
    }

    /// Charges the next retries to this host.
    pub(crate) fn bind(&mut self, quota: Arc<Quota>) {
        self.quota = Some(quota);
    }

    /// How often the server asked for fewer requests and was asked again.
    pub(crate) fn throttled_retries(&self) -> u64 {
        self.throttled_retries
    }

    /// Whether the last loop stopped because the host's quota was spent.
    pub(crate) fn quota_exhausted(&self) -> bool {
        self.quota_exhausted
    }

    /// Runs `attempt` until it asks to stop or no retry is left. An error of `attempt` is
    /// passed on at once.
    pub(crate) fn run(&mut self, mut attempt: impl FnMut(&mut Self) -> Result<Decision>) -> Result<()> {
        self.quota_exhausted = false;
        self.succeeded = None;
        self.depth += 1;
        let result = loop {
            let decision = match attempt(self) {
                Ok(Decision::Finish) => break Ok(()),
                Ok(decision) => decision,
                Err(error) => break Err(error),
            };
            // To ask for a retry is to say that the last answer was no success.
            self.succeeded = None;
            match self.admit(&decision) {
                Some(wait) => {
                    if let Err(error) = sleep(wait) {
                        break Err(error);
                    }
                }
                None => break Ok(()),
            }
        };
        self.depth -= 1;
        if self.depth == 0
            && result.is_ok()
            && let Some(succeeded) = self.succeeded
        {
            self.settle(succeeded);
        }
        result
    }

    /// What the status of the last answer says. It counts once no loop can send again.
    pub(crate) fn record(&mut self, succeeded: bool) {
        self.succeeded = Some(succeeded);
        if self.depth == 0 {
            self.settle(succeeded);
        }
    }

    fn settle(&mut self, succeeded: bool) {
        self.succeeded = None;
        let charges = std::mem::take(&mut self.charges);
        if !succeeded {
            return;
        }
        let now = Instant::now();
        if charges.is_empty()
            && let Some(quota) = &self.quota
        {
            quota.release(Quota::SUCCESS_REFUND, now);
        }
        for charge in charges {
            charge.quota.release(charge.cost, now);
        }
    }

    /// Takes a retry from the budget and returns how long to wait before it, or `None` when
    /// none is left.
    fn admit(&mut self, decision: &Decision) -> Option<Duration> {
        let throttled = matches!(decision, Decision::Throttled(_));
        // `http_retries = 0` switches retries off, throttled ones too.
        let most = if throttled && self.policy.retries > 0 {
            self.policy.retries.saturating_add(Self::EXTRA_THROTTLED_RETRIES)
        } else {
            self.policy.retries
        };
        if self.retries_used >= most {
            self.charges.clear();
            return None;
        }
        let cost = if *decision == Decision::Transient {
            Quota::TRANSIENT_COST
        } else {
            Quota::RETRY_COST
        };
        if let Some(quota) = &self.quota {
            let now = Instant::now();
            let cost = if throttled && !self.policy.quota_throttled {
                quota.acquire_up_to(cost, now)
            } else if quota.try_acquire(cost, now) {
                cost
            } else {
                self.quota_exhausted = true;
                self.charges.clear();
                return None;
            };
            if self.charges.last().is_some_and(|last| !last.throttled) {
                self.charges.pop();
            }
            self.charges.push(Charge {
                quota: Arc::clone(quota),
                cost,
                throttled,
            });
        }
        self.retries_used += 1;
        self.throttled_retries += u64::from(throttled);
        let floor_ms = match decision {
            Decision::Throttled(Some(retry_after)) => {
                retry_after_ms(retry_after, SystemTime::now()).unwrap_or(0)
            }
            _ => 0,
        };
        let base_ms = if throttled {
            self.policy.wait_ms.max(self.policy.throttled_wait_ms)
        } else {
            self.policy.wait_ms
        };
        let random = RandomEngine::default().next_random_integer64();
        Some(Duration::from_millis(wait_ms(
            base_ms,
            self.policy.backoff,
            self.retries_used,
            floor_ms,
            random,
            throttled,
        )))
    }
}

/// The wait before retry number `retry`: a random part of a window that grows by `backoff`
/// with every retry, or of its upper half when the server asked for fewer requests; at least
/// `floor_ms`.
fn wait_ms(base_ms: u64, backoff: f32, retry: u64, floor_ms: u64, random: u64, throttled: bool) -> u64 {
    let window =
        (base_ms as f64 * f64::from(backoff).powf((retry - 1) as f64)).min(Budget::LONGEST_WAIT_MS as f64);
    let window = window as u64;
    let least = if throttled { window / 2 } else { 0 };
    let wait = least + random % (window - least + 1);
    wait.max(floor_ms.min(Budget::LONGEST_WAIT_MS))
}

/// The milliseconds a `Retry-After` header asks for: a number of seconds or a date.
fn retry_after_ms(value: &str, now: SystemTime) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1000).min(Budget::LONGEST_WAIT_MS));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    let wait = date.duration_since(now).unwrap_or_default();
    Some(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX))
}

/// Waits, and stops early when the query is interrupted.
fn sleep(wait: Duration) -> Result<()> {
    const SLICE: Duration = Duration::from_millis(50);
    let client = roastedduck_function::file_system::opener();
    let deadline = Instant::now() + wait;
    loop {
        if let Some(client) = &client {
            client.interrupt_check()?;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(SLICE));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Test assertions")]
mod tests {
    use super::*;

    const POLICY: Policy = Policy {
        retries: 3,
        wait_ms: 0,
        backoff: 4.0,
        quota_throttled: true,
        throttled_wait_ms: 0,
    };

    fn budget(policy: Policy, quota: &Arc<Quota>) -> Budget {
        let mut budget = Budget::new(policy);
        budget.bind(Arc::clone(quota));
        budget
    }

    /// Asks for `decision` until the budget stops, and returns the attempts made.
    fn attempts(budget: &mut Budget, decision: &Decision) -> u64 {
        let mut count = 0;
        budget
            .run(|_| {
                count += 1;
                Ok(decision.clone())
            })
            .unwrap();
        budget.record(false);
        count
    }

    fn left(quota: &Quota) -> u32 {
        quota.tokens().available
    }

    #[test]
    fn throttled_requests_get_five_more_retries_unless_retries_are_off() {
        let quota = Arc::<Quota>::default();
        let throttled = Decision::Throttled(None);
        assert_eq!(attempts(&mut budget(POLICY, &quota), &Decision::Retry), 4);
        assert_eq!(attempts(&mut budget(POLICY, &quota), &Decision::Transient), 4);
        assert_eq!(attempts(&mut budget(POLICY, &quota), &throttled), 9);
        assert_eq!(left(&quota), 500 - 3 * 5 - 3 * 10 - 8 * 5);
        let off = Policy { retries: 0, ..POLICY };
        assert_eq!(attempts(&mut budget(off, &quota), &throttled), 1);
    }

    #[test]
    fn a_success_gives_back_the_last_retry_and_the_throttled_ones_before_it() {
        let quota = Arc::<Quota>::default();
        let succeed_after = |decisions: &[Decision]| {
            let mut decisions = decisions.iter().cloned();
            let mut budget = budget(POLICY, &quota);
            budget
                .run(|budget| {
                    Ok(decisions.next().unwrap_or_else(|| {
                        budget.record(true);
                        Decision::Finish
                    }))
                })
                .unwrap();
        };
        let throttled = Decision::Throttled(None);
        succeed_after(&[throttled.clone(), throttled.clone(), Decision::Retry]);
        assert_eq!(left(&quota), 500);
        succeed_after(&[Decision::Transient, Decision::Retry]);
        assert_eq!(left(&quota), 490);
        succeed_after(&[]);
        assert_eq!(left(&quota), 491);
    }

    #[test]
    fn an_inner_loop_leaves_the_verdict_to_the_outer_one() {
        let quota = Arc::<Quota>::default();
        let mut budget = budget(POLICY, &quota);
        let mut rounds = 0;
        budget
            .run(|budget| {
                budget.run(|_| Ok(Decision::Finish))?;
                // The status says 200, the document in the body says otherwise.
                budget.record(true);
                rounds += 1;
                Ok(if rounds == 1 {
                    Decision::Retry
                } else {
                    Decision::Finish
                })
            })
            .unwrap();
        assert_eq!(rounds, 2);
        assert_eq!(left(&quota), 500);
    }

    #[test]
    fn a_spent_quota_refuses_retries_until_the_host_was_idle() {
        let quota = Arc::<Quota>::default();
        let start = Instant::now();
        assert_eq!(quota.acquire_up_to(498, start), 498);
        let mut refused = budget(POLICY, &quota);
        assert_eq!(attempts(&mut refused, &Decision::Retry), 1);
        assert!(refused.quota_exhausted());
        let lenient = Policy {
            quota_throttled: false,
            ..POLICY
        };
        assert_eq!(
            attempts(&mut budget(lenient, &quota), &Decision::Throttled(None)),
            9
        );
        assert_eq!(left(&quota), 0);
        assert!(quota.try_acquire(5, Instant::now() + Quota::IDLE_RESET));
        assert_eq!(left(&quota), 495);
    }

    #[test]
    fn waits_grow_and_stay_inside_their_window() {
        assert_eq!(wait_ms(100, 4.0, 1, 0, 100, false), 100);
        assert_eq!(wait_ms(100, 4.0, 1, 0, 101, false), 0);
        assert_eq!(wait_ms(100, 4.0, 3, 0, 1600, false), 1600);
        assert_eq!(wait_ms(100, 4.0, 60, 0, 20_000, false), 20_000);
        assert_eq!(wait_ms(100, 4.0, 1, 0, 51, true), 50);
        assert_eq!(wait_ms(100, 4.0, 1, 700, 3, true), 700);
        assert_eq!(wait_ms(100, 4.0, 1, 90_000, 3, true), 20_000);
        assert_eq!(wait_ms(0, 4.0, 1, 0, 7, false), 0);
    }

    #[test]
    fn retry_after_is_a_number_of_seconds_or_a_date() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        assert_eq!(retry_after_ms(" 3 ", now), Some(3000));
        assert_eq!(retry_after_ms("86400", now), Some(20_000));
        assert_eq!(retry_after_ms("Sun, 06 Nov 1994 08:49:40 GMT", now), Some(3000));
        assert_eq!(retry_after_ms("Sun, 06 Nov 1994 08:00:00 GMT", now), Some(0));
        assert_eq!(retry_after_ms("soon", now), None);
        assert_eq!(retry_after_ms("", now), None);
    }

    #[test]
    fn the_quietest_host_makes_room_for_a_new_one() {
        let quotas = Quotas::default();
        let first = quotas.get("http://h0");
        for i in 1..Quotas::MOST_HOSTS {
            quotas.get(&format!("http://h{i}"));
        }
        assert!(first.try_acquire(5, Instant::now() + Duration::from_secs(1)));
        quotas.get("http://new");
        assert!(Arc::ptr_eq(&first, &quotas.get("http://h0")));
        assert_eq!(quotas.0.lock().unwrap().len(), Quotas::MOST_HOSTS);
    }
}
