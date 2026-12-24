# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Transparent session recovery on borrowed async pool sessions.

Mock cases use plaintext loopback TDS and synthetic credentials. They cover
native recovery ownership, keying and credential scope, not TLS or real Entra.
Live cases need a SQL Server login that may KILL its own sessions.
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
        if self.refusing:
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
            with pytest.raises(core.InterfaceError, match="Invalid connect_retry"):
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


@pytest.mark.parametrize("autocommit", [True, False])
def test_recovery_and_execution_share_the_operation_deadline(server, context, autocommit):
    async def run():
        async with Proxy(server.port) as proxy, pool() as manager:
            # Without the operation deadline, 255 one-second attempts would run for minutes.
            options = dict(
                context,
                server=proxy.address,
                connect_retry_count=255,
                connect_retry_interval=1,
            )
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", FutureWarning)
                connection = await core.PyAsyncConnection.connect(
                    options, autocommit=autocommit, pool=manager
                )
            connection.timeout = 2
            cursor = connection.cursor()
            proxy.refusing = True
            proxy.sever()
            await asyncio.sleep(0.05)
            started = time.monotonic()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            assert time.monotonic() - started < 3.5
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()

            proxy.refusing = False
            replacement = await asyncio.wait_for(connect(options, manager), 5)
            await replacement.close()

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


# Pooled managed identity recovery, with the azure.identity.aio credential replaced.


@pytest.fixture
def identity_context(server):
    return {
        "server": server.sql_address,
        "database": "master",
        "authentication": "ActiveDirectoryMSI",
        "user_name": CLIENT_ID,
        "encryption": "Optional",
        "connect_retry_interval": 1,
    }


@pytest.fixture
def credentials(monkeypatch):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    state = SimpleNamespace(instances=[], hook=None, close_hook=None)

    def constructor(name):
        def create(**kwargs):
            instance = SimpleNamespace(
                name=name,
                kwargs=kwargs,
                loop=asyncio.get_running_loop(),
                closed=0,
                close_finished=False,
                scopes=[],
            )

            async def get_token(scope, **_):
                assert asyncio.get_running_loop() is instance.loop
                instance.scopes.append(scope)
                if state.hook is not None:
                    result = await state.hook(instance)
                    if result is not None:
                        return result
                return SimpleNamespace(
                    token=f"token-{len(state.instances)}", expires_on=int(time.time()) + 3600
                )

            async def close():
                instance.closed += 1
                try:
                    if state.close_hook is not None:
                        await state.close_hook(instance)
                finally:
                    instance.close_finished = True

            instance.get_token = get_token
            instance.close = close
            state.instances.append(instance)
            return instance

        return create

    for name in ("ManagedIdentityCredential", "ClientSecretCredential"):
        monkeypatch.setattr(aio, name, constructor(name))
    return state


def test_managed_identity_recovery_uses_a_new_operation_scope(server, identity_context, credentials):
    async def run():
        async with pool() as manager:
            connection = await connect(identity_context, manager, managed_identity_tenant=TENANT)
            await drop_idle_session(server, connection)
            assert len(credentials.instances) == 1
            cursor = connection.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await connection.close()
        # The recovery login acquired its own token through a new owned credential.
        assert len(credentials.instances) == 2
        assert credentials.instances[1].kwargs == {"client_id": CLIENT_ID}
        assert all(instance.closed == 1 for instance in credentials.instances)
        assert recovery_logins(server) == 1

    asyncio.run(run())


def test_managed_identity_recovery_cancellation_preserves_cancelled_error(
    server, identity_context, credentials
):
    async def run():
        async with pool() as manager:
            connection = await connect(identity_context, manager, managed_identity_tenant=TENANT)
            await drop_idle_session(server, connection)
            started = asyncio.Event()
            blocked = asyncio.Event()

            async def block(_):
                started.set()
                await blocked.wait()

            credentials.hook = block
            cursor = connection.cursor()
            pending = asyncio.ensure_future(cursor.execute("SELECT 1", use_prepare=False))
            await asyncio.wait_for(started.wait(), 5)
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
            await asyncio.wait_for(connection.close(), 5)
            credentials.hook = None
            assert credentials.instances[1].closed == 1

            # Cancelled recovery discarded the lease and released its slot.
            replacement = await asyncio.wait_for(
                connect(identity_context, manager, managed_identity_tenant=TENANT), 5
            )
            cursor = replacement.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() == (1,)
            await cursor.close()
            await replacement.close()
        assert all(
            info.request_count == 0 for info in server.get_connections() if info.recovery_login
        )

    asyncio.run(run())


