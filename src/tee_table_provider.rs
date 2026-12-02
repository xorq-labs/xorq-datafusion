//! `TeeTableProvider`: batchcorder's tee provider linked natively.
//!
//! The `batchcorder-datafusion` wheel crosses into the host over
//! `datafusion-ffi`, which ties it to one DataFusion major and needs its own
//! Tokio runtime, codec and version check. This crate links the provider
//! directly instead: `register_table_provider` registers the inner
//! `Arc<dyn TableProvider>`, and the reader tasks run on this crate's runtime.
//!
//! The batchcorder crates still do the caching (`StreamCache`) and the scans
//! (`TeeTableProvider`, `TeeFanoutRule`). Only the adapter that pulls from the
//! Python reader is local, [`GatedUpstream`], so those pulls follow the same
//! rules as every other Python-backed stream in this crate.

use std::sync::Arc;

use arrow::array::{make_array, ArrayData, ArrayRef, AsArray, RecordBatch, RecordBatchOptions};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer};
use arrow::datatypes::{DataType, Schema};
use arrow::error::ArrowError;
use arrow::ffi_stream::RecordBatchStreamReader;
use arrow::ipc::reader::StreamDecoder;
use arrow::ipc::writer::StreamWriter;
use arrow::pyarrow::PyArrowType;
use arrow::record_batch::RecordBatchReader;
use batchcorder_core::{Bounding, CacheConfig, StreamCache, Upstream};
use batchcorder_datafusion::TeeTableProvider;
use batchcorder_pyo3::{arrow_to_boundary, parse_disk_config, parse_write_policy};
use datafusion::catalog::TableProvider;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::utils::{enter_python, runtime_closed, runtime_handle};

/// The tee's upstream: the Python reader, pulled under the same exit gate and
/// with the same terminal errors as the crate's other Python-backed streams.
///
/// * Each pull holds a ticket from the Python gate, so `close()` and the
///   `atexit` hook wait for a pull already inside Python and refuse new ones:
///   a pull thread re-entering a finalizing interpreter aborts the process.
/// * The first error is terminal. batchcorder-core hands a failed upstream to
///   the next reader, and a Python generator that raised reports a clean end
///   on its next pull, so without this an `unbounded` provider would serve
///   the rows read before the error as the whole table.
/// * Each batch is copied into memory this crate owns ([`OwnedCopier`])
///   before the ticket is returned, and the imported batch is released under
///   the ticket. Buffers that belong to Python (numpy, pandas) take the GIL
///   when freed, and the cache frees batches later on runtime threads, at
///   exit included.
/// * Once the gate is closed the reader and the copier are leaked rather than
///   released, as `dispose_pull` does: releasing either may call into Python.
///
/// Not covered, unlike the read-ahead pool's `PullGuard`: the reader is
/// released on whichever thread drops the cache last, which can be a runtime
/// worker when a cancelled plan holds the last reference. Releasing a pyarrow
/// reader takes the GIL there briefly.
struct GatedUpstream {
    source: Option<Source>,
    failed: Option<String>,
}

struct Source {
    reader: RecordBatchStreamReader,
    copier: OwnedCopier,
}

impl Upstream for GatedUpstream {
    fn next_batch(&mut self) -> Option<Result<RecordBatch, ArrowError>> {
        if let Some(msg) = &self.failed {
            return Some(Err(ArrowError::ExternalError(
                format!("the upstream reader failed: {msg}").into(),
            )));
        }
        let Source { reader, copier } = self.source.as_mut()?;
        let Some(_entered) = enter_python() else {
            return Some(Err(ArrowError::ExternalError(Box::new(runtime_closed()))));
        };
        // Do not hold the GIL across next(): an exported pyarrow stream's
        // get_next takes it itself, and a native producer (a pyarrow scanner
        // over a generator) may wait on its own thread that needs the GIL,
        // which would deadlock. Same rule as `py_record_batch_provider.rs`.
        let pulled = reader
            .next()
            .map(|r| r.and_then(|batch| copier.copy(&batch)));
        if let Some(Err(e)) = &pulled {
            self.failed = Some(e.to_string());
        }
        // Done with the reader: release it now, under the ticket. The cache
        // keeps the upstream until the provider is dropped, and the copier
        // holds the last dictionary it saw, which may be Python-owned.
        if !matches!(pulled, Some(Ok(_))) {
            self.source = None;
        }
        pulled
    }
}

