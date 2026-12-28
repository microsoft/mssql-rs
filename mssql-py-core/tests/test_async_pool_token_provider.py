# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Pooled caller-owned token providers through the private async pool.

Tokens are synthetic and the mock server uses plaintext loopback TCP, so these
cover native exact-token keying, provider ownership and cancellation, not TLS or
a real Entra identity.
"""

import asyncio
import contextvars
import gc
import socket
import time
import traceback
import warnings
import weakref
from types import SimpleNamespace

import mssql_py_core
import pytest

try:
    import mssql_mock_tds
except ImportError:
    mssql_mock_tds = None


SCOPE = "https://database.windows.net/.default"
FIRST_TOKEN = "pooled-provider-token-first-0000000000"
SECOND_TOKEN = "pooled-provider-token-second-000000000"
FOLLOW_UP_TOKEN = "pooled-provider-token-follow-up-000000"
LATE_TOKEN = "pooled-provider-token-late-0000000000"


def provider_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def pooled_connect(context, pool, provider, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, token_provider=provider, **kwargs
        )


def token_result(token, expires_in=3600):
    if expires_in is None:
        return SimpleNamespace(token=token)
    return SimpleNamespace(token=token, expires_on=int(time.time()) + expires_in)


class Provider:
    """Caller-owned provider recording every call and any close attempt."""

    def __init__(self, tokens=(FIRST_TOKEN,), expires_in=3600, hook=None):
        self.tokens = list(tokens)
        self.expires_in = expires_in
        self.hook = hook
        self.scopes = []
        self.loops = []
        self.close_calls = 0
        self.started = asyncio.Event()

    def next_token(self):
        return self.tokens[min(len(self.scopes) - 1, len(self.tokens) - 1)]

    async def get_token(self, scope, *args, **kwargs):
        assert not args and not kwargs
        self.scopes.append(scope)
        self.loops.append(asyncio.get_running_loop())
        self.started.set()
        if self.hook is not None:
            return await self.hook(self)
        await asyncio.sleep(0)
        return token_result(self.next_token(), self.expires_in)

    async def close(self):
        self.close_calls += 1


async def select_one(connection):
    cursor = connection.cursor()
    try:
        await cursor.execute("SELECT 1", use_prepare=False)
        assert await cursor.fetchone() == (1,)
    finally:
        await cursor.close()


async def wait_for_peer_close(sock):
    loop = asyncio.get_running_loop()
    sock.setblocking(False)
    while await loop.sock_recv(sock, 65536):
        pass


async def wait_for_provider_calls(provider, count, tasks, timeout=10):
    """Waits for provider calls, failing fast with a task's error instead of hanging."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while len(provider.scopes) < count:
        failed = next(
            (task for task in tasks if task.done() and (task.cancelled() or task.exception())),
            None,
        )
        if failed is not None or loop.time() >= deadline:
            for task in tasks:
                task.cancel()
            if failed is not None:
                failed.result()
            pytest.fail(f"provider reached {len(provider.scopes)} of {count} calls")
        await asyncio.sleep(0.01)


def received_tokens(server):
    return [info.access_token for info in server.get_connections()]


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
    return {"server": server.sql_address, "database": "master", "encryption": "Optional"}


@pytest.fixture
def silent_listener():
    """Accepts TCP but never answers, so a physical open stalls after token resolution."""
    loopback = "127.0.0.1"  # DevSkim: ignore DS162092 -- loopback-only stalled server
    listener = socket.socket()
    listener.bind((loopback, 0))
    listener.listen()
    listener.setblocking(False)
    try:
        yield listener, f"tcp:{loopback},{listener.getsockname()[1]}"
    finally:
        listener.close()


def test_capability_flag_is_independent_of_the_auth_version():
    assert mssql_py_core._ASYNC_POOL_TOKEN_PROVIDER_VERSION == 1
    assert mssql_py_core._ASYNC_POOL_AUTH_VERSION == 2


