# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import asyncio
import time

import mssql_py_core
import pytest


def assert_closed_without_violations(server):
    deadline = time.monotonic() + 5.0
    while True:
        physical, = server.get_connections()
        if physical.transport_closed or time.monotonic() >= deadline:
            break
        time.sleep(0.01)
    assert physical.transport_closed
    assert physical.protocol_violations == []


@pytest.mark.parametrize("mars", [False, True])
def test_two_cursor_results_on_one_transport(mock_client_context, mock_tds_server, mars):
    conn = mssql_py_core.PyCoreConnection({**mock_client_context, "mars_enabled": mars})
    try:
        assert conn.mars_enabled is mars
        first = conn.cursor()
        second = conn.cursor()
        first.execute("SELECT 1")
        if not mars:
            assert first.fetchall() == [(1,)]
        second.execute("SELECT CAST(1 AS BIGINT), 2, 3")
        if mars:
            assert first.fetchall() == [(1,)]
        first.close()
        assert second.fetchall() == [(1, 2, 3)]
        second.close()
        physical, = mock_tds_server.get_connections()
        assert physical.mars_negotiated is mars
        assert physical.protocol_violations == []
        if mars:
            assert len(set(physical.opened_sids)) >= 2
        else:
            assert not physical.opened_sids
    finally:
        conn.close()
    assert_closed_without_violations(mock_tds_server)


@pytest.mark.parametrize("use_prepare", [False, True])
@pytest.mark.parametrize("producer_fails", [False, True])
def test_async_streamed_json_tvp_mars(
    mock_client_context, mock_tds_server, use_prepare, producer_fails
):
    mock_tds_server.register_int_rows("SELECT @__mssql_py_0_1", ["n"], [[37]])

    async def run():
        conn = await mssql_py_core.PyAsyncConnection.connect(
            {**mock_client_context, "mars_enabled": True}, autocommit=True
        )
        try:
            cursor = conn.cursor()
            sibling = conn.cursor()
            pulled = []
            original = ValueError("producer failed")

            def rows():
                pulled.append(1)
                yield (mssql_py_core._JsonSnapshot('["' + "x" * 12000 + '"]'),)
                pulled.append(2)
                if producer_fails:
                    raise original
                yield (None,)

            tvp = mssql_py_core._StreamingTableValuedParameter(
                "dbo.T", [mssql_py_core.SQL_JSON], rows()
            )
            if producer_fails:
                with pytest.raises(ValueError) as error:
                    await cursor.execute("SELECT ?", tvp, use_prepare=use_prepare)
                assert error.value is original
            else:
                await cursor.execute("SELECT ?", tvp, use_prepare=use_prepare)
                assert await cursor.fetchall() == [(37,)]
            assert pulled == [1, 2]
            await sibling.execute("SELECT 1", use_prepare=False)
            assert await sibling.fetchall() == [(1,)]
            await cursor.close()
            await sibling.close()
        finally:
            await conn.close()

    asyncio.run(run())
    physical, = mock_tds_server.get_connections()
    assert physical.mars_negotiated
    assert_closed_without_violations(mock_tds_server)


@pytest.mark.parametrize("use_prepare", [False, True])
def test_async_streamed_json_tvp_cancel_while_parked(
    mock_client_context, mock_tds_server, use_prepare
):
    async def run():
        conn = await mssql_py_core.PyAsyncConnection.connect(
            {**mock_client_context, "mars_enabled": True}, autocommit=True
        )
        loop = asyncio.get_running_loop()
        original_call = loop.call_soon_threadsafe
        parked = asyncio.Event()
        held = []
        requests = 0

        def intercept(callback, *args, **kwargs):
            nonlocal requests
            if type(callback).__name__ == "RowRequest":
                requests += 1
                if requests == 2:
                    held.append(callback)
                    return original_call(parked.set)
            return original_call(callback, *args, **kwargs)

        loop.call_soon_threadsafe = intercept
        try:
            cursor = conn.cursor()
            sibling = conn.cursor()
            pulled = []

            def rows():
                pulled.append(1)
                yield (mssql_py_core._JsonSnapshot('["' + "x" * 12000 + '"]'),)
                pulled.append(2)
                yield (None,)

            tvp = mssql_py_core._StreamingTableValuedParameter(
                "dbo.T", [mssql_py_core.SQL_JSON], rows()
            )
            pending = cursor.execute("SELECT ?", tvp, use_prepare=use_prepare)
            await asyncio.wait_for(parked.wait(), 10)
            assert requests == 2 and pulled == [1] and len(held) == 1
            await asyncio.wait_for(pending._cancel_and_settle(), 10)
            with pytest.raises((asyncio.CancelledError, mssql_py_core.OperationalError)):
                await pending
            await sibling.execute("SELECT 1", use_prepare=False)
            assert await sibling.fetchall() == [(1,)]
            await cursor.close()
            await sibling.close()
        finally:
            loop.call_soon_threadsafe = original_call
            await conn.close()

    asyncio.run(run())
    physical, = mock_tds_server.get_connections()
    assert physical.mars_negotiated
    assert_closed_without_violations(mock_tds_server)
