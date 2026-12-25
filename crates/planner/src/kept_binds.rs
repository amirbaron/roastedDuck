//! What binding a prepared statement already ran.
//!
//! DuckDB runs the plan it prepared, unless it has to bind the statement again. This port binds
//! for every execution, to see the current catalog entries. That makes no difference while
//! binding only looks. The bind of `quack_query` runs its query, though, as its columns are not
//! known earlier: bound twice, a remote `INSERT` would insert twice. A prepared statement
//! therefore keeps what such binds returned, and an execution for which DuckDB would run the
//! prepared plan takes it from there. So do those of `postgres_query`, whose bind asks the
//! server for the columns.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use roastedduck_common::{ByteString, Result};
use roastedduck_function::{
    BindReuse, FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
};
use roastedduck_types::Value;

use crate::binder::Binder;

/// One call, and what its bind returned.
#[derive(Clone, Debug)]
pub struct KeptBind {
    function: Arc<str>,
    inputs: Vec<Value>,
    named_parameters: Vec<(ByteString, Value)>,
    output: TableFunctionBindOutput,
    /// Whether an execution took it already, if it is for one only.
    taken: Option<Arc<AtomicBool>>,
}

impl KeptBind {
    fn is_of(&self, function: &TableFunction, input: &TableFunctionBindInput<'_>) -> bool {
        self.function == function.name
            && self.inputs == input.inputs
            && self.named_parameters == input.named_parameters
    }

    fn take(&self) -> bool {
        self.taken
            .as_ref()
            .is_none_or(|taken| !taken.swap(true, Ordering::AcqRel))
    }
}

/// The kept binds while a statement is bound.
#[derive(Debug, Default)]
pub struct KeptBinds {
    /// Those of the prepared statement that runs.
    available: Vec<KeptBind>,
    /// Those a statement being prepared will keep; `None` if no statement is.
    kept: Option<Vec<KeptBind>>,
}

impl KeptBinds {
    /// The binding is of a statement being prepared.
    pub(crate) fn preparing(self) -> Self {
        Self {
            kept: Some(Vec::new()),
            ..self
        }
    }

    /// Lets the binding take `binds` too.
    pub(crate) fn offer(&mut self, binds: &[KeptBind]) {
        self.available.extend_from_slice(binds);
    }

    /// Ends the binding: what the prepared statement keeps.
    pub(crate) fn into_kept(self) -> Vec<KeptBind> {
        self.kept.unwrap_or_default()
    }
}

impl Binder {
    fn with_kept_binds<T: Default>(&self, f: impl FnOnce(&mut KeptBinds) -> T) -> T {
        self.with_parameters(|parameters| f(&mut parameters.kept_binds))
            .unwrap_or_default()
    }

    /// Calls the bind callback of `function`, or takes what it returned before.
    pub(crate) fn bind_or_reuse(
        &self,
        function: &TableFunction,
        input: &TableFunctionBindInput<'_>,
        bind: impl FnOnce(&TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput>,
    ) -> Result<TableFunctionBindOutput> {
        if function.bind_reuse == BindReuse::Never {
            return bind(input);
        }
        let reused = self.with_kept_binds(|binds| {
            binds
                .available
                .iter()
                .find(|bind| bind.is_of(function, input) && bind.take())
                .map(|bind| bind.output.clone())
        });
        let output = match reused {
            Some(output) => output,
            None => bind(input)?,
        };
        if function.bind_reuse == BindReuse::Always
            && output
                .bind_data
                .as_deref()
                .is_some_and(FunctionData::reads_database)
        {
            return Ok(output);
        }
        self.with_kept_binds(|binds| {
            if let Some(kept) = &mut binds.kept {
                kept.push(KeptBind {
                    function: function.name.clone(),
                    inputs: input.inputs.to_vec(),
                    named_parameters: input.named_parameters.to_vec(),
                    output: output.clone(),
                    taken: (function.bind_reuse == BindReuse::Once).then(Arc::default),
                });
            }
        });
        Ok(output)
    }

    /// The kept binds for a statement inside this one, that of a `PREPARE` or an `EXECUTE`.
    pub(crate) fn lend_kept_binds(&self) -> KeptBinds {
        self.with_kept_binds(|binds| KeptBinds {
            available: binds.available.clone(),
            kept: binds.kept.as_ref().map(|_| Vec::new()),
        })
    }

    /// This statement also keeps what the one inside it does.
    pub(crate) fn keep_binds(&self, inner: &[KeptBind]) {
        self.with_kept_binds(|binds| {
            if let Some(kept) = &mut binds.kept {
                kept.extend_from_slice(inner);
            }
        });
    }
}
