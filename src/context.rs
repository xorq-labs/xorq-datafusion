use crate::catalog::{PyCatalog, PyTable};
use crate::dataframe::PyDataFrame;
use crate::dataset::Dataset;
use crate::errors::from_datafusion_error;
use crate::expr::sort_expr::PySortExpr;
use crate::ffi_table_provider::{codec_for, HostedFfiTableProvider};
use crate::functions::hash_int::HashIntFunc;
use crate::functions::json::json_functions;
use crate::functions::map_concat::MapConcatFunc;
use crate::functions::mode::ModeFunc;
use crate::ibis_table::IbisTable;
use crate::object_storage::{
    get_object_store, register_object_store_and_config_extensions, AwsOptions, GcpOptions,
};
use crate::optimizer::PyOptimizerRule;
use crate::provider::PyTableProvider;
use crate::py_record_batch_provider::PyRecordBatchProvider;
use crate::tee_table_provider::PyTeeTableProvider;
use crate::udaf::PyAggregateUDF;
use crate::udf::PyScalarUDF;
use crate::udwf::PyWindowUDF;
use crate::utils::{runtime_handle, wait_for_future};
use batchcorder_datafusion::TeeFanoutRule;
use datafusion::arrow::datatypes::{DataType, Schema};
use datafusion::arrow::pyarrow::PyArrowType;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::datasource::file_format::file_compression_type::FileCompressionType;
use datafusion::datasource::listing::{ListingTable, ListingTableConfig, ListingTableUrl};
use datafusion::datasource::MemTable;
use datafusion::datasource::TableProvider;
use datafusion::execution::context::{DataFilePaths, SessionConfig, SessionContext, SessionState};
use datafusion::execution::options::ReadOptions;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::execution::session_state::SessionStateBuilder;
use datafusion::prelude::{CsvReadOptions, DataFrame, ParquetReadOptions};
use datafusion_common::config::ConfigFileType;
use datafusion_common::{exec_err, ScalarValue, TableReference};
use datafusion_expr::Expr;
use datafusion_expr::{AggregateUDF, ScalarUDF};
use datafusion_ffi::proto::logical_extension_codec::FFI_LogicalExtensionCodec;
use datafusion_ffi::table_provider::FFI_TableProvider;
use datafusion_proto::logical_plan::DefaultLogicalExtensionCodec;
use object_store::{Error, GetOptions, ObjectMeta, ObjectStoreScheme};
use pyo3::exceptions::{PyImportError, PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use tokio::task::JoinSet;

/// Configuration options for a SessionContext
#[pyclass(from_py_object, name = "SessionConfig", module = "let", subclass)]
#[derive(Clone, Default)]
pub(crate) struct PySessionConfig {
    pub(crate) config: SessionConfig,
}

impl From<SessionConfig> for PySessionConfig {
    fn from(config: SessionConfig) -> Self {
        Self { config }
    }
}

#[pymethods]
impl PySessionConfig {
    #[pyo3(signature = (config_options=None))]
    #[new]
    fn new(config_options: Option<HashMap<String, String>>) -> Self {
        let mut config = SessionConfig::new();
        if let Some(hash_map) = config_options {
            for (k, v) in &hash_map {
                config = config.set(k, &ScalarValue::Utf8(Some(v.clone())));
            }
        }

        Self { config }
    }

    fn with_create_default_catalog_and_schema(&self, enabled: bool) -> Self {
        Self::from(
            self.config
                .clone()
                .with_create_default_catalog_and_schema(enabled),
        )
    }

    fn with_default_catalog_and_schema(&self, catalog: &str, schema: &str) -> Self {
        Self::from(
            self.config
                .clone()
                .with_default_catalog_and_schema(catalog, schema),
        )
    }

    fn with_information_schema(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_information_schema(enabled))
    }

    fn with_batch_size(&self, batch_size: usize) -> Self {
        Self::from(self.config.clone().with_batch_size(batch_size))
    }

    fn with_target_partitions(&self, target_partitions: usize) -> Self {
        Self::from(
            self.config
                .clone()
                .with_target_partitions(target_partitions),
        )
    }

    fn with_repartition_aggregations(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_repartition_aggregations(enabled))
    }

    fn with_repartition_joins(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_repartition_joins(enabled))
    }

    fn with_repartition_windows(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_repartition_windows(enabled))
    }

    fn with_repartition_sorts(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_repartition_sorts(enabled))
    }

    fn with_repartition_file_scans(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_repartition_file_scans(enabled))
    }

    fn with_repartition_file_min_size(&self, size: usize) -> Self {
        Self::from(self.config.clone().with_repartition_file_min_size(size))
    }

    fn with_parquet_pruning(&self, enabled: bool) -> Self {
        Self::from(self.config.clone().with_parquet_pruning(enabled))
    }

    fn set(&self, key: &str, value: &str) -> Self {
        Self::from(self.config.clone().set_str(key, value))
    }
}

