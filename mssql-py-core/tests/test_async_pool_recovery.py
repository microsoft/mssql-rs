# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Transparent session recovery on borrowed async pool sessions.

Only SQL password sessions recover. Mock cases use plaintext loopback TDS and
synthetic credentials, not TLS or real Entra. Live cases need a SQL Server login
that may KILL its own sessions.
"""

import asyncio
import contextlib
import time
import warnings
from types import SimpleNamespace
from uuid import uuid4

import mssql_py_core as core
import pytest

try:
    import mssql_mock_tds
except ImportError:
    mssql_mock_tds = None


CLOSING_QUERY = "SELECT 1 AS close_session"
CLIENT_ID = "11111111-2222-3333-4444-555555555555"
TENANT = "test-tenant"


def pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return core._AsyncPool(**settings)


def connect(context, manager, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return core.PyAsyncConnection.connect(context, autocommit=True, pool=manager, **kwargs)


@pytest.fixture
def server():
    if mssql_mock_tds is None:
        pytest.skip("mssql_mock_tds is not installed")
    server = mssql_mock_tds.PyMockTdsServer(port=0, tls=False)
    server.set_session_recovery(True)
    server.set_reset_connection_ack(True)
    server.close_connection_after(CLOSING_QUERY)
    with server:
        yield server


@pytest.fixture
def context(server):
    return {
        "server": server.sql_address,
        "database": "master",
        "user_name": "test-user",
        "password": "test-password",
        "encryption": "Optional",
        "connect_retry_interval": 1,
    }


async def wait_until(condition, timeout=5):
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "condition was not reached"
        await asyncio.sleep(0.01)


async def drop_idle_session(server, connection):
    """Make the server close a borrowed session, its newest login, between requests."""
    cursor = connection.cursor()
    try:
        await cursor.execute(CLOSING_QUERY, use_prepare=False)
        assert await cursor.fetchone() == (1,)
        assert await cursor.fetchone() is None
    finally:
        await cursor.close()
    await wait_until(lambda: server.get_connections()[-1].transport_closed)
    # Let the client observe the closed socket before its next request.
    await asyncio.sleep(0.05)


class Proxy:
    """Loopback TCP relay that can sever, refuse or stall the sessions it carries."""

    def __init__(self, port):
        self.upstream = port
        self.pipes = []
        self.accepted = 0
        self.refusals = 0
        self.refusing = False
        self.stalled = False

    async def __aenter__(self):
        self.server = await asyncio.start_server(self._accept, "127.0.0.1", 0)
        self.address = f"127.0.0.1,{self.server.sockets[0].getsockname()[1]}"
        return self

    async def __aexit__(self, *_):
        self.sever()
        self.server.close()
        await self.server.wait_closed()

    async def _accept(self, reader, writer):
        self.accepted += 1
        if self.refusing or self.refusals:
            self.refusals = max(self.refusals - 1, 0)
            writer.transport.abort()
            return
        upstream_reader, upstream_writer = await asyncio.open_connection("127.0.0.1", self.upstream)
        self.pipes.append((writer, upstream_writer))

        async def relay(source, target, response):
            try:
                while data := await source.read(65536):
                    if not (response and self.stalled):
                        target.write(data)
                        await target.drain()
            except (ConnectionError, OSError):
                pass
            finally:
                target.transport.abort()

        await asyncio.gather(
            relay(reader, upstream_writer, False), relay(upstream_reader, writer, True)
        )

    def sever(self):
        for client, upstream in self.pipes:
            client.transport.abort()
            upstream.transport.abort()
        self.pipes.clear()


def recovery_logins(server):
    return sum(info.recovery_login for info in server.get_connections())


def test_recovery_version_is_exported():
    assert core._ASYNC_POOL_RECOVERY_VERSION == 1


@pytest.mark.parametrize(
    "option",
    [
        {"connect_retry_count": -1},
        {"connect_retry_count": 256},
        {"connect_retry_count": True},
        {"connect_retry_count": "1"},
        {"connect_retry_count": 1.5},
        {"connect_retry_interval": 0},
        {"connect_retry_interval": 61},
        {"connect_retry_interval": False},
    ],
)
@pytest.mark.parametrize("disabled", [False, True])
def test_invalid_recovery_settings_fail_before_io(option, disabled):
    async def run():
        async with pool() as manager:
            if disabled:
                manager.disable()
            with pytest.raises(core.InterfaceError, match="Invalid or unsupported pooled"):
                await connect(
                    {
                        "server": "127.0.0.1,1",
                        "user_name": "test-user",
                        "password": "test-password",
                        **option,
                    },
                    manager,
                )

    asyncio.run(run())


@pytest.mark.parametrize("use_prepare", [False, True])
@pytest.mark.parametrize("count", [None, 1, 3])
def test_borrowed_session_recovers_after_idle_disconnect(server, context, count, use_prepare):
    async def run():
        options = dict(context)
        if count is not None:
            options["connect_retry_count"] = count
        async with pool() as manager:
            connection = await connect(options, manager)
            try:
                cursor = connection.cursor()
                # Prepare first so recovery must invalidate the session-bound handle.
                await cursor.execute("SELECT 1", use_prepare=use_prepare)
                assert await cursor.fetchone() == (1,)
                assert await cursor.fetchone() is None
                # Read the prepared reply's tail so the helper's cursor can run.
                assert await cursor.nextset() is False
                await drop_idle_session(server, connection)
                await cursor.execute("SELECT 1", use_prepare=use_prepare)
                assert await cursor.fetchone() == (1,)
                await cursor.close()
            finally:
                await connection.close()
            assert recovery_logins(server) == 1
            assert server.connection_count() == 2

            # Return drained and reset-acknowledged reuse of the recovered session.
            connection = await connect(options, manager)
            cursor = connection.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await connection.close()
            assert server.connection_count() == 2

    asyncio.run(run())


def test_omitted_retry_settings_recover_with_the_defaults(server, context):
    async def run():
        options = dict(context)
        options.pop("connect_retry_interval")
        async with pool() as manager:
            connection = await connect(options, manager)
            await drop_idle_session(server, connection)
            cursor = connection.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await connection.close()
        assert recovery_logins(server) == 1
        assert server.connection_count() == 2

    asyncio.run(run())


def test_zero_retry_count_disables_recovery_and_discards(server, context):
    async def run():
        options = dict(context, connect_retry_count=0)
        async with pool() as manager:
            connection = await connect(options, manager)
            await drop_idle_session(server, connection)
            cursor = connection.cursor()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
            assert recovery_logins(server) == 0

            replacement = await asyncio.wait_for(connect(options, manager), 5)
            await replacement.close()
            assert server.connection_count() == 2

    asyncio.run(run())


def test_failed_recovery_retires_the_connection_and_releases_capacity(server, context):
    async def run():
        async with pool() as manager:
            connection = await connect(context, manager)
            await drop_idle_session(server, connection)
            # The reconnect login no longer acknowledges recovery, so it is rejected.
            server.set_session_recovery(False)
            cursor = connection.cursor()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
            server.set_session_recovery(True)

            # max_size=1: only a released slot lets this connect proceed.
            replacement = await asyncio.wait_for(connect(context, manager), 5)
            cursor = replacement.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await replacement.close()
            assert all(
                info.request_count == 0 for info in server.get_connections() if info.recovery_login
            )

    asyncio.run(run())


def test_open_transaction_is_not_recovered(server, context):
    async def run():
        async with pool() as manager:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", FutureWarning)
                connection = await core.PyAsyncConnection.connect(
                    context, autocommit=False, pool=manager
                )
            cursor = connection.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            assert await cursor.fetchone() is None
            await drop_idle_session(server, connection)
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
            assert recovery_logins(server) == 0

    asyncio.run(run())

def test_cancelled_recovery_preserves_cancelled_error_and_releases_capacity(server, context):
    async def run():
        async with Proxy(server.port) as proxy, pool() as manager:
            options = dict(
                context, server=proxy.address, connect_retry_count=3, connect_retry_interval=10
            )
            connection = await connect(options, manager)
            cursor = connection.cursor()
            proxy.refusing = True
            proxy.sever()
            await asyncio.sleep(0.05)
            # The first attempt is refused; recovery then waits out its retry interval.
            pending = asyncio.ensure_future(cursor.execute("SELECT 1", use_prepare=False))
            await asyncio.sleep(0.5)
            assert not pending.done()
            started = time.monotonic()
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
            await asyncio.wait_for(connection.close(), 5)
            assert time.monotonic() - started < 5

            proxy.refusing = False
            replacement = await asyncio.wait_for(connect(options, manager), 5)
            cursor = replacement.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await replacement.close()
            assert recovery_logins(server) == 0

    asyncio.run(run())


@pytest.mark.parametrize("operation", ["execute", "executemany"])
def test_connection_lost_after_send_is_not_replayed(server, context, operation):
    async def run():
        async with Proxy(server.port) as proxy, pool() as manager:
            options = dict(context, server=proxy.address)
            connection = await connect(options, manager)
            cursor = connection.cursor()
            before = sum(info.request_count for info in server.get_connections())
            proxy.stalled = True
            if operation == "execute":
                pending = cursor.execute("SELECT 1", use_prepare=False)
            else:
                pending = cursor.executemany("SELECT ?", [(1,), (2,)], use_prepare=False)
            pending = asyncio.ensure_future(pending)
            await wait_until(
                lambda: sum(info.request_count for info in server.get_connections()) > before
            )
            # The request reached the server; its outcome is now unknown to the client.
            proxy.sever()
            with pytest.raises(core.OperationalError):
                await asyncio.wait_for(pending, 5)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
            proxy.stalled = False
            assert recovery_logins(server) == 0
            assert sum(info.request_count for info in server.get_connections()) == before + 1

            replacement = await asyncio.wait_for(connect(options, manager), 5)
            await replacement.close()

    asyncio.run(run())


def test_retry_settings_partition_physical_reuse(server, context):
    async def run():
        async with pool() as manager:
            for options in (
                context,
                dict(context, connect_retry_count=1),
                dict(context, connect_retry_count=2),
                dict(context, connect_retry_interval=2),
            ):
                connection = await connect(options, manager)
                await connection.close()
        # Omission and an explicit 1 share the effective count.
        assert server.connection_count() == 3

    asyncio.run(run())


def test_pooled_physical_connect_retries_like_a_direct_connect(server, context):
    async def run():
        async with Proxy(server.port) as proxy, pool() as manager:
            options = dict(
                context, server=proxy.address, connect_retry_count=1, connect_retry_interval=1
            )
            proxy.refusals = 1
            connection = await connect(options, manager)
            assert proxy.accepted == 2

            # The opened client keeps the count for recovery.
            cursor = connection.cursor()
            proxy.sever()
            await asyncio.sleep(0.05)
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await connection.close()
            assert recovery_logins(server) == 1

    asyncio.run(run())


def test_pooled_physical_connect_without_retry_makes_one_attempt(server, context):
    async def run():
        async with Proxy(server.port) as proxy, pool() as manager:
            proxy.refusals = 1
            with pytest.raises(core.Error):
                await connect(dict(context, server=proxy.address, connect_retry_count=0), manager)
            assert proxy.accepted == 1

    asyncio.run(run())


# Pooled Entra and exact-token sessions are not recovered.

SERVICE_PRINCIPAL_ID = "3aaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
ENTRA_MODES = {
    "managed-identity": (
        {"authentication": "ActiveDirectoryMSI", "user_name": CLIENT_ID},
        {"managed_identity_tenant": TENANT},
    ),
    "service-principal": (
        {
            "authentication": "ActiveDirectoryServicePrincipal",
            "user_name": SERVICE_PRINCIPAL_ID,
            "password": "client-secret",
        },
        {"entra_tenant": TENANT},
    ),
    # Driver-owned DefaultAzureCredential, keyed by its exact token.
    "default": ({"authentication": "ActiveDirectoryDefault"}, {"entra_tenant": TENANT}),
}


RAW_TOKEN = "pooled-raw-token-must-stay-private"


@pytest.mark.parametrize("count", [1, 255])
@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize("mode", [*ENTRA_MODES, "token-provider", "raw-token"])
def test_unrecovered_modes_reject_a_nonzero_retry_count_before_io(mode, disabled, count):
    class ForbiddenProvider:
        async def get_token(self, scope):
            pytest.fail("token provider reached")

    async def run():
        options, arguments = {
            **ENTRA_MODES,
            "token-provider": ({}, {"token_provider": ForbiddenProvider()}),
            "raw-token": ({"access_token": RAW_TOKEN}, {}),
        }[mode]
        async with pool() as manager:
            if disabled:
                manager.disable()
            with pytest.raises(core.InterfaceError, match="require connect_retry_count=0") as caught:
                await connect(
                    {"server": "127.0.0.1,1", **options, "connect_retry_count": count},
                    manager,
                    **arguments,
                )
            assert RAW_TOKEN not in str(caught.value)

    asyncio.run(run())


def test_raw_token_sessions_are_not_recovered(server):
    async def run():
        context = {
            "server": server.sql_address,
            "database": "master",
            "encryption": "Optional",
            "access_token": RAW_TOKEN,
        }
        async with pool() as manager:
            connection = await connect(context, manager)
            await connection.close()
            # Omission and an explicit 0 share the key, so the session is reused.
            connection = await connect(dict(context, connect_retry_count=0), manager)
            assert server.connection_count() == 1
            await drop_idle_session(server, connection)
            cursor = connection.cursor()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
        assert recovery_logins(server) == 0
        assert [info.access_token for info in server.get_connections()] == [RAW_TOKEN]

    asyncio.run(run())


@pytest.fixture
def credentials(monkeypatch):
    """Replaces the azure.identity.aio credentials and records each one created."""
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    instances = []

    def create(**kwargs):
        async def get_token(scope, **_):
            return SimpleNamespace(token="token", expires_on=int(time.time()) + 3600)

        async def close():
            pass

        instance = SimpleNamespace(kwargs=kwargs, get_token=get_token, close=close)
        instances.append(instance)
        return instance

    for name in ("ManagedIdentityCredential", "ClientSecretCredential", "DefaultAzureCredential"):
        monkeypatch.setattr(aio, name, create)
    return instances


@pytest.mark.parametrize("mode", list(ENTRA_MODES))
def test_entra_sessions_are_not_recovered(server, credentials, mode):
    async def run():
        options, arguments = ENTRA_MODES[mode]
        context = {
            "server": server.sql_address,
            "database": "master",
            "encryption": "Optional",
            **options,
        }
        async with pool() as manager:
            connection = await connect(context, manager, **arguments)
            await connection.close()
            # Omission and an explicit 0 share the key, so the session is reused.
            connection = await connect(dict(context, connect_retry_count=0), manager, **arguments)
            assert server.connection_count() == 1
            await drop_idle_session(server, connection)
            cursor = connection.cursor()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
        assert recovery_logins(server) == 0
        # Default resolves its token once per logical connect, including hits.
        assert len(credentials) == (2 if mode == "default" else 1)

    asyncio.run(run())


# Live SQL Server. KILL from a separate session is the standard way to exercise
# ODBC-style connection resiliency.


@pytest.fixture
def sql_context(client_context):
    if "access_token" in client_context:
        pytest.skip("Recovery tests use SQL password pooling")
    context = dict(client_context)
    context["trust_server_certificate"] = "Yes" if context["trust_server_certificate"] else "No"
    context.update(connect_retry_count=3, connect_retry_interval=1)
    return context


async def scalar(connection, sql, use_prepare=False, parameters=()):
    cursor = connection.cursor()
    try:
        await cursor.execute(sql, *parameters, use_prepare=use_prepare)
        return (await cursor.fetchone())[0]
    finally:
        await cursor.close()


SESSION_IDENTITY = (
    "SELECT CONCAT(@@SPID, ':', CONVERT(nvarchar(36), connection_id)) "
    "FROM sys.dm_exec_connections WHERE session_id = @@SPID"
)


def spid(identity):
    return int(identity.split(":")[0])


async def kill(admin, spid):
    cursor = admin.cursor()
    try:
        await cursor.execute(f"KILL {int(spid)}", use_prepare=False)
    finally:
        await cursor.close()


async def admin_connection(sql_context):
    direct = dict(sql_context, connect_retry_count=0)
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return await core.PyAsyncConnection.connect(direct, autocommit=True)


@pytest.mark.integration
def test_live_killed_borrowed_session_recovers_with_a_new_session(sql_context):
    async def run():
        admin = await admin_connection(sql_context)
        try:
            async with pool() as manager:
                connection = await connect(sql_context, manager)
                cursor = connection.cursor()
                await cursor.execute(SESSION_IDENTITY, use_prepare=True)
                old = (await cursor.fetchone())[0]
                await kill(admin, spid(old))
                # Let the client observe the closed socket before the next request.
                await asyncio.sleep(1.5)
                # The prepared handle belonged to the killed session.
                await cursor.execute(SESSION_IDENTITY, use_prepare=True)
                new = (await cursor.fetchone())[0]
                # SQL Server can reuse a freed SPID; the physical connection is new.
                assert new != old
                await cursor.close()
                await connection.close()

                connection = await connect(sql_context, manager)
                assert await scalar(connection, SESSION_IDENTITY) == new
                await connection.close()
        finally:
            await admin.close()

    asyncio.run(run())


async def wait_for_committed_row(admin, table, timeout=10):
    deadline = time.monotonic() + timeout
    # READPAST skips the uncommitted row instead of waiting on its lock.
    while await scalar(admin, f"SELECT COUNT(*) FROM {table} WITH (READPAST)") != 1:
        assert time.monotonic() < deadline, "the INSERT did not commit before the deadline"
        await asyncio.sleep(0.05)


@pytest.mark.integration
def test_live_session_lost_mid_execute_is_not_replayed(sql_context):
    async def run():
        admin = await admin_connection(sql_context)
        table = "##pool_recovery_" + uuid4().hex
        cursor = admin.cursor()
        await cursor.execute(f"CREATE TABLE {table}(n int)", use_prepare=False)
        await cursor.close()
        try:
            async with pool() as manager:
                connection = await connect(sql_context, manager)
                identity = await scalar(connection, SESSION_IDENTITY)
                cursor = connection.cursor()
                pending = asyncio.ensure_future(
                    cursor.execute(
                        f"INSERT INTO {table} VALUES (1); WAITFOR DELAY '00:00:10'",
                        use_prepare=False,
                    )
                )
                # KILL only once the INSERT has committed, so the count below
                # tells replay apart from a statement that never ran.
                try:
                    await wait_for_committed_row(admin, table)
                except BaseException:
                    pending.cancel()
                    with contextlib.suppress(BaseException):
                        await pending
                    raise
                await kill(admin, spid(identity))
                with pytest.raises(core.DatabaseError):
                    await asyncio.wait_for(pending, 10)
                with pytest.raises(core.InterfaceError, match="broken"):
                    connection.cursor()
                await connection.close()

                replacement = await asyncio.wait_for(connect(sql_context, manager), 10)
                assert await scalar(replacement, SESSION_IDENTITY) != identity
                await replacement.close()
            assert await scalar(admin, f"SELECT COUNT(*) FROM {table}") == 1
        finally:
            cursor = admin.cursor()
            await cursor.execute(f"DROP TABLE {table}", use_prepare=False)
            await cursor.close()
            await admin.close()

    asyncio.run(run())


@pytest.mark.integration
def test_live_open_transaction_is_not_recovered(sql_context):
    async def run():
        admin = await admin_connection(sql_context)
        try:
            async with pool() as manager:
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore", FutureWarning)
                    connection = await core.PyAsyncConnection.connect(
                        sql_context, autocommit=False, pool=manager
                    )
                await kill(admin, await scalar(connection, "SELECT @@SPID"))
                await asyncio.sleep(1.5)
                with pytest.raises(core.Error):
                    await scalar(connection, "SELECT @@SPID")
                with pytest.raises(core.InterfaceError, match="broken"):
                    connection.cursor()
                await connection.close()
                replacement = await asyncio.wait_for(connect(sql_context, manager), 10)
                await replacement.close()
        finally:
            await admin.close()

    asyncio.run(run())

