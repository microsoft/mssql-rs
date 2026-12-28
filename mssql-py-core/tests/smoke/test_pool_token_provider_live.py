# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Live pooled caller-owned token provider against Azure SQL.

The provider wraps the attached user-assigned managed identity, so the pool sees
only a caller-owned async ``get_token``. Opt-in: requires AQE_ENTRA_TEST=1,
SQL_SERVER, SQL_DATABASE and MI_CLIENT_ID, and must run on Azure compute with
that identity attached.
"""

import asyncio
import os
import warnings

import mssql_py_core
import pytest

from ..conftest import _build_context_async_entra

pytestmark = [pytest.mark.smoke, pytest.mark.integration]


def test_live_token_provider_reuses_one_session_and_stays_caller_owned():
    context = _build_context_async_entra("ActiveDirectoryMSI")
    if not os.environ.get("MI_CLIENT_ID"):
        pytest.fail("Live pooled token provider configuration is missing: MI_CLIENT_ID")
    # The provider is the only authentication source on the pooled path.
    for field in ("authentication", "user_name"):
        context.pop(field, None)
    context["trust_server_certificate"] = "No"
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")

    class Provider:
        def __init__(self, credential):
            self.credential = credential
            self.scopes = []
            self.closed = False

        async def get_token(self, scope):
            self.scopes.append(scope)
            return await self.credential.get_token(scope)

        async def close(self):
            self.closed = True

    async def scalar(connection, sql):
        cursor = connection.cursor()
        try:
            await cursor.execute(sql, use_prepare=False)
            return (await cursor.fetchone())[0]
        finally:
            await cursor.close()

    def connect(pool, provider, **kwargs):
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            return mssql_py_core.PyAsyncConnection.connect(
                context, autocommit=True, pool=pool, token_provider=provider, **kwargs
            )

    async def run():
        credential = aio.ManagedIdentityCredential(client_id=os.environ["MI_CLIENT_ID"])
        provider = Provider(credential)
        try:
            async with mssql_py_core._AsyncPool(
                max_size=1, acquire_timeout=60, cleanup_timeout=30, shutdown_timeout=30
            ) as active:
                first = await connect(active, provider, isolation_level="SERIALIZABLE")
                spid = await scalar(first, "SELECT @@SPID")
                await scalar(first, "CREATE TABLE #pool_provider_boundary(n int); SELECT 1")
                await first.close()

                # The SDK cache returns the same token, so the exact-token key hits.
                second = await connect(active, provider)
                try:
                    assert await scalar(second, "SELECT @@SPID") == spid
                    assert (
                        await scalar(second, "SELECT OBJECT_ID('tempdb..#pool_provider_boundary')")
                        is None
                    )
                finally:
                    await second.close()
            assert provider.scopes == ["https://database.windows.net/.default"] * 2
            assert not provider.closed
        finally:
            await credential.close()

    asyncio.run(run())
