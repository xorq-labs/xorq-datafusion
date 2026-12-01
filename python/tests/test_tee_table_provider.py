"""xorq_datafusion.TeeTableProvider: batchcorder's tee provider, linked natively.

The provider is registered as a native ``TableProvider``, not over
datafusion-ffi, so these tests need no ``batchcorder-datafusion`` wheel.
"""

import gc
import os
import subprocess
import sys
import weakref
from decimal import Decimal

import numpy as np
import pyarrow as pa
import pytest

from xorq_datafusion import SessionContext, TeeTableProvider

N_ROWS = 1000
CHUNK = 50
SELF_JOIN = (
    "select a.k, count(*) as c from t a join t b on a.k = b.k group by a.k order by a.k"
)


def _batches() -> list[pa.RecordBatch]:
    out = []
    for start in range(0, N_ROWS, CHUNK):
        x = list(range(start, start + CHUNK))
        out.append(pa.record_batch({"k": [v % 7 for v in x], "x": x}))
    return out


def _schema() -> pa.Schema:
    return _batches()[0].schema


def _provider(**kwargs):
    reader = pa.RecordBatchReader.from_batches(_schema(), _batches())
    return TeeTableProvider(reader, **kwargs)


def _tee_ctx(provider) -> SessionContext:
    ctx = SessionContext()
    ctx.register_table_provider("t", provider)
    return ctx


def _reference_result(sql: str) -> pa.Table:
    ctx = SessionContext()
    ctx.register_record_batches("t", [_batches()])
    return ctx.sql(sql).to_arrow_table()


def test_tee_provider_is_native():
    provider = _provider()
    assert not hasattr(provider, "__datafusion_table_provider__")
    assert provider.schema == _schema()
    assert TeeTableProvider.__module__ == "xorq_datafusion"


QUERIES = [
    pytest.param("select count(*) as c, sum(x) as s from t", 1, id="single-scan"),
    pytest.param(SELF_JOIN, 2, id="self-join"),
    pytest.param(
        "with c as (select k, x from t where x % 2 = 0) "
        "select (select count(*) from c) as n, (select sum(x) from c) as s, "
        "(select max(k) from c) as m",
        3,
        id="cte-x3",
    ),
    pytest.param(
        "select count(*) as c from (select x from t union all select x from t where false)",
        1,
        id="pruned-branch",
    ),
]


@pytest.mark.parametrize(("sql", "scans"), QUERIES)
def test_tee_provider_matches_reference_with_exact_fanout(sql, scans):
    provider = _provider()
    ctx = _tee_ctx(provider)
    assert ctx.table_exist("t")
    result = ctx.sql(sql).to_arrow_table()
    assert result.equals(_reference_result(sql))
    assert provider.scans_planned == scans
    assert provider.scans_executed == scans
    assert provider.evicted_count == provider.ingested_count == N_ROWS // CHUNK
    assert provider.upstream_exhausted
    assert provider.is_sealed


def test_tee_provider_execute_stream():
    provider = _provider()
    ctx = _tee_ctx(provider)
    batches = [batch.to_pyarrow() for batch in ctx.sql(SELF_JOIN).execute_stream()]
    result = pa.Table.from_batches(batches)
    assert result.equals(_reference_result(SELF_JOIN))
    assert provider.scans_executed == 2


def test_tee_provider_survives_dropped_context():
    provider = _provider()
    ctx = _tee_ctx(provider)
    df = ctx.sql(SELF_JOIN)
    del ctx
    gc.collect()
    assert df.to_arrow_table().equals(_reference_result(SELF_JOIN))
    assert provider.scans_executed == 2


def test_tee_provider_with_temporary_context():
    df = _tee_ctx(_provider()).sql(SELF_JOIN)
    gc.collect()
    assert df.to_arrow_table().equals(_reference_result(SELF_JOIN))


def test_tee_provider_stream_survives_dropped_context():
    ctx = _tee_ctx(_provider())
    stream = ctx.sql(SELF_JOIN).execute_stream()
    del ctx
    gc.collect()
    result = pa.Table.from_batches([batch.to_pyarrow() for batch in stream])
    assert result.equals(_reference_result(SELF_JOIN))


def test_sealed_tee_provider_rejects_second_query():
    ctx = _tee_ctx(_provider())
    ctx.sql("select sum(x) from t").collect()
    with pytest.raises(ValueError, match="register a new provider"):
        ctx.sql("select sum(x) from t").collect()


