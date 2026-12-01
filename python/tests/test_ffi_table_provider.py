"""Table providers loaded over the datafusion-python FFI protocol."""

import gc
import subprocess
import sys

import pytest

from xorq_datafusion import SessionContext


def test_session_exposes_logical_extension_codec():
    capsule = SessionContext().__datafusion_logical_extension_codec__()
    assert type(capsule).__name__ == "PyCapsule"
    assert "datafusion_logical_extension_codec" in repr(capsule)


class _NotACapsule:
    def __datafusion_table_provider__(self, session):
        return object()


class _WrongCapsule:
    def __datafusion_table_provider__(self, session):
        # Any capsule with a different name must be rejected.
        return session.__datafusion_logical_extension_codec__()


class _RecordsSession:
    def __init__(self):
        self.session = None

    def __datafusion_table_provider__(self, session):
        self.session = session
        return object()


class _NoArgProvider:
    def __datafusion_table_provider__(self):
        return object()


class _NoArgNativeProvider:
    # A C method taking no arguments (METH_NOARGS), like an old native provider.
    __datafusion_table_provider__ = {}.copy


def test_ffi_native_provider_without_session_argument_is_reported():
    with pytest.raises(ImportError, match="must accept the SessionContext"):
        SessionContext().register_table_provider("t", _NoArgNativeProvider())


class _RaisesTypeError:
    def __datafusion_table_provider__(self, session):
        raise TypeError("raised by the provider")


def test_ffi_provider_must_return_capsule():
    with pytest.raises(TypeError, match="must return a PyCapsule"):
        SessionContext().register_table_provider("t", _NotACapsule())


def test_ffi_provider_capsule_name_is_checked():
    with pytest.raises(ValueError, match="datafusion_table_provider"):
        SessionContext().register_table_provider("t", _WrongCapsule())


def test_ffi_provider_receives_the_session():
    ctx = SessionContext()
    provider = _RecordsSession()
    with pytest.raises(TypeError, match="must return a PyCapsule"):
        ctx.register_table_provider("t", provider)
    assert provider.session is ctx


def test_ffi_provider_without_session_argument_is_reported():
    with pytest.raises(ImportError, match="must accept the SessionContext") as exc:
        SessionContext().register_table_provider("t", _NoArgProvider())
    assert "positional argument" in str(exc.value)
    assert isinstance(exc.value.__cause__, TypeError)


class _NativeTypeError:
    # A builtin raises from native code, so its TypeError carries no Python
    # traceback, like one raised inside a pyo3 provider.
    __datafusion_table_provider__ = staticmethod(len)


def test_ffi_provider_native_type_error_is_not_rewritten():
    with pytest.raises(TypeError, match="has no len"):
        SessionContext().register_table_provider("t", _NativeTypeError())


class _ArityErrorInBody:
    def __datafusion_table_provider__(self, session):
        def helper(x):
            return x

        return helper(session, session)


def test_ffi_provider_arity_error_in_body_is_not_rewritten():
    with pytest.raises(TypeError, match="helper"):
        SessionContext().register_table_provider("t", _ArityErrorInBody())


def test_ffi_provider_type_error_is_not_rewritten():
    with pytest.raises(TypeError, match="raised by the provider"):
        SessionContext().register_table_provider("t", _RaisesTypeError())


_SHUTDOWN_SCRIPT = """
from xorq_datafusion import SessionContext
from xorq_datafusion._internal import runtime

ctx = SessionContext()
runtime.shutdown(None)
try:
    ctx.__datafusion_logical_extension_codec__()
except RuntimeError as e:
    assert "shut down" in str(e), e
    print("ok")
"""


def test_codec_after_runtime_shutdown_raises_runtime_error():
    proc = subprocess.run(
        [sys.executable, "-c", _SHUTDOWN_SCRIPT],
        timeout=60,
        check=False,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "ok"


# datafusion-python's FFI example binds the host's codec as-is, so it exercises
# the host keeping that codec's task context alive.
# Build it from datafusion-python's examples/datafusion-ffi-example.
@pytest.mark.parametrize("drop_ctx", [False, True])
def test_ffi_example_provider_survives_dropped_context(drop_ctx):
    ffi_example = pytest.importorskip("datafusion_ffi_example")
    ctx = SessionContext()
    ctx.register_table_provider("t", ffi_example.MyTableProvider(3, 2, 4))
    df = ctx.sql('select count(*) as c from t where "A" > 0')
    if drop_ctx:
        del ctx
        gc.collect()
    assert df.to_pydict() == {"c": [13]}
