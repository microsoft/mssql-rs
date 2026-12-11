# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import time

import mssql_py_core
import pytest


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
    deadline = time.monotonic() + 5.0
    while True:
        physical, = mock_tds_server.get_connections()
        if physical.transport_closed or time.monotonic() >= deadline:
            break
        time.sleep(0.01)
    assert physical.transport_closed
    assert physical.protocol_violations == []