impl Drop for GatedUpstream {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            match enter_python() {
                Some(_entered) => drop(source),
                None => std::mem::forget(source),
            }
        }
    }
}

/// Copies imported batches into buffers this crate allocated, so freeing a
/// cached batch never calls back into Python.
///
/// Two steps. First an Arrow IPC round trip through one stream writer and
/// decoder kept for the life of the reader: the IPC writer copies only the
/// part of each buffer a batch uses, so a slice of a larger array (what
/// `Table.to_reader(max_chunksize=...)` and pyarrow's dataset scanner yield)
/// costs its own size, not its parent's, and it writes a dictionary only when
/// it differs from the last one written for that column, so the decoder hands
/// back one decoded dictionary for all the batches that share it. Then every
/// decoded buffer is copied into an allocation of its own: decoded buffers are
/// slices of one encoded message, and batchcorder charges each buffer the
/// capacity of its whole allocation against `memory_capacity`. A dictionary
/// the decoder shares is copied once and the copy shared.
///
/// IPC writes every data buffer of a view array, so top-level `Utf8View` and
/// `BinaryView` columns are compacted first; views nested in a list or struct
/// keep their whole data buffers.
///
/// The writer keeps the last dictionary it wrote for each column to compare
/// against the next one, which may be Python-owned: drop the copier only under
/// a gate ticket.
struct OwnedCopier {
    writer: StreamWriter<Vec<u8>>,
    decoder: StreamDecoder,
    /// Decoded dictionaries of the last batch and their copies.
    dictionaries: Vec<(ArrayData, ArrayData)>,
}

impl OwnedCopier {
    fn try_new(schema: &Schema) -> Result<Self, ArrowError> {
        Ok(Self {
            writer: StreamWriter::try_new(Vec::new(), schema)?,
            // SAFETY: the decoder reads only what `writer` just encoded from an
            // imported batch, and arrow trusts imported batches unvalidated
            // under the C Data Interface contract; validating the round trip
            // would only re-check our own encoding (UTF-8 included).
            decoder: unsafe { StreamDecoder::new().with_skip_validation(true) },
            dictionaries: Vec::new(),
        })
    }

    fn copy(&mut self, batch: &RecordBatch) -> Result<RecordBatch, ArrowError> {
        let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
        let batch = compact_views(batch, &options)?;
        self.writer.write(&batch)?;
        let mut encoded = Buffer::from_vec(std::mem::take(self.writer.get_mut()));
        let decoded = match self.decoder.decode(&mut encoded)? {
            Some(decoded) if encoded.is_empty() => decoded,
            _ => {
                return Err(ArrowError::IpcError(
                    "copying a batch through IPC did not decode exactly one batch".into(),
                ))
            }
        };
        let mut dictionaries = Vec::new();
        let columns = decoded
            .columns()
            .iter()
            .map(|column| make_array(self.own(&column.to_data(), &mut dictionaries)))
            .collect();
        self.dictionaries = dictionaries;
        RecordBatch::try_new_with_options(batch.schema(), columns, &options)
    }