def test_unbounded_tee_provider_can_be_queried_repeatedly():
    provider = _provider(bounding="unbounded")
    ctx = _tee_ctx(provider)
    sql = "select k, sum(x) as s from t group by k order by k"
    expected = _reference_result(sql)
    for _ in range(3):
        assert ctx.sql(sql).to_arrow_table().equals(expected)
    assert provider.evicted_count == 0
    assert provider.ingested_count == N_ROWS // CHUNK


def _failing_reader(fail_at):
    def gen():
        for i, batch in enumerate(_batches()):
            if i == fail_at:
                raise OSError("upstream broke")
            yield batch

    return pa.RecordBatchReader.from_batches(_schema(), gen())


# A Python generator that raised reports a clean end on its next pull, so an
# upstream error must stay terminal: otherwise the next query would read the
# rows cached before the error as the whole table.
def test_upstream_error_is_terminal_for_later_queries():
    provider = TeeTableProvider(_failing_reader(5), bounding="unbounded")
    ctx = _tee_ctx(provider)
    for _ in range(2):
        with pytest.raises(ValueError, match="upstream broke"):
            ctx.sql("select count(*) as c from t").collect()
    assert not provider.upstream_exhausted


def test_seal_and_close():
    provider = _provider()
    assert not provider.is_sealed
    provider.seal()
    assert provider.is_sealed
    ctx = _tee_ctx(provider)
    provider.close()
    provider.close()
    with pytest.raises(ValueError, match="Dataset has been closed"):
        ctx.sql("select count(*) from t").collect()


# TeeFanoutRule is in the session's physical optimizer: it pins a tee scan
# inside a recursive term, so the sealed cache keeps the batches each
# iteration re-reads. Without the rule this query fails.
RECURSIVE = (
    "with recursive r(n) as (select 0 as n union all "
    "select r.n + 1 from r join (select max(k) as m from t) s on r.n < s.m) "
    "select n from r order by n"
)


def test_sealed_tee_provider_in_recursive_cte():
    provider = _provider()
    result = _tee_ctx(provider).sql(RECURSIVE).to_pydict()
    assert result == _reference_result(RECURSIVE).to_pydict() == {"n": list(range(7))}
    assert provider.evicted_count == provider.ingested_count == N_ROWS // CHUNK


@pytest.mark.parametrize("bounding", ["counted:2", "bogus"])
def test_invalid_bounding_is_rejected(bounding):
    reader = pa.RecordBatchReader.from_batches(_schema(), _batches())
    with pytest.raises(ValueError, match="bounding must be 'sealed' or 'unbounded'"):
        TeeTableProvider(reader, bounding=bounding)


def test_disk_args_must_be_given_together(tmp_path):
    reader = pa.RecordBatchReader.from_batches(_schema(), _batches())
    with pytest.raises(ValueError, match="disk_path and disk_capacity"):
        TeeTableProvider(reader, disk_path=str(tmp_path))


def _disk_bytes(path):
    return sum(f.stat().st_size for f in path.rglob("*") if f.is_file())


def test_tee_provider_spills_to_disk(tmp_path):
    provider = _provider(
        memory_capacity=1, disk_path=str(tmp_path), disk_capacity=1 << 30
    )
    assert any(tmp_path.iterdir())
    ctx = _tee_ctx(provider)
    assert ctx.sql(SELF_JOIN).to_arrow_table().equals(_reference_result(SELF_JOIN))
    assert _disk_bytes(tmp_path) > 0
    provider.close()
    assert not any(tmp_path.iterdir())


# With room in memory, on_insertion still writes every batch to disk as it
# arrives, and on_eviction writes nothing until a batch leaves memory.
@pytest.mark.parametrize(
    ("write_policy", "written"), [("on_insertion", True), ("on_eviction", False)]
)
def test_write_policy_decides_when_batches_reach_disk(tmp_path, write_policy, written):
    provider = _provider(
        memory_capacity=1 << 30,
        disk_path=str(tmp_path),
        disk_capacity=1 << 30,
        write_policy=write_policy,
        bounding="unbounded",
    )
    _tee_ctx(provider).sql("select count(*) from t").collect()
    assert (_disk_bytes(tmp_path) > 0) is written


def test_invalid_write_policy_is_rejected():
    reader = pa.RecordBatchReader.from_batches(_schema(), _batches())
    with pytest.raises(ValueError, match="write_policy must be"):
        TeeTableProvider(reader, write_policy="bogus")


