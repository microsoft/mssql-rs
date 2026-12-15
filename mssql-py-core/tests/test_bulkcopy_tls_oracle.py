# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Test that bulk-copy TLS cases distinguish the server's actual session mode."""

import importlib.util
import os
from pathlib import Path
from types import SimpleNamespace

import pytest

from . import test_bulkcopy_tls as tls


@pytest.fixture
def simulated_session(monkeypatch):
    class FakeCursor:
        def __init__(self, mode):
            self.mode = mode
            self.queries = []
            self.bulkcopy_called = False

        def execute(self, query):
            self.queries.append(query)

        def fetchone(self):
            return (self.mode,)

        def bulkcopy(self, *args, **kwargs):
            self.bulkcopy_called = True
            return {"rows_copied": 3, "batch_count": 2}

        bulkcopy_arrow = bulkcopy

        def fetchall(self):
            return [(1, 100), (2, None), (3, -300)]

    def install(mode):
        cursor = FakeCursor(mode)

        class FakeConnection:
            def __init__(self, context):
                pass

            def cursor(self):
                return cursor

            def close(self):
                pass

        monkeypatch.setattr(tls.mssql_py_core, "PyCoreConnection", FakeConnection)
        return cursor

    return install


@pytest.mark.parametrize("use_arrow", [False, True])
@pytest.mark.parametrize(
    ("encryption", "trust_cert", "expected"),
    [
        ("Mandatory", True, "TRUE"),
        ("Optional", True, "FALSE"),
        ("Optional", False, "FALSE"),
    ],
)
def test_bulkcopy_tls_checks_session_mode(
    monkeypatch, simulated_session, use_arrow, encryption, trust_cert, expected
):
    monkeypatch.setenv("MSSQL_BULKCOPY_TLS_REQUIRE_MODES", "1")
    cursor = simulated_session(expected)
    tls.test_bulkcopy_tls({}, use_arrow, encryption, trust_cert)
    assert cursor.queries[0] == (
        "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID"
    )
    assert cursor.bulkcopy_called


@pytest.mark.parametrize("use_arrow", [False, True])
@pytest.mark.parametrize(
    ("encryption", "trust_cert", "actual"),
    [
        ("Mandatory", True, "FALSE"),
        ("Optional", True, "TRUE"),
        ("Optional", False, "TRUE"),
    ],
)
def test_bulkcopy_tls_rejects_wrong_session_mode(
    monkeypatch, simulated_session, use_arrow, encryption, trust_cert, actual
):
    monkeypatch.setenv("MSSQL_BULKCOPY_TLS_REQUIRE_MODES", "1")
    cursor = simulated_session(actual)
    try:
        with pytest.raises(AssertionError, match="encrypt_option"):
            tls.test_bulkcopy_tls({}, use_arrow, encryption, trust_cert)
    except pytest.skip.Exception as exc:
        pytest.fail(f"Required TLS mode was skipped: {exc}")
    assert not cursor.bulkcopy_called


@pytest.mark.parametrize("use_arrow", [False, True])
def test_bulkcopy_tls_skips_overridden_optional_mode_outside_harness(
    monkeypatch, simulated_session, use_arrow
):
    monkeypatch.delenv("MSSQL_BULKCOPY_TLS_REQUIRE_MODES", raising=False)
    cursor = simulated_session("TRUE")
    with pytest.raises(pytest.skip.Exception, match="login-only TLS was not exercised"):
        tls.test_bulkcopy_tls({}, use_arrow, "Optional", True)
    assert not cursor.bulkcopy_called


@pytest.mark.parametrize("original_mode", [None, "", "prior"])
def test_server_2016_harness_enables_strict_mode_for_pytest(monkeypatch, original_mode):
    path = Path(__file__).resolve().parents[2] / "scripts" / "schannel-2016" / "run_tests.py"
    spec = importlib.util.spec_from_file_location("schannel_2016_run_tests", path)
    harness = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(harness)
    monkeypatch.setattr(
        harness.sys, "getwindowsversion", lambda: SimpleNamespace(major=10, minor=0, build=14393),
        raising=False,
    )
    monkeypatch.setattr(harness.os, "chdir", lambda _: None)
    monkeypatch.setenv("SQL_SERVER", "unused")
    monkeypatch.setenv("SQL_PASSWORD", "unused")
    key = "MSSQL_BULKCOPY_TLS_REQUIRE_MODES"
    monkeypatch.setenv(key, "outer-sentinel")
    if original_mode is None:
        monkeypatch.delenv(key)
    else:
        monkeypatch.setenv(key, original_mode)
    observed = {}

    def run_pytest(args):
        observed["strict"] = os.environ.get("MSSQL_BULKCOPY_TLS_REQUIRE_MODES")
        observed["args"] = args
        return 0

    monkeypatch.setattr(harness.pytest, "main", run_pytest)
    assert harness.main() == 0
    assert observed["strict"] == "1"
    assert Path(observed["args"][0]).name == "test_bulkcopy_tls.py"
    assert "--tb=short" in observed["args"]


def test_server_2016_harness_rejects_other_windows_build(monkeypatch):
    path = Path(__file__).resolve().parents[2] / "scripts" / "schannel-2016" / "run_tests.py"
    spec = importlib.util.spec_from_file_location("schannel_2016_run_tests_other_build", path)
    harness = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(harness)
    monkeypatch.setattr(
        harness.sys, "getwindowsversion", lambda: SimpleNamespace(major=10, minor=0, build=17763),
        raising=False,
    )
    monkeypatch.setattr(harness.os, "chdir", lambda _: None)
    monkeypatch.setenv("SQL_SERVER", "unused")
    monkeypatch.setenv("SQL_PASSWORD", "unused")
    monkeypatch.setitem(harness.sys.modules, "mssql_py_core", SimpleNamespace(__file__="mock"))
    monkeypatch.setitem(harness.sys.modules, "pyarrow", SimpleNamespace(__version__="mock"))
    pytest_started = []
    monkeypatch.setattr(harness.pytest, "main", lambda args: pytest_started.append(args) or 0)

    with pytest.raises(
        RuntimeError, match="This reproduction requires Windows Server 2016 build 14393"
    ):
        harness.main()
    assert not pytest_started


@pytest.mark.parametrize("missing", ["SQL_SERVER", "SQL_PASSWORD"])
def test_server_2016_harness_requires_sql_environment(monkeypatch, missing):
    path = Path(__file__).resolve().parents[2] / "scripts" / "schannel-2016" / "run_tests.py"
    spec = importlib.util.spec_from_file_location("schannel_2016_run_tests_missing_env", path)
    harness = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(harness)
    monkeypatch.setattr(
        harness.sys, "getwindowsversion", lambda: SimpleNamespace(major=10, minor=0, build=14393),
        raising=False,
    )
    monkeypatch.delenv("SQL_SERVER", raising=False)
    monkeypatch.delenv("SQL_PASSWORD", raising=False)
    other = "SQL_PASSWORD" if missing == "SQL_SERVER" else "SQL_SERVER"
    monkeypatch.setenv(other, "unused")
    monkeypatch.setattr(harness.os, "chdir", lambda _: None)
    monkeypatch.setitem(harness.sys.modules, "mssql_py_core", SimpleNamespace(__file__="mock"))
    monkeypatch.setitem(harness.sys.modules, "pyarrow", SimpleNamespace(__version__="mock"))
    pytest_started = []
    monkeypatch.setattr(harness.pytest, "main", lambda args: pytest_started.append(args) or 0)

    with pytest.raises(
        RuntimeError, match=f"{missing} must be supplied at container runtime"
    ):
        harness.main()
    assert not pytest_started