def test_same_token_reuses_one_session_and_provider_runs_once_per_connect(context, server):
    async def run():
        marker = contextvars.ContextVar("pooled-provider-caller")
        observed = []
        loop = asyncio.get_running_loop()

        async def token(instance):
            observed.append(marker.get())
            assert asyncio.get_running_loop() is loop
            return token_result(FIRST_TOKEN)

        provider = Provider(hook=token)
        async with provider_pool() as active:
            for caller in ("first", "hit", "second-hit"):
                marker.set(caller)
                connection = await pooled_connect(context, active, provider)
                await select_one(connection)
                await connection.close()

        assert observed == ["first", "hit", "second-hit"]
        assert provider.scopes == [SCOPE] * 3
        assert all(item is loop for item in provider.loops)
        assert provider.close_calls == 0
        assert server.connection_count() == 1
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_rotation_opens_a_new_session_and_never_reuses_across_tokens(context, server):
    async def run():
        provider = Provider(tokens=[FIRST_TOKEN, SECOND_TOKEN, SECOND_TOKEN, FIRST_TOKEN])
        async with provider_pool() as active:
            for _ in range(4):
                connection = await pooled_connect(context, active, provider)
                await select_one(connection)
                await connection.close()

        assert provider.scopes == [SCOPE] * 4
        assert provider.close_calls == 0
        # Rotation retires the previous settled generation of the same family.
        assert received_tokens(server) == [FIRST_TOKEN, SECOND_TOKEN, FIRST_TOKEN]

    asyncio.run(run())


def test_non_caching_provider_logs_in_on_every_connect(context, server):
    async def run():
        tokens = [f"pooled-provider-token-fresh-{index}-0000000000" for index in range(4)]
        provider = Provider(tokens=tokens)
        async with provider_pool() as active:
            for _ in tokens:
                connection = await pooled_connect(context, active, provider)
                await select_one(connection)
                await connection.close()

        assert provider.scopes == [SCOPE] * len(tokens)
        assert server.connection_count() == len(tokens)
        assert received_tokens(server) == tokens

    asyncio.run(run())


def test_known_and_unknown_expiry_are_separate_keys(context, server):
    async def run():
        unknown = Provider(expires_in=None)
        known = Provider(expires_in=3600)
        async with provider_pool() as active:
            for provider in (unknown, unknown, known, known):
                connection = await pooled_connect(context, active, provider)
                await select_one(connection)
                await connection.close()

        assert len(unknown.scopes) == len(known.scopes) == 2
        assert server.connection_count() == 2
        assert received_tokens(server) == [FIRST_TOKEN, FIRST_TOKEN]

    asyncio.run(run())


def test_none_expiry_is_unknown_and_matches_a_missing_attribute(context, server):
    async def none_expiry(instance):
        return SimpleNamespace(token=FIRST_TOKEN, expires_on=None)

    async def run():
        async with provider_pool() as active:
            for provider in (Provider(expires_in=None), Provider(hook=none_expiry)):
                connection = await pooled_connect(context, active, provider)
                await connection.close()
        assert server.connection_count() == 1

    asyncio.run(run())


@pytest.mark.parametrize("expiry", [1.5e9, "1700000000", True])
def test_non_integer_expiry_fails_with_a_controlled_cause(context, server, expiry):
    async def invalid(instance):
        return SimpleNamespace(token=FIRST_TOKEN, expires_on=expiry)

    async def run():
        async with provider_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active, Provider(hook=invalid))
        assert isinstance(caught.value.__cause__, TypeError)
        assert str(caught.value.__cause__) == "Async token provider must return integer expires_on"
        assert server.connection_count() == 0

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
def test_token_inside_the_refresh_margin_fails_closed(context, server, disabled):
    async def run():
        provider = Provider(expires_in=60)
        async with provider_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active, provider)
            assert caught.value.pool_reason == "TokenExpired"
            assert FIRST_TOKEN not in "".join(traceback.format_exception(caught.value))
            assert server.connection_count() == 0

            provider.expires_in = 3600
            connection = await pooled_connect(context, active, provider)
            await connection.close()
        assert provider.scopes == [SCOPE] * 2
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_disabled_admission_opens_directly_with_one_resolution_per_connect(context, server):
    async def run():
        provider = Provider()
        async with provider_pool() as active:
            active.disable()
            for _ in range(2):
                connection = await pooled_connect(context, active, provider)
                await select_one(connection)
                await connection.close()
        assert provider.scopes == [SCOPE] * 2
        assert provider.close_calls == 0
        assert server.connection_count() == 2

    asyncio.run(run())


