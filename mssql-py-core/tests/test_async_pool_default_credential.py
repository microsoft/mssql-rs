# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Pooled ActiveDirectoryDefault through the private async pool.

The azure.identity.aio DefaultAzureCredential is replaced with a synthetic
credential and the mock server uses plaintext loopback TCP, so these cover native
exact-token keying, driver-owned credential lifetime and cancellation, not TLS or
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
TENANT = "tenant.example"
FIRST_TOKEN = "pooled-default-token-first-00000000000"
SECOND_TOKEN = "pooled-default-token-second-0000000000"
FOLLOW_UP_TOKEN = "pooled-default-token-follow-up-0000000"
LATE_TOKEN = "pooled-default-token-late-000000000000"


def default_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def default_connect(context, pool, *, tenant=TENANT, **kwargs):
    if tenant is not None:
        kwargs["entra_tenant"] = tenant
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, **kwargs
        )


def token_result(token, expires_in=3600):
    return SimpleNamespace(token=token, expires_on=int(time.time()) + expires_in)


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


async def settle(predicate, attempts=50):
    for _ in range(attempts):
        if predicate():
            return
        await asyncio.sleep(0.02)


async def hold_while_waiting(tasks, duration, ready=None, ready_timeout=10):
    """Holds capacity until ``ready()`` (bounded by ``ready_timeout``) and then for
    ``duration``, failing fast with a task's error and failing if any waiter was
    granted a session early or ``ready()`` never held."""
    loop = asyncio.get_running_loop()

    def check_early_completion():
        done = next((task for task in tasks if task.done()), None)
        if done is not None:
            for task in tasks:
                task.cancel()
            if done.cancelled() or done.exception():
                done.result()
            pytest.fail("a waiter completed while max_size capacity was checked out")

    if ready is not None:
        deadline = loop.time() + ready_timeout
        while not ready():
            check_early_completion()
            if loop.time() >= deadline:
                for task in tasks:
                    task.cancel()
                pytest.fail("waiters did not resolve tokens while capacity was checked out")
            await asyncio.sleep(0.01)
    deadline = loop.time() + duration
    while loop.time() < deadline:
        check_early_completion()
        await asyncio.sleep(0.01)


def received_tokens(server):
    return [info.access_token for info in server.get_connections()]


class Sdk:
    """Replaces DefaultAzureCredential and records every driver-owned instance."""

    def __init__(self, tokens=(FIRST_TOKEN,)):
        self.tokens = list(tokens)
        self.instances = []
        self.resolved = 0
        self.get_hook = None
        self.close_hook = None
        self.constructed = asyncio.Event()
        self.started = asyncio.Event()

    def next_token(self):
        return self.tokens[min(len(self.instances), len(self.tokens) - 1)]

    def __call__(self, **kwargs):
        sdk = self
        token = self.next_token()

        class Credential:
            def __init__(self):
                self.kwargs = kwargs
                self.loop = asyncio.get_running_loop()
                self.token = token
                self.calls = []
                self.close_calls = 0
                self.close_finished = False

            async def get_token(self, *scopes, **options):
                assert asyncio.get_running_loop() is self.loop
                self.calls.append((scopes, options))
                sdk.started.set()
                if sdk.get_hook is not None:
                    result = await sdk.get_hook(self)
                else:
                    await asyncio.sleep(0)
                    result = token_result(self.token)
                sdk.resolved += 1
                return result

            async def close(self):
                assert asyncio.get_running_loop() is self.loop
                self.close_calls += 1
                try:
                    if sdk.close_hook is not None:
                        await sdk.close_hook(self)
                finally:
                    self.close_finished = True

        credential = Credential()
        self.instances.append(credential)
        self.constructed.set()
        return credential


@pytest.fixture
def sdk(monkeypatch):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    state = Sdk()
    monkeypatch.setattr(aio, "DefaultAzureCredential", state)
    return state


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


def default_context(address):
    return {
        "server": address,
        "database": "master",
        "authentication": "ActiveDirectoryDefault",
        "encryption": "Optional",
    }


@pytest.fixture
def context(server):
    return default_context(server.sql_address)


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


