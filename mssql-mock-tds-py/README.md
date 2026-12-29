# mssql-mock-tds Python bindings

Testing-only Python bindings for the
[mock TDS server](https://github.com/microsoft/mssql-rs/blob/main/mssql-mock-tds/README.md).
The server accepts SQL-password and FedAuth login flows without validating
credentials. It is not a database or authentication service.

The distribution name is `mssql-mock-tds`; the import name is `mssql_mock_tds`.
Wheel publishing is currently configured in the repository's sandbox pipeline,
not a public PyPI release workflow.

## Build from source

Requires Python 3.11 or later and the repository's Rust toolchain. Non-Windows
builds also need OpenSSL development libraries. From a repository checkout,
with a Python virtual environment activated:

```sh
cd mssql-mock-tds-py
python -m pip install .
```

## Use in tests

```python
from mssql_mock_tds import PyMockTdsServer

with PyMockTdsServer(port=0) as server:
    print(server.sql_address)
```

The constructor binds to loopback; port `0` selects an available port. Entering
the context starts the server, and leaving it stops the listener. Put client
calls and assertions inside the context, and close clients before leaving it.
`server.sql_address` is `host,port`; `server.address` is `host:port`.

Use `get_connections()`, `get_last_access_token()`, or
`has_received_token(token)` to inspect received connections and FedAuth tokens.
Keep token values out of logs. For explicit lifecycle management, call
`start()` and `stop()`; an instance cannot be restarted after it has started.

For recovery tests, call `set_session_recovery(True)` before connecting and
`close_connection_after(query)` to register a SELECT-1 response followed by
transport closure. `get_connections()` exposes each connection's `recovery_login`
flag, `request_count` (received SQL-batch/RPC headers), and `transport_closed`.
Before triggering recovery, wait with a timeout for the initial connection's
`transport_closed` flag.

`RESETCONNECTION` requests are acknowledged by default so cached sessions can be
reset on checkout; call `set_reset_connection_ack(False)` to model a server that
omits the acknowledgement (`set_reset_connection_ack(True)` re-enables it). The
acknowledgement models the protocol response only, not real session cleanup.

For MARS tests, `PyMockTdsServer(empty_eom_delay_ms=300)` ends every response
on a MARS session with a payload-free end-of-message packet sent that many
milliseconds later. A request that read its final DONE stays pending
server-side until then, and a COMMIT, SAVE or rollback to a savepoint sent
meanwhile fails with error 3981 and ends the transaction (a BEGIN outside a
transaction, or a full ROLLBACK that begins the next one, fails with error
3988), while a plain full ROLLBACK still runs, as the mock models SQL Server. `get_connections()` also reports whether each connection
negotiated MARS (`mars_negotiated`), the SMP session IDs its client opened,
in order (`opened_sids`), and each rule the client broke under MARS
(`protocol_violations`), which a test that expects success checks is empty.
That list is complete once `transport_closed` is true: the mock records a
connection's last frames, such as its FINs, after the client closes it.

`register_int_rows(query, columns, rows)` registers a result of INT columns for
`query`; it raises `ValueError` (leaving any prior registration unchanged) when
`columns` is empty or has 65,535 or more entries, when any column name exceeds
255 UTF-16 code units, or when any row's length differs from `columns`. These
bindings otherwise do not expose the full Rust query-registration API.
Unregistered queries receive an empty DONE response; the default registered
queries include `SELECT 1`. See the Rust README for protocol limitations.

## TLS

`PyMockTdsServer(tls=True)` uses TDS 7.4 TLS and searches for the repository's
test certificates relative to the working directory. It does not accept a
certificate path. Generate the
[test certificates](https://github.com/microsoft/mssql-rs/blob/main/mssql-tds/tests/test_certificates/README.md)
and run from the repository root, `mssql-tds`, or a sibling crate directory.
Certificates are not bundled in the wheel.

## License

MIT
