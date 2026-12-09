# Connection and query microbenchmark

Each sample opens a connection, queries `sys.columns`, and closes the
connection. It measures that full lifecycle, not query execution alone.

First follow the [local build instructions](../README.md#build-from-source).
From `mssql-js/perf`, run:

```sh
node query.mjs off
node query.mjs on
node query.mjs overlap
```

Set `SQL_PASSWORD` for the SQL login. `DB_HOST` defaults to `localhost` and
`DB_USER` to `sa`; `DB_PORT` defaults to 1433. The helper uses database `master` and trusts the
server certificate. Use a disposable test environment.

The default (`off`) and `on` run the identical single-request workload. `overlap`
instead opens two requests on one negotiated connection before draining either.
Each run emits JSON with mode, workload, operations/second and raw sample
periods in seconds. Add `--smoke` after the mode for one checked execution
without timings; a smoke result is not performance evidence.
