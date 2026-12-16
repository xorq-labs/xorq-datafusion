import subprocess
import sys
import textwrap

import pytest

import xorq_datafusion as xdf


def _run(script, timeout=10):
    proc = subprocess.Popen(
        [sys.executable, "-c", textwrap.dedent(script)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        out, err = proc.communicate(timeout=timeout)
        return proc.returncode, out.decode(), err.decode()
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate()
        pytest.fail("process hung — possible deadlock")


def test_close_is_exported():
    assert callable(xdf.close)
    assert "close" in xdf.__all__


def test_atexit_registered():
    code, out, err = _run("""
        import atexit
        before = atexit._ncallbacks()
        import xorq_datafusion  # noqa: F401
        after = atexit._ncallbacks()
        print("registered" if after > before else "not_registered")
    """)
    assert code == 0, err
    assert "registered" in out


def test_close_idempotent():
    code, out, err = _run("""
        import xorq_datafusion as xdf
        xdf.close()
        xdf.close(0)
        xdf.close(5)
        xdf.close()
        print("ok")
    """)
    assert code == 0, err
    assert "ok" in out


def test_close_after_query():
    code, out, err = _run("""
        import xorq_datafusion as xdf
        import pyarrow as pa
        ctx = xdf.SessionContext()
        batch = pa.RecordBatch.from_arrays([pa.array([1, 2, 3])], names=["a"])
        ctx.register_record_batches("t", [[batch]])
        fn = xdf.udf(lambda x: x.is_null(), [pa.int64()], pa.bool_(), "immutable", "fn")
        ctx.register_udf(fn)
        ctx.sql("select fn(a) from t").collect()
        xdf.close(0)
        print("ok")
    """)
    assert code == 0, err
    assert "ok" in out


def test_atexit_fires_cleanly():
    """atexit-registered close() must not raise on normal process exit."""
    code, out, err = _run("""
        import xorq_datafusion as xdf
        import pyarrow as pa
        ctx = xdf.SessionContext()
        batch = pa.RecordBatch.from_arrays([pa.array([1, 2, 3])], names=["a"])
        ctx.register_record_batches("t", [[batch]])
        fn = xdf.udf(lambda x: x.is_null(), [pa.int64()], pa.bool_(), "immutable", "fn")
        ctx.register_udf(fn)
        ctx.sql("select fn(a) from t").collect()
        print("ok")
        # atexit fires close() here — must not raise
    """)
    assert code == 0, err
    assert "ok" in out


def test_operations_after_close_raise():
    """After close(), DataFusion operations must raise, not hang."""
    code, out, err = _run("""
        import xorq_datafusion as xdf
        import pyarrow as pa
        ctx = xdf.SessionContext()
        batch = pa.RecordBatch.from_arrays([pa.array([1])], names=["a"])
        ctx.register_record_batches("t", [[batch]])
        xdf.close(0)
        try:
            ctx.sql("select a from t").collect()
            print("no_error")
        except BaseException:
            print("raised")
    """)
    assert code == 0, err
    assert "raised" in out
    assert "no_error" not in out


# A LIMIT stops consuming while the read-ahead pull thread is still inside the
# reader's generator (here, in time.sleep, GIL released). Nothing joins that
# thread before Py_Finalize; when it took the GIL back on the finalizing
# interpreter, CPython 3.13 pthread_exit'ed it and pyarrow's GIL guard aborted
# the process ("PyGILState_Release: thread state ... must be current when
# releasing"). It did so on every run; the atexit close() must now wait it out.
_PARKED_PULL_AT_EXIT = """
    import threading
    import time
    import pyarrow as pa
    import xorq_datafusion as xdf

    # Set once the read-ahead pull past the LIMIT is inside the generator.
    parked = threading.Event()

    def gen():
        for i in range(100):
            if i > 1:
                parked.set()
            if i > 0:
                time.sleep({delay})
            yield pa.record_batch({{"a": [i]}})

    ctx = xdf.SessionContext()
    reader = pa.RecordBatchReader.from_batches(pa.schema({{"a": pa.int64()}}), gen())
    {register}
    print(ctx.sql("select * from s limit 2").to_arrow_table().num_rows)
"""

# The same pull, made by a TeeTableProvider's reader task instead of the
# read-ahead pool: the tee's upstream goes through the same gate.
_REGISTER = {
    "reader": 'ctx.register_record_batch_reader("s", reader)',
    "tee": 'ctx.register_table_provider("s", xdf.TeeTableProvider(reader))',
}
SOURCES = pytest.mark.parametrize("source", sorted(_REGISTER))


def _parked(delay, source):
    return _PARKED_PULL_AT_EXIT.format(delay=delay, register=_REGISTER[source])


@SOURCES
@pytest.mark.parametrize("attempt", range(3))
def test_exit_with_read_ahead_pull_inside_python(attempt, source):
    code, out, err = _run(_parked(0.005, source))
    assert code == 0, err
    assert out.strip() == "2"
    assert "Fatal Python error" not in err


# A pull parked inside the reader's generator, made by a full scan on a daemon
# thread. Unlike the LIMIT in _PARKED_PULL_AT_EXIT, nothing can end the query
# before the pull starts, so the pull is in flight once `parked` is set, on any
# number of CPUs. `{inside}` runs inside the generator, holding the pull's ticket.
_IN_FLIGHT_PULL = """
    import threading
    import time
    import pyarrow as pa
    import xorq_datafusion as xdf

    parked = threading.Event()
    {setup}

    def gen():
        yield pa.record_batch({{"a": [0]}})
        {inside}
        parked.set()
        time.sleep({delay})
        yield pa.record_batch({{"a": [1]}})

    def scan():
        try:
            ctx.sql("select * from s").collect()
        except Exception:
            pass  # refused once close() has run

    ctx = xdf.SessionContext()
    reader = pa.RecordBatchReader.from_batches(pa.schema({{"a": pa.int64()}}), gen())
    {register}
    threading.Thread(target=scan, daemon=True).start()
    assert parked.wait(10)
"""


def _in_flight(delay, source="reader", inside="pass", setup="pass"):
    return _IN_FLIGHT_PULL.format(
        delay=delay, register=_REGISTER[source], inside=inside, setup=setup
    )


@SOURCES
def test_close_reports_pull_still_inside_python(source):
    """A pull that outlives pull_timeout_secs is reported, not waited on forever."""
    code, out, err = _run(
        _in_flight(3, source)
        + """
    import os, sys
    print(xdf.close(pull_timeout_secs=0.2))
    sys.stdout.flush()
    os._exit(0)  # the stuck pull would still crash a normal finalization
"""
    )
    assert code == 0, err
    assert out.split() == ["False"]


@SOURCES
def test_close_returns_true_when_pulls_finish(source):
    code, out, err = _run(
        _parked(0.05, source)
        + """
    print(xdf.close())
"""
    )
    assert code == 0, err
    assert out.split() == ["2", "True"]


@pytest.mark.parametrize(
    ("pull_timeout_secs", "waited"),
    [('float("inf")', True), ('float("nan")', False), ("-1.0", False), ("None", False)],
)
def test_close_accepts_any_pull_timeout(pull_timeout_secs, waited):
    """inf waits without limit; NaN, negatives and None do not wait; none panic."""
    # The pull sleeps 0.5s: only a close() that waits sees it finish.
    code, out, err = _run(
        _in_flight(0.5)
        + f"""
    print(xdf.close(pull_timeout_secs={pull_timeout_secs}))
"""
    )
    assert code == 0, err
    assert out.split() == [str(waited)]


# A Python UDF still running on a tokio worker when the interpreter exits. The
# worker is not a Python thread, so nothing joins it before Py_Finalize; its
# next GIL acquisition on the finalizing interpreter crashes (3.13) or hangs
# (3.14) the process. UDF calls now go through the same gate as the pulls.
_UDF_RUNNING_AT_EXIT = """
    import threading, time
    import pyarrow as pa
    import pyarrow.compute as pc
    import xorq_datafusion as xdf

    entered = threading.Event()

    def slow_plus_one(a):
        entered.set()
        time.sleep({delay})
        return pc.add(a, 1)

    ctx = xdf.SessionContext(
        config=xdf.SessionConfig().with_target_partitions(2).with_batch_size(8)
    )
    ctx.register_record_batches(
        "t", [[pa.record_batch({{"a": list(range(i, i + 8))}}) for i in range(0, 400, 8)]]
    )
    ctx.register_udf(
        xdf.udf(slow_plus_one, [pa.int64()], pa.int64(), "immutable", "slow_plus_one")
    )
    outcome = []

    def query():
        try:
            ctx.sql("select slow_plus_one(a) from t").collect()
            outcome.append("finished")
        except Exception as e:
            outcome.append(str(e))

    threading.Thread(target=query, daemon=True).start()
    entered.wait()
"""


@pytest.mark.parametrize("attempt", range(3))
def test_exit_with_python_udf_running(attempt):
    code, out, err = _run(_UDF_RUNNING_AT_EXIT.format(delay=0.01))
    assert code == 0, err
    assert "Fatal Python error" not in err


def test_close_waits_for_a_running_udf():
    """close() counts a UDF call already inside Python like a pull: it waits for
    it to return (here ~0.3s) before shutting the runtime down. Afterwards the
    query fails, either because its next UDF call is refused or because the
    runtime cancelled it first; it never finishes."""
    code, out, err = _run(
        _UDF_RUNNING_AT_EXIT.format(delay=0.3)
        + """
    start = time.monotonic()
    closed = xdf.close(pull_timeout_secs=5)
    print(closed, round(time.monotonic() - start, 2))
    deadline = time.monotonic() + 5
    while not outcome and time.monotonic() < deadline:
        time.sleep(0.01)
    print(outcome)
"""
    )
    assert code == 0, err
    first, outcome = out.strip().splitlines()
    closed, waited = first.split()
    assert closed == "True"
    assert float(waited) >= 0.1
    assert outcome != "[]"
    assert "finished" not in outcome
    assert "no longer calls into Python" in outcome or "cancelled" in outcome, outcome


# Batches whose buffers belong to numpy take the GIL when they are freed, so
# freeing one on a runtime thread while the interpreter finalizes aborts the
# process ("terminate called without an active exception"). The generator lives
# in its own module: one defined in __main__ keeps the stream reachable through
# module globals, which hides the crash.
_NUMPY_SOURCE = """
import threading
import time
import numpy as np
import pyarrow as pa

# LIMIT 2 needs only batch 0; pulling batch 1 is read-ahead. `started` is set
# when pull 1 enters the generator, `returned` when pull 2 does.
started = threading.Event()
returned = threading.Event()


def gen(columns, delay):
    names = [f"c{j}" for j in range(columns)]
    for i in range(100):
        if i == 1:
            started.set()
        if i == 2:
            returned.set()
        if i > 0 and delay:
            time.sleep(delay)
        # No local keeps the arrays: the suspended frame must not hold them.
        yield pa.RecordBatch.from_arrays(
            [pa.array(np.arange(i, i + 10)) for _ in range(columns)], names=names
        )


def reader(columns, delay):
    schema = pa.schema([(f"c{j}", pa.int64()) for j in range(columns)])
    return pa.RecordBatchReader.from_batches(schema, gen(columns, delay))
"""

_NUMPY_STREAM_ALIVE_AT_EXIT = """
    import sys
    sys.path.insert(0, {path!r})
    import pyarrow as pa
    import xorq_datafusion as xdf
    import numpy_source

    ctx = xdf.SessionContext()
    reader = numpy_source.reader(1, 0)
    {register}
    stream = ctx.sql("select * from s").execute_stream()
    next(iter(stream))
    print("ok")
"""

_NUMPY_PULL_AT_EXIT = """
    import sys
    sys.path.insert(0, {path!r})
    import pyarrow as pa
    import xorq_datafusion as xdf
    import numpy_source

    ctx = xdf.SessionContext()
    reader = numpy_source.reader(2000, 0.02)
    {register}
    print(ctx.sql("select * from s limit 2").to_arrow_table().num_rows)
    # Exit right after. True: pull 1 started and pull 2 had not, so pull 1 is
    # still inside Python unless it returned in the gap before pull 2.
    print(numpy_source.started.wait({wait}) and not numpy_source.returned.is_set())
"""


@pytest.fixture
def numpy_source(tmp_path):
    (tmp_path / "numpy_source.py").write_text(_NUMPY_SOURCE)
    return str(tmp_path)


# Timing-dependent: about 70% of tee runs aborted before the fix, so run it 5
# times. The reader source is a control: the main thread frees its buffered
# batches with the GIL, so it passed before the fix too.
@SOURCES
@pytest.mark.parametrize("attempt", range(5))
def test_exit_with_numpy_backed_stream_alive(numpy_source, source, attempt):
    code, out, err = _run(
        _NUMPY_STREAM_ALIVE_AT_EXIT.format(
            path=numpy_source, register=_REGISTER[source]
        )
    )
    assert code == 0, err
    assert out.strip() == "ok"


@SOURCES
@pytest.mark.parametrize("attempt", range(3))
def test_exit_with_numpy_backed_pull_inside_python(numpy_source, source, attempt):
    code, out, err = _run(
        _NUMPY_PULL_AT_EXIT.format(
            path=numpy_source,
            register=_REGISTER[source],
            wait=10 if source == "tee" else 0,
        ),
        timeout=60,
    )
    assert code == 0, err
    rows, in_flight = out.split()
    assert rows == "2"
    # The tee always reads batch 1 ahead; the reader path's read-ahead may end
    # at LIMIT 2 before pulling it (always, on one CPU), so only the tee run
    # can prove a pull was inside Python when the script exited.
    if source == "tee":
        assert in_flight == "True"


def test_close_inside_a_pull_does_not_wait_on_itself():
    """close() from the thread holding a ticket waits only for the others."""
    code, out, err = _run(
        _in_flight(0, inside="print(xdf.close(pull_timeout_secs=float('inf')))")
    )
    assert code == 0, err
    assert out.split() == ["True"]


def test_forked_child_does_not_inherit_pulls_in_flight():
    code, out, err = _run(
        _in_flight(3)
        + """
    import os, sys
    pid = os.fork()
    if pid == 0:
        t0 = time.monotonic()
        ok = xdf.close(pull_timeout_secs=1.0)
        print(ok, time.monotonic() - t0 < 0.5)
        sys.stdout.flush()
        os._exit(0)
    os.waitpid(pid, 0)
    os._exit(0)
"""
    )
    assert code == 0, err
    assert out.split() == ["True", "True"]


def test_exit_warns_when_a_pull_outlives_the_timeout():
    """The atexit close() names the timeout instead of stalling silently."""
    code, out, err = _run(_in_flight(30) + "\n    print('ok')\n")
    assert out.split() == ["ok"]
    assert "pull_timeout_secs" in err


def test_ctrl_c_interrupts_an_unbounded_close():
    code, out, err = _run(
        _in_flight(6)
        + """
    import os, signal, sys
    t0 = time.monotonic()
    threading.Timer(0.5, os.kill, (os.getpid(), signal.SIGINT)).start()
    try:
        xdf.close(pull_timeout_secs=float("inf"))
        print("returned")
    except KeyboardInterrupt:
        print("interrupted", time.monotonic() - t0 < 2)
    try:
        ctx.sql("select 1").collect()
        print("runtime_up")
    except BaseException:  # PanicException, as in test_operations_after_close_raise
        print("runtime_down")  # shut down before the interrupt propagated
    sys.stdout.flush()
    os._exit(0)
"""
    )
    assert code == 0, err
    assert out.split() == ["interrupted", "True", "runtime_down"]


def test_concurrent_closes_inside_pulls_do_not_wait_on_each_other():
    """Two ticket holders closing at once wait for neither ticket."""
    code, out, err = _run("""
        import threading
        import pyarrow as pa
        import xorq_datafusion as xdf

        both = threading.Barrier(2)

        def gen():
            yield pa.record_batch({"a": [0]})
            both.wait()
            print(xdf.close(pull_timeout_secs=float("inf")), flush=True)
            yield pa.record_batch({"a": [1]})

        def scan(name):
            try:
                ctx.sql(f"select * from {name}").collect()
            except Exception:
                pass  # refused once close() has run

        ctx = xdf.SessionContext()
        schema = pa.schema({"a": pa.int64()})
        for name in ("s", "t"):
            reader = pa.RecordBatchReader.from_batches(schema, gen())
            ctx.register_record_batch_reader(name, reader)
        scans = [threading.Thread(target=scan, args=(n,)) for n in ("s", "t")]
        for t in scans:
            t.start()
        for t in scans:
            t.join()
    """)
    assert code == 0, err
    assert out.split() == ["True", "True"]


def test_fork_hook_registered_earlier_can_use_the_gate():
    """Other at-fork hooks run around ours; none may find the gate locked."""
    code, out, err = _run("""
        import os
        os.register_at_fork(
            after_in_child=lambda: print(xdf.close(pull_timeout_secs=0), flush=True)
        )
        import xorq_datafusion as xdf
        import signal, time
        pid = os.fork()
        if pid == 0:
            os._exit(0)
        for _ in range(50):
            if os.waitpid(pid, os.WNOHANG)[0]:
                print("ok")
                break
            time.sleep(0.1)
        else:
            os.kill(pid, signal.SIGKILL)  # deadlocked in the at-fork hook
            print("child_hung")
    """)
    assert code == 0, err
    assert out.split() == ["True", "ok"]
