# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Built-in aio credential selection and ownership over mock FedAuth login."""

import asyncio
import builtins
import contextvars
import gc
import sys
import threading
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

# Upper bound for native references to settle, not a performance target; shared CI
# agents have missed a 2 s bound by under a millisecond.
SETTLE_TIMEOUT_SECONDS = 10

MODES = [
    ("ActiveDirectoryDefault", "DefaultAzureCredential", {}),
    ("ActiveDirectoryMsi", "ManagedIdentityCredential", {}),
    (
        "ActiveDirectoryMSI",
        "ManagedIdentityCredential",
        {"user_name": "user-assigned-client-id"},
    ),
    (
        "ActiveDirectoryServicePrincipal",
        "ClientSecretCredential",
        {"user_name": "client-id", "password": "client-secret"},
    ),
]


def connect(context, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(context, **kwargs)


@pytest.fixture
def builtin_context(mock_client_context):
    return {
        key: value for key, value in mock_client_context.items() if key != "access_token"
    }


@pytest.fixture
def builtin_sdk(monkeypatch):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    state = SimpleNamespace(instances=[], get_hook=None, close_hook=None)

    def constructor(name):
        def create(**kwargs):
            instance = SimpleNamespace(
                name=name,
                kwargs=kwargs,
                loop=asyncio.get_running_loop(),
                thread=threading.get_ident(),
                scopes=[],
                token_kwargs=[],
                close_calls=0,
                close_finished=False,
                token=f"{name}-token",
            )

            async def get_token(scope, **kwargs):
                assert asyncio.get_running_loop() is instance.loop
                assert threading.get_ident() == instance.thread
                instance.scopes.append(scope)
                instance.token_kwargs.append(kwargs)
                if state.get_hook is not None:
                    return await state.get_hook(instance)
                await asyncio.sleep(0)
                return SimpleNamespace(token=instance.token)

            async def close():
                assert asyncio.get_running_loop() is instance.loop
                assert threading.get_ident() == instance.thread
                instance.close_calls += 1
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

    for name in {name for _, name, _ in MODES}:
        monkeypatch.setattr(aio, name, constructor(name))
    return state


@pytest.mark.parametrize("mode,class_name,options", MODES)
def test_builtin_mode_constructs_aio_credential_and_sends_token(
    builtin_context, builtin_sdk, mock_tds_server, monkeypatch, mode, class_name, options
):
    async def run():
        loop = asyncio.get_running_loop()
        identity = contextvars.ContextVar("identity")
        identity.set("builtin-caller")

        async def get_token(instance):
            assert identity.get() == "builtin-caller"
            return SimpleNamespace(token=instance.token)

        def unexpected_executor(*args, **kwargs):
            pytest.fail("Built-in acquisition must not use a driver executor")

        builtin_sdk.get_hook = get_token
        monkeypatch.setattr(loop, "run_in_executor", unexpected_executor)
        context = dict(builtin_context, authentication=mode, **options)
        original = dict(context)
        connection = await connect(context, autocommit=True)
        try:
            assert context == original
            assert len(builtin_sdk.instances) == 1
            instance = builtin_sdk.instances[0]
            assert instance.name == class_name
            assert instance.scopes == ["https://database.windows.net/.default"]
            assert instance.token_kwargs == [
                {"tenant_id": "test-tenant"} if class_name == "DefaultAzureCredential" else {}
            ]
            assert instance.close_calls == 1
            assert instance.close_finished
            assert mock_tds_server.get_last_access_token() == instance.token
            if class_name == "ClientSecretCredential":
                assert instance.kwargs == {
                    "tenant_id": "test-tenant",
                    "client_id": "client-id",
                    "client_secret": "client-secret",
                    "authority": "login.microsoftonline.com",
                }
            elif class_name == "ManagedIdentityCredential":
                expected = {"client_id": options["user_name"]} if options else {}
                assert instance.kwargs == expected
            else:
                assert instance.kwargs == {"authority": "login.microsoftonline.com"}
            cursor = connection.cursor()
            try:
                await cursor.execute("SELECT 1", use_prepare=False)
                assert await cursor.fetchone() == (1,)
            finally:
                await cursor.close()
        finally:
            await connection.close()

    asyncio.run(run())


def test_constructor_failure_is_not_retried(
    builtin_context, builtin_sdk, monkeypatch
):
    import azure.identity.aio as aio

    calls = []

    def construct(**kwargs):
        calls.append(kwargs)
        raise RuntimeError("private-constructor-diagnostic")

    monkeypatch.setattr(aio, "DefaultAzureCredential", construct)

    async def run():
        with pytest.raises(mssql_py_core.OperationalError) as caught:
            await connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        assert "private-constructor" not in str(caught.value)
        assert len(calls) == 1
        assert not builtin_sdk.instances

    asyncio.run(run())


@pytest.mark.parametrize("failure", ["synchronous-error", "nonawaitable", "cancelled"])
def test_get_token_startup_failure_still_closes_owned_credential(
    builtin_context, builtin_sdk, monkeypatch, failure
):
    import azure.identity.aio as aio

    construct = aio.DefaultAzureCredential

    def create(**kwargs):
        instance = construct(**kwargs)

        def get_token(scope, **kwargs):
            if failure == "synchronous-error":
                raise RuntimeError("private-startup-diagnostic")
            return None

        async def cancelled(scope, **kwargs):
            raise asyncio.CancelledError

        instance.get_token = cancelled if failure == "cancelled" else get_token
        return instance

    monkeypatch.setattr(aio, "DefaultAzureCredential", create)

    async def run():
        expected = (
            asyncio.CancelledError
            if failure == "cancelled"
            else mssql_py_core.OperationalError
        )
        with pytest.raises(expected):
            await connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        assert len(builtin_sdk.instances) == 1
        assert builtin_sdk.instances[0].close_calls == 1
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


def test_owned_close_timeout_does_not_send_token(
    builtin_context, builtin_sdk, mock_tds_server
):
    async def run():
        cancelled = asyncio.Event()

        async def close(instance):
            try:
                await asyncio.Future()
            finally:
                cancelled.set()

        builtin_sdk.close_hook = close
        context = dict(
            builtin_context,
            authentication="ActiveDirectoryDefault",
            connect_timeout=15,
        )
        with pytest.raises(mssql_py_core.OperationalError):
            await asyncio.wait_for(connect(context), 8)
        assert cancelled.is_set()
        assert builtin_sdk.instances[0].close_calls == 1
        assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)

    asyncio.run(run())


