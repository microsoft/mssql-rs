# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Caller-supplied raw access tokens through the private async pool.

A raw token is an already-resolved exact token: it keys the pool by its
fingerprint, carries unknown expiry and is never refreshed. Tokens are
synthetic and the mock server uses plaintext loopback TCP, so these cover
native keying, validation and redaction, not TLS or a real Entra identity.
"""

import asyncio
import socket
import time
import traceback
import warnings
from types import SimpleNamespace

import mssql_py_core
import pytest

try:
    import mssql_mock_tds
except ImportError:
    mssql_mock_tds = None


FIRST_TOKEN = "pooled-raw-token-first-0000000000000000"
SECOND_TOKEN = "pooled-raw-token-second-000000000000000"
CLIENT_ID = "11111111-2222-3333-4444-555555555555"


def raw_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def connect(context, token, pool=None, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            dict(context, access_token=token), autocommit=True, pool=pool, **kwargs
        )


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


async def hold_while_waiting(tasks, duration):
    """Gives waiters a bounded window while capacity is held, failing fast with a
    task's error and failing if any waiter was granted a session early."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + duration
    while loop.time() < deadline:
        done = next((task for task in tasks if task.done()), None)
        if done is not None:
            for task in tasks:
                task.cancel()
            if done.cancelled() or done.exception():
                done.result()
            pytest.fail("a waiter completed while max_size capacity was checked out")
        await asyncio.sleep(0.01)


def received_tokens(server):
    return [info.access_token for info in server.get_connections()]


def assert_token_not_leaked(error, token):
    """Checks the formatted traceback for ``FIRST_TOKEN`` and for the supplied
    token as text (which also covers a bytes repr) and as hex."""
    rendered = "".join(traceback.format_exception(error))
    forms = {FIRST_TOKEN, FIRST_TOKEN.encode().hex()}
    if isinstance(token, str) and token:
        token = token.encode()
    if isinstance(token, bytes) and token:
        forms |= {token.decode("utf-8", "replace"), token.hex()}
    for form in forms:
        assert form not in rendered


async def assert_no_connection_attempt(listener):
    try:
        accepted, _ = await asyncio.wait_for(
            asyncio.get_running_loop().sock_accept(listener), 0.25
        )
    except asyncio.TimeoutError:
        return
    accepted.close()
    pytest.fail("invalid raw-token configuration opened a socket")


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
    """Accepts TCP but never answers, so a physical open stalls."""
    loopback = "127.0.0.1"  # DevSkim: ignore DS162092 -- loopback-only stalled server
    listener = socket.socket()
    listener.bind((loopback, 0))
    listener.listen()
    listener.setblocking(False)
    try:
        yield listener, f"tcp:{loopback},{listener.getsockname()[1]}"
    finally:
        listener.close()


def test_capability_flag_is_independent_of_other_auth_versions():
    assert mssql_py_core._ASYNC_POOL_RAW_TOKEN_VERSION == 1
    assert mssql_py_core._ASYNC_POOL_TOKEN_PROVIDER_VERSION == 1


def test_same_token_reuses_one_session(context, server):
    async def run():
        async with raw_pool() as active:
            for _ in range(3):
                connection = await connect(context, FIRST_TOKEN, active)
                await select_one(connection)
                await connection.close()
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_different_tokens_never_share_a_session(context, server):
    async def run():
        async with raw_pool() as active:
            for token in (FIRST_TOKEN, SECOND_TOKEN, SECOND_TOKEN, FIRST_TOKEN):
                connection = await connect(context, token, active)
                await select_one(connection)
                await connection.close()
        # Rotation retires the previous settled generation of the same family.
        assert received_tokens(server) == [FIRST_TOKEN, SECOND_TOKEN, FIRST_TOKEN]

    asyncio.run(run())


def test_physical_options_still_partition_a_token(context, server):
    async def run():
        async with raw_pool() as active:
            for options in (context, dict(context, database="other"), context):
                connection = await connect(options, FIRST_TOKEN, active)
                await connection.close()
        assert server.connection_count() == 2

    asyncio.run(run())