#[pyclass(from_py_object, name = "SessionState", module = "let", subclass)]
#[derive(Clone)]
pub(crate) struct PySessionState {
    pub(crate) session_state: SessionState,
}

impl From<SessionState> for PySessionState {
    fn from(session_state: SessionState) -> Self {
        Self { session_state }
    }
}

#[pymethods]
impl PySessionState {
    #[pyo3(signature = (config=None))]
    #[new]
    fn new(config: Option<PySessionConfig>) -> Self {
        let config = if let Some(c) = config {
            c.config
        } else {
            SessionConfig::default().with_information_schema(true)
        };
        let runtime_config = RuntimeEnvBuilder::default();
        let runtime = Arc::new(runtime_config.build().unwrap());

        let session_state = SessionStateBuilder::new()
            .with_config(config)
            .with_runtime_env(runtime)
            .with_default_features()
            .with_physical_optimizer_rule(Arc::new(TeeFanoutRule))
            .build();

        Self { session_state }
    }

    fn add_optimizer_rule(&self, rule: &Bound<'_, PyAny>) -> Self {
        let rule = PyOptimizerRule::new(rule);

        Self::from(
            SessionStateBuilder::new_from_existing(self.session_state.clone())
                .with_optimizer_rule(Arc::new(rule))
                .build(),
        )
    }
}

/// `PySessionContext` is able to plan and execute DataFusion plans.
/// It has a powerful optimizer, a physical planner for local execution, and a
/// multithreaded execution engine to perform the execution.
#[pyclass(from_py_object, name = "SessionContext", module = "let", subclass)]
#[derive(Clone)]
pub(crate) struct PySessionContext {
    // Behind an `Arc` because the FFI logical extension codec handed to foreign
    // table providers keeps only a `Weak` to the task context provider: the
    // strong reference must live as long as this Python object does.
    pub(crate) ctx: Arc<SessionContext>,
}

#[pymethods]
impl PySessionContext {
    #[pyo3(signature = (session_state=None, config=None))]
    #[new]
    fn new(
        session_state: Option<PySessionState>,
        config: Option<PySessionConfig>,
    ) -> PyResult<Self> {
        let runtime_config = RuntimeEnvBuilder::default();
        let runtime = Arc::new(runtime_config.build().map_err(from_datafusion_error)?);
        let session_state = match (session_state, config) {
            (Some(s), _) => s.session_state,
            (None, Some(c)) => SessionStateBuilder::new()
                .with_config(c.config)
                .with_runtime_env(runtime)
                .with_default_features()
                .with_physical_optimizer_rule(Arc::new(TeeFanoutRule))
                .build(),
            (None, _) => {
                let session_config = SessionConfig::default().with_information_schema(true);
                SessionStateBuilder::new()
                    .with_config(session_config)
                    .with_runtime_env(runtime)
                    .with_default_features()
                    .with_physical_optimizer_rule(Arc::new(TeeFanoutRule))
                    .build()
            }
        };

        let ctx = SessionContext::new_with_state(session_state.clone());
        // register the UDF with the context, so it can be invoked by name and from SQL
        ctx.register_udf(ScalarUDF::from(HashIntFunc::new()));
        ctx.register_udaf(AggregateUDF::from(ModeFunc::new()));
        ctx.register_udf(ScalarUDF::from(MapConcatFunc::new()));
        json_functions()
            .into_iter()
            .for_each(|udf| ctx.register_udf(udf));

        Ok(PySessionContext { ctx: Arc::new(ctx) })
    }