# A Python-generator upstream read concurrently by several DataFusion scans.
# Every pull needs the GIL, and the reader tasks run on this crate's runtime,
# so this fails (by timeout, in a subprocess) if a worker holds the GIL while
# waiting on another scan's pull.
_PYTHON_UPSTREAM_SCRIPT = """
import pyarrow as pa
from xorq_datafusion import SessionContext, TeeTableProvider

schema = pa.schema([("k", pa.int64()), ("x", pa.int64())])

def gen():
    for b in range(200):
        x = list(range(b * 10, (b + 1) * 10))
        yield pa.record_batch({"k": [v % 5 for v in x], "x": x}, schema=schema)

provider = TeeTableProvider(pa.RecordBatchReader.from_batches(schema, gen()))
ctx = SessionContext()
ctx.register_table_provider("t", provider)
out = ctx.sql(
    "select (select count(*) from t) as n, (select sum(x) from t) as s, "
    "(select count(*) from t a join t b on a.x = b.x) as j"
).to_pydict()
assert out == {"n": [2000], "s": [sum(range(2000))], "j": [2000]}, out
assert provider.scans_planned == 4, provider.scans_planned
print("ok")
"""


def test_tee_provider_python_upstream_concurrent_scans_do_not_deadlock():
    try:
        proc = subprocess.run(
            [sys.executable, "-c", _PYTHON_UPSTREAM_SCRIPT],
            timeout=60,
            check=False,
            capture_output=True,
            text=True,
        )
    except subprocess.TimeoutExpired:
        pytest.fail("deadlock: concurrent scans over a Python upstream hung")
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "ok"


_SHUTDOWN_SCRIPT = """
import pyarrow as pa
from xorq_datafusion import TeeTableProvider
from xorq_datafusion._internal import runtime

runtime.shutdown(None)
reader = pa.RecordBatchReader.from_batches(pa.schema([("x", pa.int64())]), [])
try:
    TeeTableProvider(reader)
except RuntimeError as e:
    assert "shut down" in str(e), e
    print("ok")
"""