def test_unknown_expiry_is_keyed_apart_from_known_provider_expiry(context, server):
    class Provider:
        def __init__(self, expires_on):
            self.expires_on = expires_on

        async def get_token(self, scope):
            if self.expires_on is None:
                return SimpleNamespace(token=FIRST_TOKEN)
            return SimpleNamespace(token=FIRST_TOKEN, expires_on=self.expires_on)

    def provider_connect(active, provider):
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            return mssql_py_core.PyAsyncConnection.connect(
                context, autocommit=True, pool=active, token_provider=provider
            )

    async def run():
        async with raw_pool() as active:
            connection = await connect(context, FIRST_TOKEN, active)
            await connection.close()
            # The same opaque token with unknown expiry is the same exact-token key.
            connection = await provider_connect(active, Provider(None))
            await connection.close()
            assert server.connection_count() == 1
            # Known expiry is a different key in the same family.
            connection = await provider_connect(active, Provider(int(time.time()) + 3600))
            await connection.close()
            assert server.connection_count() == 2
            # Unknown expiry is never refreshed or treated as expired on reuse.
            connection = await connect(context, FIRST_TOKEN, active)
            await select_one(connection)
            await connection.close()
        assert received_tokens(server) == [FIRST_TOKEN] * 3

    asyncio.run(run())


def test_disabled_admission_opens_directly_with_the_frozen_token(context, server):
    async def run():
        async with raw_pool() as active:
            active.disable()
            for _ in range(2):
                connection = await connect(context, FIRST_TOKEN, active)
                await select_one(connection)
                await connection.close()
        assert received_tokens(server) == [FIRST_TOKEN] * 2

    asyncio.run(run())


def test_direct_connect_sends_the_plain_token(context, server):
    async def run():
        for token in (FIRST_TOKEN, "jwt-\u00e9-\U0001f511-utf16"):
            connection = await connect(context, token)
            await select_one(connection)
            await connection.close()
        assert received_tokens(server) == [FIRST_TOKEN, "jwt-\u00e9-\U0001f511-utf16"]

    asyncio.run(run())


class ForbiddenProvider:
    def get_token(self, scope):
        raise AssertionError("token provider reached")


@pytest.mark.parametrize("pooled", [True, False], ids=["pooled", "direct"])
@pytest.mark.parametrize(
    "options,arguments",
    [
        ({"authentication": "ActiveDirectoryMSI"}, {}),
        ({"authentication": "SqlPassword"}, {}),
        ({"user_name": "user"}, {}),
        ({"password": "dummy-password"}, {}),
        ({"trusted_connection": "Yes"}, {}),
        ({"trusted_connection": "maybe"}, {}),
        ({"entra_id_token_factory": lambda *args: b""}, {}),
        ({}, {"token_provider": ForbiddenProvider()}),
        ({}, {"managed_identity_tenant": "test-tenant"}),
        ({}, {"entra_tenant": "test-tenant"}),
        ({}, {"managed_identity_principal_id": CLIENT_ID}),
        ({"access_token": ""}, {}),
        ({"access_token": 5}, {}),
        ({"access_token": FIRST_TOKEN.encode()}, {}),
    ],
    ids=[
        "authentication", "sql-password-mode", "user", "password", "trusted",
        "invalid-trusted", "token-factory", "token-provider", "mi-tenant", "entra-tenant",
        "mi-principal",
        "empty-token", "non-string-token", "bytes-token",
    ],
)
def test_invalid_combinations_fail_before_io_without_the_token(
    silent_listener, options, arguments, pooled
):
    listener, address = silent_listener

    async def run():
        context = {"server": address, "database": "master", "encryption": "Optional"}
        extra = dict(options)
        token = extra.pop("access_token", FIRST_TOKEN)
        context.update(extra)
        async with raw_pool(acquire_timeout=1) as active:
            with pytest.raises(mssql_py_core.InterfaceError) as caught:
                await connect(context, token, active if pooled else None, **arguments)
            assert_token_not_leaked(caught.value, token)
            await assert_no_connection_attempt(listener)

    asyncio.run(run())


@pytest.mark.parametrize(
    "options",
    [{"connect_retry_count": 1}, {"packet_size": 100}, {"unsupported": "value"}, {"server": ""}],
    ids=["retry-count", "packet-size", "unknown-option", "empty-server"],
)
def test_unsupported_pooled_options_fail_before_io(silent_listener, options):
    listener, address = silent_listener

    async def run():
        context = {"server": address, "encryption": "Optional", **options}
        async with raw_pool(acquire_timeout=1) as active:
            with pytest.raises(mssql_py_core.InterfaceError) as caught:
                await connect(context, FIRST_TOKEN, active)
            assert_token_not_leaked(caught.value, FIRST_TOKEN)
            await assert_no_connection_attempt(listener)

    asyncio.run(run())