    /// Returns a PyDataFrame whose plan corresponds to the SQL statement.
    fn sql(&self, query: &str, py: Python) -> PyResult<PyDataFrame> {
        let result = self.ctx.sql(query);
        let df = wait_for_future(py, result).map_err(from_datafusion_error)?;
        Ok(PyDataFrame::new(df))
    }

    fn deregister_table(&self, name: &str) -> PyResult<()> {
        self.ctx
            .deregister_table(name)
            .map_err(from_datafusion_error)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (name,
                        paths,
                        table_partition_cols=vec![],
                        parquet_pruning=true,
                        file_extension=".parquet",
                        skip_metadata=true,
                        schema=None,
                        storage_options=None
    ))]
    fn register_parquet(
        &self,
        name: &str,
        paths: &Bound<'_, PyAny>,
        table_partition_cols: Vec<(String, String)>,
        parquet_pruning: bool,
        file_extension: &str,
        skip_metadata: bool,
        schema: Option<PyArrowType<Schema>>,
        storage_options: Option<HashMap<String, String>>,
        py: Python,
    ) -> PyResult<()> {
        let paths = paths.extract::<Vec<String>>()?;

        let mut options = ParquetReadOptions::default()
            .table_partition_cols(convert_table_partition_cols(table_partition_cols)?)
            .parquet_pruning(parquet_pruning)
            .skip_metadata(skip_metadata);
        options.file_extension = file_extension;
        options.schema = schema.as_ref().map(|x| &x.0);
        let storage_options = storage_options.unwrap_or_default();

        let result = async {
            let mut set = JoinSet::new();

            for path in paths.iter() {
                let path_clone = path.clone(); // Clone each path for ownership
                let ctx = self.ctx.clone(); // Clone if needed
                let storage_options = storage_options.clone(); // Clone if needed

                set.spawn(async move {
                    register_object_store_and_config_extensions(
                        &ctx,
                        &path_clone,
                        Some(ConfigFileType::PARQUET),
                        &storage_options,
                    )
                    .await
                });
            }

            set.join_all().await;
            self.register_parquet_from_multiple_paths(name, paths, options)
                .await
        };

        wait_for_future(py, result).map_err(|e| PyValueError::new_err(format!("{e}")))?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (name,
                        paths,
                        schema=None,
                        has_header=true,
                        delimiter=",",
                        schema_infer_max_records=1000,
                        file_extension=".csv",
                        file_compression_type=None,
                        storage_options=None))]
    fn register_csv(
        &self,
        name: &str,
        paths: &Bound<'_, PyAny>,
        schema: Option<PyArrowType<Schema>>,
        has_header: bool,
        delimiter: &str,
        schema_infer_max_records: usize,
        file_extension: &str,
        file_compression_type: Option<String>,
        storage_options: Option<HashMap<String, String>>,
        py: Python,
    ) -> PyResult<()> {
        let paths = paths.extract::<Vec<String>>()?;

        let delimiter = delimiter.as_bytes();
        if delimiter.len() != 1 {
            return Err(PyValueError::new_err(
                "Delimiter must be a single character",
            ));
        }
        let storage_options = storage_options.unwrap_or_default();

        let mut options = CsvReadOptions::new()
            .has_header(has_header)
            .delimiter(delimiter[0])
            .schema_infer_max_records(schema_infer_max_records)
            .file_extension(file_extension)
            .file_compression_type(parse_file_compression_type(file_compression_type)?);
        options.schema = schema.as_ref().map(|x| &x.0);

        let result = async {
            let mut set = JoinSet::new();

            for path in paths.iter() {
                let path_clone = path.clone(); // Clone each path for ownership
                let ctx = self.ctx.clone(); // Clone if needed
                let storage_options = storage_options.clone(); // Clone if needed

                set.spawn(async move {
                    register_object_store_and_config_extensions(
                        &ctx,
                        &path_clone,
                        Some(ConfigFileType::CSV),
                        &storage_options,
                    )
                    .await
                });
            }

            set.join_all().await;
            self.register_csv_from_multiple_paths(name, paths, options)
                .await
        };

        wait_for_future(py, result).map_err(|e| PyValueError::new_err(format!("{e}")))?;

        Ok(())
    }

    fn register_record_batches(
        &self,
        name: &str,
        partitions: PyArrowType<Vec<Vec<RecordBatch>>>,
    ) -> PyResult<()> {
        let schema = partitions.0[0][0].schema();
        let table = MemTable::try_new(schema, partitions.0).map_err(from_datafusion_error)?;
        self.ctx
            .register_table(name, Arc::new(table))
            .map_err(from_datafusion_error)?;
        Ok(())
    }

    #[pyo3(signature = (name,
                        reader,
                        sort_order=None))]
    pub fn register_record_batch_reader(
        &self,
        name: &str,
        reader: Bound<'_, PyAny>,
        sort_order: Option<Vec<PySortExpr>>,
    ) -> PyResult<()> {
        // Extract the schema from the Python object's .schema attribute so that we
        // do not consume the stream here — it will be re-acquired on each execute().
        let schema: Arc<Schema> = Arc::new(
            reader
                .getattr("schema")?
                .extract::<PyArrowType<Schema>>()?
                .0,
        );

        // Only plain columns are accepted. The ordering stops at the first column
        // the schema does not have: a sort prefix is still a valid ordering, a
        // sort with a gap in it is not.
        let mut ordering = vec![];
        for sort in sort_order.into_iter().flatten() {
            match &sort.sort.expr {
                Expr::Column(col) if schema.index_of(&col.name).is_ok() => ordering.push(sort.sort),
                Expr::Column(_) => break,
                expr => {
                    return Err(PyValueError::new_err(format!("Unsupported expr {expr:?}")));
                }
            }
        }

        let table = PyRecordBatchProvider::try_new(reader.unbind(), schema, ordering)
            .map_err(from_datafusion_error)?;
        self.ctx
            .register_table(name, Arc::new(table))
            .map_err(from_datafusion_error)?;

        Ok(())
    }

    pub fn register_ibis_table(
        &self,
        name: &str,
        reader: &Bound<'_, PyAny>,
        py: Python,
    ) -> PyResult<()> {
        let table: Arc<dyn TableProvider> = Arc::new(IbisTable::new(reader, py)?);

        self.ctx
            .register_table(name, table)
            .map_err(from_datafusion_error)?;

        Ok(())
    }

    #[pyo3(name = "register_table_provider")]
    pub fn register_py_table_provider(
        slf: &Bound<'_, Self>,
        name: &str,
        provider: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let this = slf.borrow();
        let table: Arc<dyn TableProvider> = if let Ok(tee) = provider.cast::<PyTeeTableProvider>() {
            tee.get().table_provider()
        } else if provider.hasattr("__datafusion_table_provider__")? {
            this.import_ffi_table_provider(slf.as_any(), provider)?
        } else {
            Arc::new(PyTableProvider::new(provider)?)
        };

        this.ctx
            .register_table(name, table)
            .map_err(from_datafusion_error)?;

        Ok(())
    }

    pub fn register_dataframe(&self, name: &str, dataframe: PyDataFrame) -> PyResult<()> {
        let table: Arc<dyn TableProvider> = dataframe.df.as_ref().clone().into_view();

        self.ctx
            .register_table(name, table)
            .map_err(from_datafusion_error)?;

        Ok(())
    }

    pub fn register_table(&self, name: &str, table: &PyTable) -> PyResult<()> {
        self.ctx
            .register_table(name, table.table())
            .map_err(from_datafusion_error)?;
        Ok(())
    }

    /// Exposes this session's logical extension codec to FFI table providers,
    /// following the datafusion-python protocol. The codec holds only a weak
    /// reference to this context, so it must not outlive it.
    pub fn __datafusion_logical_extension_codec__<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        let codec = self.ffi_logical_extension_codec()?;
        PyCapsule::new_with_value(py, codec, c"datafusion_logical_extension_codec")
    }

    fn register_dataset(&self, name: &str, dataset: &Bound<'_, PyAny>, py: Python) -> PyResult<()> {
        let table: Arc<dyn TableProvider> = Arc::new(Dataset::new(dataset, py)?);

        self.ctx
            .register_table(name, table)
            .map_err(from_datafusion_error)?;

        Ok(())
    }

    fn tables(&self) -> HashSet<String> {
        self.ctx
            .catalog("datafusion")
            .unwrap()
            .schema("public")
            .unwrap()
            .table_names()
            .iter()
            .cloned()
            .collect()
    }

    fn table(&self, name: &str, py: Python) -> PyResult<PyDataFrame> {
        let x = wait_for_future(py, self.ctx.table(name)).map_err(from_datafusion_error)?;
        Ok(PyDataFrame::new(x))
    }

    fn table_exist(&self, name: &str) -> PyResult<bool> {
        self.ctx.table_exist(name).map_err(from_datafusion_error)
    }

    fn empty_table(&self) -> PyResult<PyDataFrame> {
        Ok(PyDataFrame::new(
            self.ctx.read_empty().map_err(from_datafusion_error)?,
        ))
    }

    fn session_id(&self) -> String {
        self.ctx.session_id()
    }

    fn register_udf(&self, udf: PyScalarUDF) -> PyResult<()> {
        self.ctx.register_udf(udf.function);
        Ok(())
    }

    fn register_udaf(&self, udaf: PyAggregateUDF) -> PyResult<()> {
        self.ctx.register_udaf(udaf.function);
        Ok(())
    }

    pub fn register_udwf(&self, udwf: PyWindowUDF) -> PyResult<()> {
        self.ctx.register_udwf(udwf.function);
        Ok(())
    }

    #[pyo3(signature = (path, file_format, **kwargs))]
    pub fn get_object_metadata(
        &self,
        path: PathBuf,
        file_format: &str,
        kwargs: Option<&Bound<'_, PyDict>>,
        py: Python,
    ) -> PyResult<Py<PyDict>> {
        let path = path
            .to_str()
            .ok_or_else(|| PyValueError::new_err("Unable to convert path to a string"))?;

        let storage_options = kwargs
            .unwrap_or(&PyDict::new(py))
            .get_item("storage_options")
            .and_then(|item| item.unwrap_or(PyDict::new(py).into_any()).extract())
            .unwrap_or_default();

        let location = &path.to_string();

        // Parse the location URL to extract the scheme and other components
        let table_path = ListingTableUrl::parse(location).map_err(from_datafusion_error)?;

        // Extract the scheme (e.g., "s3", "gcs") from the parsed URL
        let scheme = table_path.scheme();

        // Obtain a reference to the URL
        let url = table_path.as_ref();

        match scheme {
            // For Amazon S3 or Alibaba Cloud OSS
            "s3" | "oss" | "cos" => {
                // Register AWS specific table options in the session context:
                self.ctx
                    .register_table_options_extension(AwsOptions::default())
            }
            // For Google Cloud Storage
            "gs" | "gcs" => {
                // Register GCP specific table options in the session context:
                self.ctx
                    .register_table_options_extension(GcpOptions::default())
            }
            // For unsupported schemes, do nothing:
            _ => {}
        }

        let format = match file_format {
            "csv" => Some(ConfigFileType::CSV),
            "json" => Some(ConfigFileType::JSON),
            "parquet" => Some(ConfigFileType::PARQUET),
            _ => None,
        };

        // Clone and modify the default table options based on the provided options
        let mut table_options = self.ctx.state().default_table_options().clone();
        if let Some(format) = format {
            table_options.set_config_format(format);
        }

        if let "s3" | "oss" | "cos" | "gs" | "gcs" = scheme {
            table_options
                .alter_with_string_hash_map(&storage_options)
                .map_err(from_datafusion_error)?;
        }

        let result = async {
            // Retrieve the appropriate object store based on the scheme, URL, and modified table options
            let store = get_object_store(&self.ctx.state(), scheme, url, &table_options)
                .await
                .map_err(|e| Error::Generic {
                    store: "Config",
                    source: format!("Source: {e}").into(),
                })?;
            let (_, object_path) = ObjectStoreScheme::parse(url)?;
            store
                .get_opts(&object_path, GetOptions::new().with_head(true))
                .await
                .map(|r| r.meta)
        };

        let metadata =
            wait_for_future(py, result).map_err(|e| PyValueError::new_err(format!("Err: {e}")))?;

        metadata_to_pydict(py, metadata)
    }

    fn __repr__(&self) -> PyResult<String> {
        let config = self.ctx.copied_config();
        let mut config_entries = config
            .options()
            .entries()
            .iter()
            .filter(|e| e.value.is_some())
            .map(|e| format!("{} = {}", e.key, e.value.as_ref().unwrap()))
            .collect::<Vec<_>>();
        config_entries.sort();
        Ok(format!(
            "SessionContext: id={}; configs=[\n\t{}]",
            self.session_id(),
            config_entries.join("\n\t")
        ))
    }

    #[pyo3(signature = (name="datafusion"))]
    fn catalog(&self, name: &str) -> PyResult<PyCatalog> {
        match self.ctx.catalog(name) {
            Some(catalog) => Ok(PyCatalog::new(catalog)),
            None => Err(PyKeyError::new_err(format!(
                "Catalog with name {} doesn't exist.",
                name,
            ))),
        }
    }
}

