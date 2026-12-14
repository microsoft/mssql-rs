# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Live pooled user-assigned managed identity against Azure SQL.

Opt-in: requires AQE_ENTRA_TEST=1, SQL_SERVER, SQL_DATABASE, MI_CLIENT_ID and
AZURE_TENANT_ID, and must run on Azure compute with that identity attached.
"""

import asyncio
import os
import warnings
from uuid import UUID

import mssql_py_core
import pytest

from ..conftest import _build_context_async_entra

pytestmark = [pytest.mark.smoke, pytest.mark.integration]


def identity_pool(**overrides):
    settings = dict(max_size=1, acquire_timeout=10, cleanup_timeout=10, shutdown_timeout=10)
    settings.update(overrides)
    return mssql_py_core._AsyncPool(**settings)


def pooled_connect(context, pool, *, tenant, **kwargs):
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", FutureWarning)
        return mssql_py_core.PyAsyncConnection.connect(
            context, autocommit=True, pool=pool, managed_identity_tenant=tenant, **kwargs
        )


def test_live_user_assigned_identity_reuses_one_session(monkeypatch):
    context = _build_context_async_entra("ActiveDirectoryMSI")
    # Pooled preparation accepts only the canonical string form.
    context["trust_server_certificate"] = "No"
    missing = [key for key in ("MI_CLIENT_ID", "AZURE_TENANT_ID") if not os.environ.get(key)]
    if missing:
        pytest.fail("Live pooled managed identity configuration is missing: " + ", ".join(missing))
    tenant = os.environ["AZURE_TENANT_ID"]
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")
    selected, requested, closed = [], [], []

    class ObservedIdentity(aio.ManagedIdentityCredential):
        def __init__(self, **kwargs):
            selected.append(kwargs.get("client_id"))
            super().__init__(**kwargs)

        async def get_token(self, *scopes, **kwargs):
            requested.append(scopes)
            return await super().get_token(*scopes, **kwargs)

        async def close(self):
            closed.append(True)
            await super().close()

    monkeypatch.setattr(aio, "ManagedIdentityCredential", ObservedIdentity)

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

    async def run():
        async with identity_pool(acquire_timeout=60, cleanup_timeout=30, shutdown_timeout=30) as active:
            # Real FEDAUTHINFO authority must match the trusted tenant before credential use.
            with pytest.raises(mssql_py_core.OperationalError) as rejected:
                await pooled_connect(
                    context, active, tenant="00000000-0000-0000-0000-000000000000"
                )
            assert isinstance(rejected.value.__cause__, ValueError)
            assert str(rejected.value.__cause__) == "Entra authority tenant changed"
            assert not selected and not requested

            first = await pooled_connect(context, active, tenant=tenant, isolation_level="SERIALIZABLE")
            spid = await scalar(first, "SELECT @@SPID")
            await scalar(
                first,
                "SET LOCK_TIMEOUT 1234; CREATE TABLE #pool_mi_boundary(n int); SELECT 1",
            )
            await first.close()
            assert len(requested) == 1

            second = await pooled_connect(context, active, tenant=tenant)
            try:
                assert await scalar(second, "SELECT @@SPID") == spid
                assert await scalar(second, "SELECT @@LOCK_TIMEOUT") == -1
                assert await scalar(second, "SELECT OBJECT_ID('tempdb..#pool_mi_boundary')") is None
                assert await scalar(second, isolation) == 2
            finally:
                await second.close()
            assert len(requested) == 1

            active.disable()
            active.enable()
            replacement = await pooled_connect(context, active, tenant=tenant)
            try:
                assert await scalar(replacement, "SELECT 1") == 1
            finally:
                await replacement.close()
            assert len(requested) == 2

    asyncio.run(run())
    assert set(selected) == {str(UUID(os.environ["MI_CLIENT_ID"]))}
    assert len(closed) == len(selected)