class CapturingLogger:
    """The py-core logger bridge calls ``py_core_log`` for each native event."""

    def __init__(self):
        self.records = []

    def py_core_log(self, level, message, module, line):
        self.records.append(f"{level} {module}:{line} {message}")


def test_token_never_reaches_logs(context, server):
    logger = CapturingLogger()
    records = logger.records

    async def run():
        async with raw_pool() as active:
            for pool in (active, active, None):
                connection = await connect(context, FIRST_TOKEN, pool, python_logger=logger)
                await select_one(connection)
                await connection.close()
            with pytest.raises(mssql_py_core.InterfaceError):
                await connect(
                    dict(context, user_name="user"), FIRST_TOKEN, active, python_logger=logger
                )
        assert records
        assert not any(FIRST_TOKEN in record for record in records)

    asyncio.run(run())


@pytest.mark.parametrize("interrupt", ["cancel", "timeout"])
def test_interrupted_open_restores_capacity(silent_listener, interrupt):
    listener, address = silent_listener

    async def run():
        context = {"server": address, "database": "master", "encryption": "Optional"}
        loop = asyncio.get_running_loop()
        async with raw_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(connect(context, FIRST_TOKEN, active))
            accepted, _ = await asyncio.wait_for(loop.sock_accept(listener), 5)
            try:
                if interrupt == "cancel":
                    future.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await future
                else:
                    with pytest.raises(mssql_py_core.OperationalError) as caught:
                        await asyncio.wait_for(future, 5)
                    assert caught.value.pool_reason == "AcquireTimeout"
                    assert "Open" in str(caught.value)
                    assert FIRST_TOKEN not in "".join(traceback.format_exception(caught.value))
                await asyncio.wait_for(wait_for_peer_close(accepted), 5)
            finally:
                accepted.close()

            # max_size=1: a leaked slot would time out waiting, not while opening.
            with pytest.raises(mssql_py_core.OperationalError) as follow_up:
                await connect(context, FIRST_TOKEN, active, acquire_timeout=0.5)
            assert follow_up.value.pool_reason == "AcquireTimeout"
            assert "Open" in str(follow_up.value)

    asyncio.run(run())


def test_concurrent_same_token_connects_respect_max_size_and_reuse(context, server):
    # Python cannot observe native queue registration, so this case checks
    # capacity and reuse only. Waiter order is covered deterministically in Rust by
    # pool::manager::tests::queue_limit_counts_queued_not_assigned_grants_and_preserves_fifo,
    # pool::manager::tests::exact_token_retirement_preserves_fifo_and_max_waiting and
    # pool::fit::cancellation_before_and_after_assignment_preserves_fifo.
    async def run():
        completed = []
        active_sessions = 0
        peak_sessions = 0
        async with raw_pool(max_size=1) as active:
            holder = await connect(context, FIRST_TOKEN, active)
            active_sessions = peak_sessions = 1

            async def borrow(index):
                nonlocal active_sessions, peak_sessions
                connection = await connect(context, FIRST_TOKEN, active)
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
                await hold_while_waiting(tasks, 0.3)
            except BaseException:
                await holder.close()
                raise
            assert completed == []
            active_sessions -= 1
            await holder.close()
            await asyncio.wait_for(asyncio.gather(*tasks), 10)

        assert sorted(completed) == [0, 1, 2]
        assert peak_sessions == 1
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_caller_dictionary_is_not_mutated(context, server):
    async def run():
        options = dict(context, access_token=FIRST_TOKEN)
        snapshot = dict(options)
        async with raw_pool() as active:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", FutureWarning)
                connection = await mssql_py_core.PyAsyncConnection.connect(
                    options, autocommit=True, pool=active
                )
            await connection.close()
        assert options == snapshot
        assert received_tokens(server) == [FIRST_TOKEN]

    asyncio.run(run())


def test_national_cloud_host_is_not_rejected_for_a_raw_token():
    # The driver requests no scope for a raw token, so the Azure Public guard
    # for pooled token providers does not apply; the call is admitted.
    async def run():
        context = {"server": "tcp:raw-token-guard.database.chinacloudapi.cn,1433"}
        async with raw_pool() as active:
            future = connect(context, FIRST_TOKEN, active)
            future.cancel()
            with pytest.raises(asyncio.CancelledError):
                await future

    asyncio.run(run())