@pytest.mark.parametrize("wait_after_cancel", [False, True])
def test_close_timeout_is_terminal_even_if_close_suppresses_cancellation(
    builtin_context, builtin_sdk, mock_tds_server, wait_after_cancel
):
    async def run():
        released = asyncio.Event()
        finished = asyncio.Event()
        unhandled = []
        loop = asyncio.get_running_loop()
        loop.set_exception_handler(lambda _, context: unhandled.append(context))

        async def close(instance):
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                if wait_after_cancel:
                    await released.wait()
            finally:
                finished.set()

        builtin_sdk.close_hook = close
        connection = None
        try:
            with pytest.raises(mssql_py_core.OperationalError):
                connection = await asyncio.wait_for(
                    connect(
                        dict(
                            builtin_context,
                            authentication="ActiveDirectoryDefault",
                            connect_timeout=15,
                        )
                    ),
                    8,
                )
        finally:
            released.set()
            await asyncio.wait_for(finished.wait(), 2)
            if connection is not None:
                await connection.close()
        for _ in range(5):
            await asyncio.sleep(0)
        gc.collect()
        assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
        assert not unhandled

    asyncio.run(run())


def test_cleanup_failure_trace_uses_connection_logger_without_sdk_diagnostics(
    builtin_context, builtin_sdk
):
    async def run():
        messages = []

        class Logger:
            def py_core_log(self, _level, message, _module, _line):
                messages.append(message)

        async def close(instance):
            raise RuntimeError("private-sdk-close-diagnostic")

        builtin_sdk.close_hook = close
        with pytest.raises(mssql_py_core.OperationalError) as caught:
            await connect(
                dict(builtin_context, authentication="ActiveDirectoryDefault"),
                python_logger=Logger(),
            )
        assert any(
            "Failed to close driver-owned async Entra credential" in message
            for message in messages
        )
        assert "private-sdk-close-diagnostic" not in "\n".join(messages)
        assert "private-sdk-close-diagnostic" not in str(caught.value)
        assert builtin_sdk.instances[0].token not in "\n".join(messages)

    asyncio.run(run())


def test_token_is_not_sent_until_owned_credential_is_closed(
    builtin_context, builtin_sdk, mock_tds_server
):
    async def run():
        closing = asyncio.Event()
        release = asyncio.Event()

        async def close(instance):
            closing.set()
            await release.wait()

        builtin_sdk.close_hook = close
        future = connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        await asyncio.wait_for(closing.wait(), 2)
        try:
            assert not future.done()
            assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
        finally:
            release.set()
        connection = await future
        await connection.close()
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


@pytest.mark.parametrize("failure", ["get-token", "invalid-token", "close", "both"])
def test_owned_credential_cleanup_on_failure(
    builtin_context, builtin_sdk, mock_tds_server, failure
):
    async def run():
        async def get_token(instance):
            if failure in ("get-token", "both"):
                raise RuntimeError("private-sdk-diagnostic")
            return SimpleNamespace(
                token=None if failure == "invalid-token" else instance.token
            )

        async def close(instance):
            if failure in ("close", "both"):
                raise RuntimeError("private-sdk-close-diagnostic")

        builtin_sdk.get_hook = get_token
        builtin_sdk.close_hook = close
        with pytest.raises(mssql_py_core.OperationalError) as caught:
            await connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        assert "private-sdk" not in str(caught.value)
        assert len(builtin_sdk.instances) == 1
        instance = builtin_sdk.instances[0]
        assert instance.close_calls == 1
        assert instance.close_finished
        assert not mock_tds_server.has_received_token(instance.token)

    asyncio.run(run())


@pytest.mark.parametrize("cancel_during_close", [False, True])
def test_cancel_connect_does_not_abandon_owned_cleanup(
    builtin_context, builtin_sdk, mock_tds_server, cancel_during_close
):
    async def run():
        entered = asyncio.Event()
        closed = asyncio.Event()
        release_close = asyncio.Event()
        loop = asyncio.get_running_loop()
        unhandled = []
        loop.set_exception_handler(lambda _, context: unhandled.append(context))

        async def get_token(instance):
            if cancel_during_close:
                return SimpleNamespace(token=instance.token)
            entered.set()
            await asyncio.Future()

        async def close(instance):
            if cancel_during_close:
                entered.set()
                await release_close.wait()
            closed.set()

        builtin_sdk.get_hook = get_token
        builtin_sdk.close_hook = close
        future = connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        await asyncio.wait_for(entered.wait(), 2)
        future.cancel()
        future.cancel()
        with pytest.raises(asyncio.CancelledError):
            await future
        release_close.set()
        await asyncio.wait_for(closed.wait(), 2)
        for _ in range(5):
            await asyncio.sleep(0)
        gc.collect()
        assert builtin_sdk.instances[0].close_calls == 1
        assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
        assert not unhandled

    asyncio.run(run())


