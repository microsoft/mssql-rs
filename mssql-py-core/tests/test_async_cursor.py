# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Tests for asynchronous cursor registration, creation, and lifecycle."""

import asyncio
import gc
import warnings

import mssql_py_core
import pytest


async def connect(client_context, *, autocommit=True):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return await mssql_py_core.PyAsyncConnection.connect(
            client_context, autocommit=autocommit
        )


@pytest.mark.parametrize("mars", [False, True])
async def test_mars_async_cursor_isolation(mars_cursor_fixture, mars):
    client_context, (left, right) = mars_cursor_fixture
    conn = await connect({**client_context, "mars_enabled": mars})
    try:
        assert conn.mars_enabled is mars
        first = conn.cursor()
        await first.execute(left, use_prepare=False)
        spid, n = await first.fetchone()
        assert spid > 0 and n == 11
        if not mars:
            assert tuple(await first.fetchone()) == (spid, 12)
            assert await first.fetchone() is None
            await first.close()

        second = conn.cursor()
        await second.execute(right, use_prepare=False)
        assert tuple(await second.fetchone()) == (spid, 21)
        if mars:
            # The first cursor still has unread results when closed.
            await first.close()
        assert tuple(await second.fetchone()) == (spid, 22)
        assert await second.fetchone() is None
        await second.close()
    finally:
        await conn.close()


@pytest.mark.parametrize(
    "context_fixture",
    ["mock_client_context", pytest.param("client_context", marks=pytest.mark.integration)],
)
def test_retained_cursor_survives_connection_wrapper_collection(
    request, context_fixture
):
    async def run():
        conn = await connect(request.getfixturevalue(context_fixture))
        cursor = conn.cursor()
        del conn
        gc.collect()

        try:
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await cursor.fetchone() is not None
        finally:
            await cursor.close()

    asyncio.run(run())


@pytest.mark.parametrize(
    "context_fixture",
    ["mock_client_context", pytest.param("client_context", marks=pytest.mark.integration)],
)
def test_cursor_close_preserves_parent_and_sibling(request, context_fixture):
    async def run():
        conn = await connect(request.getfixturevalue(context_fixture))
        try:
            first = conn.cursor()
            sibling = conn.cursor()
            await first.execute("SELECT 1", use_prepare=False)
            await first.close()

            assert not conn.closed
            await sibling.execute("SELECT 1", use_prepare=False)
            assert await sibling.fetchone() is not None
            await sibling.close()
            assert await conn.commit() is None
        finally:
            await conn.close()

    asyncio.run(run())


@pytest.mark.parametrize(
    "context_fixture",
    ["mock_client_context", pytest.param("client_context", marks=pytest.mark.integration)],
)
@pytest.mark.parametrize(
    "operation", ["execute", "executemany", "fetchone", "fetchmany", "fetchall", "nextset"]
)
def test_retained_cursor_rejects_work_after_connection_close(
    request, context_fixture, operation
):
    async def run():
        conn = await connect(request.getfixturevalue(context_fixture))
        cursor = conn.cursor()
        await conn.close()

        arguments = {
            "execute": ("SELECT 1",),
            "executemany": ("SELECT ?", [(1,)]),
        }
        with pytest.raises(mssql_py_core.InterfaceError, match="Connection is closed"):
            await getattr(cursor, operation)(*arguments.get(operation, ()))
        assert await cursor.close() is None

    asyncio.run(run())


@pytest.mark.parametrize(
    "context_fixture",
    ["mock_client_context", pytest.param("client_context", marks=pytest.mark.integration)],
)
@pytest.mark.parametrize("operation", ["fetchone", "fetchmany", "fetchall", "nextset"])
def test_buffered_cursor_rejects_work_after_connection_close(
    request, context_fixture, operation
):
    async def run():
        conn = await connect(request.getfixturevalue(context_fixture))
        cursor = conn.cursor()
        try:
            await cursor.executemany("SELECT ?", [(1,), (2,)], use_prepare=False)
        finally:
            await conn.close()

        with pytest.raises(mssql_py_core.InterfaceError, match="Connection is closed"):
            await getattr(cursor, operation)()
        assert await cursor.close() is None

    asyncio.run(run())