@pytest.mark.parametrize(
    "options,arguments",
    [
        ({"authentication": "ActiveDirectoryMSI"}, {}),
        ({"authentication": "ActiveDirectoryDefault"}, {}),
        ({"user_name": "user"}, {}),
        ({"password": "dummy-password"}, {}),
        ({"trusted_connection": "Yes"}, {}),
        ({"trusted_connection": "maybe"}, {}),
        ({"access_token": "raw-token"}, {}),
        ({"entra_id_token_factory": object()}, {}),
        ({}, {"entra_tenant": "test-tenant"}),
        ({}, {"managed_identity_tenant": "test-tenant"}),
        ({}, {"managed_identity_principal_id": "31111111-2222-3333-4444-555555555555"}),
        ({"connect_retry_count": 1}, {}),
        ({"connect_retry_count": True}, {}),
        ({"packet_size": 100}, {}),
        ({"unsupported_option": "value"}, {}),
        ({"encryption": "bogus"}, {}),
        ({"server": ""}, {}),
    ],
    ids=[
        "authentication", "default-authentication", "user", "password", "trusted",
        "invalid-trusted", "access-token", "token-factory", "entra-tenant", "mi-tenant",
        "mi-principal", "retry-count", "bool-retry-count", "packet-size", "unknown-option",
        "encryption", "empty-server",
    ],
)
def test_invalid_combinations_fail_before_provider_or_io(silent_listener, options, arguments):
    listener, address = silent_listener

    class ForbiddenProvider:
        def get_token(self, scope):
            raise AssertionError("token provider reached")

        async def close(self):
            raise AssertionError("caller-owned provider closed")

    async def run():
        context = {"server": address, "database": "master", "encryption": "Optional"}
        context.update(options)
        async with provider_pool(acquire_timeout=1) as active:
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(context, active, ForbiddenProvider(), **arguments)
            try:
                accepted, _ = await asyncio.wait_for(
                    asyncio.get_running_loop().sock_accept(listener), 0.25
                )
            except asyncio.TimeoutError:
                pass
            else:
                accepted.close()
                pytest.fail("invalid pooled provider configuration opened a socket")

    asyncio.run(run())


def test_provider_without_get_token_is_rejected_before_io(silent_listener):
    listener, address = silent_listener

    async def run():
        async with provider_pool(acquire_timeout=1) as active:
            with pytest.raises(mssql_py_core.InterfaceError, match="get_token"):
                await pooled_connect({"server": address}, active, object())

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "host",
    [
        "x.database.chinacloudapi.cn",
        "tcp:x.database.usgovcloudapi.net,1433",
        "X.Database.ChinaCloudAPI.cn.",
    ],
)
def test_non_public_server_fails_before_provider_or_io(context, server, host, disabled):
    async def run():
        provider = Provider()
        async with provider_pool() as active:
            if disabled:
                active.disable()
            # The pooled built-in modes map this guard the same way after FEDAUTHINFO.
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect({**context, "server": host}, active, provider)
            assert caught.value.pool_reason == "PoolError"
            assert isinstance(caught.value.__cause__, ValueError)
            assert "Azure Public SQL scope" in str(caught.value.__cause__)
            assert provider.scopes == []
            assert server.connection_count() == 0

            # Nothing was admitted, so a public target still connects.
            connection = await pooled_connect(context, active, provider)
            await connection.close()
        assert provider.scopes == [SCOPE]
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def _raise_private_failure():
    try:
        raise RuntimeError("private-provider-inner-diagnostic " + LATE_TOKEN)
    except RuntimeError as cause:
        error = ValueError("private-provider-outer-diagnostic")
        if hasattr(error, "add_note"):
            error.add_note("private-provider-note")
        raise error from cause


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize("failure", ["raise", "token-property", "expiry-property"])
def test_provider_failure_redacts_the_complete_chain_and_logs(context, server, disabled, failure):
    records = []

    class Capture:
        # The py-core logger bridge calls py_core_log for each native event.
        def py_core_log(self, level, message, module, line):
            records.append(f"{level} {module}:{line} {message}")

    logger = Capture()

    async def token(instance):
        if failure == "raise":
            _raise_private_failure()

        class Result:
            @property
            def token(self):
                if failure == "token-property":
                    _raise_private_failure()
                return LATE_TOKEN

            @property
            def expires_on(self):
                _raise_private_failure()

        return Result()

    async def run():
        provider = Provider(hook=token)
        async with provider_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active, provider, python_logger=logger)
            rendered = "".join(traceback.format_exception(caught.value))
            for sentinel in ("private-provider-", LATE_TOKEN):
                assert sentinel not in rendered
                assert not any(sentinel in record for record in records)
            assert isinstance(caught.value.__cause__, RuntimeError)
            assert str(caught.value.__cause__) == "Async Entra credential provider failed"
            assert caught.value.__cause__.__cause__ is None
            assert records
            assert server.connection_count() == 0

            # Capacity is restored and no other identity was attempted.
            provider.hook = None
            provider.tokens = [FOLLOW_UP_TOKEN]
            connection = await pooled_connect(context, active, provider)
            await connection.close()
        assert provider.close_calls == 0
        assert received_tokens(server) == [FOLLOW_UP_TOKEN]

    asyncio.run(run())