@pytest.mark.parametrize("owned", [False, True])
@pytest.mark.parametrize("completion_queued", [False, True])
def test_cancelled_connect_cannot_send_token_before_tokio_processes_cancellation(
    builtin_context, builtin_sdk, mock_tds_server, monkeypatch, capfd, owned, completion_queued
):
    harness = getattr(mssql_py_core, "_EntraRecoveryAuth", None)
    if harness is None:
        pytest.skip("requires a debug build with recovery authentication test hooks")
    collector = harness()
    release_native = threading.Event()
    references = []
    releases = []

    async def run():
        loop = asyncio.get_running_loop()
        closing = asyncio.Event()
        release = asyncio.Event()
        native_settled = asyncio.Event()
        native_settled_sync = threading.Event()
        settled_before_observer = []
        messages = []

        class Logger:
            def py_core_log(self, _level, message, _module, _line):
                messages.append(message)
                if (
                    "PyAsyncConnection::connect: token acquisition cancelled" in message
                    or "PyAsyncConnection::connect: connection established" in message
                    or "PyAsyncConnection::connect: failed:" in message
                ):
                    native_settled_sync.set()
                    loop.call_soon_threadsafe(native_settled.set)
                    # Force native publication to occur after observer-loop shutdown.
                    releases.append(release_native.wait(10))

        async def close(instance):
            closing.set()
            await release.wait()

        async def get_token(instance):
            if not owned:
                closing.set()
                await release.wait()
            return SimpleNamespace(token=instance.token)

        builtin_sdk.close_hook = close
        builtin_sdk.get_hook = get_token
        context = dict(builtin_context)
        options = {"python_logger": Logger()}
        if owned:
            context["authentication"] = "ActiveDirectoryDefault"
        else:
            from azure.identity.aio import DefaultAzureCredential

            options["token_provider"] = DefaultAzureCredential()
        future = connect(context, **options)
        references.append(weakref.ref(future))
        await asyncio.wait_for(closing.wait(), 2)
        # Withhold the runtime bridge's cancellation callback to model a busy
        # Tokio executor; the caller-loop authentication callback must suffice.
        callbacks = [
            callback
            for callback, _ in future._callbacks
            if type(callback).__name__ != "ConnectCancellation"
        ]
        assert callbacks
        for callback in callbacks:
            future.remove_done_callback(callback)
        if completion_queued:
            call_soon = loop.call_soon
            completion_type = "CredentialCloseCompletion" if owned else "TokenCompletion"

            def queue_completion(callback, *args, context=None):
                if type(callback).__name__ == completion_type:
                    def complete_before_observer():
                        callback(*args)
                        # Let Tokio settle while asyncio's done callbacks remain queued.
                        settled_before_observer.append(native_settled_sync.wait(2))

                    call_soon(future.cancel)
                    return call_soon(complete_before_observer, context=context)
                return call_soon(callback, *args, context=context)

            patch.setattr(loop, "call_soon", queue_completion)
        else:
            future.cancel()
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await future
        await asyncio.wait_for(native_settled.wait(), 2)
        if completion_queued:
            assert settled_before_observer == [True]
        assert builtin_sdk.instances[0].close_calls == (1 if owned else 0)
        assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
        assert any("token acquisition cancelled" in message for message in messages)
        # Resume withheld delivery cancellation before closing the observer loop.
        for callback in callbacks:
            callback(future)

    try:
        with monkeypatch.context() as patch:
            asyncio.run(run())
    finally:
        release_native.set()
    deadline = time.monotonic() + SETTLE_TIMEOUT_SECONDS
    while references[0]() is not None:
        collector.collect_python_references()
        gc.collect()
        assert time.monotonic() < deadline, "Native connect delivery did not settle"
        time.sleep(0)
    assert releases == [True]
    assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
    assert "Event loop is closed" not in capfd.readouterr().err


def test_login_timeout_still_closes_owned_credential(builtin_context, builtin_sdk):
    async def run():
        closed = asyncio.Event()

        async def get_token(instance):
            await asyncio.Future()

        async def close(instance):
            closed.set()

        builtin_sdk.get_hook = get_token
        builtin_sdk.close_hook = close
        context = dict(
            builtin_context,
            authentication="ActiveDirectoryDefault",
            connect_timeout=1,
            connect_retry_count=0,
        )
        with pytest.raises(mssql_py_core.OperationalError, match="(?i)timeout"):
            await asyncio.wait_for(connect(context), 3)
        await asyncio.wait_for(closed.wait(), 2)
        assert builtin_sdk.instances[0].close_calls == 1

    asyncio.run(run())


def test_login_deadline_does_not_restart_when_owned_cleanup_begins(
    builtin_context, builtin_sdk, mock_tds_server
):
    async def run():
        closing = asyncio.Event()
        release = asyncio.Event()
        closed = asyncio.Event()

        async def close(instance):
            closing.set()
            await release.wait()
            closed.set()

        builtin_sdk.close_hook = close
        context = dict(
            builtin_context,
            authentication="ActiveDirectoryDefault",
            connect_timeout=1,
        )
        try:
            with pytest.raises(mssql_py_core.OperationalError, match="(?i)timeout"):
                await asyncio.wait_for(connect(context), 2)
            assert closing.is_set()
            assert not closed.is_set()
            assert not mock_tds_server.has_received_token(builtin_sdk.instances[0].token)
        finally:
            release.set()
        await asyncio.wait_for(closed.wait(), 2)
        assert builtin_sdk.instances[0].close_calls == 1

    asyncio.run(run())


@pytest.mark.parametrize("owned", [False, True])
@pytest.mark.parametrize("expire_on_retry", [False, True])
def test_transport_retry_preserves_credential_ownership_and_native_login_budget(
    builtin_context, builtin_sdk, mock_tds_server, owned, expire_on_retry
):
    async def run():
        handlers = set()
        connections = []
        transport_attempts = []
        acquisitions = []
        second_cancelled = asyncio.Event()
        owned_closed = asyncio.Event()

        async def forward(reader, writer):
            try:
                while data := await reader.read(65536):
                    writer.write(data)
                    await writer.drain()
            except ConnectionError:
                pass  # The first connection is deliberately aborted below.

        async def relay(reader, writer):
            handler = asyncio.current_task()
            handlers.add(handler)
            pipes = []
            upstream = None
            try:
                transport_attempts.append(writer)
                if len(transport_attempts) == 1:
                    if expire_on_retry:
                        await asyncio.sleep(1)
                    writer.transport.abort()
                    return
                upstream_reader, upstream = await asyncio.open_connection(
                    "127.0.0.1", mock_tds_server.port
                )
                connections.append((writer, upstream))
                pipes = [
                    asyncio.create_task(forward(reader, upstream)),
                    asyncio.create_task(forward(upstream_reader, writer)),
                ]
                await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
            finally:
                for pipe in pipes:
                    pipe.cancel()
                await asyncio.gather(*pipes, return_exceptions=True)
                writer.close()
                if upstream is not None:
                    upstream.close()
                handlers.remove(handler)

        async def get_token(instance):
            acquisitions.append(instance)
            if expire_on_retry:
                try:
                    await asyncio.Future()
                finally:
                    second_cancelled.set()
            return SimpleNamespace(token="retried-connection-token")

        async def close(instance):
            owned_closed.set()

        builtin_sdk.get_hook = get_token
        builtin_sdk.close_hook = close
        server = await asyncio.start_server(relay, "127.0.0.1", 0)
        connection = None
        try:
            context = dict(
                builtin_context,
                server=f"127.0.0.1,{server.sockets[0].getsockname()[1]}",
                connect_timeout=2 if expire_on_retry else 5,
                connect_retry_count=3,
                connect_retry_interval=0,
            )
            options = {}
            if owned:
                context["authentication"] = "ActiveDirectoryDefault"
            else:
                from azure.identity.aio import DefaultAzureCredential

                options["token_provider"] = DefaultAzureCredential()
            started = asyncio.get_running_loop().time()
            if expire_on_retry:
                with pytest.raises(mssql_py_core.OperationalError, match="(?i)timeout"):
                    await asyncio.wait_for(connect(context, **options), 2.8)
                elapsed = asyncio.get_running_loop().time() - started
                assert 1.8 <= elapsed < 2.8
                await asyncio.wait_for(second_cancelled.wait(), 2)
                if owned:
                    for _ in range(10):
                        if all(item.close_finished for item in builtin_sdk.instances):
                            break
                        await asyncio.sleep(0)
            else:
                connection = await asyncio.wait_for(connect(context, **options), 5)
                assert mock_tds_server.get_last_access_token() == "retried-connection-token"
                await connection.close()
                await connection.close()
            assert len(transport_attempts) == 2
            assert len(acquisitions) == 1
            assert len(builtin_sdk.instances) == 1
            assert all(
                item.close_calls == (1 if owned else 0)
                for item in builtin_sdk.instances
            )
            assert owned_closed.is_set() == owned
        finally:
            if connection is not None:
                await connection.close()
            server.close()
            await server.wait_closed()
            for pair in connections:
                for writer in pair:
                    writer.close()
            await asyncio.gather(*handlers)

    asyncio.run(run())


