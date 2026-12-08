# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Pooled user-assigned managed identity through the private async pool.

Credentials are synthetic and the mock server uses plaintext loopback TCP, so
these tests cover native ownership and keying, not TLS or a real Entra identity.
"""

import asyncio
import contextvars
import gc
import os
import time
import warnings
import weakref
from types import SimpleNamespace

import mssql_py_core as core
import pytest

from .conftest import _build_context_async_entra
from .test_async_entra_builtin_credentials import builtin_sdk  # noqa: F401

try:
    import mssql_mock_tds
except ImportError:
    mssql_mock_tds = None


CLIENT_ID = "11111111-2222-3333-4444-555555555555"
OTHER_CLIENT_ID = "21111111-2222-3333-4444-555555555555"
# The tenant in the mock server's FEDAUTHINFO authority.
TENANT = "test-tenant"


def pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return core._AsyncPool(**settings)


def connect(context, pool, *, tenant=TENANT, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, managed_identity_tenant=tenant, **kwargs
        )


async def select_one(connection):
    cursor = connection.cursor()
    try:
        await cursor.execute("SELECT 1", use_prepare=False)
        assert await cursor.fetchone() == (1,)
    finally:
        await cursor.close()


@pytest.fixture
def server():
    if mssql_mock_tds is None:
        pytest.skip("mssql_mock_tds is not installed")
    server = mssql_mock_tds.PyMockTdsServer(port=0, tls=False)
    if not hasattr(server, "set_reset_connection_ack"):
        pytest.skip("requires mssql_mock_tds built from this checkout")
    server.set_reset_connection_ack(True)
    with server:
        yield server


@pytest.fixture
def context(server):
    return {
        "server": server.sql_address,
        "database": "master",
        "authentication": "ActiveDirectoryMSI",
        "user_name": CLIENT_ID,
        "encryption": "Optional",
    }


def valid_token(instance):
    return SimpleNamespace(token=instance.token, expires_on=int(time.time()) + 3600)


def test_hit_is_token_free_and_replacement_uses_the_current_callers_context(
    context, server, builtin_sdk
):
    async def run():
        caller = contextvars.ContextVar("pool-mi-caller")
        observed = []

        async def token(instance):
            observed.append(caller.get())
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with pool() as active:
            caller.set("first")
            connection = await connect(context, active)
            await select_one(connection)
            await connection.close()
            logins = server.connection_count()

            caller.set("hit")
            connection = await connect(dict(reversed(list(context.items()))), active)
            await select_one(connection)
            await connection.close()
            assert server.connection_count() == logins
            assert observed == ["first"]

            # Disabling discards idle clients; replacement uses this call's factory.
            active.disable()
            active.enable()
            caller.set("replacement")
            connection = await connect(context, active)
            await select_one(connection)
            await connection.close()
            assert server.connection_count() == logins + 1
        assert observed == ["first", "replacement"]
        assert all(item.kwargs == {"client_id": CLIENT_ID} for item in builtin_sdk.instances)
        assert all(item.close_calls == 1 and item.close_finished for item in builtin_sdk.instances)

    asyncio.run(run())


def test_disabled_admission_opens_directly_with_the_same_identity_bridge(
    context, server, builtin_sdk
):
    async def run():
        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with pool() as active:
            active.disable()
            for _ in range(2):
                connection = await connect(context, active)
                await select_one(connection)
                await connection.close()
        assert len(builtin_sdk.instances) == 2
        assert server.connection_count() == 2

    asyncio.run(run())


@pytest.mark.parametrize(
    "change",
    [{"user_name": OTHER_CLIENT_ID}, {"database": "different-database"}],
    ids=["selector", "database"],
)
def test_identity_and_physical_options_never_hit_another_keys_session(
    context, server, builtin_sdk, change
):
    async def run():
        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with pool() as active:
            for options in (context, dict(context, **change)):
                connection = await connect(options, active)
                await select_one(connection)
                await connection.close()
        assert len(builtin_sdk.instances) == 2
        assert server.connection_count() == 2

    asyncio.run(run())


def test_unexpected_server_tenant_is_rejected_before_credential_use(
    context, server, builtin_sdk
):
    async def run():
        async with pool() as active:
            with pytest.raises(core.OperationalError) as rejected:
                await connect(context, active, tenant="other-tenant")
        assert isinstance(rejected.value.__cause__, ValueError)
        assert str(rejected.value.__cause__) == "Entra authority tenant changed"
        assert not builtin_sdk.instances
        assert server.get_last_access_token() is None

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_auth_cancels_the_task_on_its_loop_and_ignores_a_late_token(
    context, server, builtin_sdk, interrupt
):
    async def run():
        started = asyncio.Event()
        settled = asyncio.Event()

        async def token(instance):
            if len(builtin_sdk.instances) > 1:
                return valid_token(instance)
            started.set()
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                return valid_token(instance)
            finally:
                settled.set()

        async def close(instance):
            assert settled.is_set()

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        async with pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(connect(context, active))
            await asyncio.wait_for(started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            else:
                with pytest.raises(core.OperationalError) as caught:
                    await future
                assert caught.value.pool_reason == "AcquireTimeout"
            await asyncio.wait_for(settled.wait(), 5)
            for _ in range(20):
                if builtin_sdk.instances[0].close_finished:
                    break
                await asyncio.sleep(0.05)
            assert builtin_sdk.instances[0].close_finished
            assert server.get_last_access_token() is None
            connection = await connect(context, active)
            await select_one(connection)
            await connection.close()

    asyncio.run(run())


def test_idle_client_retains_no_owned_credential(context, monkeypatch):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    references = []

    class Credential:
        def __init__(self, *, client_id):
            assert client_id == CLIENT_ID
            references.append(weakref.ref(self))

        async def get_token(self, scope):
            assert scope == "https://database.windows.net/.default"
            return SimpleNamespace(token="opaque", expires_on=int(time.time()) + 3600)

        async def close(self):
            pass

    monkeypatch.setattr(aio, "ManagedIdentityCredential", Credential)

    async def run():
        async with pool() as active:
            connection = await connect(context, active)
            await connection.close()
            for _ in range(20):
                gc.collect()
                if references[0]() is None:
                    break
                await asyncio.sleep(0)
            assert references[0]() is None
            connection = await connect(context, active)
            await connection.close()
            assert len(references) == 1

    asyncio.run(run())


def test_provider_failure_chains_its_cause_without_exposing_it(context, server, builtin_sdk):
    async def run():
        async def token(instance):
            raise ValueError("private-sdk-diagnostic")

        builtin_sdk.get_hook = token
        async with pool() as active:
            with pytest.raises(core.OperationalError) as caught:
                await connect(context, active)
        assert "private-sdk-diagnostic" not in str(caught.value)
        assert isinstance(caught.value.__cause__, ValueError)
        assert server.get_last_access_token() is None
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


def test_provider_cancellation_remains_cancellation(context, server, builtin_sdk):
    async def run():
        async def token(instance):
            raise asyncio.CancelledError

        builtin_sdk.get_hook = token
        async with pool() as active:
            with pytest.raises(asyncio.CancelledError):
                await connect(context, active)
        assert server.get_last_access_token() is None
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


def test_cancelled_connect_never_sends_a_token_released_by_credential_close(
    context, server, builtin_sdk
):
    async def run():
        acquired = asyncio.Event()
        release_close = asyncio.Event()

        async def token(instance):
            acquired.set()
            return valid_token(instance)

        async def close(instance):
            await release_close.wait()

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        async with pool() as active:
            future = asyncio.ensure_future(connect(context, active))
            await asyncio.wait_for(acquired.wait(), 5)
            # The token is ready but held by owned-credential cleanup.
            future.cancel()
            release_close.set()
            with pytest.raises(asyncio.CancelledError):
                await future
            for _ in range(20):
                if builtin_sdk.instances[0].close_finished:
                    break
                await asyncio.sleep(0.05)
            await asyncio.sleep(0.2)
        assert builtin_sdk.instances[0].close_finished
        assert server.get_last_access_token() is None

    asyncio.run(run())


@pytest.mark.parametrize("released", [True, False])
def test_pool_close_waits_for_credential_cleanup_of_a_cancelled_connect(
    context, server, builtin_sdk, released
):
    async def run():
        acquired = asyncio.Event()
        closing = asyncio.Event()
        release_close = asyncio.Event()

        async def token(instance):
            acquired.set()
            await asyncio.Future()

        async def close(instance):
            closing.set()
            await release_close.wait()

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        active = pool(shutdown_timeout=2)
        future = asyncio.ensure_future(connect(context, active))
        await asyncio.wait_for(acquired.wait(), 5)
        future.cancel()
        with pytest.raises(asyncio.CancelledError):
            await future
        await asyncio.wait_for(closing.wait(), 5)

        shutdown = asyncio.ensure_future(active.aclose())
        await asyncio.sleep(0.3)
        # Credential cleanup is part of the pool's shutdown budget.
        assert not shutdown.done()
        if released:
            release_close.set()
            await asyncio.wait_for(shutdown, 5)
            assert builtin_sdk.instances[0].close_finished
        else:
            with pytest.raises(core.OperationalError) as caught:
                await asyncio.wait_for(shutdown, 5)
            assert caught.value.pool_reason == "ShutdownTimeout"
            release_close.set()

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize("interrupt", ["cancel", "timeout", "shutdown"])
def test_shutdown_joins_interrupted_auth_and_credential_cleanup(
    context, server, builtin_sdk, disabled, interrupt
):
    async def run():
        started = asyncio.Event()
        cancelled = asyncio.Event()
        finish_auth = asyncio.Event()
        closing = asyncio.Event()
        finish_close = asyncio.Event()

        async def token(instance):
            started.set()
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                cancelled.set()
                await finish_auth.wait()
                return valid_token(instance)

        async def close(instance):
            closing.set()
            await finish_close.wait()

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        active = pool(acquire_timeout=1 if interrupt == "timeout" else 10)
        if disabled:
            active.disable()
        future = asyncio.ensure_future(connect(context, active))
        shutdown = None
        try:
            await asyncio.wait_for(started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            elif interrupt == "timeout":
                with pytest.raises(core.OperationalError) as caught:
                    await future
                assert caught.value.pool_reason == "AcquireTimeout"
            else:
                shutdown = asyncio.ensure_future(active.aclose())
                with pytest.raises(core.InterfaceError) as caught:
                    await future
                assert caught.value.pool_reason == "Closed"
            await asyncio.wait_for(cancelled.wait(), 5)
            if shutdown is None:
                shutdown = asyncio.ensure_future(active.aclose())
            done, _ = await asyncio.wait([shutdown], timeout=0.1)
            assert not done, "shutdown finished before the auth task settled"
            finish_auth.set()
            await asyncio.wait_for(closing.wait(), 5)
            done, _ = await asyncio.wait([shutdown], timeout=0.1)
            assert not done, "shutdown finished before credential cleanup settled"
            finish_close.set()
            await asyncio.wait_for(shutdown, 5)
            assert builtin_sdk.instances[0].close_finished
            assert server.get_last_access_token() is None
        finally:
            finish_auth.set()
            finish_close.set()
            future.cancel()
            await asyncio.gather(future, return_exceptions=True)
            if shutdown is not None:
                await asyncio.gather(shutdown, return_exceptions=True)
            await active.aclose()

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["timeout", "cancel", "credential-timeout"])
def test_incomplete_shutdown_can_rejoin_pending_credential_cleanup(
    context, server, builtin_sdk, interrupt
):
    async def run():
        closing = asyncio.Event()
        close_cancelled = asyncio.Event()
        finish_close = asyncio.Event()

        async def token(instance):
            return valid_token(instance)

        async def close(instance):
            closing.set()
            try:
                await finish_close.wait()
            except asyncio.CancelledError:
                if interrupt != "credential-timeout":
                    raise
                close_cancelled.set()
                await finish_close.wait()

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        active = pool(shutdown_timeout=10 if interrupt == "cancel" else 0.5)
        future = asyncio.ensure_future(connect(context, active))
        shutdown = None
        try:
            await asyncio.wait_for(closing.wait(), 5)
            if interrupt == "credential-timeout":
                await asyncio.wait_for(close_cancelled.wait(), 10)
                with pytest.raises(core.OperationalError):
                    await future
            else:
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            shutdown = asyncio.ensure_future(active.aclose())
            if interrupt != "cancel":
                with pytest.raises(core.OperationalError) as caught:
                    await asyncio.wait_for(shutdown, 5)
                assert caught.value.pool_reason == "ShutdownTimeout"
            else:
                done, _ = await asyncio.wait([shutdown], timeout=0.1)
                assert not done
                shutdown.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await shutdown
            assert not builtin_sdk.instances[0].close_finished
            with pytest.raises(core.InterfaceError) as caught:
                await connect(context, active)
            assert caught.value.pool_reason == "Closed"
            shutdown = asyncio.ensure_future(active.aclose())
            done, _ = await asyncio.wait([shutdown], timeout=0.05)
            assert not done, "repeated shutdown lost pending credential cleanup"
            finish_close.set()
            await asyncio.wait_for(shutdown, 5)
            assert builtin_sdk.instances[0].close_finished
            assert server.get_last_access_token() is None
        finally:
            finish_close.set()
            future.cancel()
            await asyncio.gather(future, return_exceptions=True)
            if shutdown is not None:
                await asyncio.gather(shutdown, return_exceptions=True)
            await active.aclose()

    asyncio.run(run())


@pytest.mark.parametrize("expiry", [Ellipsis, None, True, 0, "near-expiry"])
def test_ineligible_token_metadata_fails_without_sending_the_token(
    context, server, builtin_sdk, expiry
):
    async def run():
        async def token(instance):
            if expiry is Ellipsis:
                return SimpleNamespace(token=instance.token)
            # The default refresh margin is 300 seconds.
            value = int(time.time()) + 10 if expiry == "near-expiry" else expiry
            return SimpleNamespace(token=instance.token, expires_on=value)

        builtin_sdk.get_hook = token
        async with pool() as active:
            with pytest.raises(core.OperationalError):
                await connect(context, active)
        assert server.get_last_access_token() is None
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


@pytest.mark.parametrize(
    "options, tenant",
    [
        ({"password": "client-secret"}, TENANT),
        ({"user_name": ""}, TENANT),
        ({"user_name": "not-a-uuid"}, TENANT),
        ({"authentication": "ActiveDirectoryDefault"}, TENANT),
        ({"authentication": "SqlPassword", "password": "pw"}, TENANT),
        ({}, "common"),
        ({}, ""),
        ({"unknown": "sensitive-value"}, TENANT),
    ],
    ids=[
        "password", "missing-selector", "invalid-selector", "default-chain",
        "sql-with-tenant", "multi-tenant", "empty-tenant", "unknown-option",
    ],
)
def test_unapproved_identity_configuration_fails_before_credentials_or_io(
    context, server, builtin_sdk, options, tenant
):
    async def run():
        async with pool() as active:
            with pytest.raises(core.InterfaceError):
                await connect(dict(context, **options), active, tenant=tenant)
        assert not builtin_sdk.instances
        assert server.connection_count() == 0

    asyncio.run(run())


def test_managed_identity_without_a_trusted_tenant_is_not_pooled(context, server, builtin_sdk):
    async def run():
        async with pool() as active:
            with pytest.raises(core.InterfaceError):
                await connect(context, active, tenant=None)
        assert not builtin_sdk.instances

    asyncio.run(run())


def test_tenant_requires_the_private_pool(context, builtin_sdk):
    async def run():
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            with pytest.raises(core.InterfaceError, match="private async pool"):
                core.PyAsyncConnection.connect(context, managed_identity_tenant=TENANT)
        assert not builtin_sdk.instances

    asyncio.run(run())


def test_existing_parser_adaptation_is_equivalent_for_pool_keys(context, server, builtin_sdk):
    parser_module = pytest.importorskip("mssql_python.connection_string_parser")
    helpers = pytest.importorskip("mssql_python.helpers")
    parser = parser_module._ConnectionStringParser(validate_keywords=True)

    def adapt(value):
        return helpers.connstr_to_pycore_params(parser._parse(value), strict=True)

    first = adapt(
        f"Server={server.sql_address};Database={{master}};"
        f"Authentication=ActiveDirectoryMSI;UID={CLIENT_ID};Encrypt=Optional;"
    )
    second = adapt(
        f"Encrypt=No;UID={CLIENT_ID.upper()};Address={server.sql_address};"
        f"Database=master;Authentication=ActiveDirectoryMSI;"
    )

    async def run():
        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with pool() as active:
            for options in (first, second):
                connection = await connect(options, active)
                await connection.close()
        assert len(builtin_sdk.instances) == 1
        assert server.connection_count() == 1

    asyncio.run(run())


@pytest.mark.integration
def test_live_user_assigned_identity_reuses_one_session(monkeypatch):
    context = _build_context_async_entra("ActiveDirectoryMSI")
    # Pooled preparation accepts only the canonical string form.
    context["trust_server_certificate"] = "No"
    missing = [key for key in ("MI_CLIENT_ID", "AZURE_TENANT_ID") if not os.environ.get(key)]
    if missing:
        pytest.fail("Live pooled managed identity configuration is missing: " + ", ".join(missing))
    tenant = os.environ["AZURE_TENANT_ID"]
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    selected, requested, closed = [], [], []

    class ObservedIdentity(aio.ManagedIdentityCredential):
        def __init__(self, **kwargs):
            selected.append(kwargs.get("client_id"))
            super().__init__(**kwargs)

        async def get_token(self, *scopes, **kwargs):
            requested.append(scopes)
            return await super().get_token(*scopes, **kwargs)

        async def close(self):
            closed.append(True)
            await super().close()

    monkeypatch.setattr(aio, "ManagedIdentityCredential", ObservedIdentity)

    async def scalar(connection, sql):
        cursor = connection.cursor()
        try:
            await cursor.execute(sql, use_prepare=False)
            return (await cursor.fetchone())[0]
        finally:
            await cursor.close()

    isolation = (
        "SELECT CAST(transaction_isolation_level AS int) "
        "FROM sys.dm_exec_sessions WHERE session_id=@@SPID"
    )

    async def run():
        async with pool(acquire_timeout=60, cleanup_timeout=30, shutdown_timeout=30) as active:
            # Real FEDAUTHINFO authority must match the trusted tenant before credential use.
            with pytest.raises(core.OperationalError) as rejected:
                await connect(
                    context, active, tenant="00000000-0000-0000-0000-000000000000"
                )
            assert isinstance(rejected.value.__cause__, ValueError)
            assert str(rejected.value.__cause__) == "Entra authority tenant changed"
            assert not selected and not requested

            first = await connect(context, active, tenant=tenant, isolation_level="SERIALIZABLE")
            spid = await scalar(first, "SELECT @@SPID")
            await scalar(
                first,
                "SET LOCK_TIMEOUT 1234; CREATE TABLE #pool_mi_boundary(n int); SELECT 1",
            )
            await first.close()
            assert len(requested) == 1

            second = await connect(context, active, tenant=tenant)
            try:
                assert await scalar(second, "SELECT @@SPID") == spid
                assert await scalar(second, "SELECT @@LOCK_TIMEOUT") == -1
                assert await scalar(second, "SELECT OBJECT_ID('tempdb..#pool_mi_boundary')") is None
                assert await scalar(second, isolation) == 2
            finally:
                await second.close()
            assert len(requested) == 1

            active.disable()
            active.enable()
            replacement = await connect(context, active, tenant=tenant)
            try:
                assert await scalar(replacement, "SELECT 1") == 1
            finally:
                await replacement.close()
            assert len(requested) == 2

    asyncio.run(run())
    assert set(selected) == {os.environ["MI_CLIENT_ID"]}
    assert len(closed) == len(selected)