@pytest.mark.parametrize("result", [None, "", 7])
def test_invalid_token_result_keeps_the_controlled_validation_cause(context, server, result):
    async def token(instance):
        return SimpleNamespace(token=result)

    async def run():
        async with provider_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active, Provider(hook=token))
        assert isinstance(caught.value.__cause__, (TypeError, ValueError))
        assert "Async token provider" in str(caught.value.__cause__)
        assert server.connection_count() == 0

    asyncio.run(run())


def test_provider_cancellation_remains_cancellation(context, server):
    async def token(instance):
        raise asyncio.CancelledError

    async def run():
        async with provider_pool() as active:
            with pytest.raises(asyncio.CancelledError):
                await pooled_connect(context, active, Provider(hook=token))
        assert server.connection_count() == 0

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_resolution_never_uses_a_late_token_and_restores_capacity(
    context, server, interrupt
):
    async def run():
        settled = asyncio.Event()

        async def late(instance):
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                # Suppressing cancellation still cannot publish this token.
                return token_result(LATE_TOKEN)
            finally:
                settled.set()

        provider = Provider(hook=late)
        async with provider_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(pooled_connect(context, active, provider))
            await asyncio.wait_for(provider.started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            else:
                with pytest.raises(mssql_py_core.OperationalError) as caught:
                    await asyncio.wait_for(future, 5)
                assert caught.value.pool_reason == "AcquireTimeout"
                assert "ResolveToken" in str(caught.value)
            await asyncio.wait_for(settled.wait(), 5)
            await asyncio.sleep(0.1)

            provider.hook = None
            provider.tokens = [FOLLOW_UP_TOKEN]
            connection = await asyncio.wait_for(pooled_connect(context, active, provider), 5)
            await select_one(connection)
            await connection.close()
        assert not server.has_received_token(LATE_TOKEN)
        assert received_tokens(server) == [FOLLOW_UP_TOKEN]
        assert provider.close_calls == 0

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_open_restores_capacity_without_another_provider_call(
    silent_listener, interrupt
):
    listener, address = silent_listener

    async def run():
        provider = Provider()
        context = {"server": address, "database": "master", "encryption": "Optional"}
        loop = asyncio.get_running_loop()
        async with provider_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(pooled_connect(context, active, provider))
            accepted, _ = await asyncio.wait_for(loop.sock_accept(listener), 5)
            try:
                assert provider.scopes == [SCOPE]
                if interrupt == "cancel":
                    future.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await future
                else:
                    with pytest.raises(mssql_py_core.OperationalError) as caught:
                        await asyncio.wait_for(future, 5)
                    assert caught.value.pool_reason == "AcquireTimeout"
                    assert "Open" in str(caught.value)
                # The interrupted open released its transport.
                await asyncio.wait_for(wait_for_peer_close(accepted), 5)
            finally:
                accepted.close()

            # max_size=1: a leaked slot would time out waiting, not while opening.
            with pytest.raises(mssql_py_core.OperationalError) as follow_up:
                await pooled_connect(context, active, provider, acquire_timeout=0.5)
            assert follow_up.value.pool_reason == "AcquireTimeout"
            assert "Open" in str(follow_up.value)
        assert provider.scopes == [SCOPE] * 2
        assert provider.close_calls == 0

    asyncio.run(run())


def test_idle_client_holds_no_provider_or_caller_context(context, server):
    async def run():
        marker = contextvars.ContextVar("pooled-provider-context")

        class Witness:
            pass

        references = {}

        async def first_connect(active):
            witness = Witness()
            references["context"] = weakref.ref(witness)
            marker.set(witness)
            provider = Provider()
            references["provider"] = weakref.ref(provider)
            connection = await pooled_connect(context, active, provider)
            await select_one(connection)
            await connection.close()

        async with provider_pool() as active:
            await asyncio.create_task(first_connect(active))
            for _ in range(20):
                gc.collect()
                if references["provider"]() is None and references["context"]() is None:
                    break
                await asyncio.sleep(0)
            assert references["provider"]() is None
            assert references["context"]() is None

            # The idle session is still pooled and reused by an equal token.
            connection = await pooled_connect(context, active, Provider())
            await connection.close()
        assert server.connection_count() == 1

    asyncio.run(run())


def test_concurrent_same_token_connects_respect_max_size_and_reuse(context, server):
    # Python cannot observe native queue registration, and a waiter's provider
    # call precedes it, so this case checks capacity and reuse only. Waiter order
    # is covered deterministically in Rust by
    # pool::manager::tests::queue_limit_counts_queued_not_assigned_grants_and_preserves_fifo,
    # pool::manager::tests::exact_token_retirement_preserves_fifo_and_max_waiting and
    # pool::fit::cancellation_before_and_after_assignment_preserves_fifo.
    async def run():
        provider = Provider()
        completed = []
        active_sessions = 0
        peak_sessions = 0
        async with provider_pool(max_size=1) as active:
            holder = await pooled_connect(context, active, provider)
            active_sessions = peak_sessions = 1

            async def borrow(index):
                nonlocal active_sessions, peak_sessions
                connection = await pooled_connect(context, active, provider)
                active_sessions += 1
                peak_sessions = max(peak_sessions, active_sessions)
                try:
                    await select_one(connection)
                finally:
                    active_sessions -= 1
                    await connection.close()
                completed.append(index)

            tasks = [asyncio.create_task(borrow(index)) for index in range(3)]
            try:
                await wait_for_provider_calls(provider, 4, tasks)
            except BaseException:
                await holder.close()
                raise
            assert completed == []
            active_sessions -= 1
            await holder.close()
            await asyncio.wait_for(asyncio.gather(*tasks), 10)

        assert sorted(completed) == [0, 1, 2]
        assert peak_sessions == 1
        assert provider.scopes == [SCOPE] * 4
        assert server.connection_count() == 1

    asyncio.run(run())


def test_pool_close_waits_for_a_cancelled_provider_task(context, server):
    async def run():
        release = asyncio.Event()
        settled = asyncio.Event()

        async def stubborn(instance):
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                await release.wait()
                return token_result(LATE_TOKEN)
            finally:
                settled.set()

        provider = Provider(hook=stubborn)
        active = provider_pool(shutdown_timeout=0.3)
        future = asyncio.ensure_future(pooled_connect(context, active, provider))
        await asyncio.wait_for(provider.started.wait(), 5)
        future.cancel()
        with pytest.raises(asyncio.CancelledError):
            await future
        with pytest.raises(mssql_py_core.OperationalError) as caught:
            await active.aclose()
        assert caught.value.pool_reason == "ShutdownTimeout"
        assert not settled.is_set()
        release.set()
        await asyncio.wait_for(settled.wait(), 5)
        await asyncio.wait_for(active.aclose(), 5)
        assert not server.has_received_token(LATE_TOKEN)
        assert provider.close_calls == 0

    asyncio.run(run())
