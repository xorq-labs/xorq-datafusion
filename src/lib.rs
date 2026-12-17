use crate::sql::{builder, parser};
use pyo3::prelude::*;
#[allow(clippy::borrow_deref_ref)]
pub mod catalog;
pub mod common;
#[allow(clippy::borrow_deref_ref)]
mod context;
mod dataframe;
mod dataset;
mod dataset_exec;
mod errors;
pub mod expr;
mod ffi_table_provider;
mod functions;
mod ibis_filter_expression;
mod ibis_table;
mod ibis_table_exec;
pub mod model;
mod optimizer;
pub mod physical_plan;
mod provider;
mod py_record_batch_provider;
mod pyarrow_filter_expression;
pub mod pyarrow_util;
mod record_batch;
pub mod sql;
mod tee_table_provider;
#[allow(clippy::borrow_deref_ref)]
mod udaf;
#[allow(clippy::borrow_deref_ref)]
mod udf;
mod udwf;
pub mod utils;

mod object_storage;

/// Handle to the process-wide tokio runtime, exposed so Python can shut it
/// down before sys.exit() to avoid a Py_Finalize / blocking-pool deadlock.
#[pyclass(name = "TokioRuntime", module = "xorq_datafusion._internal")]
struct TokioRuntime;

#[pymethods]
impl TokioRuntime {
    /// Stop pull threads and Python callbacks (UDF, UDAF and UDWF calls, table
    /// provider scans and filter pushdown, optimizer rules) from entering
    /// Python, wait up to `pull_timeout_secs` for the ones already inside to
    /// return, then shut the runtime down (waiting up to `timeout_secs`). For
    /// both, `None` means do not wait; `pull_timeout_secs` also takes `inf` for
    /// no limit. The default lives in the Python `close()`.
    ///
    /// Returns `False` when some pull or callback was still inside Python at
    /// the deadline. Every later query that reads a Python-backed table or calls
    /// a Python callback fails: this is meant for interpreter exit. A signal
    /// handler that raises (Ctrl-C) ends the wait: the runtime is still shut
    /// down, then the exception propagates.
    #[pyo3(signature = (timeout_secs=None, pull_timeout_secs=None))]
    fn shutdown(
        &self,
        py: Python,
        timeout_secs: Option<u64>,
        pull_timeout_secs: Option<f64>,
    ) -> PyResult<bool> {
        use std::time::{Duration, Instant};
        // Waits this long at most between signal checks.
        const SLICE: Duration = Duration::from_millis(100);
        // NaN and negatives mean no wait; too large for a Duration (inf) means no
        // limit.
        let pull_timeout = match pull_timeout_secs {
            None => Duration::ZERO,
            Some(secs) => Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::MAX),
        };
        let deadline = Instant::now().checked_add(pull_timeout);
        // Held across every slice, so another closer never counts this thread's
        // tickets as in flight between two slices.
        let closing = crate::utils::close_python_gate();
        // GIL released for both waits: an in-flight pull needs it to finish.
        let quiesced = loop {
            let left = deadline.map_or(SLICE, |d| d.saturating_duration_since(Instant::now()));
            let quiesced = py.detach(|| closing.wait(left.min(SLICE)));
            if quiesced || deadline.is_some() && left <= SLICE {
                break Ok(quiesced);
            }
            if let Err(interrupted) = py.check_signals() {
                break Err(interrupted);
            }
        };
        drop(closing);
        py.detach(|| crate::utils::shutdown_runtime(timeout_secs));
        quiesced
    }

    fn _after_fork_in_child(&self) {
        crate::utils::gate_after_fork_in_child();
    }
}

/// Low-level xorq internal package.
#[pymodule]
fn _internal(py: Python, m: Bound<'_, PyModule>) -> PyResult<()> {
    // object_store's reqwest client is built without a bundled rustls provider
    // (see Cargo.toml); give it ring. Err means a provider is already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();

    m.add_class::<TokioRuntime>()?;
    m.add("runtime", pyo3::Py::new(py, TokioRuntime {})?)?;

    m.add_class::<context::PySessionConfig>()?;
    m.add_class::<context::PySessionContext>()?;
    m.add_class::<context::PySessionState>()?;
    m.add_class::<dataframe::PyDataFrame>()?;
    m.add_class::<udf::PyScalarUDF>()?;
    m.add_class::<udaf::PyAggregateUDF>()?;
    m.add_class::<udwf::PyWindowUDF>()?;
    m.add_class::<sql::logical::PyLogicalPlan>()?;
    m.add_class::<physical_plan::PyExecutionPlan>()?;
    m.add_class::<parser::PyContextProvider>()?;
    m.add_class::<builder::PyLogicalPlanBuilder>()?;
    m.add_class::<optimizer::PyOptimizerContext>()?;
    m.add_class::<optimizer::PyOptimizerRule>()?;
    m.add_class::<provider::PyTableProvider>()?;
    m.add_class::<catalog::PyTable>()?;
    m.add_class::<tee_table_provider::PyTeeTableProvider>()?;

    // Register `common` as a submodule. Matching `datafusion-common` https://docs.rs/datafusion-common/latest/datafusion_common/
    let common = PyModule::new(py, "common")?;
    common::init_module(&common)?;
    m.add_submodule(&common)?;

    // Register `expr` as a submodule. Matching `datafusion-expr` https://docs.rs/datafusion-expr/latest/datafusion_expr/
    let expr = PyModule::new(py, "expr")?;
    expr::init_module(&expr)?;
    m.add_submodule(&expr)?;

    let parser = PyModule::new(py, "parser")?;
    parser::init_module(&parser)?;
    m.add_submodule(&parser)?;

    let optimizer = PyModule::new(py, "optimizer")?;
    optimizer::init_module(&optimizer)?;
    m.add_submodule(&optimizer)?;

    let builder = PyModule::new(py, "builder")?;
    builder::init_module(&builder)?;
    m.add_submodule(&builder)?;

    Ok(())
}