@pytest.mark.parametrize("scheduling", ["acquisition", "cleanup"])
def test_scheduling_failure_discards_unstarted_coroutine(
    builtin_context, builtin_sdk, monkeypatch, scheduling
):
    async def run():
        schedule = asyncio.ensure_future
        calls = 0

        def fail_once(awaitable, **kwargs):
            nonlocal calls
            calls += 1
            if calls == (1 if scheduling == "acquisition" else 2):
                raise RuntimeError("private-scheduler-diagnostic")
            return schedule(awaitable, **kwargs)

        monkeypatch.setattr(asyncio, "ensure_future", fail_once)
        with pytest.raises(mssql_py_core.OperationalError) as caught:
            await connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        assert "private-scheduler" not in str(caught.value)
        if scheduling == "acquisition":
            assert builtin_sdk.instances[0].close_calls == 1
        gc.collect()

    asyncio.run(run())


def test_cleanup_failure_preserves_provider_cancellation(
    builtin_context, builtin_sdk
):
    async def run():
        async def get_token(instance):
            raise asyncio.CancelledError

        async def close(instance):
            raise RuntimeError("private-cleanup-diagnostic")

        builtin_sdk.get_hook = get_token
        builtin_sdk.close_hook = close
        with pytest.raises(asyncio.CancelledError):
            await connect(dict(builtin_context, authentication="ActiveDirectoryDefault"))
        assert builtin_sdk.instances[0].close_calls == 1

    asyncio.run(run())


def test_owned_credentials_are_not_reused_or_closed_again_on_connection_close(
    builtin_context, builtin_sdk
):
    async def run():
        connection = await connect(
            dict(builtin_context, authentication="ActiveDirectoryDefault")
        )
        instance = builtin_sdk.instances[-1]
        assert instance.close_calls == 1
        await connection.close()
        await connection.close()
        assert instance.close_calls == 1
        assert not [
            task for task in asyncio.all_tasks() if task is not asyncio.current_task()
        ]

    asyncio.run(run())
    asyncio.run(run())
    assert len(builtin_sdk.instances) == 2
    assert builtin_sdk.instances[0].loop is not builtin_sdk.instances[1].loop


@pytest.mark.parametrize("module", ["azure.identity.aio", "aiohttp"])
def test_missing_optional_dependency_is_explicit(monkeypatch, module):
    monkeypatch.setitem(sys.modules, module, None)
    with pytest.raises(mssql_py_core.OperationalError, match="azure-async"):
        connect(
            {
                "server": "127.0.0.1,1",
                "authentication": "ActiveDirectoryDefault",
            }
        )


def test_dependency_initialization_error_is_a_safe_native_exception(monkeypatch):
    import_module = builtins.__import__

    def fail_import(name, *args, **kwargs):
        if name == "azure.identity.aio":
            raise RuntimeError("private-dependency-diagnostic")
        return import_module(name, *args, **kwargs)

    monkeypatch.setattr(builtins, "__import__", fail_import)
    with pytest.raises(mssql_py_core.OperationalError, match="dependencies") as caught:
        connect(
            {
                "server": "127.0.0.1,1",
                "authentication": "ActiveDirectoryDefault",
            }
        )
    assert "private-dependency" not in str(caught.value)


def test_non_entra_and_custom_provider_do_not_require_sdk(
    mock_client_context, monkeypatch
):
    async def run():
        monkeypatch.setitem(sys.modules, "azure.identity.aio", None)
        monkeypatch.setitem(sys.modules, "aiohttp", None)
        raw = await connect(mock_client_context)
        await raw.close()

        class Credential:
            async def get_token(self, scope):
                return SimpleNamespace(token="custom-without-sdk")

        context = {
            key: value
            for key, value in mock_client_context.items()
            if key != "access_token"
        }
        custom = await connect(context, token_provider=Credential())
        await custom.close()

    asyncio.run(run())


@pytest.mark.parametrize(
    "mode",
    [
        "ActiveDirectoryInteractive",
        "ActiveDirectoryDeviceCodeFlow",
        "ActiveDirectoryWorkloadIdentity",
    ],
)
def test_unimplemented_builtin_modes_fail_before_network(mode):
    with pytest.raises(mssql_py_core.NotSupportedError, match="built-in AQE"):
        connect({"server": "127.0.0.1,1", "authentication": mode})


def test_sync_factory_is_not_used_for_builtin_async_mode():
    with pytest.raises(mssql_py_core.InterfaceError, match="entra_id_token_factory"):
        connect(
            {
                "server": "127.0.0.1,1",
                "authentication": "ActiveDirectoryServicePrincipal",
                "user_name": "client-id",
                "password": "secret",
                "entra_id_token_factory": lambda *args: b"sync-token",
            }
        )