def assert_closed_once(sdk):
    assert sdk.instances
    for credential in sdk.instances:
        assert credential.close_calls == 1
        assert credential.close_finished


def test_capability_flag_is_independent_of_other_versions():
    assert mssql_py_core._ASYNC_POOL_DEFAULT_VERSION == 1
    assert mssql_py_core._ASYNC_POOL_TOKEN_PROVIDER_VERSION == 1
    assert mssql_py_core._ASYNC_POOL_AUTH_VERSION == 2


def test_same_token_reuses_one_session_with_one_owned_credential_per_connect(
    context, server, sdk
):
    async def run():
        marker = contextvars.ContextVar("pooled-default-caller")
        observed = []
        loop = asyncio.get_running_loop()

        async def token(credential):
            observed.append(marker.get())
            assert asyncio.get_running_loop() is loop
            return token_result(credential.token)

        sdk.get_hook = token
        async with default_pool() as active:
            for caller in ("first", "hit", "second-hit"):
                marker.set(caller)
                connection = await default_connect(context, active, tenant="Tenant.Example")
                await select_one(connection)
                await connection.close()

        assert observed == ["first", "hit", "second-hit"]
        assert len(sdk.instances) == 3
        for credential in sdk.instances:
            assert credential.kwargs == {"authority": "login.microsoftonline.com"}
            assert credential.loop is loop
            # The trusted tenant is requested before lookup; FEDAUTHINFO never chooses it.
            assert credential.calls == [((SCOPE,), {"tenant_id": TENANT})]
        assert_closed_once(sdk)
        assert server.connection_count() == 1
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_rotation_opens_a_new_session_and_never_reuses_another_tokens_session(
    context, server, sdk
):
    async def run():
        sdk.tokens = [FIRST_TOKEN, SECOND_TOKEN, SECOND_TOKEN, FIRST_TOKEN]
        async with default_pool() as active:
            for _ in range(4):
                connection = await default_connect(context, active)
                await select_one(connection)
                await connection.close()

        assert len(sdk.instances) == 4
        assert_closed_once(sdk)
        # Default may switch identities, so the key follows the exact token and
        # rotation retires the previous settled generation of the same family.
        assert received_tokens(server) == [FIRST_TOKEN, SECOND_TOKEN, FIRST_TOKEN]

    asyncio.run(run())


def test_new_token_per_credential_logs_in_every_connect_and_retires_the_idle_session(
    context, server, sdk
):
    # Models a Default source whose token cache lives only in the credential
    # instance: every driver-owned credential returns a token no earlier one did.
    tokens = [f"pooled-default-token-instance-{index}-0000000000" for index in range(4)]
    messages = []

    class Logger:
        def py_core_log(self, level, message, _module, _line):
            messages.append((level, message))

    def transports_closed():
        return [info.transport_closed for info in server.get_connections()]

    async def run():
        sdk.tokens = tokens
        # max_size is per key, so an idle old-token session never blocks the new
        # token; retirement is observed directly as the server-side transport close.
        async with default_pool(max_size=1, acquire_timeout=5) as active:
            for index, token in enumerate(tokens):
                connection = await default_connect(context, active, python_logger=Logger())
                await select_one(connection)
                await connection.close()
                assert server.connection_count() == index + 1
                assert received_tokens(server)[-1] == token
                expected = [True] * index + [False]
                await settle(lambda: transports_closed() == expected)
                assert transports_closed() == expected

        assert len(sdk.instances) == len(tokens)
        assert [credential.token for credential in sdk.instances] == tokens
        for credential in sdk.instances:
            assert credential.calls == [((SCOPE,), {"tenant_id": TENANT})]
        assert_closed_once(sdk)
        assert received_tokens(server) == tokens

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        asyncio.run(run())
    # Repeated logins and retirement are silent: no warning and no error.
    assert [str(warning.message) for warning in caught] == []
    assert [message for level, message in messages if level >= 30] == []


def test_disabled_admission_opens_directly_with_one_credential_per_connect(
    context, server, sdk
):
    async def run():
        async with default_pool() as active:
            active.disable()
            for _ in range(2):
                connection = await default_connect(context, active)
                await select_one(connection)
                await connection.close()
        assert len(sdk.instances) == 2
        assert_closed_once(sdk)
        assert server.connection_count() == 2

    asyncio.run(run())


