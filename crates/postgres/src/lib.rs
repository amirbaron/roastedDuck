//! First-party PostgreSQL backend. SQL/catalog integration is owned by the runtime.
pub mod binary_file;
pub mod config;
mod connect;
pub mod conninfo;
pub mod debug;
pub mod decode;
pub mod encode;
mod error;
mod message;
pub mod oauth;
pub mod parameters;
pub mod pool;
mod result;
mod rows;
mod session;
mod stream;
mod tls;
mod transport;
pub mod types;
mod wire;

use roastedduck_common::{Error, Result};
use std::future::Future;
use std::sync::Arc;

pub use message::{Format, Parameter};
pub use result::{Column, Description, TextResult};
pub use rows::{Batch, RowFields, Split, check_header};
pub use session::{CopyWriter, Session};
pub use stream::RowStream;

use transport::Transport;

#[derive(Debug)]
struct RuntimeOwner(Option<tokio::runtime::Runtime>);
impl Drop for RuntimeOwner {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = std::thread::spawn(move || drop(runtime)).join();
            } else {
                drop(runtime);
            }
        }
    }
}

/// The runtime on which connections are established and cancelled. An established session
/// is read and written by the threads that use it.
#[derive(Clone, Debug)]
pub struct Driver(Arc<RuntimeOwner>);
impl Driver {
    /// The process's runtime: two workers and at most eight blocking threads (DNS lookups),
    /// shared by every database, pool and scan, so that the number of scans in a query or
    /// of attached databases does not multiply threads.
    pub fn new() -> Result<Self> {
        static SHARED: std::sync::Mutex<Option<Driver>> = std::sync::Mutex::new(None);
        let mut shared = SHARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(driver) = shared.as_ref() {
            return Ok(driver.clone());
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(8)
            .enable_all()
            .build()
            .map_err(|error| error::connection_error(error.to_string()))?;
        let driver = Self(Arc::new(RuntimeOwner(Some(runtime))));
        *shared = Some(driver.clone());
        Ok(driver)
    }
    fn wait<F: Future + Send>(&self, future: F) -> Result<F::Output>
    where
        F::Output: Send,
    {
        let runtime = self
            .0
            .0
            .as_ref()
            .ok_or_else(|| Error::internal("PostgreSQL runtime is closed"))?;
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| scope.spawn(|| runtime.block_on(future)).join())
                .map_err(|_| Error::internal("PostgreSQL runtime worker panicked"))
        } else {
            Ok(runtime.block_on(future))
        }
    }
    pub fn connect(&self, parameters: &config::Parameters) -> Result<Session> {
        connect::connect(self, parameters)
    }
    fn wire(
        &self,
        transport: Transport,
        read: &[u8],
        cancel: tokio_postgres::CancelToken,
        parameters: &config::Parameters,
    ) -> wire::Wire {
        wire::Wire::new(transport, read, self.clone(), cancel, parameters.clone())
    }
}