@pytest.mark.parametrize("mode,class_name,options", MODES)
def test_actual_sdk_construction_and_close_without_token_network(
    builtin_context, monkeypatch, mode, class_name, options
):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    actual_class = getattr(aio, class_name)
    closed = []

    def construct(**kwargs):
        credential = actual_class(**kwargs)
        actual_close = credential.close

        async def get_token(scope, **token_kwargs):
            assert token_kwargs == (
                {"tenant_id": "test-tenant"} if class_name == "DefaultAzureCredential" else {}
            )
            return SimpleNamespace(token="sdk-construction-test")

        async def close():
            await actual_close()
            closed.append(credential)

        monkeypatch.setattr(credential, "get_token", get_token)
        monkeypatch.setattr(credential, "close", close)
        return credential

    monkeypatch.setattr(aio, class_name, construct)

    async def run():
        connection = await connect(dict(builtin_context, authentication=mode, **options))
        await connection.close()
        assert len(closed) == 1

    asyncio.run(run())

# Pooled managed identity through the private async pool. Credentials are synthetic and the
# mock server uses plaintext loopback TCP, so these cover native ownership and keying, not TLS
# or a real Entra identity.

CLIENT_ID = "11111111-2222-3333-4444-555555555555"
OTHER_CLIENT_ID = "21111111-2222-3333-4444-555555555555"
SYSTEM_PRINCIPAL_ID = "31111111-2222-3333-4444-555555555555"
OTHER_SYSTEM_PRINCIPAL_ID = "41111111-2222-3333-4444-555555555555"
SERVICE_PRINCIPAL_ID = "3aaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
OTHER_SERVICE_PRINCIPAL_ID = "4aaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
SERVICE_PRINCIPAL_CREDENTIAL = "secret"
ROTATED_SERVICE_PRINCIPAL_CREDENTIAL = "secret123"
# The tenant in the mock server's FEDAUTHINFO authority.
TENANT = "test-tenant"


def identity_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def pooled_connect(context, pool, *, tenant=TENANT, principal_id=None, **kwargs):
    if principal_id is not None:
        kwargs["managed_identity_principal_id"] = principal_id
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, managed_identity_tenant=tenant, **kwargs
        )


def service_principal_context(
    server, client_id=SERVICE_PRINCIPAL_ID, credential=SERVICE_PRINCIPAL_CREDENTIAL
):
    return {
        "server": server.sql_address,
        "database": "master",
        "authentication": "ActiveDirectoryServicePrincipal",
        "user_name": client_id,
        "password": credential,
        "encryption": "Optional",
    }


def pooled_service_principal_connect(context, pool, *, tenant=TENANT, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, entra_tenant=tenant, **kwargs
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


def test_service_principal_hit_is_token_free_and_closes_owned_credential(
    server, builtin_sdk
):
    async def run():
        caller = contextvars.ContextVar("pool-service-principal-caller")
        observed = []

        async def token(instance):
            observed.append(caller.get())
            return valid_token(instance)

        builtin_sdk.get_hook = token
        context = service_principal_context(server)
        async with identity_pool() as active:
            caller.set("miss")
            connection = await pooled_service_principal_connect(context, active)
            await select_one(connection)
            await connection.close()
            logins = server.connection_count()

            caller.set("hit")
            connection = await pooled_service_principal_connect(
                dict(reversed(list(context.items()))), active
            )
            await select_one(connection)
            await connection.close()
            assert server.connection_count() == logins

        assert observed == ["miss"]
        assert len(builtin_sdk.instances) == 1
        credential = builtin_sdk.instances[0]
        assert credential.name == "ClientSecretCredential"
        assert credential.kwargs == {
            "tenant_id": TENANT,
            "client_id": SERVICE_PRINCIPAL_ID,
            "client_secret": SERVICE_PRINCIPAL_CREDENTIAL,
            "authority": "login.microsoftonline.com",
        }
        assert credential.close_calls == 1
        assert credential.close_finished

    asyncio.run(run())


def test_service_principal_client_and_credential_changes_open_distinct_sessions(
    server, builtin_sdk
):
    async def run():
        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        contexts = [
            service_principal_context(server),
            service_principal_context(server, credential=ROTATED_SERVICE_PRINCIPAL_CREDENTIAL),
            service_principal_context(server, client_id=OTHER_SERVICE_PRINCIPAL_ID),
        ]
        async with identity_pool() as active:
            for context in contexts:
                connection = await pooled_service_principal_connect(context, active)
                await connection.close()

        assert server.connection_count() == 3
        assert len(builtin_sdk.instances) == 3
        assert [instance.kwargs["client_id"] for instance in builtin_sdk.instances] == [
            SERVICE_PRINCIPAL_ID,
            SERVICE_PRINCIPAL_ID,
            OTHER_SERVICE_PRINCIPAL_ID,
        ]
        assert [instance.kwargs["client_secret"] for instance in builtin_sdk.instances] == [
            SERVICE_PRINCIPAL_CREDENTIAL,
            ROTATED_SERVICE_PRINCIPAL_CREDENTIAL,
            SERVICE_PRINCIPAL_CREDENTIAL,
        ]
        assert all(
            instance.close_calls == 1 and instance.close_finished
            for instance in builtin_sdk.instances
        )

    asyncio.run(run())


def test_service_principal_rejects_server_tenant_before_credential_construction(
    server, builtin_sdk
):
    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as rejected:
                await pooled_service_principal_connect(
                    service_principal_context(server),
                    active,
                    tenant="other-tenant",
                )
        assert isinstance(rejected.value.__cause__, ValueError)
        assert str(rejected.value.__cause__) == "Entra authority tenant changed"
        assert not builtin_sdk.instances
        assert server.get_last_access_token() is None

    asyncio.run(run())


def test_service_principal_rejects_ambiguous_tenant_inputs_before_io(server, builtin_sdk):
    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.InterfaceError):
                mssql_py_core.PyAsyncConnection.connect(
                    service_principal_context(server),
                    pool=active,
                    entra_tenant=TENANT,
                    managed_identity_tenant=TENANT,
                )
        assert not builtin_sdk.instances
        assert server.connection_count() == 0

    asyncio.run(run())