@pytest.mark.parametrize(
    "options,arguments",
    [
        ({}, {"tenant": None}),
        ({}, {"tenant": ""}),
        ({}, {"tenant": "common"}),
        ({}, {"tenant": "Organizations"}),
        ({}, {"tenant": "consumers"}),
        ({}, {"tenant": "tenant/other"}),
        ({}, {"tenant": None, "managed_identity_tenant": TENANT}),
        ({}, {"managed_identity_tenant": TENANT}),
        ({}, {"managed_identity_principal_id": "31111111-2222-3333-4444-555555555555"}),
        ({"user_name": "11111111-2222-3333-4444-555555555555"}, {}),
        ({"password": "default-credential-password"}, {}),
        ({"access_token": "raw-token"}, {}),
        ({"trusted_connection": "Yes"}, {}),
        ({"connect_retry_count": 1}, {}),
        ({"mars_enabled": True}, {}),
        ({}, {"token_provider": "provider"}),
        ({}, {"tenant": None, "token_provider": "provider"}),
    ],
    ids=[
        "missing-tenant", "empty-tenant", "common", "organizations", "consumers",
        "path-tenant", "mi-tenant-alias", "both-tenants", "mi-principal", "user", "password",
        "access-token", "trusted", "retry-count", "mars", "provider-and-tenant",
        "provider-only",
    ],
)
@pytest.mark.parametrize("disabled", [False, True])
def test_invalid_combinations_fail_before_credentials_or_io(
    silent_listener, sdk, options, arguments, disabled
):
    listener, address = silent_listener

    class ForbiddenProvider:
        def get_token(self, scope):
            raise AssertionError("token provider reached")

    async def run():
        context = default_context(address)
        context.update(options)
        kwargs = dict(arguments)
        if kwargs.get("token_provider") == "provider":
            kwargs["token_provider"] = ForbiddenProvider()
        async with default_pool(acquire_timeout=1) as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.InterfaceError):
                await default_connect(context, active, **kwargs)
            try:
                accepted, _ = await asyncio.wait_for(
                    asyncio.get_running_loop().sock_accept(listener), 0.25
                )
            except asyncio.TimeoutError:
                pass
            else:
                accepted.close()
                pytest.fail("invalid pooled Default configuration opened a socket")
        assert not sdk.instances

    asyncio.run(run())


@pytest.mark.parametrize("count", [1, 255])
@pytest.mark.parametrize("disabled", [False, True])
def test_nonzero_retry_count_fails_before_credentials_or_io(silent_listener, sdk, count, disabled):
    # Pooled Default is never recovered, since recovery would need a fresh credential.
    listener, address = silent_listener

    async def run():
        context = {**default_context(address), "connect_retry_count": count}
        async with default_pool(acquire_timeout=1) as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.InterfaceError, match="require connect_retry_count=0"):
                await default_connect(context, active)
            try:
                accepted, _ = await asyncio.wait_for(
                    asyncio.get_running_loop().sock_accept(listener), 0.25
                )
            except asyncio.TimeoutError:
                pass
            else:
                accepted.close()
                pytest.fail("a nonzero pooled Default retry count opened a socket")
        assert not sdk.instances

    asyncio.run(run())


def test_omitted_retry_count_means_zero_and_connects(context, server, sdk):
    async def run():
        async with default_pool() as active:
            for options in ({}, {"connect_retry_count": 0}):
                connection = await default_connect({**context, **options}, active)
                await select_one(connection)
                await connection.close()
        # Omission and an explicit 0 share the key, so the session is reused.
        assert server.connection_count() == 1
        assert received_tokens(server) == [FIRST_TOKEN]
        assert not any(info.recovery_login for info in server.get_connections())
        assert len(sdk.instances) == 2
        assert_closed_once(sdk)

    asyncio.run(run())