def test_managed_identity_without_recovery_acquires_no_operation_token(
    server, identity_context, credentials
):
    async def run():
        options = dict(identity_context, connect_retry_count=0)
        async with pool() as manager:
            connection = await connect(options, manager, managed_identity_tenant=TENANT)
            await drop_idle_session(server, connection)
            cursor = connection.cursor()
            with pytest.raises(core.OperationalError):
                await cursor.execute("SELECT 1", use_prepare=False)
            await connection.close()
        assert len(credentials.instances) == 1
        assert recovery_logins(server) == 0

    asyncio.run(run())


# Pooled client-secret service principal recovery, with the credential replaced.

SERVICE_PRINCIPAL_ID = "3aaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
SECRET = "client-secret-sentinel-7f1c"


@pytest.fixture
def principal_context(server):
    return {
        "server": server.sql_address,
        "database": "master",
        "authentication": "ActiveDirectoryServicePrincipal",
        "user_name": SERVICE_PRINCIPAL_ID,
        "password": SECRET,
        "encryption": "Optional",
        "connect_retry_interval": 1,
    }


def principal_connect(context, manager, **kwargs):
    return connect(context, manager, entra_tenant=TENANT, **kwargs)


async def select_one(connection):
    cursor = connection.cursor()
    try:
        await cursor.execute("SELECT 1", use_prepare=False)
        assert await cursor.fetchone() == (1,)
    finally:
        await cursor.close()


def test_service_principal_recovery_uses_a_new_credential_scope(
    server, principal_context, credentials
):
    async def run():
        async with pool() as manager:
            connection = await principal_connect(principal_context, manager)
            await drop_idle_session(server, connection)
            assert len(credentials.instances) == 1
            await select_one(connection)
            await connection.close()

            # The recovered session was returned and is reused without a token.
            connection = await principal_connect(principal_context, manager)
            await select_one(connection)
            await connection.close()
        assert server.connection_count() == 2
        assert recovery_logins(server) == 1
        assert [instance.name for instance in credentials.instances] == [
            "ClientSecretCredential",
            "ClientSecretCredential",
        ]
        expected = {
            "tenant_id": TENANT,
            "client_id": SERVICE_PRINCIPAL_ID,
            "client_secret": SECRET,
            "authority": "login.microsoftonline.com",
        }
        assert all(instance.kwargs == expected for instance in credentials.instances)
        assert all(
            instance.closed == 1 and instance.close_finished for instance in credentials.instances
        )

    asyncio.run(run())


def test_service_principal_recovery_rejects_a_token_inside_the_refresh_margin(
    server, principal_context, credentials
):
    async def run():
        async with pool() as manager:
            connection = await principal_connect(principal_context, manager)
            await drop_idle_session(server, connection)

            async def expiring(_):
                return SimpleNamespace(token="expiring", expires_on=int(time.time()) + 60)

            credentials.hook = expiring
            with pytest.raises(core.OperationalError, match="refresh margin"):
                await connection.cursor().execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
            credentials.hook = None

            # max_size=1: the refused lease was discarded and its slot released.
            replacement = await asyncio.wait_for(principal_connect(principal_context, manager), 5)
            await select_one(replacement)
            await replacement.close()
        assert all(instance.closed == 1 for instance in credentials.instances)
        assert all(
            info.request_count == 0 for info in server.get_connections() if info.recovery_login
        )

    asyncio.run(run())


def test_service_principal_recovery_fails_closed_without_an_operation_scope(
    server, principal_context, credentials
):
    async def run():
        async with pool() as manager:
            # Disabled at admission: the caller owns a direct connection whose
            # login-scoped callback is inactive after connect.
            manager.disable()
            connection = await principal_connect(principal_context, manager)
            await drop_idle_session(server, connection)
            with pytest.raises(core.OperationalError):
                await connection.cursor().execute("SELECT 1", use_prepare=False)
            await connection.close()
        assert len(credentials.instances) == 1
        assert not any(
            info.authenticated for info in server.get_connections() if info.recovery_login
        )

    asyncio.run(run())


