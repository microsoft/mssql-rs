# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Live pooled raw access token against Azure SQL.

The token is acquired up front from the attached user-assigned managed identity
and passed as the plain ``access_token`` context string, so the pool sees only an
already-resolved exact token. Opt-in: requires AQE_ENTRA_TEST=1, SQL_SERVER,
SQL_DATABASE and MI_CLIENT_ID, and must run on Azure compute with that identity
attached.
"""

import asyncio
import os
import warnings

import mssql_py_core
import pytest

from ..conftest import _build_context_async_entra

pytestmark = [pytest.mark.smoke, pytest.mark.integration]


def test_live_raw_token_reuses_one_session_by_exact_token():
    context = _build_context_async_entra("ActiveDirectoryMSI")
    if not os.environ.get("MI_CLIENT_ID"):
        pytest.fail("Live pooled raw token configuration is missing: MI_CLIENT_ID")
    # The token is the only authentication source on the pooled path.
    for field in ("authentication", "user_name"):
        context.pop(field, None)
    context["trust_server_certificate"] = "No"
    aio = pytest.importorskip("azure.identity.aio")
    pytest.importorskip("aiohttp")

    async def scalar(connection, sql):
        cursor = connection.cursor()
        try:
            await cursor.execute(sql, use_prepare=False)
            return (await cursor.fetchone())[0]
        finally:
            await cursor.close()

    def connect(pool, token, **kwargs):
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", FutureWarning)
            return mssql_py_core.PyAsyncConnection.connect(
                dict(context, access_token=token), autocommit=True, pool=pool, **kwargs
            )

    async def run():
        async with aio.ManagedIdentityCredential(
            client_id=os.environ["MI_CLIENT_ID"]
        ) as credential:
            token = (await credential.get_token("https://database.windows.net/.default")).token
        async with mssql_py_core._AsyncPool(
            max_size=1, acquire_timeout=60, cleanup_timeout=30, shutdown_timeout=30
        ) as active:
            first = await connect(active, token, isolation_level="SERIALIZABLE")
            spid = await scalar(first, "SELECT @@SPID")
            await scalar(first, "CREATE TABLE #pool_raw_token_boundary(n int); SELECT 1")
            await first.close()

            second = await connect(active, token)
            try:
                assert await scalar(second, "SELECT @@SPID") == spid
                assert (
                    await scalar(second, "SELECT OBJECT_ID('tempdb..#pool_raw_token_boundary')")
                    is None
                )
            finally:
                await second.close()

        # The same token also authenticates an unpooled connection.
        direct = await connect(None, token)
        try:
            assert await scalar(direct, "SELECT 1") == 1
        finally:
            await direct.close()

    asyncio.run(run())