def test_tenant_requires_the_private_pool_and_direct_default_is_unchanged(server, sdk):
    async def run():
        context = default_context(server.sql_address)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            with pytest.raises(mssql_py_core.InterfaceError, match="private async pool"):
                await mssql_py_core.PyAsyncConnection.connect(context, entra_tenant=TENANT)
            assert not sdk.instances

            # Direct Default still requests the server's validated FEDAUTHINFO tenant.
            connection = await mssql_py_core.PyAsyncConnection.connect(context)
        await connection.close()
        assert len(sdk.instances) == 1
        assert sdk.instances[0].calls == [((SCOPE,), {"tenant_id": "test-tenant"})]
        assert_closed_once(sdk)

    asyncio.run(run())


def _raise_private_failure():
    try:
        raise RuntimeError("private-default-inner-diagnostic " + LATE_TOKEN)
    except RuntimeError as cause:
        error = ValueError("private-default-outer-diagnostic")
        if hasattr(error, "add_note"):
            error.add_note("private-default-note")
        raise error from cause


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "failure",
    ["get-token", "constructor", "close", "token-property", "expiry-property", "spoofed"],
)
def test_credential_failure_redacts_the_complete_chain_and_logs(
    context, server, sdk, monkeypatch, disabled, failure
):
    aio = pytest.importorskip("azure.identity.aio")
    messages = []

    class Logger:
        def py_core_log(self, _level, message, _module, _line):
            messages.append(message)

    async def token(credential):
        if failure == "get-token":
            _raise_private_failure()
        if failure == "spoofed":
            # A driver-like message from the SDK is still not trusted.
            raise TypeError("Async token provider must return integer expires_on")
        if failure in ("token-property", "expiry-property"):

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
        return token_result(LATE_TOKEN)

    async def close(credential):
        _raise_private_failure()

    async def run():
        sdk.get_hook = token
        if failure == "close":
            sdk.close_hook = close
        if failure == "constructor":

            def construct(**kwargs):
                _raise_private_failure()

            monkeypatch.setattr(aio, "DefaultAzureCredential", construct)

        async with default_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await default_connect(context, active, python_logger=Logger())
            rendered = "".join(traceback.format_exception(caught.value))
            for sentinel in ("private-default-", LATE_TOKEN, "integer expires_on"):
                assert sentinel not in rendered
                assert not any(sentinel in message for message in messages)
            assert isinstance(caught.value.__cause__, RuntimeError)
            assert str(caught.value.__cause__) == "Async Entra credential provider failed"
            assert caught.value.__cause__.__cause__ is None
            assert server.connection_count() == 0
            if failure != "constructor":
                assert_closed_once(sdk)

            # Capacity is restored and no other identity or unpooled path was tried.
            monkeypatch.setattr(aio, "DefaultAzureCredential", sdk)
            sdk.get_hook = None
            sdk.close_hook = None
            sdk.tokens = [FOLLOW_UP_TOKEN]
            connection = await default_connect(context, active)
            await select_one(connection)
            await connection.close()
        assert_closed_once(sdk)
        assert received_tokens(server) == [FOLLOW_UP_TOKEN]

    asyncio.run(run())


@pytest.mark.parametrize(
    "expires_on,cause_type,cause_message",
    [
        (Ellipsis, TypeError, "Async token provider must return integer expires_on"),
        (None, TypeError, "Async token provider must return integer expires_on"),
        (1.5e9, TypeError, "Async token provider must return integer expires_on"),
        (2**100, ValueError, "Async token provider returned invalid expires_on"),
    ],
)
def test_driver_owned_credential_must_report_a_valid_expiry(
    context, server, sdk, expires_on, cause_type, cause_message
):
    async def token(credential):
        if expires_on is Ellipsis:
            return SimpleNamespace(token=credential.token)
        return SimpleNamespace(token=credential.token, expires_on=expires_on)

    async def run():
        sdk.get_hook = token
        async with default_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await default_connect(context, active)
        assert isinstance(caught.value.__cause__, cause_type)
        assert str(caught.value.__cause__) == cause_message
        assert FIRST_TOKEN not in "".join(traceback.format_exception(caught.value))
        assert server.connection_count() == 0
        assert_closed_once(sdk)

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
def test_token_inside_the_refresh_margin_fails_closed(context, server, sdk, disabled):
    async def run():
        async def near_expiry(credential):
            # The default refresh margin is 300 seconds.
            return token_result(credential.token, expires_in=60)

        sdk.get_hook = near_expiry
        async with default_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await default_connect(context, active)
            assert caught.value.pool_reason == "TokenExpired"
            assert FIRST_TOKEN not in "".join(traceback.format_exception(caught.value))
            assert server.connection_count() == 0

            sdk.get_hook = None
            connection = await default_connect(context, active)
            await connection.close()
        assert received_tokens(server) == [FIRST_TOKEN]
        assert_closed_once(sdk)

    asyncio.run(run())