impl PySessionContext {
    fn ffi_logical_extension_codec(&self) -> PyResult<FFI_LogicalExtensionCodec> {
        Ok(codec_for(
            Arc::new(DefaultLogicalExtensionCodec {}),
            &self.ctx,
            Some(runtime_handle()?),
        ))
    }

    /// Imports a table provider that implements the datafusion-python FFI
    /// protocol (`__datafusion_table_provider__`).
    ///
    /// `session` is the Python object for `self`; providers may treat it as a
    /// session, for example to ask it for `__datafusion_logical_extension_codec__`.
    fn import_ffi_table_provider(
        &self,
        session: &Bound<'_, PyAny>,
        provider: &Bound<'_, PyAny>,
    ) -> PyResult<Arc<dyn TableProvider>> {
        let runtime = runtime_handle()?;
        let py = provider.py();
        let capsule = provider
            .call_method1("__datafusion_table_provider__", (session,))
            .map_err(|err| {
                // Only an arity mismatch on the call itself means the provider
                // predates the session argument. Such an error is raised before
                // the method's frame exists, so it has no traceback; one raised
                // in a Python method body has one. Native (pyo3) providers raise
                // without a traceback too, hence the message check as well.
                if err.is_instance_of::<PyTypeError>(py)
                    && err.traceback(py).is_none()
                    && is_arity_error(&err.to_string())
                {
                    let import_err = PyImportError::new_err(format!(
                        "Incompatible libraries. `__datafusion_table_provider__` must accept \
                         the SessionContext it is being installed on. Upgrade the library \
                         providing this table. ({err})"
                    ));
                    import_err.set_cause(py, Some(err));
                    import_err
                } else {
                    err
                }
            })?;
        let capsule = capsule.cast::<PyCapsule>().map_err(|_| {
            PyTypeError::new_err("__datafusion_table_provider__ must return a PyCapsule")
        })?;
        let ptr = capsule
            .pointer_checked(Some(c"datafusion_table_provider"))
            .map_err(|_| {
                PyValueError::new_err(
                    "__datafusion_table_provider__ must return a 'datafusion_table_provider' capsule",
                )
            })?;
        // SAFETY: the capsule name was checked above, and by the datafusion-python
        // protocol a capsule with that name holds an `FFI_TableProvider`. The
        // conversion below clones the FFI struct while the capsule is alive, so
        // the borrow does not outlive its owner.
        let ffi = unsafe { ptr.cast::<FFI_TableProvider>().as_ref() };

        // FFI structs are only ABI-compatible within one DataFusion major version.
        // This check is a diagnostic, not a guarantee: `version` is not the first
        // field, so reading it already assumes our layout. Upstream offers no
        // layout-independent marker; this catches the common case of a library
        // built against a nearby major whose fields up to `version` still line up.
        let (ours, theirs) = (datafusion_ffi::version(), unsafe { (ffi.version)() });
        if ours != theirs {
            return Err(PyValueError::new_err(format!(
                "table provider was built against DataFusion {theirs}, \
                 but xorq-datafusion uses DataFusion {ours}"
            )));
        }

        Ok(Arc::new(HostedFfiTableProvider::new(
            ffi,
            &self.ctx,
            Some(runtime),
        )))
    }