@pytest.mark.integration
def test_cursor_close_drains_results_and_rejects_further_use(client_context):
    async def run():
        conn = await connect(client_context)
        try:
            cursor = conn.cursor()
            await cursor.execute("SELECT CAST(? AS int)", 1)
            assert await cursor.close() is None
            assert await cursor.close() is None
            with pytest.raises(RuntimeError, match="Cursor is closed"):
                await cursor.execute("SELECT 1")
            with pytest.raises(RuntimeError, match="Cursor is closed"):
                cursor.setinputsizes([(4, 0, 0)])
        finally:
            await conn.close()

    asyncio.run(run())


def test_cursor_close_after_connection_close_is_noop(mock_client_context):
    async def run():
        conn = await connect(mock_client_context)
        cursor = conn.cursor()
        await conn.close()

        assert await cursor.close() is None
        assert await cursor.close() is None
        with pytest.raises(RuntimeError, match="Cursor is closed"):
            await cursor.execute("SELECT 1")

    asyncio.run(run())


def test_cursor_close_without_execute_is_idempotent(mock_client_context):
    async def run():
        conn = await connect(mock_client_context)
        try:
            cursor = conn.cursor()
            assert await cursor.close() is None
            assert await cursor.close() is None
            with pytest.raises(RuntimeError, match="Cursor is closed"):
                await cursor.execute("SELECT 1")
        finally:
            await conn.close()

    asyncio.run(run())


def test_cursor_close_can_retry_after_another_cursor_releases_results(
    mock_client_context,
):
    async def run():
        conn = await connect(mock_client_context)
        try:
            owner = conn.cursor()
            blocked = conn.cursor()
            await owner.execute("SELECT 1", use_prepare=False)

            with pytest.raises(mssql_py_core.InterfaceError, match="busy with another cursor"):
                blocked.close()

            await owner.close()
            assert await blocked.close() is None
            with pytest.raises(RuntimeError, match="Cursor is closed"):
                blocked.setinputsizes([(4, 0, 0)])
        finally:
            await conn.close()

    asyncio.run(run())


def test_dropped_cursor_with_unread_rows_does_not_leave_connection_busy(
    mock_client_context,
):
    async def run():
        conn = await connect(mock_client_context)
        try:
            cursor = conn.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            del cursor
            gc.collect()

            for _ in range(100):
                await asyncio.sleep(0.01)
                probe = conn.cursor()
                try:
                    await probe.execute("SET NOCOUNT ON", use_prepare=False)
                except mssql_py_core.InterfaceError as error:
                    if "busy" in str(error).lower():
                        continue
                    assert "broken" in str(error).lower()
                    break
                else:
                    await probe.close()
                    break
            else:
                pytest.fail("Dropped cursor left the connection permanently busy")
        finally:
            await conn.close()

    asyncio.run(run())


def test_dropped_idle_cursor_does_not_break_another_cursor(mock_client_context):
    async def run():
        conn = await connect(mock_client_context)
        try:
            idle = conn.cursor()
            await idle.execute("SET NOCOUNT ON", use_prepare=False)

            owner = conn.cursor()
            await owner.execute("SELECT 1", use_prepare=False)

            del idle
            gc.collect()

            await owner.close()
            probe = conn.cursor()
            await probe.execute("SET NOCOUNT ON", use_prepare=False)
            await probe.close()
        finally:
            await conn.close()

    asyncio.run(run())