def test_credential_cancellation_remains_cancellation(context, server, sdk):
    async def token(credential):
        raise asyncio.CancelledError

    async def run():
        sdk.get_hook = token
        async with default_pool() as active:
            with pytest.raises(asyncio.CancelledError):
                await default_connect(context, active)
            await settle(lambda: sdk.instances[0].close_finished)
        assert server.connection_count() == 0
        assert_closed_once(sdk)

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_resolution_never_uses_a_late_token_and_restores_capacity(
    context, server, sdk, interrupt
):
    async def run():
        settled = asyncio.Event()

        async def late(credential):
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                # Suppressing cancellation still cannot publish this token.
                return token_result(LATE_TOKEN)
            finally:
                settled.set()

        sdk.get_hook = late
        async with default_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(default_connect(context, active))
            await asyncio.wait_for(sdk.started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            else:
                with pytest.raises(mssql_py_core.OperationalError) as caught:
                    await asyncio.wait_for(future, 5)
                assert caught.value.pool_reason == "AcquireTimeout"
                assert "ResolveToken" in str(caught.value)
                assert LATE_TOKEN not in "".join(traceback.format_exception(caught.value))
            await asyncio.wait_for(settled.wait(), 5)
            await settle(lambda: sdk.instances[0].close_finished)
            assert_closed_once(sdk)

            # max_size=1: a leaked slot would time out instead of connecting.
            sdk.get_hook = None
            sdk.tokens = [FOLLOW_UP_TOKEN]
            connection = await asyncio.wait_for(default_connect(context, active), 5)
            await select_one(connection)
            await connection.close()
        assert not server.has_received_token(LATE_TOKEN)
        assert received_tokens(server) == [FOLLOW_UP_TOKEN]
        assert len(sdk.instances) == 2
        assert_closed_once(sdk)

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_open_restores_capacity_without_another_credential(
    silent_listener, sdk, interrupt
):
    listener, address = silent_listener

    async def run():
        context = default_context(address)
        loop = asyncio.get_running_loop()
        async with default_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(default_connect(context, active))
            accepted, _ = await asyncio.wait_for(loop.sock_accept(listener), 5)
            try:
                # The credential is closed before its token reaches the socket.
                assert len(sdk.instances) == 1
                assert_closed_once(sdk)
                if interrupt == "cancel":
                    future.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await future
                else:
                    with pytest.raises(mssql_py_core.OperationalError) as caught:
                        await asyncio.wait_for(future, 5)
                    assert caught.value.pool_reason == "AcquireTimeout"
                    assert "Open" in str(caught.value)
                await asyncio.wait_for(wait_for_peer_close(accepted), 5)
            finally:
                accepted.close()

            # max_size=1: a leaked slot would time out waiting, not while opening.
            with pytest.raises(mssql_py_core.OperationalError) as follow_up:
                await default_connect(context, active, acquire_timeout=0.5)
            assert follow_up.value.pool_reason == "AcquireTimeout"
            assert "Open" in str(follow_up.value)
        assert len(sdk.instances) == 2
        assert_closed_once(sdk)

    asyncio.run(run())


def test_idle_client_retains_no_credential_or_caller_context(context, server, sdk):
    async def run():
        marker = contextvars.ContextVar("pooled-default-context")

        class Witness:
            pass

        references = {}

        async def first_connect(active):
            witness = Witness()
            references["context"] = weakref.ref(witness)
            marker.set(witness)
            connection = await default_connect(context, active)
            await select_one(connection)
            await connection.close()

        async with default_pool() as active:
            await asyncio.create_task(first_connect(active))
            references["credential"] = weakref.ref(sdk.instances[0])
            sdk.instances.clear()
            for _ in range(20):
                gc.collect()
                if references["credential"]() is None and references["context"]() is None:
                    break
                await asyncio.sleep(0)
            assert references["credential"]() is None
            assert references["context"]() is None

            # The idle session is still pooled and reused by an equal token.
            connection = await default_connect(context, active)
            await connection.close()
        assert server.connection_count() == 1

    asyncio.run(run())


@pytest.mark.parametrize("released", [True, False])
def test_pool_close_waits_for_credential_cleanup_of_a_cancelled_connect(
    context, server, sdk, released
):
    async def run():
        closing = asyncio.Event()
        release_close = asyncio.Event()

        async def token(credential):
            await asyncio.Future()

        async def close(credential):
            closing.set()
            await release_close.wait()

        sdk.get_hook = token
        sdk.close_hook = close
        active = default_pool(shutdown_timeout=2)
        future = asyncio.ensure_future(default_connect(context, active))
        await asyncio.wait_for(sdk.started.wait(), 5)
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
            assert_closed_once(sdk)
        else:
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await asyncio.wait_for(shutdown, 5)
            assert caught.value.pool_reason == "ShutdownTimeout"
            release_close.set()
            await settle(lambda: sdk.instances[0].close_finished)
            await asyncio.wait_for(active.aclose(), 5)
            assert_closed_once(sdk)
        assert server.connection_count() == 0

    asyncio.run(run())


def test_concurrent_connects_respect_max_size_and_reuse(context, server, sdk):
    # Python cannot observe native queue registration, so this case holds capacity
    # until every waiter has resolved its token and then checks capacity and reuse.
    # Waiter order is covered deterministically in Rust by
    # pool::manager::tests::queue_limit_counts_queued_not_assigned_grants_and_preserves_fifo,
    # pool::manager::tests::exact_token_retirement_preserves_fifo_and_max_waiting and
    # pool::fit::cancellation_before_and_after_assignment_preserves_fifo.
    async def run():
        completed = []
        active_sessions = 0
        peak_sessions = 0
        async with default_pool(max_size=1) as active:
            holder = await default_connect(context, active)
            active_sessions = peak_sessions = 1

            async def borrow(index):
                nonlocal active_sessions, peak_sessions
                connection = await default_connect(context, active)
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
                # Token resolution precedes native admission, so the hold covers
                # contenders rather than finishing before any waiter arrives.
                await hold_while_waiting(tasks, 0.3, ready=lambda: sdk.resolved >= 4)
            except BaseException:
                await holder.close()
                raise
            assert completed == []
            active_sessions -= 1
            await holder.close()
            await asyncio.wait_for(asyncio.gather(*tasks), 10)

        assert sorted(completed) == [0, 1, 2]
        assert peak_sessions == 1
        # One driver-owned credential per connect attempt, each requested once and closed once.
        assert len(sdk.instances) == 4
        for credential in sdk.instances:
            assert credential.calls == [((SCOPE,), {"tenant_id": TENANT})]
        assert_closed_once(sdk)
        assert server.connection_count() == 1
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "host", ["x.database.chinacloudapi.cn", "tcp:x.database.usgovcloudapi.net,1433"]
)
def test_non_public_server_fails_before_credentials_or_io(context, server, sdk, host, disabled):
    async def run():
        async with default_pool() as active:
            if disabled:
                active.disable()
            # The same guard and mapping as a pooled token_provider.
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await default_connect({**context, "server": host}, active)
            assert caught.value.pool_reason == "PoolError"
            assert isinstance(caught.value.__cause__, ValueError)
            assert "Azure Public SQL scope" in str(caught.value.__cause__)
            assert not sdk.instances
            assert server.connection_count() == 0

            # Nothing was admitted, so a public target still connects.
            connection = await default_connect(context, active)
            await connection.close()
        assert len(sdk.instances) == 1
        assert_closed_once(sdk)
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())