def test_service_principal_constructor_failure_redacts_the_credential(
    server, builtin_sdk, monkeypatch
):
    import azure.identity.aio as aio

    credential = "raw-credential-sentinel"

    def construct(**kwargs):
        raise RuntimeError(f"private constructor received {kwargs['client_secret']}")

    monkeypatch.setattr(aio, "ClientSecretCredential", construct)

    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_service_principal_connect(
                    service_principal_context(server, credential=credential),
                    active,
                )
        rendered = "".join(traceback.format_exception(caught.value))
        assert credential not in rendered
        assert not builtin_sdk.instances
        assert server.get_last_access_token() is None

    asyncio.run(run())


def test_system_assigned_identity_hit_reuses_session_without_client_id(
    context, server, builtin_sdk
):
    async def run():
        system_assigned = dict(context)
        system_assigned.pop("user_name")

        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with identity_pool() as active:
            for _ in range(2):
                connection = await pooled_connect(
                    system_assigned,
                    active,
                    principal_id=SYSTEM_PRINCIPAL_ID,
                )
                await select_one(connection)
                await connection.close()

        assert server.connection_count() == 1
        assert len(builtin_sdk.instances) == 1
        assert builtin_sdk.instances[0].kwargs == {"_exclude_workload_identity_credential": True}
        assert builtin_sdk.instances[0].close_calls == 1

    asyncio.run(run())


def test_system_assigned_identity_excludes_workload_identity_fallback(
    context, server, monkeypatch, tmp_path
):
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    real_credential = aio.ManagedIdentityCredential
    selected = []
    token_file = tmp_path / "federated-token"
    token_file.write_text("synthetic-token")
    monkeypatch.delenv("IDENTITY_ENDPOINT", raising=False)
    monkeypatch.delenv("MSI_ENDPOINT", raising=False)
    monkeypatch.setenv("AZURE_AUTHORITY_HOST", "https://login.microsoftonline.com")
    monkeypatch.setenv("AZURE_CLIENT_ID", CLIENT_ID)
    monkeypatch.setenv("AZURE_TENANT_ID", TENANT)
    monkeypatch.setenv("AZURE_FEDERATED_TOKEN_FILE", str(token_file))

    class Credential:
        def __init__(self, **kwargs):
            self.actual = real_credential(**kwargs)
            selected.append(type(self.actual._credential).__name__)

        async def get_token(self, scope):
            assert scope == "https://database.windows.net/.default"
            return SimpleNamespace(token="opaque", expires_on=int(time.time()) + 3600)

        async def close(self):
            await self.actual.close()

    monkeypatch.setattr(aio, "ManagedIdentityCredential", Credential)

    async def run():
        system_assigned = dict(context)
        system_assigned.pop("user_name")
        async with identity_pool() as active:
            connection = await pooled_connect(
                system_assigned,
                active,
                principal_id=SYSTEM_PRINCIPAL_ID,
            )
            await select_one(connection)
            await connection.close()

    asyncio.run(run())
    assert selected == ["ImdsCredential"]
    assert server.connection_count() == 1


def test_system_assigned_identity_replacement_cannot_hit_the_old_principal(
    context, server, builtin_sdk
):
    async def run():
        system_assigned = dict(context)
        system_assigned.pop("user_name")

        async def token(instance):
            return valid_token(instance)

        builtin_sdk.get_hook = token
        async with identity_pool() as active:
            for principal_id in (SYSTEM_PRINCIPAL_ID, OTHER_SYSTEM_PRINCIPAL_ID):
                connection = await pooled_connect(
                    system_assigned,
                    active,
                    principal_id=principal_id,
                )
                await select_one(connection)
                await connection.close()

        assert server.connection_count() == 2
        assert len(builtin_sdk.instances) == 2

    asyncio.run(run())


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
        async with identity_pool() as active:
            caller.set("first")
            connection = await pooled_connect(context, active)
            await select_one(connection)
            await connection.close()
            logins = server.connection_count()

            caller.set("hit")
            connection = await pooled_connect(dict(reversed(list(context.items()))), active)
            await select_one(connection)
            await connection.close()
            assert server.connection_count() == logins
            assert observed == ["first"]

            # Disabling discards idle clients; replacement uses this call's factory.
            active.disable()
            active.enable()
            caller.set("replacement")
            connection = await pooled_connect(context, active)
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
        async with identity_pool() as active:
            active.disable()
            for _ in range(2):
                connection = await pooled_connect(context, active)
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
        async with identity_pool() as active:
            for options in (context, dict(context, **change)):
                connection = await pooled_connect(options, active)
                await select_one(connection)
                await connection.close()
        assert len(builtin_sdk.instances) == 2
        assert server.connection_count() == 2

    asyncio.run(run())