def test_service_principal_recovery_cleanup_is_joined_by_pool_shutdown(
    server, principal_context, credentials
):
    async def run():
        manager = pool()
        # Created before any await so the cleanup below never depends on setup.
        closing = asyncio.Event()
        release = asyncio.Event()
        try:
            connection = await principal_connect(principal_context, manager)
            await drop_idle_session(server, connection)

            async def slow_close(instance):
                if len(credentials.instances) > 1:
                    closing.set()
                    await release.wait()

            credentials.close_hook = slow_close
            cursor = connection.cursor()
            pending = asyncio.ensure_future(cursor.execute("SELECT 1", use_prepare=False))
            await asyncio.wait_for(closing.wait(), 5)
            pending.cancel()
            with pytest.raises(asyncio.CancelledError):
                await pending
            await asyncio.wait_for(connection.close(), 5)

            shutdown = asyncio.ensure_future(manager.aclose())
            await asyncio.sleep(0.2)
            assert not shutdown.done()
            assert not credentials.instances[1].close_finished
            release.set()
            await asyncio.wait_for(shutdown, 5)
            assert credentials.instances[1].close_finished
            assert credentials.instances[1].closed == 1
        finally:
            release.set()
            await manager.aclose()

    asyncio.run(run())


@pytest.mark.parametrize("disabled_logger", [False, True])
def test_service_principal_recovery_failure_redacts_the_secret(
    server, principal_context, credentials, disabled_logger
):
    import traceback

    messages = []

    class Logger:
        def py_core_log(self, _level, message, _module, _line):
            messages.append(message)

    async def run():
        async with pool() as manager:
            options = {} if disabled_logger else {"python_logger": Logger()}
            connection = await principal_connect(principal_context, manager, **options)
            await drop_idle_session(server, connection)

            async def fail(instance):
                try:
                    raise RuntimeError(f"inner diagnostic {instance.kwargs['client_secret']}")
                except RuntimeError as cause:
                    error = ValueError(f"sdk diagnostic {instance.kwargs['client_secret']}")
                    if hasattr(error, "add_note"):
                        error.add_note(f"sdk note {instance.kwargs['client_secret']}")
                    raise error from cause

            credentials.hook = fail
            with pytest.raises(core.OperationalError) as caught:
                await connection.cursor().execute("SELECT 1", use_prepare=False)
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()
        rendered = "".join(traceback.format_exception(caught.value))
        assert SECRET not in rendered
        assert "sdk diagnostic" not in rendered
        assert SECRET not in "\n".join(messages)
        if not disabled_logger:
            assert messages
        assert credentials.instances[1].closed == 1

    asyncio.run(run())


@pytest.fixture
def failing_scope_imports(monkeypatch):
    """Makes building a credential scope fail with text that must stay private."""
    import builtins

    real_import = builtins.__import__
    state = SimpleNamespace(active=False)

    def guarded_import(name, *args, **kwargs):
        if state.active and name == "azure.identity.aio":
            error = RuntimeError(f"sdk import failed for {SECRET} in {TENANT}")
            if hasattr(error, "add_note"):
                error.add_note(f"sdk note {SECRET}")
            raise error
        return real_import(name, *args, **kwargs)

    monkeypatch.setattr(builtins, "__import__", guarded_import)
    return state


@pytest.mark.parametrize("operation", ["execute", "executemany", "close"])
@pytest.mark.parametrize("mode", ["managed-identity", "service-principal"])
def test_failed_credential_scope_setup_is_reported_and_retires_the_connection(
    server,
    identity_context,
    principal_context,
    credentials,
    failing_scope_imports,
    mode,
    operation,
):
    import traceback

    messages = []

    class Logger:
        def py_core_log(self, _level, message, _module, _line):
            messages.append(message)

    async def borrow(manager):
        if mode == "managed-identity":
            return await connect(
                identity_context, manager, managed_identity_tenant=TENANT, python_logger=Logger()
            )
        return await principal_connect(principal_context, manager, python_logger=Logger())

    async def run():
        async with pool() as manager:
            connection = await borrow(manager)
            cursor = connection.cursor()
            failing_scope_imports.active = True
            with pytest.raises(core.OperationalError) as caught:
                if operation == "execute":
                    await cursor.execute("SELECT 1", use_prepare=False)
                elif operation == "executemany":
                    await cursor.executemany("SELECT ?", [(1,)], use_prepare=False)
                else:
                    await cursor.close()
            failing_scope_imports.active = False
            with pytest.raises(core.InterfaceError, match="broken"):
                connection.cursor()
            await connection.close()

            # max_size=1: the retired lease was discarded and its slot released.
            replacement = await asyncio.wait_for(borrow(manager), 5)
            await select_one(replacement)
            await replacement.close()
        error = caught.value
        assert "credential scope setup failed" in str(error)
        assert isinstance(error.__cause__, RuntimeError)
        assert str(error.__cause__) == "Async Entra credential provider failed"
        rendered = "".join(traceback.format_exception(error))
        logs = "\n".join(messages)
        assert any("credential scope setup failed" in message for message in messages)
        for private in (SECRET, "sdk import failed", "sdk note"):
            assert private not in rendered
            assert private not in logs
        # Construction failed before any credential or token request.
        assert len(credentials.instances) == 2
        assert recovery_logins(server) == 0

    asyncio.run(run())