    async fn _table(&self, name: &str) -> datafusion_common::Result<DataFrame> {
        self.ctx.table(name).await
    }

    async fn register_csv_from_multiple_paths(
        &self,
        name: &str,
        table_paths: Vec<String>,
        options: CsvReadOptions<'_>,
    ) -> datafusion::common::Result<()> {
        self._register_types(name, table_paths, options).await
    }

    async fn register_parquet_from_multiple_paths(
        &self,
        name: &str,
        table_paths: Vec<String>,
        options: ParquetReadOptions<'_>,
    ) -> datafusion::common::Result<()> {
        self._register_types(name, table_paths, options).await
    }

    async fn _register_types<'a>(
        &self,
        name: &str,
        table_paths: Vec<String>,
        options: impl ReadOptions<'a>,
    ) -> datafusion::common::Result<()> {
        let table_paths = table_paths.to_urls()?;
        let session_config = self.ctx.copied_config();
        let listing_options =
            options.to_listing_options(&session_config, self.ctx.copied_table_options());

        let option_extension = listing_options.file_extension.clone();

        if table_paths.is_empty() {
            return exec_err!("No table paths were provided");
        }

        // check if the file extension matches the expected extension
        for path in &table_paths {
            let file_path = path.as_str();
            if !file_path.ends_with(option_extension.clone().as_str()) && !path.is_collection() {
                return exec_err!(
                    "File path '{file_path}' does not match the expected extension '{option_extension}'"
                );
            }
        }

        let resolved_schema = options
            .get_resolved_schema(&session_config, self.ctx.state(), table_paths[0].clone())
            .await?;

        let config = ListingTableConfig::new_with_multi_paths(table_paths)
            .with_listing_options(listing_options)
            .with_schema(resolved_schema);
        let table = ListingTable::try_new(config)?;
        self.ctx
            .register_table(TableReference::Bare { table: name.into() }, Arc::new(table))?;
        Ok(())
    }
}