def test_unexpected_server_tenant_is_rejected_before_credential_use(
    context, server, builtin_sdk
):
    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.OperationalError) as rejected:
                await pooled_connect(context, active, tenant="other-tenant")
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
        async with identity_pool(acquire_timeout=1 if interrupt == "timeout" else 10) as active:
            future = asyncio.ensure_future(pooled_connect(context, active))
            await asyncio.wait_for(started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            else:
                with pytest.raises(mssql_py_core.OperationalError) as caught:
                    await future
                assert caught.value.pool_reason == "AcquireTimeout"
            await asyncio.wait_for(settled.wait(), 5)
            for _ in range(20):
                if builtin_sdk.instances[0].close_finished:
                    break
                await asyncio.sleep(0.05)
            assert builtin_sdk.instances[0].close_finished
            assert server.get_last_access_token() is None
            connection = await pooled_connect(context, active)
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
        async with identity_pool() as active:
            connection = await pooled_connect(context, active)
            await connection.close()
            for _ in range(20):
                gc.collect()
                if references[0]() is None:
                    break
                await asyncio.sleep(0)
            assert references[0]() is None
            connection = await pooled_connect(context, active)
            await connection.close()
            assert len(references) == 1

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "failure, provider",
    [
        ("get-token", "managed-identity"),
        ("constructor", "managed-identity"),
        ("close", "managed-identity"),
        ("spoofed-tenant", "managed-identity"),
        ("token-property", "managed-identity"),
        ("expiry-property", "managed-identity"),
        ("spoofed-validation-type", "managed-identity"),
        ("spoofed-validation-value", "managed-identity"),
        ("get-token", "service-principal"),
    ],
)
def test_provider_failure_redacts_the_complete_exception_chain(
    context, server, builtin_sdk, monkeypatch, disabled, failure, provider
):
    read_properties = []
    messages = []
    sdk_secret = "sdk-client-secret-sentinel"
    connection_secret = "connection-option-secret-sentinel"
    is_service_principal = provider == "service-principal"
    secret_suffix = f": {sdk_secret}" if is_service_principal else ""

    class Logger:
        def py_core_log(self, _level, message, _module, _line):
            messages.append(message)

    def fail():
        try:
            raise RuntimeError(f"private-sdk-inner-diagnostic{secret_suffix}")
        except RuntimeError as cause:
            error_type, message = {
                "spoofed-tenant": (ValueError, "Entra authority tenant changed"),
                "spoofed-validation-type": (
                    TypeError, "Async token provider must return integer expires_on"
                ),
                "spoofed-validation-value": (
                    ValueError, "Async token provider returned an empty token"
                ),
            }.get(failure, (ValueError, f"private-sdk-diagnostic{secret_suffix}"))
            error = error_type(message)
            if hasattr(error, "add_note"):
                error.add_note(f"private-sdk-note{secret_suffix}")
            if failure == "close":
                raise error
            raise error from cause

    async def run():
        async def token(instance):
            if failure in ("token-property", "expiry-property"):
                class TokenResult:
                    @property
                    def token(self):
                        read_properties.append("token")
                        if failure == "token-property":
                            fail()
                        return instance.token

                    @property
                    def expires_on(self):
                        read_properties.append("expires_on")
                        fail()

                return TokenResult()
            if failure != "close":
                fail()
            return valid_token(instance)

        async def close(instance):
            fail()

        if failure == "constructor":
            import azure.identity.aio as aio

            def construct(**kwargs):
                fail()

            monkeypatch.setattr(aio, "ManagedIdentityCredential", construct)
        if failure == "close":
            builtin_sdk.close_hook = close

        builtin_sdk.get_hook = token
        connection_context = (
            service_principal_context(server, credential=connection_secret)
            if is_service_principal
            else context
        )
        connect_with_pool = (
            pooled_service_principal_connect if is_service_principal else pooled_connect
        )
        async with identity_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await connect_with_pool(connection_context, active, python_logger=Logger())
            assert server.get_last_access_token() is None
            if is_service_principal:
                failed_credential = builtin_sdk.instances[0]
                assert failed_credential.kwargs["client_secret"] == connection_secret
                assert failed_credential.close_calls == 1
                assert failed_credential.close_finished
                assert messages
                failure_logs = "\n".join(messages)
                for secret in (sdk_secret, connection_secret):
                    assert secret not in failure_logs

                async def recover(instance):
                    return valid_token(instance)

                builtin_sdk.get_hook = recover
                connection = await connect_with_pool(
                    connection_context, active, python_logger=Logger()
                )
                await select_one(connection)
                await connection.close()
                assert failed_credential.close_calls == 1
        rendered = "".join(traceback.format_exception(caught.value))
        assert "private-sdk-" not in rendered
        assert "Entra authority tenant changed" not in rendered
        assert isinstance(caught.value.__cause__, RuntimeError)
        assert str(caught.value.__cause__) == "Async Entra credential provider failed"
        if failure != "constructor":
            assert builtin_sdk.instances[0].close_calls == 1
            assert builtin_sdk.instances[0].close_finished
        if is_service_principal:
            for secret in (sdk_secret, connection_secret):
                assert secret not in rendered
            assert len(builtin_sdk.instances) == 2
            assert builtin_sdk.instances[1].close_calls == 1
            assert builtin_sdk.instances[1].close_finished
        if failure in ("token-property", "expiry-property"):
            assert read_properties == (
                ["token"] if failure == "token-property" else ["token", "expires_on"]
            )

    asyncio.run(run())


def test_provider_cancellation_remains_cancellation(context, server, builtin_sdk):
    async def run():
        async def token(instance):
            raise asyncio.CancelledError

        builtin_sdk.get_hook = token
        async with identity_pool() as active:
            with pytest.raises(asyncio.CancelledError):
                await pooled_connect(context, active)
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
        async with identity_pool() as active:
            future = asyncio.ensure_future(pooled_connect(context, active))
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
        active = identity_pool(shutdown_timeout=2)
        future = asyncio.ensure_future(pooled_connect(context, active))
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
            with pytest.raises(mssql_py_core.OperationalError) as caught:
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
        active = identity_pool(acquire_timeout=1 if interrupt == "timeout" else 10)
        if disabled:
            active.disable()
        future = asyncio.ensure_future(pooled_connect(context, active))
        shutdown = None
        try:
            await asyncio.wait_for(started.wait(), 5)
            if interrupt == "cancel":
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            elif interrupt == "timeout":
                with pytest.raises(mssql_py_core.OperationalError) as caught:
                    await future
                assert caught.value.pool_reason == "AcquireTimeout"
            else:
                shutdown = asyncio.ensure_future(active.aclose())
                with pytest.raises(mssql_py_core.InterfaceError) as caught:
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
        active = identity_pool(shutdown_timeout=10 if interrupt == "cancel" else 0.5)
        future = asyncio.ensure_future(pooled_connect(context, active))
        shutdown = None
        try:
            await asyncio.wait_for(closing.wait(), 5)
            if interrupt == "credential-timeout":
                await asyncio.wait_for(close_cancelled.wait(), 10)
                with pytest.raises(mssql_py_core.OperationalError):
                    await future
            else:
                future.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await future
            shutdown = asyncio.ensure_future(active.aclose())
            if interrupt != "cancel":
                with pytest.raises(mssql_py_core.OperationalError) as caught:
                    await asyncio.wait_for(shutdown, 5)
                assert caught.value.pool_reason == "ShutdownTimeout"
            else:
                done, _ = await asyncio.wait([shutdown], timeout=0.1)
                assert not done
                shutdown.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await shutdown
            assert not builtin_sdk.instances[0].close_finished
            with pytest.raises(mssql_py_core.InterfaceError) as caught:
                await pooled_connect(context, active)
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


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "expiry,cause_type,cause_message",
    [
        (Ellipsis, TypeError, "Async token provider must return integer expires_on"),
        (None, TypeError, "Async token provider must return integer expires_on"),
        (True, TypeError, "Async token provider must return integer expires_on"),
        (1.5, TypeError, "Async token provider must return integer expires_on"),
        ("invalid", TypeError, "Async token provider must return integer expires_on"),
        (2**63 - 1, ValueError, "Async token provider returned invalid expires_on"),
        (2**100, ValueError, "Async token provider returned invalid expires_on"),
        (0, None, None),
        ("near-expiry", None, None),
    ],
)
def test_ineligible_token_metadata_fails_without_sending_the_token(
    context, server, builtin_sdk, expiry, cause_type, cause_message, disabled
):
    async def run():
        async def token(instance):
            if expiry is Ellipsis:
                return SimpleNamespace(token=instance.token)
            # The default refresh margin is 300 seconds.
            value = int(time.time()) + 10 if expiry == "near-expiry" else expiry
            return SimpleNamespace(token=instance.token, expires_on=value)

        builtin_sdk.get_hook = token
        async with identity_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active)
        if cause_type is None:
            assert caught.value.__cause__ is None
        else:
            assert isinstance(caught.value.__cause__, cause_type)
            assert str(caught.value.__cause__) == cause_message
        assert server.get_last_access_token() is None
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize(
    "token,cause_type,cause_message",
    [
        (Ellipsis, TypeError, "Async token provider must return an object with a non-empty string token"),
        (None, TypeError, "Async token provider must return an object with a non-empty string token"),
        ("", ValueError, "Async token provider returned an empty token"),
        (" \t ", ValueError, "Async token provider returned an empty token"),
    ],
)
def test_invalid_token_preserves_controlled_validation_cause(
    context, server, builtin_sdk, token, cause_type, cause_message, disabled
):
    async def run():
        async def acquire(instance):
            result = valid_token(instance)
            if token is Ellipsis:
                del result.token
            else:
                result.token = token
            return result

        builtin_sdk.get_hook = acquire
        async with identity_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active)
        cause = caught.value.__cause__
        assert isinstance(cause, cause_type)
        assert str(cause) == cause_message
        assert cause.__cause__ is None and cause.__context__ is None
        assert server.get_last_access_token() is None
        assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