@pytest.mark.parametrize("lease", ["sql-password", "recovery-disabled"])
def test_leases_without_a_credential_scope_ignore_scope_setup(
    server, context, identity_context, credentials, failing_scope_imports, lease
):
    async def run():
        async with pool() as manager:
            if lease == "sql-password":
                connection = await connect(context, manager)
            else:
                connection = await connect(
                    dict(identity_context, connect_retry_count=0),
                    manager,
                    managed_identity_tenant=TENANT,
                )
            failing_scope_imports.active = True
            await select_one(connection)
            cursor = connection.cursor()
            await cursor.executemany("SELECT ?", [(1,)], use_prepare=False)
            await cursor.close()
            failing_scope_imports.active = False
            await connection.close()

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


# SQL Server buffers small results; this sends the first one before the delayed tail.
FLUSH = "RAISERROR('', 0, 1) WITH NOWAIT; "


@pytest.mark.integration
@pytest.mark.parametrize("operation", ["execute", "executemany"])
def test_live_unread_batch_drain_stays_within_the_next_operation_timeout(
    sql_context, operation
):
    """A retained batch whose tail outlasts the next statement's timeout."""

    async def run():
        async with pool() as manager:
            connection = await connect(sql_context, manager)
            try:
                connection.timeout = 2
                cursor = connection.cursor()
                await cursor.execute(
                    "SELECT 1; " + FLUSH + "WAITFOR DELAY '00:00:10'; SELECT 2",
                    use_prepare=False,
                )
                assert await cursor.fetchone() == (1,)
                started = time.monotonic()
                # The drain keeps the cursor's fixed timeout, so it ends by the new deadline.
                with pytest.raises(core.OperationalError, match="(?i)time"):
                    if operation == "execute":
                        await cursor.execute("SELECT 3", use_prepare=False)
                    else:
                        await cursor.executemany("SELECT ?", [(3,)], use_prepare=False)
                elapsed = time.monotonic() - started
                assert elapsed < 3, elapsed
            finally:
                await connection.close()

    asyncio.run(run())


@pytest.mark.integration
def test_live_executemany_row_deadline_covers_its_buffered_result_tail(sql_context):
    async def run():
        async with pool() as manager:
            connection = await connect(sql_context, manager)
            try:
                connection.timeout = 2
                cursor = connection.cursor()
                # Draining this tail spends about 0.8 s of the next row's budget.
                await cursor.execute(
                    "SELECT 1; " + FLUSH + "WAITFOR DELAY '00:00:00.800'; SELECT 2",
                    use_prepare=False,
                )
                assert await cursor.fetchone() == (1,)
                started = time.monotonic()
                # The row's first result arrives at once; its tail lands after its deadline,
                # though within the rounded-up budget TDS was given.
                with pytest.raises(core.OperationalError, match="(?i)time"):
                    await cursor.executemany(
                        "SELECT ?; " + FLUSH + "WAITFOR DELAY '00:00:01.600'; SELECT 2",
                        [(3,)],
                        use_prepare=False,
                    )
                elapsed = time.monotonic() - started
                assert elapsed < 2.4, elapsed
            finally:
                await connection.close()

    asyncio.run(run())


@pytest.mark.integration
def test_live_cursor_keeps_its_creation_timeout_across_executions(sql_context):
    """A cursor cannot pair an untimed retained batch with a timed execute."""

    async def run():
        async with pool() as manager:
            connection = await connect(sql_context, manager)
            try:
                cursor = connection.cursor()
                assert cursor.timeout == 0
                await cursor.execute(
                    "SELECT 1; " + FLUSH + "WAITFOR DELAY '00:00:03'; SELECT 2",
                    use_prepare=False,
                )
                assert await cursor.fetchone() == (1,)
                connection.timeout = 1
                assert cursor.timeout == 0
                with pytest.raises(AttributeError):
                    cursor.timeout = 1
                started = time.monotonic()
                # Still untimed: the drain waits out the tail instead of timing out.
                await cursor.execute("SELECT 3", use_prepare=False)
                assert await cursor.fetchone() == (3,)
                assert time.monotonic() - started >= 2
                await cursor.close()
                later = connection.cursor()
                assert later.timeout == 1
                await later.close()
            finally:
                await connection.close()

    asyncio.run(run())