def test_tee_provider_after_runtime_shutdown_raises_runtime_error():
    proc = subprocess.run(
        [sys.executable, "-c", _SHUTDOWN_SCRIPT],
        timeout=60,
        check=False,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "ok"


# A reader produced by native code that pulls a Python source on its own
# thread: pyarrow's scanner reads the generator on an Arrow IO thread, which
# needs the GIL. A tee pull that held the GIL across the scanner's get_next
# would wait on that thread forever.
_NATIVE_READER_SCRIPT = """
import time
import pyarrow as pa
import pyarrow.dataset as ds
from xorq_datafusion import SessionContext, TeeTableProvider

schema = pa.schema([("a", pa.int64())])

def gen():
    for i in range(200):
        time.sleep(0.005)
        yield pa.record_batch({"a": [i]}, schema=schema)

reader = ds.Scanner.from_batches(pa.RecordBatchReader.from_batches(schema, gen())).to_reader()
ctx = SessionContext()
ctx.register_table_provider("t", TeeTableProvider(reader))
print(ctx.sql("select count(*) as c from t").to_pydict()["c"][0])
"""


def test_native_reader_over_python_source_does_not_deadlock():
    try:
        proc = subprocess.run(
            [sys.executable, "-c", _NATIVE_READER_SCRIPT],
            timeout=30,
            check=False,
            capture_output=True,
            text=True,
        )
    except subprocess.TimeoutExpired:
        pytest.fail("deadlock: the tee pull held the GIL across a native reader")
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "200"


def _awkward_table() -> pa.Table:
    n = 40
    ints = [None if v % 5 == 0 else v for v in range(n)]
    table = pa.table(
        {
            "i": pa.array(ints, pa.int64()),
            "b": pa.array([None if v % 7 == 0 else v % 2 == 0 for v in range(n)]),
            "s": pa.array(
                [None if v % 3 == 0 else f"s{v}" * (v % 4) for v in range(n)]
            ),
            "ls": pa.array(
                [f"large{v}" * (v % 3) for v in range(n)], pa.large_string()
            ),
            "bin": pa.array([bytes([v]) * (v % 5) for v in range(n)], pa.binary()),
            "fsb": pa.array([bytes([v, v]) for v in range(n)], pa.binary(2)),
            "sv": pa.array([f"view-{v}-" * 3 for v in range(n)], pa.string_view()),
            "d": pa.array([f"k{v % 3}" for v in range(n)]).dictionary_encode(),
            "l": pa.array([[v, None, v + 1] if v % 4 else None for v in range(n)]),
            "lsv": pa.array(
                [[f"nested-view-{v}-" * 2] for v in range(n)],
                pa.list_(pa.string_view()),
            ),
            "fsl": pa.array([[v, v + 1] for v in range(n)], pa.list_(pa.int32(), 2)),
            "st": pa.array(
                [{"x": v, "y": None if v % 2 else str(v)} for v in range(n)]
            ),
            "m": pa.array(
                [[(f"k{v}", v)] if v % 3 else None for v in range(n)],
                pa.map_(pa.string(), pa.int64()),
            ),
            "su": pa.UnionArray.from_sparse(
                pa.array([v % 2 for v in range(n)], pa.int8()),
                [pa.array(range(n), pa.int64()), pa.array([str(v) for v in range(n)])],
            ),
            "du": pa.UnionArray.from_dense(
                pa.array([v % 2 for v in range(n)], pa.int8()),
                pa.array([v // 2 for v in range(n)], pa.int32()),
                [pa.array(range(n), pa.int64()), pa.array([str(v) for v in range(n)])],
            ),
            "ree": pa.RunEndEncodedArray.from_arrays(
                pa.array(range(4, n + 1, 4), pa.int32()),
                pa.array([f"run{v}" for v in range(n // 4)]),
            ),
            "nul": pa.nulls(n),
            "dec": pa.array(
                [None if v is None else Decimal(v) / 4 for v in ints],
                pa.decimal128(12, 2),
            ),
        }
    )
    # Sliced, so arrays carry non-zero offsets into their buffers.
    return table.slice(3, 31)


# Every batch is copied into memory the engine owns; the copy must keep every
# layout detail: offsets, null bitmaps, children, dictionaries, view buffers,
# and the row count of an empty batch.
def test_tee_copy_preserves_awkward_layouts():
    table = _awkward_table()
    batches = table.to_batches(max_chunksize=7)
    batches.insert(2, batches[1].slice(0, 0))
    reader = pa.RecordBatchReader.from_batches(table.schema, batches)
    provider = TeeTableProvider(reader)
    result = _tee_ctx(provider).sql("select * from t").to_arrow_table()
    assert result.combine_chunks().equals(table.combine_chunks())


def _dictionary_stream() -> tuple[pa.Schema, list[pa.RecordBatch]]:
    n = 12
    d = pa.array([f"k{v % 3}" for v in range(n)]).dictionary_encode()
    d2 = pa.array([f"z{v % 4}" for v in range(n)]).dictionary_encode()
    grown = pa.array([f"k{v % 5}" for v in range(n)]).dictionary_encode()

    def batch(dictionary):
        return pa.record_batch(
            {
                "a": dictionary,
                # A second column sharing the same dictionary.
                "b": dictionary,
                "l": pa.ListArray.from_arrays(
                    pa.array(range(len(dictionary) + 1), pa.int32()),
                    dictionary,
                ),
                "st": pa.StructArray.from_arrays([dictionary], names=["x"]),
            }
        )

    # Same, replaced, back, grown, a slice of the grown one, back, empty,
    # replaced again: each batch must keep its own dictionary.
    sequence = [d, d2, d, grown, grown.slice(2, 6), d, d.slice(0, 0), d2]
    batches = [batch(x) for x in sequence]
    return batches[0].schema, batches


# The copy reuses the copy of a dictionary the IPC decoder shares across
# batches; a dictionary that changes, or is shared between columns or nested,
# must still come back as the one each batch carried.
def test_tee_copy_keeps_each_batch_dictionary():
    schema, batches = _dictionary_stream()
    reader = pa.RecordBatchReader.from_batches(schema, batches)
    provider = TeeTableProvider(reader, bounding="unbounded")
    ctx = _tee_ctx(provider)
    for _ in range(2):
        result = ctx.sql("select * from t").to_arrow_table()
        expected = pa.Table.from_batches(batches)
        assert result.num_rows == expected.num_rows
        assert result.to_pylist() == expected.to_pylist()


# Run in a subprocess so its resident memory reflects this provider alone. It
# reads current RSS (not the ru_maxrss peak, which the freed source list and
# the first query's fixed cost would dominate) after a warm-up query.
_SLICED_COPY_SCRIPT = """
import gc
import os
import pyarrow as pa
from xorq_datafusion import SessionContext, TeeTableProvider


def rss():
    with open("/proc/self/statm") as f:
        return int(f.read().split()[1]) * os.sysconf("SC_PAGE_SIZE")


rows, slices = 400_000, 100
values = pa.array([f"{{v:020d}}-padding-padding" for v in range(rows)])
column = {column}
table = pa.table({{"c": column}})
warm = SessionContext()
warm.register_table_provider("w", TeeTableProvider(table.slice(0, 10).to_reader()))
warm.sql("select count(*) from w").collect()
gc.collect()
reader = table.to_reader(max_chunksize=rows // slices)
ctx = SessionContext()
# batchcorder charges a shared dictionary to every batch against the
# capacity; lift the cap so the test measures memory actually used.
provider = TeeTableProvider(reader, bounding="unbounded", memory_capacity=1 << 40)
ctx.register_table_provider("t", provider)
before = rss()
ctx.sql("select count(*) from t").collect()
print(table.nbytes, rss() - before)
"""


# A slice of a larger array, as Table.to_reader(max_chunksize=...) and
# pyarrow's dataset scanner yield, must cost its own size in the cache, not
# its parent's; a dictionary shared by every batch is cached once.
@pytest.mark.skipif(
    not os.path.exists("/proc/self/statm"), reason="reads RSS from /proc"
)
@pytest.mark.parametrize(
    "column", ["values", "values.dictionary_encode()"], ids=["string", "dictionary"]
)
def test_tee_copy_of_sliced_batches_costs_the_slice(column):
    proc = subprocess.run(
        [sys.executable, "-c", _SLICED_COPY_SCRIPT.format(column=column)],
        timeout=120,
        check=False,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stderr
    nbytes, grown = map(int, proc.stdout.split())
    # A copy per slice of the whole parent would grow by about `slices` (100)
    # times nbytes; a copy of each slice, by about nbytes.
    assert grown < 20 * nbytes, (nbytes, grown)


# batchcorder charges every buffer the capacity of its allocation, so each
# copied buffer must own an allocation of its own size.
def test_tee_copy_is_charged_its_own_size():
    table = pa.table({f"c{i}": pa.array(range(100_000)) for i in range(10)})
    provider = TeeTableProvider(
        table.to_reader(max_chunksize=10_000),
        bounding="unbounded",
        memory_capacity=2 * table.nbytes,
    )
    ctx = _tee_ctx(provider)
    assert ctx.sql("select count(*) as c from t").to_pydict() == {"c": [100_000]}


def _numpy_batches(refs: list):
    for i in range(5):
        values = np.arange(i * 1000, (i + 1) * 1000, dtype=np.int64)
        refs.append(weakref.ref(values))
        yield pa.record_batch([pa.array(values)], names=["a"])


def _numpy_dictionary_batches(refs: list):
    values = np.arange(100, 110, dtype=np.int64)
    refs.append(weakref.ref(values))
    dictionary = pa.array(values)
    del values
    for i in range(3):
        keys = np.full(1000, i, dtype=np.int32)
        refs.append(weakref.ref(keys))
        yield pa.record_batch(
            [pa.DictionaryArray.from_arrays(pa.array(keys), dictionary)], names=["d"]
        )


# Once the reader is exhausted nothing keeps a dictionary column's numpy
# buffers either: the copy compares each dictionary with the last one, so it
# must let go of the last one when the stream ends.
def test_tee_releases_python_dictionary_after_exhaustion():
    refs: list = []
    schema = pa.schema([("d", pa.dictionary(pa.int32(), pa.int64()))])
    reader = pa.RecordBatchReader.from_batches(schema, _numpy_dictionary_batches(refs))
    provider = TeeTableProvider(reader, bounding="unbounded")
    ctx = _tee_ctx(provider)
    assert ctx.sql("select count(*) as c from t").to_pydict() == {"c": [3000]}
    assert provider.upstream_exhausted
    del reader
    gc.collect()
    assert len(refs) == 4
    assert [r() is None for r in refs] == [True] * 4
    assert ctx.sql("select sum(d) as s from t").to_pydict() == {"s": [3 * 1000 * 101]}


# The tee caches its own copy of every batch, so no Python-owned buffer
# outlives the pull that read it: freeing one takes the GIL, which a runtime
# thread cannot do at interpreter exit.
def test_tee_cache_keeps_no_python_buffers():
    refs: list = []
    schema = pa.schema([("a", pa.int64())])
    reader = pa.RecordBatchReader.from_batches(schema, _numpy_batches(refs))
    provider = TeeTableProvider(reader, bounding="unbounded")
    ctx = _tee_ctx(provider)
    assert ctx.sql("select sum(a) as s from t").to_pydict() == {"s": [sum(range(5000))]}
    assert provider.upstream_exhausted
    del reader
    gc.collect()
    assert len(refs) == 5
    assert [r() is None for r in refs] == [True] * 5
    # Still served from the cache.
    assert ctx.sql("select count(*) as c from t").to_pydict() == {"c": [5000]}


def test_tee_copy_of_column_free_batches():
    batch = pa.RecordBatch.from_pydict({"a": [1, 2, 3]}).select([])
    reader = pa.RecordBatchReader.from_batches(batch.schema, [batch, batch])
    ctx = _tee_ctx(TeeTableProvider(reader))
    assert ctx.sql("select count(*) as c from t").to_pydict() == {"c": [6]}
