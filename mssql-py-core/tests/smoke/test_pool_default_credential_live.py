# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Live pooled ActiveDirectoryDefault against Azure SQL.

In the ACI smoke stage DefaultAzureCredential resolves to the attached
user-assigned managed identity: no environment or workload identity is
configured, and AZURE_CLIENT_ID selects MI_CLIENT_ID for the managed identity
leg. Opt-in: requires AQE_ENTRA_TEST=1, SQL_SERVER, SQL_DATABASE, MI_CLIENT_ID
and AZURE_TENANT_ID, and must run on Azure compute with that identity attached.
"""

import asyncio
import os
import warnings

import mssql_py_core
import pytest

from ..conftest import _build_context_async_entra

pytestmark = [pytest.mark.smoke, pytest.mark.integration]

SCOPE = "https://database.windows.net/.default"


def default_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=60, cleanup_timeout=30, shutdown_timeout=30)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def pooled_connect(context, pool, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, **kwargs
        )


def test_live_default_credential_keys_by_exact_token_and_closes_each_credential(monkeypatch):
    context = _build_context_async_entra("ActiveDirectoryDefault")
    missing = [key for key in ("MI_CLIENT_ID", "AZURE_TENANT_ID") if not os.environ.get(key)]
    if missing:
        pytest.fail("Live pooled Default configuration is missing: " + ", ".join(missing))
    # Pooled Default accepts no UID; the identity comes only from the credential chain.
    context.pop("user_name", None)
    # Pooled preparation accepts only the canonical string form.
    context["trust_server_certificate"] = "No"
    monkeypatch.setenv("AZURE_CLIENT_ID", os.environ["MI_CLIENT_ID"])
    tenant = os.environ["AZURE_TENANT_ID"]
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    constructed, requested, tokens, closed = [], [], [], []

    class ObservedDefault(aio.DefaultAzureCredential):
        def __init__(self, **kwargs):
            constructed.append(kwargs)
            super().__init__(**kwargs)

        async def get_token(self, *scopes, **kwargs):
            requested.append((scopes, kwargs))
            result = await super().get_token(*scopes, **kwargs)
            tokens.append(result.token)
            return result

        async def close(self):
            closed.append(True)
            await super().close()

    monkeypatch.setattr(aio, "DefaultAzureCredential", ObservedDefault)

    async def scalar(connection, sql):
        cursor = connection.cursor()
        try:
            await cursor.execute(sql, use_prepare=False)
            return (await cursor.fetchone())[0]
        finally:
            await cursor.close()

    isolation = (
        "SELECT CAST(transaction_isolation_level AS int) "
        "FROM sys.dm_exec_sessions WHERE session_id=@@SPID"
    )

    async def physical_connection_id(connection):
        # Azure SQL Database always exposes the current connection's request without
        # performance-state permissions; CURRENT_REQUEST_ID() isn't documented there.
        connection_id = await scalar(
            connection,
            "SELECT CONVERT(varchar(36), connection_id) FROM sys.dm_exec_requests "
            "WHERE session_id = @@SPID",
        )
        assert connection_id is not None
        return connection_id

    async def run():
        async with default_pool() as active:
            # The trusted tenant is required before any credential exists.
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(context, active)
            with pytest.raises(mssql_py_core.InterfaceError):
                await pooled_connect(context, active, entra_tenant="common")
            assert not constructed

            first = await pooled_connect(
                context, active, entra_tenant=tenant, isolation_level="SERIALIZABLE"
            )
            try:
                session = await physical_connection_id(first)
                login = await scalar(first, "SELECT SUSER_SNAME()")
                # SERIALIZABLE first, so READ COMMITTED on reuse proves the reset.
                assert await scalar(first, isolation) == 4
                await scalar(first, "CREATE TABLE #pool_default_boundary(n int); SELECT 1")
            finally:
                await first.close()

            second = await pooled_connect(context, active, entra_tenant=tenant)
            try:
                assert await scalar(second, "SELECT SUSER_SNAME()") == login
                second_session = await physical_connection_id(second)
                if tokens[0] == tokens[1]:
                    # The same exact token reuses the reset session.
                    assert second_session == session
                    assert (
                        await scalar(second, "SELECT OBJECT_ID('tempdb..#pool_default_boundary')")
                        is None
                    )
                    assert await scalar(second, isolation) == 2
                else:
                    # A rotated token never reuses another token's session.
                    assert second_session != session
            finally:
                await second.close()

    asyncio.run(run())
    # One driver-owned credential per logical connect, each closed exactly once.
    assert constructed == [{"authority": "login.microsoftonline.com"}] * 2
    assert requested == [((SCOPE,), {"tenant_id": tenant.lower()})] * 2
    assert len(closed) == 2