@pytest.mark.parametrize("disabled", [False, True])
@pytest.mark.parametrize("cleanup_failure", ["close", "scheduling"])
def test_driver_validation_cause_survives_credential_close_failure(
    context, server, builtin_sdk, monkeypatch, disabled, cleanup_failure
):
    async def run():
        async def token(instance):
            return SimpleNamespace(token=instance.token)

        async def close(instance):
            raise RuntimeError("private-sdk-close-diagnostic")

        rejected_close = []
        if cleanup_failure == "scheduling":
            schedule = asyncio.ensure_future

            def reject_close(awaitable, **kwargs):
                if getattr(getattr(awaitable, "cr_code", None), "co_name", "") == "close":
                    rejected_close.append(True)
                    raise RuntimeError("private-scheduler-diagnostic")
                return schedule(awaitable, **kwargs)

            monkeypatch.setattr(asyncio, "ensure_future", reject_close)

        builtin_sdk.get_hook = token
        builtin_sdk.close_hook = close
        async with identity_pool() as active:
            if disabled:
                active.disable()
            with pytest.raises(mssql_py_core.OperationalError) as caught:
                await pooled_connect(context, active)
        assert isinstance(caught.value.__cause__, TypeError)
        assert str(caught.value.__cause__) == "Async token provider must return integer expires_on"
        rendered = "".join(traceback.format_exception(caught.value))
        assert "private-sdk-close-diagnostic" not in rendered
        assert "private-scheduler-diagnostic" not in rendered
        assert server.get_last_access_token() is None
        assert rejected_close == ([True] if cleanup_failure == "scheduling" else [])
        if cleanup_failure == "close":
            assert builtin_sdk.instances[0].close_finished

    asyncio.run(run())


@pytest.mark.parametrize(
    "options, tenant",
    [
        ({"password": "client-secret"}, TENANT),
        ({"user_name": "not-a-uuid"}, TENANT),
        ({"authentication": "ActiveDirectoryDefault"}, TENANT),
        ({"authentication": "SqlPassword", "password": "pw"}, TENANT),
        ({}, "common"),
        ({}, ""),
        ({"unknown": "sensitive-value"}, TENANT),
    ],
    ids=[
        "password", "invalid-selector", "default-chain", "sql-with-tenant",
        "multi-tenant", "empty-tenant", "unknown-option",
    ],
)
def test_unapproved_identity_configuration_fails_before_credentials_or_io(
    context, server, builtin_sdk, options, tenant
):
    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(dict(context, **options), active, tenant=tenant)
        assert not builtin_sdk.instances
        assert server.connection_count() == 0

    asyncio.run(run())


def test_managed_identity_without_a_trusted_tenant_is_not_pooled(context, server, builtin_sdk):
    async def run():
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(context, active, tenant=None)
        assert not builtin_sdk.instances

    asyncio.run(run())


@pytest.mark.parametrize(
    "principal_id",
    [None, "not-a-uuid", "00000000-0000-0000-0000-000000000000"],
)
def test_system_assigned_identity_requires_a_trusted_principal_before_io(
    context, server, builtin_sdk, principal_id
):
    async def run():
        system_assigned = dict(context)
        system_assigned.pop("user_name")
        async with identity_pool() as active:
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(
                    system_assigned,
                    active,
                    principal_id=principal_id,
                )
        assert not builtin_sdk.instances
        assert server.connection_count() == 0

    asyncio.run(run())


def test_tenant_requires_the_private_pool(context, server, builtin_sdk):
    async def run():
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            with pytest.raises(mssql_py_core.InterfaceError, match="private async pool"):
                mssql_py_core.PyAsyncConnection.connect(context, entra_tenant=TENANT)
            with pytest.raises(mssql_py_core.InterfaceError, match="private async pool"):
                mssql_py_core.PyAsyncConnection.connect(context, managed_identity_tenant=TENANT)
            with pytest.raises(mssql_py_core.InterfaceError, match="private async pool"):
                mssql_py_core.PyAsyncConnection.connect(
                    context,
                    managed_identity_principal_id=SYSTEM_PRINCIPAL_ID,
                )
        assert not builtin_sdk.instances
        assert server.connection_count() == 0

    asyncio.run(run())
