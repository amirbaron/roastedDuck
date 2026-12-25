//! The connections of a database: idle ones wait for the next request to their host, and
//! `http_client_pool_capacity` limits how many requests are under way at once
//! (`HTTPTransportManager` and `HTTPClientPool`).
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use roastedduck_common::Result;
use roastedduck_function::FunctionClient;
use ureq::unversioned::transport::{ConnectionDetails, Connector, Transport};

use crate::certificates::Certificates;
use crate::parameters::Route;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `HTTPFSUtil::IsSecureConnection`
pub(crate) fn uses_tls(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

#[derive(Debug, Default)]
pub(crate) struct Transports {
    /// One agent for each way to connect. It keeps the idle connections.
    agents: Mutex<Vec<(Route, ureq::Agent)>>,
    certificates: Arc<Certificates>,
    slots: Arc<Slots>,
}

impl Transports {
    /// The most ways to connect that keep idle connections.
    const MOST_ROUTES: usize = 64;

    /// Those of the current database, or new ones without a database.
    pub(crate) fn current() -> Arc<Self> {
        roastedduck_function::file_system::opener()
            .and_then(|client| client.object_cache())
            .map(|cache| cache.get_or_insert_with("httpfs.transports", Self::default))
            .unwrap_or_default()
    }

    pub(crate) fn certificates(&self) -> &Arc<Certificates> {
        &self.certificates
    }

    /// The agent for requests to `url` that connect along `route`.
    pub(crate) fn agent(&self, route: &Route, url: &str) -> Result<ureq::Agent> {
        if uses_tls(url) {
            route.verify_certificates(&self.certificates)?;
        }
        let mut agents = lock(&self.agents);
        if let Some((_, agent)) = agents.iter().find(|(known, _)| known == route) {
            return Ok(agent.clone());
        }
        let agent = route.agent(&self.certificates)?;
        if agents.len() < Self::MOST_ROUTES {
            agents.push((route.clone(), agent.clone()));
        }
        Ok(agent)
    }

    /// Closes the idle connections; those in use close after their request.
    pub(crate) fn invalidate(&self) {
        lock(&self.agents).clear();
    }

    /// Waits until fewer requests than the pool's capacity are under way.
    pub(crate) fn admit(&self, client: Option<&FunctionClient>) -> Result<Permit> {
        self.slots.acquire(capacity(client), || {
            client.map_or(Ok(()), FunctionClient::interrupt_check)
        })
    }
}

/// `http_client_pool_capacity`, or DuckDB's automatic value (`AutomaticCapacity`).
fn capacity(client: Option<&FunctionClient>) -> usize {
    let number = |name: &str| {
        let value = client?.settings()?.current_setting(name).ok()?.as_i64()?;
        usize::try_from(value).ok()
    };
    if let Some(capacity) = number("http_client_pool_capacity").filter(|capacity| *capacity > 0) {
        return capacity;
    }
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let descriptors = roastedduck_common::file_descriptor_limit();
    automatic_capacity(cores, number("async_threads").unwrap_or(0), descriptors)
}

pub(crate) const MOST_AUTOMATIC: usize = 256;

fn automatic_capacity(cores: usize, async_threads: usize, descriptors: Option<u64>) -> usize {
    let wanted = if cores >= 128 {
        MOST_AUTOMATIC
    } else {
        (cores * 2).max(16)
    };
    let share = descriptors.map_or(usize::MAX, |limit| {
        usize::try_from(limit / 8).unwrap_or(usize::MAX).max(1)
    });
    // Every async thread can have a request under way.
    wanted.max(async_threads).min(share)
}

/// Requests under way, and those that wait for one of them to end, first come first served.
#[derive(Debug, Default)]
struct Slots {
    state: Mutex<Queue>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Queue {
    active: usize,
    waiting: VecDeque<u64>,
    next_ticket: u64,
}

impl Slots {
    fn acquire(self: &Arc<Self>, capacity: usize, interrupted: impl Fn() -> Result<()>) -> Result<Permit> {
        let mut queue = lock(&self.state);
        if queue.active >= capacity || !queue.waiting.is_empty() {
            let ticket = queue.next_ticket;
            queue.next_ticket += 1;
            queue.waiting.push_back(ticket);
            while queue.active >= capacity || queue.waiting.front() != Some(&ticket) {
                (queue, _) = self
                    .changed
                    .wait_timeout(queue, Duration::from_millis(100))
                    .unwrap_or_else(PoisonError::into_inner);
                if let Err(error) = interrupted() {
                    queue.waiting.retain(|waiting| *waiting != ticket);
                    self.changed.notify_all();
                    return Err(error);
                }
            }
            queue.waiting.pop_front();
            self.changed.notify_all();
        }
        queue.active += 1;
        Ok(Permit(Arc::clone(self)))
    }
}

/// Leave for one request; it lasts until the body of the response is read or dropped.
#[derive(Debug)]
pub(crate) struct Permit(Arc<Slots>);

impl Drop for Permit {
    fn drop(&mut self) {
        lock(&self.0.state).active -= 1;
        self.0.changed.notify_all();
    }
}

thread_local! {
    static CONNECTED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `request` and tells whether it opened a connection instead of using an idle one.
pub(crate) fn observe_connection<T>(request: impl FnOnce() -> T) -> (T, bool) {
    CONNECTED.set(false);
    let result = request();
    (result, CONNECTED.take())
}

/// The last link of the chain of connectors, which only runs for a new connection.
#[derive(Debug)]
pub(crate) struct NewConnection;

impl<In: Transport> Connector<In> for NewConnection {
    type Out = In;
    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        connection: Option<In>,
    ) -> std::result::Result<Option<In>, ureq::Error> {
        CONNECTED.set(true);
        Ok(connection)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use roastedduck_common::{Error, ErrorKind};

    #[test]
    fn automatic_capacity_follows_cores_async_threads_and_descriptors() {
        assert_eq!(automatic_capacity(2, 0, None), 16);
        assert_eq!(automatic_capacity(14, 8, None), 28);
        assert_eq!(automatic_capacity(14, 64, None), 64);
        assert_eq!(automatic_capacity(128, 0, None), 256);
        assert_eq!(automatic_capacity(14, 64, Some(256)), 32);
        assert_eq!(automatic_capacity(14, 64, Some(4)), 1);
    }

    #[test]
    fn waiting_requests_are_admitted_in_order() {
        let slots = Arc::new(Slots::default());
        let first = slots.acquire(1, || Ok(())).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            for number in 0..4 {
                let (waiting, order) = (Arc::clone(&slots), Arc::clone(&order));
                scope.spawn(move || {
                    let permit = waiting.acquire(1, || Ok(())).unwrap();
                    lock(&order).push(number);
                    drop(permit);
                });
                while lock(&slots.state).waiting.len() <= number {
                    std::thread::yield_now();
                }
            }
            drop(first);
        });
        assert_eq!(*lock(&order), [0, 1, 2, 3]);
        assert_eq!(lock(&slots.state).active, 0);
    }

    #[test]
    fn an_interrupted_request_leaves_the_queue() {
        let slots = Arc::new(Slots::default());
        let first = slots.acquire(1, || Ok(())).unwrap();
        let interrupted = slots.acquire(1, || Err(Error::new(ErrorKind::Interrupt, "stop")));
        assert!(interrupted.is_err());
        assert!(lock(&slots.state).waiting.is_empty());
        drop(first);
        slots.acquire(1, || Ok(())).unwrap();
    }
}
