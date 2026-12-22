//! How the functions reach AWS: over connections of their own, or over httpfs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use roastedduck_aws::Credentials;
use roastedduck_aws::api::{
    Access, ApiError, CallError, Configuration, DirectTransport, HttpRequest, HttpResponse, SendError,
    Transport,
};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::file_system::activate_opener;
use roastedduck_planner::ClientContext;
use roastedduck_types::Value;

use super::NETWORK_SETTING;
use super::secret::configuration_error;
use crate::Database;
use crate::database::DatabaseInstance;

/// The client whose query this thread works on.
pub(super) fn function_client() -> Result<Arc<FunctionClient>> {
    roastedduck_function::file_system::opener()
        .ok_or_else(|| Error::internal("an AWS function without a client"))
}

/// The context of the running query.
pub(super) fn context() -> Result<Arc<ClientContext>> {
    function_client()?
        .transaction_context()
        .and_then(|context| context.downcast().ok())
        .ok_or_else(|| Error::internal("an AWS function without a client context"))
}

/// The database of a query.
pub(super) fn instance(context: &ClientContext) -> Result<Arc<DatabaseInstance>> {
    crate::database::instance_state(context)?
        .instance()
        .upgrade()
        .ok_or_else(|| Error::invalid_input("Database was closed"))
}

/// Who calls AWS, and over which connections.
pub(super) fn access(context: &ClientContext, credentials: Credentials) -> Result<Access> {
    if !roastedduck_function::file_system::external_access_enabled() {
        return Err(Error::new(
            ErrorKind::Permission,
            "AWS cannot be reached when external access is disabled (enable_external_access)",
        ));
    }
    let client = function_client()?;
    let over_httpfs = super::setting(NETWORK_SETTING).and_then(|value| value.as_bool());
    let transport: Arc<dyn Transport> = if over_httpfs == Some(true) {
        let database = Database::from_instance(&Arc::downgrade(&instance(context)?))
            .ok_or_else(|| Error::invalid_input("Database was closed"))?;
        if !database.try_load_httpfs()? {
            return Err(configuration_error(format!(
                "AWS network calls are routed through DuckDB's HTTP layer, which only supports GET without the httpfs extension. Run 'INSTALL httpfs; LOAD httpfs;', or 'SET GLOBAL {NETWORK_SETTING} = false' to use the AWS SDK's own HTTP client"
            )));
        }
        Arc::new(HttpfsTransport(client))
    } else {
        Arc::new(DirectTransport::new(client.interrupt_flag()))
    };
    let configuration =
        Configuration::load().map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
    Ok(Access {
        transport,
        credentials,
        configuration: Arc::new(configuration),
        user_agent: crate::secrets::http_user_agent().into(),
    })
}

/// How to undo what a call did before `error`. Unlike the call itself this does not end when the
/// query is cancelled.
pub(super) fn cleanup_access(access: &Access, error: &Error) -> Access {
    let mut access = access.clone();
    if error.kind() == ErrorKind::Interrupt {
        access.transport = Arc::new(DirectTransport::new(None));
    }
    access
}

/// Sends over httpfs, with its settings and into its log.
struct HttpfsTransport(Arc<FunctionClient>);

/// How often a wait looks whether its query was cancelled.
const INTERRUPT_CHECK: Duration = Duration::from_millis(10);

fn send_error(error: &Error) -> SendError {
    if error.kind() == ErrorKind::Interrupt {
        SendError::Interrupted
    } else {
        SendError::Failed(error.raw_message().into_owned())
    }
}

impl Transport for HttpfsTransport {
    fn send(&self, request: &HttpRequest) -> std::result::Result<HttpResponse, SendError> {
        // The regions of a sweep run on threads that have no query of their own.
        let _guard = activate_opener(Arc::clone(&self.0));
        self.0.interrupt_check().map_err(|error| send_error(&error))?;
        let answer =
            roastedduck_httpfs::exchange(request.method, &request.url, &request.headers, &request.body)
                .map_err(|error| send_error(&error))?
                .map_err(SendError::Failed)?;
        Ok(HttpResponse {
            status: answer.status,
            headers: answer.headers,
            body: answer.body,
        })
    }

    fn sleep(&self, duration: Duration) -> std::result::Result<(), SendError> {
        let end = Instant::now() + duration;
        loop {
            self.0.interrupt_check().map_err(|error| send_error(&error))?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(INTERRUPT_CHECK));
        }
    }
}

/// The error of a function whose call failed; `describe` puts the answer in words.
pub(super) fn call_error(error: CallError, describe: impl FnOnce(&ApiError) -> String) -> Error {
    match error {
        CallError::Interrupted => Error::new(ErrorKind::Interrupt, "Interrupted!"),
        CallError::Failed(error) => Error::new(ErrorKind::Io, describe(&error)),
    }
}

/// What a column `error` says: DuckDB puts the exception there as it is thrown.
pub(super) fn error_text(error: &Error) -> Value {
    Value::varchar(error.clone().into_json().raw_message())
}

/// Calls `list` for each region, on the threads of the database, and returns the rows of all in
/// the order of the regions. A region that cannot be read has the row that `failed` makes.
pub(super) fn sweep<T: Send + 'static>(
    regions: &[String],
    list: impl Fn(&str) -> Result<Vec<T>> + Send + Sync + 'static,
    failed: impl Fn(&str, &Error) -> T + Send + Sync + 'static,
) -> Result<Vec<T>> {
    let read = move |region: &str| match list(region) {
        Err(error) if error.kind() == ErrorKind::Interrupt => Err(error),
        Err(error) => Ok(vec![failed(region, &error)]),
        Ok(rows) => Ok(rows),
    };
    let client = function_client()?;
    let Some(scheduler) = client.scheduler().filter(|_| regions.len() > 1) else {
        return regions.iter().try_fold(Vec::new(), |mut rows, region| {
            rows.extend(read(region)?);
            Ok(rows)
        });
    };
    let read = Arc::new(read);
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut tasks = scheduler.task_group();
    for (index, region) in regions.iter().enumerate() {
        let (read, region, sender) = (Arc::clone(&read), region.clone(), sender.clone());
        tasks.schedule(Box::new(move || {
            let rows = read(&region)?;
            // Nobody listens any more once another region was interrupted.
            let _ = sender.send((index, rows));
            Ok(())
        }));
    }
    drop(sender);
    tasks.work_on_tasks()?;
    let mut regions: Vec<_> = receiver.try_iter().collect();
    regions.sort_unstable_by_key(|(index, _)| *index);
    Ok(regions.into_iter().flat_map(|(_, rows)| rows).collect())
}
