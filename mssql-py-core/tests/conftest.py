# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Shared test fixtures and utilities.

Auth mode (SMOKE_AUTH_MODE env var):
  sql_auth          — user_name / password (default, used by all existing tests)
  access_token      — pre-fetched token via ACCESS_TOKEN env var
  managed_identity  — azure-identity ManagedIdentityCredential (ACI with user-assigned MI)
"""

import os
from functools import lru_cache
import sys
from threading import Lock
import time

import pytest
from pathlib import Path
from dotenv import load_dotenv

try:
    import mssql_mock_tds
except ImportError:
    mssql_mock_tds = None


# ---------------------------------------------------------------------------
# Env helpers
# ---------------------------------------------------------------------------

def _load_env():
    env_path = Path(__file__).parent.parent.parent / ".env"
    if env_path.exists():
        load_dotenv(env_path)


def get_db_credentials():
    """Get database credentials from environment variables or /tmp/password."""
    _load_env()

    username = os.environ.get("DB_USERNAME", "sa")

    # Try SQL_PASSWORD env var first, then /tmp/password file
    password = os.environ.get("SQL_PASSWORD")
    if not password:
        try:
            with open("/tmp/password", "r") as f:
                password = f.read().strip()
        except FileNotFoundError:
            pytest.skip("SQL_PASSWORD not set and /tmp/password not found")

    return username, password


def get_server_address():
    """Get server address from environment variable."""
    return os.environ.get("SQL_SERVER", "localhost")


def get_database_name():
    """Get database name from environment variable."""
    return os.environ.get("SQL_DATABASE", "master")


def trust_server_certificate():
    """Get trust server certificate setting from environment."""
    return os.environ.get("TRUST_SERVER_CERTIFICATE", "false").lower() == "true"


# ---------------------------------------------------------------------------
# Server capabilities
# ---------------------------------------------------------------------------

# Keep in sync with .pipeline/scripts/probe-sql-capabilities.sh.
KNOWN_CAPABILITIES = frozenset(
    {
        "use_database",
        "cross_database_reference",
        "alter_database",
        "create_schema",
        "login_system_db",
        "system_dbs_listed",
        "alias_type_names",
        "utf8_binary_fetch",
    }
)


def _missing_capabilities():
    """Capabilities the probe declared missing via DB_CAPABILITIES.

    Only the Linux ARM local-sqldb job sets it, so full SQL Server jobs never skip.
    """
    declared = set(os.environ.get("DB_CAPABILITIES", "").replace(",", " ").split())
    unknown = declared - KNOWN_CAPABILITIES
    if unknown:
        raise pytest.UsageError(f"DB_CAPABILITIES names unknown capabilities: {sorted(unknown)}")
    return declared


def require_capability(capability, test_id):
    """Skips the running test when the server declared `capability` missing.

    Skips are appended to DB_CAPABILITY_SKIP_LOG for the pipeline's allow-list check.
    """
    if capability not in KNOWN_CAPABILITIES:
        pytest.fail(f"unknown capability {capability!r}")
    if capability not in _missing_capabilities():
        return
    entry = f"{capability} mssql-py-core::{test_id}"
    log = os.environ.get("DB_CAPABILITY_SKIP_LOG")
    if log:
        with open(log, "a") as f:
            f.write(entry + "\n")
    pytest.skip(f"server lacks capability: {entry}")


def pytest_configure(config):
    config.addinivalue_line(
        "markers",
        "requires_capability(name): skip when the server declared the capability "
        "missing through DB_CAPABILITIES",
    )
    _missing_capabilities()


def pytest_collection_modifyitems(items):
    for item in items:
        for marker in item.iter_markers("requires_capability"):
            if len(marker.args) != 1 or marker.args[0] not in KNOWN_CAPABILITIES:
                raise pytest.UsageError(
                    f"{item.nodeid}: unknown capability in {marker.args!r}"
                )


@pytest.fixture(autouse=True)
def _enforce_required_capability(request):
    for marker in request.node.iter_markers("requires_capability"):
        require_capability(marker.args[0], request.node.nodeid)


# ---------------------------------------------------------------------------
# Auth-mode-aware context builders
# ---------------------------------------------------------------------------

def _get_auth_mode():
    return os.environ.get("SMOKE_AUTH_MODE", "sql_auth")


def _build_context_sql_auth():
    username, password = get_db_credentials()
    return {
        "server": get_server_address(),
        "database": get_database_name(),
        "user_name": username,
        "password": password,
        "trust_server_certificate": trust_server_certificate(),
        "encryption": os.environ.get("ENCRYPTION", "Optional"),
    }


def _build_context_access_token():
    token = os.environ.get("ACCESS_TOKEN")
    if not token:
        pytest.skip("ACCESS_TOKEN not set")
    return {
        "server": get_server_address(),
        "database": get_database_name(),
        "access_token": token,
        "trust_server_certificate": True,
        "encryption": os.environ.get("ENCRYPTION", "Mandatory"),
    }


@lru_cache(maxsize=4)
def _managed_identity_credential(client_id):
    from azure.identity import ManagedIdentityCredential

    return ManagedIdentityCredential(client_id=client_id)


_MANAGED_IDENTITY_FAILURES = {}
_MANAGED_IDENTITY_FAILURES_LOCK = Lock()


def _managed_identity_retryable_exceptions():
    from azure.core.exceptions import ServiceRequestError, ServiceResponseError
    from azure.identity import CredentialUnavailableError

    return CredentialUnavailableError, ServiceRequestError, ServiceResponseError


def _managed_identity_token(
    credential,
    *,
    attempts=3,
    retry_delay_seconds=5,
    retryable_exceptions=None,
    sleep=time.sleep,
):
    if attempts < 1:
        raise ValueError("attempts must be positive")
    if retry_delay_seconds < 0:
        raise ValueError("retry_delay_seconds must not be negative")
    if retryable_exceptions is None:
        retryable_exceptions = _managed_identity_retryable_exceptions()

    for attempt in range(1, attempts + 1):
        try:
            return credential.get_token(
                "https://database.windows.net/.default"
            ).token
        except retryable_exceptions as error:
            if attempt == attempts:
                raise
            print(
                "Managed identity endpoint is not ready "
                f"({type(error).__name__}); retry {attempt + 1}/{attempts}",
                file=sys.stderr,
                flush=True,
            )
            sleep(retry_delay_seconds)

    raise AssertionError("unreachable")


def _managed_identity_token_for_client(
    client_id,
    *,
    attempts=3,
    retry_delay_seconds=5,
    retryable_exceptions=None,
    sleep=time.sleep,
):
    if retryable_exceptions is None:
        retryable_exceptions = _managed_identity_retryable_exceptions()

    with _MANAGED_IDENTITY_FAILURES_LOCK:
        error = _MANAGED_IDENTITY_FAILURES.get(client_id)
        if error is not None:
            raise error

        credential = _managed_identity_credential(client_id)
        try:
            return _managed_identity_token(
                credential,
                attempts=attempts,
                retry_delay_seconds=retry_delay_seconds,
                retryable_exceptions=retryable_exceptions,
                sleep=sleep,
            )
        except retryable_exceptions as error:
            _MANAGED_IDENTITY_FAILURES[client_id] = error
            raise


def _build_context_managed_identity():
    client_id = os.environ.get(
        "MI_CLIENT_ID", "d5c2ef7c-cb1b-4be6-b2bd-19ca351aed80"
    )
    token = _managed_identity_token_for_client(client_id)
    return {
        "server": os.environ.get(
            "SQL_SERVER", "mssqlrustlibtest.database.windows.net"
        ),
        "database": os.environ.get("SQL_DATABASE", "librarytest"),
        "access_token": token,
        "trust_server_certificate": False,
        "encryption": os.environ.get("ENCRYPTION", "Mandatory"),
    }


_AUTH_BUILDERS = {
    "sql_auth": _build_context_sql_auth,
    "access_token": _build_context_access_token,
    "managed_identity": _build_context_managed_identity,
}


def get_client_context():
    """Build client context dict based on SMOKE_AUTH_MODE (default: sql_auth)."""
    mode = _get_auth_mode()
    builder = _AUTH_BUILDERS.get(mode)
    if not builder:
        pytest.fail(f"Unknown SMOKE_AUTH_MODE={mode!r}. Use: {list(_AUTH_BUILDERS)}")
    return builder()


def _build_context_async_entra(authentication):
    _load_env()
    if os.environ.get("AQE_ENTRA_TEST") != "1":
        pytest.skip("Live async Entra tests require AQE_ENTRA_TEST=1")

    required = ["SQL_SERVER", "SQL_DATABASE"]
    if authentication == "ActiveDirectoryServicePrincipal":
        required.extend(["AZURE_CLIENT_ID", "AZURE_CLIENT_SECRET"])
    missing = [key for key in required if not os.environ.get(key)]
    if missing:
        pytest.fail("Live async Entra configuration is missing: " + ", ".join(missing))

    context = {
        "server": os.environ["SQL_SERVER"],
        "database": os.environ["SQL_DATABASE"],
        "authentication": authentication,
        "encryption": "Mandatory",
        "trust_server_certificate": False,
        "connect_timeout": 30,
        "connect_retry_count": 0,
    }
    if authentication == "ActiveDirectoryServicePrincipal":
        context["user_name"] = os.environ["AZURE_CLIENT_ID"]
        context["password"] = os.environ["AZURE_CLIENT_SECRET"]
    elif os.environ.get("MI_CLIENT_ID"):
        context["user_name"] = os.environ["MI_CLIENT_ID"]
    return context


@pytest.fixture(
    params=["ActiveDirectoryServicePrincipal", "ActiveDirectoryMSI"],
    ids=["service-principal", "managed-identity"],
)
def async_entra_live_context(request):
    """Opt-in live login; incomplete enabled configuration is a test failure."""
    return _build_context_async_entra(request.param)


@pytest.fixture
def client_context():
    """Pytest fixture that provides client context for database connections."""
    return get_client_context()


@pytest.fixture
def mock_tds_server():
    """Ephemeral TLS mock server, including received-token inspection."""
    if mssql_mock_tds is None:
        pytest.skip("mssql_mock_tds is not installed")

    server = mssql_mock_tds.PyMockTdsServer(port=0, tls=True)
    with server:
        yield server


@pytest.fixture
def mock_client_context(mock_tds_server):
    """Client context backed by an ephemeral mock TDS server."""
    return {
        "server": mock_tds_server.sql_address,
        "database": "master",
        "access_token": "async-cursor-test-token",
        "encryption": "Optional",
        "trust_server_certificate": True,
    }


@pytest.fixture
def connection():
    """Pytest fixture that provides a connected PyCoreConnection instance."""
    import mssql_py_core

    context = get_client_context()
    conn = mssql_py_core.PyCoreConnection(context)
    yield conn
    if conn.is_connected():
        conn.close()