@pytest.mark.integration
@pytest.mark.parametrize("transaction_method", ["commit", "rollback"])
def test_transaction_operation_drains_pending_cursor_results(
    client_context, transaction_method
):
    async def run():
        conn = await connect(client_context, autocommit=False)
        try:
            cursor = conn.cursor()
            await cursor.execute("SELECT 1", use_prepare=False)
            assert await getattr(conn, transaction_method)() is None
            await cursor.close()
            assert await getattr(conn, transaction_method)() is None
        finally:
            await conn.close()

    asyncio.run(run())


def test_module_exposes_pyasynccursor():
    """PyAsyncCursor is registered on the extension module."""
    assert hasattr(mssql_py_core, "PyAsyncCursor")
    assert hasattr(mssql_py_core.PyAsyncCursor, "setinputsizes")
    assert hasattr(mssql_py_core.PyAsyncCursor, "executemany")
    assert hasattr(mssql_py_core.PyAsyncCursor, "rowcount")
    assert hasattr(mssql_py_core.PyAsyncCursor, "close")
    assert hasattr(mssql_py_core, "TableValuedParameter")
    assert mssql_py_core.SQL_XML == 241
    assert mssql_py_core.SQL_JSON == 244
    assert mssql_py_core.SQL_VECTOR == 245


def test_async_api_exposes_user_facing_docstrings():
    cursor_doc = " ".join(mssql_py_core.PyAsyncCursor.__doc__.split())
    assert "only one cursor may own an active batch" in cursor_doc
    assert "row-producing execute retains ownership" in cursor_doc
    assert "transaction completion drains dormant results" in cursor_doc
    assert "Positional parameters use `?` markers" in mssql_py_core.PyAsyncCursor.execute.__doc__
    assert "consumed only after" in mssql_py_core.PyAsyncCursor.setinputsizes.__doc__
    close_doc = " ".join(mssql_py_core.PyAsyncCursor.close.__doc__.split())
    assert "Closing an already closed cursor is a no-op" in close_doc
    assert "table-valued parameter" in mssql_py_core.TableValuedParameter.__doc__


@pytest.mark.integration
def test_cursor_close_preserves_buffered_server_diagnostics(client_context):
    async def run():
        conn = await connect(client_context)
        try:
            cursor = conn.cursor()
            await cursor.execute(
                "SELECT 1; PRINT 'b3 cleanup details';"
                "RAISERROR ('b3 cleanup failure', 16, 1)",
                use_prepare=False,
            )
            with pytest.raises(mssql_py_core.DatabaseError, match="b3 cleanup failure") as error:
                await cursor.close()
            assert any(
                message["message"] == "b3 cleanup details"
                for message in error.value.info_messages
            )
        finally:
            await conn.close()

    asyncio.run(run())


def test_two_cursors_can_be_created(mock_client_context):
    """A second cursor on the same connection is allowed (documented behavior)."""
    async def run():
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            conn = await mssql_py_core.PyAsyncConnection.connect(mock_client_context)
            try:
                cur1 = conn.cursor()
                cur2 = conn.cursor()
                assert isinstance(cur1, mssql_py_core.PyAsyncCursor)
                assert isinstance(cur2, mssql_py_core.PyAsyncCursor)
                assert cur1 is not cur2
            finally:
                await conn.close()

    asyncio.run(run())


def test_cursor_snapshots_connection_timeout(mock_client_context):
    async def run():
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            conn = await mssql_py_core.PyAsyncConnection.connect(mock_client_context)
            try:
                conn.timeout = 30
                first_cursor = conn.cursor()
                assert first_cursor.timeout == 30

                conn.timeout = 5
                assert first_cursor.timeout == 30
                assert conn.cursor().timeout == 5
            finally:
                await conn.close()

    asyncio.run(run())


def test_conn_cursor_after_close_raises_connection_closed(mock_client_context):
    """cursor() on a closed connection raises RuntimeError."""
    async def run():
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            conn = await mssql_py_core.PyAsyncConnection.connect(mock_client_context)
            await conn.close()
            with pytest.raises(mssql_py_core.InterfaceError, match="Connection is closed"):
                conn.cursor()

    asyncio.run(run())