    /// `data` with every buffer copied into an allocation of its own.
    /// Dictionaries already copied for this batch or the last are reused and
    /// recorded in `dictionaries`.
    fn own(&self, data: &ArrayData, dictionaries: &mut Vec<(ArrayData, ArrayData)>) -> ArrayData {
        let copy = |buffer: &Buffer| Buffer::from_slice_ref(buffer.as_slice());
        let children = if let DataType::Dictionary(..) = data.data_type() {
            let values = &data.child_data()[0];
            let known = dictionaries
                .iter()
                .chain(&self.dictionaries)
                .find(|(decoded, _)| decoded.ptr_eq(values))
                .map(|(_, copied)| copied.clone());
            let copied = known.unwrap_or_else(|| self.own(values, dictionaries));
            if !dictionaries
                .iter()
                .any(|(decoded, _)| decoded.ptr_eq(values))
            {
                dictionaries.push((values.clone(), copied.clone()));
            }
            vec![copied]
        } else {
            data.child_data()
                .iter()
                .map(|child| self.own(child, dictionaries))
                .collect()
        };
        let nulls = data.nulls().map(|nulls| {
            let bits = nulls.inner();
            NullBuffer::new(BooleanBuffer::new(
                copy(bits.inner()),
                bits.offset(),
                bits.len(),
            ))
        });
        let builder = data
            .clone()
            .into_builder()
            .buffers(data.buffers().iter().map(copy).collect())
            .child_data(children)
            .nulls(nulls);
        // SAFETY: same type, length, offset and buffer contents as `data`;
        // only the allocations differ.
        unsafe { builder.build_unchecked() }
    }
}

fn compact_views(
    batch: &RecordBatch,
    options: &RecordBatchOptions,
) -> Result<RecordBatch, ArrowError> {
    let is_view = |c: &ArrayRef| matches!(c.data_type(), DataType::Utf8View | DataType::BinaryView);
    if !batch.columns().iter().any(is_view) {
        return Ok(batch.clone());
    }
    let columns = batch
        .columns()
        .iter()
        .map(|c| match c.data_type() {
            DataType::Utf8View => Arc::new(c.as_string_view().gc()) as ArrayRef,
            DataType::BinaryView => Arc::new(c.as_binary_view().gc()) as ArrayRef,
            _ => c.clone(),
        })
        .collect();
    RecordBatch::try_new_with_options(batch.schema(), columns, options)
}

fn parse_bounding(bounding: &str) -> PyResult<Bounding> {
    match bounding.parse::<Bounding>() {
        Ok(b @ (Bounding::Sealed | Bounding::Unbounded)) => Ok(b),
        Ok(Bounding::Counted { .. }) | Err(_) => Err(PyValueError::new_err(format!(
            "bounding must be 'sealed' or 'unbounded', got {bounding:?}"
        ))),
    }
}

/// DataFusion table provider over a read-once Arrow stream.
///
/// Every scan of the table in a query replays the same upstream stream, which
/// is read at most once.
///
/// Parameters
/// ----------
/// reader
///     Any object exposing ``__arrow_c_stream__`` (a ``pa.RecordBatchReader``,
///     a ``pa.Table``, ...).
/// memory_capacity
///     Byte budget of the in-memory cache (or of the hot layer when spilling
///     to disk).  Defaults to a fraction of system RAM.
/// disk_path, disk_capacity
///     Spill batches to an Arrow IPC file under ``disk_path``, up to
///     ``disk_capacity`` bytes.  Give both or neither.
/// write_policy
///     ``"on_insertion"`` or ``"on_eviction"``: when batches reach disk.
/// bounding
///     ``"sealed"`` (default): readers are counted from the query plan and
///     batches are evicted once every scan has read them; one query per
///     provider.  ``"unbounded"``: never evict; the table can be queried
///     repeatedly.
///
/// Notes
/// -----
/// Every query counts against a sealed provider, including the one
/// ``repr(df)`` runs to show a preview, and ``show`` and ``count``.
///
/// The reader is pulled on this module's runtime threads, not on the thread
/// that created the provider, and pulls may move between threads, so a reader
/// tied to one thread (a sqlite3 cursor, ``threading.local`` state) does not
/// work with two or more scans.
///
/// Each scan reads up to three batches ahead of what the operator above it has
/// taken; operators that buffer (a filter followed by repartitioning, a sort)
/// may take the whole stream. Each scan also holds a runtime thread for as
/// long as its stream is alive. A stream that is
/// kept but not drained, or a reader that blocks forever past a ``LIMIT``,
/// keeps that thread; around 500 of them exhaust the runtime.
///
/// The provider keeps no reference to the reader's buffers once the reader
/// ends: each batch is copied as it is read. A slice of a larger array copies
/// only its slice, and a dictionary shared by consecutive batches is copied
/// once. While a batch is being copied it takes about twice its size in
/// memory, outside ``memory_capacity``. ``memory_capacity`` counts a
/// dictionary shared by N cached batches N times, so a large shared dictionary
/// can exhaust it long before memory runs out.
///
/// If the reader raises, the error is final: every later query over the
/// provider raises too. A batch that does not fit the cache (``memory_capacity``
/// or the disk tier) fails that query, but a later query over an
/// ``"unbounded"`` provider skips that batch without an error.
#[pyclass(module = "xorq_datafusion", name = "TeeTableProvider", frozen)]
pub struct PyTeeTableProvider {
    provider: Arc<TeeTableProvider>,
}