fn convert_table_partition_cols(
    table_partition_cols: Vec<(String, String)>,
) -> Result<Vec<(String, DataType)>, PyErr> {
    table_partition_cols
        .into_iter()
        .map(|(name, ty)| match ty.as_str() {
            "string" => Ok((name, DataType::Utf8)),
            _ => Err(PyValueError::new_err(format!(
                "Unsupported data type '{ty}' for partition column"
            ))),
        })
        .collect::<Result<Vec<_>, _>>()
}

fn parse_file_compression_type(
    file_compression_type: Option<String>,
) -> Result<FileCompressionType, PyErr> {
    FileCompressionType::from_str(&*file_compression_type.unwrap_or("".to_string()).as_str())
        .map_err(|_| {
            PyValueError::new_err("file_compression_type must one of: gzip, bz2, xz, zstd")
        })
}

/// Convert ObjectMeta to a Python dictionary
fn metadata_to_pydict(py: Python, metadata: ObjectMeta) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);

    dict.set_item("location", metadata.location.to_string())?;
    dict.set_item("last_modified", metadata.last_modified.to_string())?;
    dict.set_item("size", metadata.size)?;
    dict.set_item("e_tag", metadata.e_tag.unwrap_or_default())?;

    // Add any version information if available
    if let Some(version) = metadata.version {
        dict.set_item("version", version)?;
    }

    Ok(dict.into())
}

/// Whether a `TypeError` message reports a call with the wrong number of
/// positional arguments, as raised by Python functions ("takes 1 positional
/// argument but 2 were given"), pyo3 ("takes 0 positional arguments but 1 was
/// given") and C/Cython `METH_NOARGS` methods ("takes no arguments (1 given)").
fn is_arity_error(message: &str) -> bool {
    (message.contains("positional argument") || message.contains("takes no arguments"))
        && message.contains(" given")
}
