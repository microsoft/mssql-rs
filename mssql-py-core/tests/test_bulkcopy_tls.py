# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Bulk copy over full-session and login-only TLS."""

import os

import mssql_py_core
import pytest


@pytest.mark.integration
@pytest.mark.parametrize("use_arrow", [False, True], ids=["rows", "arrow"])
@pytest.mark.parametrize(
    ("encryption", "trust_cert"),
    [("Mandatory", True), ("Optional", True), ("Optional", False)],
)
def test_bulkcopy_tls(client_context, use_arrow, encryption, trust_cert):
    data = [(1, 100), (2, None), (3, -300)]
    if use_arrow:
        pa = pytest.importorskip("pyarrow")
        source = pa.table(
            {
                "id": pa.array([row[0] for row in data], type=pa.int32()),
                "value": pa.array([row[1] for row in data], type=pa.int32()),
            }
        )
    else:
        source = iter(data)

    context = {
        **client_context,
        "encryption": encryption,
        "trust_server_certificate": trust_cert,
    }
    conn = mssql_py_core.PyCoreConnection(context)
    try:
        cursor = conn.cursor()
        cursor.execute(
            "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID"
        )
        actual = cursor.fetchone()[0]
        expected = "TRUE" if encryption == "Mandatory" else "FALSE"
        if (
            encryption == "Optional"
            and actual == "TRUE"
            and os.environ.get("MSSQL_BULKCOPY_TLS_REQUIRE_MODES") != "1"
        ):
            pytest.skip("Server forced encryption; login-only TLS was not exercised")
        assert actual == expected, (
            f"{encryption} expected encrypt_option {expected}, got {actual}"
        )
        cursor.execute("CREATE TABLE #BulkCopyTls (id INT, value INT)")
        bulkcopy = cursor.bulkcopy_arrow if use_arrow else cursor.bulkcopy
        result = bulkcopy("#BulkCopyTls", source, batch_size=2, keep_nulls=True)
        assert result["rows_copied"] == len(data)
        assert result["batch_count"] == 2

        cursor.execute("SELECT id, value FROM #BulkCopyTls ORDER BY id")
        assert [tuple(row) for row in cursor.fetchall()] == data
    finally:
        conn.close()