impl PyTeeTableProvider {
    pub(crate) fn table_provider(&self) -> Arc<dyn TableProvider> {
        self.provider.clone()
    }

    fn cache(&self) -> &StreamCache {
        self.provider.cache()
    }
}

#[pymethods]
impl PyTeeTableProvider {
    #[new]
    #[pyo3(signature = (reader, *, memory_capacity = None, disk_path = None, disk_capacity = None, write_policy = "on_insertion", bounding = "sealed"))]
    fn new(
        py: Python<'_>,
        reader: PyArrowType<RecordBatchStreamReader>,
        memory_capacity: Option<usize>,
        disk_path: Option<String>,
        disk_capacity: Option<u64>,
        write_policy: &str,
        bounding: &str,
    ) -> PyResult<Self> {
        let bounding = parse_bounding(bounding)?;
        let write_policy = parse_write_policy(write_policy)?;
        let disk = parse_disk_config(disk_path, disk_capacity)?;
        let runtime = runtime_handle()?;
        let reader = reader.0;
        let schema = reader.schema();
        let copier = OwnedCopier::try_new(&schema).map_err(arrow_to_boundary)?;
        let upstream: Box<dyn Upstream> = Box::new(GatedUpstream {
            source: Some(Source { reader, copier }),
            failed: None,
        });
        // No wait hook: only runtime reader tasks wait for another reader's
        // ingest, and those threads never hold the GIL.
        let config = CacheConfig {
            memory_capacity,
            disk,
            write_policy,
            bounding,
            wait_hook: None,
        };
        let cache = if config.disk.is_some() {
            // Creating the disk tier is OS I/O only.
            py.detach(|| StreamCache::try_new(upstream, schema, config))
        } else {
            StreamCache::try_new(upstream, schema, config)
        }
        .map_err(arrow_to_boundary)?;
        let provider = TeeTableProvider::new(cache).with_runtime(runtime);
        Ok(Self {
            provider: Arc::new(provider),
        })
    }

    #[getter]
    fn schema(&self) -> PyArrowType<Schema> {
        PyArrowType((*self.cache().schema()).clone())
    }

    /// Number of physical scan nodes planned over this table.
    #[getter]
    fn scans_planned(&self) -> u64 {
        self.provider.stats().scans_planned()
    }

    /// Number of scan partitions that started executing.
    #[getter]
    fn scans_executed(&self) -> u64 {
        self.provider.stats().scans_executed()
    }

    #[getter]
    fn ingested_count(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.cache().ingested_count())
            .map_err(arrow_to_boundary)
    }

    #[getter]
    fn evicted_count(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.cache().evicted_count())
            .map_err(arrow_to_boundary)
    }

    #[getter]
    fn upstream_exhausted(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.cache().upstream_exhausted())
            .map_err(arrow_to_boundary)
    }

    #[getter]
    fn is_sealed(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.cache().is_sealed())
            .map_err(arrow_to_boundary)
    }

    /// Close reader registration so eviction can start (sealed only).
    fn seal(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.cache().seal()).map_err(arrow_to_boundary)
    }

    /// Release cached data and delete the disk tier.  Idempotent.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.cache().close())
            .map_err(arrow_to_boundary)
    }
}
