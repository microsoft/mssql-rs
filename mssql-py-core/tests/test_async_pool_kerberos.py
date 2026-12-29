# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Live pooled integrated (Kerberos) contracts on Linux.

Run by kerberos-test/run-kerberos-tests.sh in the Samba AD environment, which
sets KERBEROS_TEST and the credential caches below. With
KERBEROS_REQUIRE_FIXTURES set (as CI does), a missing input fails the test
instead of skipping it.

  KRB5CCNAME              testuser's ticket (the default cache)
  KERBEROS_SECOND_CCACHE  pooluser's ticket in its own cache
  KERBEROS_COLLECTION     a DIR: collection with testuser's ticket in two
                          caches, tkt1 and tkt2
"""

import asyncio
import ctypes
import ctypes.util
import os
import shutil
import subprocess
import sys

import pytest
import mssql_py_core as core

SERVER = "sql.example.local,1433"


def require(name):
    """The fixture `name`, or skip (fail under KERBEROS_REQUIRE_FIXTURES)."""
    value = os.environ.get(name)
    if value:
        return value
    message = f"{name} is not set; run kerberos-test/run-kerberos-tests.sh"
    if os.environ.get("KERBEROS_REQUIRE_FIXTURES"):
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(autouse=True)
def kerberos(monkeypatch):
    if not sys.platform.startswith("linux"):
        if os.environ.get("KERBEROS_REQUIRE_FIXTURES"):
            pytest.fail("Pooled Kerberos contracts run on Linux")
        pytest.skip("Pooled Kerberos contracts run on Linux")
    require("KERBEROS_TEST")
    # Each test switches the process's default cache; start from testuser's.
    monkeypatch.setenv("KRB5CCNAME", require("KRB5CCNAME"))


def context():
    return {
        "server": SERVER,
        "database": "master",
        "trusted_connection": "Yes",
        "encryption": "Yes",
        "trust_server_certificate": "Yes",
        "connect_timeout": 60,
    }


def pool(**overrides):
    settings = dict(
        max_size=1, acquire_timeout=30, cleanup_timeout=10, shutdown_timeout=10
    )
    settings.update(overrides)
    return core._AsyncPool(**settings)


async def connect(manager, **options):
    return await core.PyAsyncConnection.connect(
        context(), pool=manager, autocommit=True, **options
    )


async def scalar(connection, sql):
    cursor = connection.cursor()
    try:
        await cursor.execute(sql, use_prepare=False)
        row = await cursor.fetchone()
        return row[0]
    finally:
        await cursor.close()


async def session(manager, **options):
    """Checks out a session and returns its SPID and login, then returns it."""
    connection = await connect(manager, **options)
    try:
        return (
            await scalar(connection, "SELECT @@SPID"),
            (await scalar(connection, "SELECT SUSER_SNAME()")).lower(),
        )
    finally:
        await connection.close()


def switch_primary(collection, cache):
    """Makes `cache` the primary of the DIR: collection, as kswitch does."""
    subprocess.run(
        ["kswitch", "-c", f"DIR::{collection.removeprefix('DIR:')}/{cache}"],
        check=True,
    )


def ticketless_cache(path, principal):
    """A FILE: cache naming `principal` but holding no tickets: the identity
    reads, but a login bound to it has nothing to authenticate with."""
    library = ctypes.CDLL(ctypes.util.find_library("krb5") or "libkrb5.so.3")
    krb5 = ctypes.c_void_p()
    assert library.krb5_init_context(ctypes.byref(krb5)) == 0
    cache = ctypes.c_void_p()
    name = ctypes.c_void_p()
    try:
        assert library.krb5_cc_resolve(
            krb5, f"FILE:{path}".encode(), ctypes.byref(cache)
        ) == 0
        assert library.krb5_parse_name(
            krb5, principal.encode(), ctypes.byref(name)
        ) == 0
        assert library.krb5_cc_initialize(krb5, cache, name) == 0
    finally:
        if name.value:
            library.krb5_free_principal(krb5, name)
        if cache.value:
            library.krb5_cc_close(krb5, cache)
        library.krb5_free_context(krb5)
    return f"FILE:{path}"


def test_one_cache_reuses_its_session_and_resets_it():
    async def run():
        async with pool() as manager:
            first = await connect(manager)
            spid = await scalar(first, "SELECT @@SPID")
            login = (await scalar(first, "SELECT SUSER_SNAME()")).lower()
            assert "testuser" in login
            assert await scalar(
                first,
                "SELECT auth_scheme FROM sys.dm_exec_connections "
                "WHERE session_id=@@SPID",
            ) == "KERBEROS"
            await scalar(
                first,
                "SET LOCK_TIMEOUT 1234; CREATE TABLE #kerberos_boundary(n int); "
                "SELECT 1",
            )
            await first.close()

            second = await connect(manager)
            try:
                assert await scalar(second, "SELECT @@SPID") == spid
                assert (await scalar(second, "SELECT SUSER_SNAME()")).lower() == login
                assert await scalar(second, "SELECT @@LOCK_TIMEOUT") == -1
                assert await scalar(
                    second, "SELECT OBJECT_ID('tempdb..#kerberos_boundary')"
                ) is None
            finally:
                await second.close()
    asyncio.run(run())


def test_another_principals_cache_never_reuses_a_session(monkeypatch):
    default = os.environ["KRB5CCNAME"]
    second = require("KERBEROS_SECOND_CCACHE")

    async def run():
        async with pool() as manager:
            spid, login = await session(manager)
            assert "testuser" in login

            monkeypatch.setenv("KRB5CCNAME", second)
            other_spid, other_login = await session(manager)
            assert "pooluser" in other_login
            assert other_spid != spid

            # Alternating, each cache reuses only its own idle session.
            for _ in range(2):
                monkeypatch.setenv("KRB5CCNAME", default)
                assert await session(manager) == (spid, login)
                monkeypatch.setenv("KRB5CCNAME", second)
                assert await session(manager) == (other_spid, other_login)
    asyncio.run(run())


def test_a_collections_primary_cache_keys_its_own_session(monkeypatch):
    collection = require("KERBEROS_COLLECTION")
    monkeypatch.setenv("KRB5CCNAME", collection)

    async def run():
        async with pool() as manager:
            switch_primary(collection, "tkt1")
            first = await session(manager)
            switch_primary(collection, "tkt2")
            second = await session(manager)
            # One principal, two credential contexts: two sessions.
            assert first[1] == second[1] and "testuser" in first[1]
            assert first[0] != second[0]

            switch_primary(collection, "tkt1")
            assert await session(manager) == first
            switch_primary(collection, "tkt2")
            assert await session(manager) == second
    asyncio.run(run())


def test_failed_checkouts_return_their_capacity(monkeypatch, tmp_path):
    default = os.environ["KRB5CCNAME"]
    assert default.startswith("FILE:"), "testuser's cache must be a FILE: cache"
    empty = f"FILE:{tmp_path / 'empty-ccache'}"
    path = tmp_path / "ticketless-ccache"
    ticketless = ticketless_cache(path, "testuser@EXAMPLE.LOCAL")

    async def run():
        async with pool(max_size=1) as manager:
            # Fails before admission (no principal), then inside the login
            # (a principal but no ticket), each more times than the capacity.
            for cache in (empty, ticketless):
                monkeypatch.setenv("KRB5CCNAME", cache)
                for _ in range(3):
                    with pytest.raises(core.OperationalError) as error:
                        await connect(manager)
                    assert str(tmp_path) not in str(error.value)

            # The same cache, now holding the principal's ticket: the same
            # key, whose single slot every failed login must have returned.
            shutil.copyfile(default.removeprefix("FILE:"), path)
            spid, login = await session(manager, acquire_timeout=5)
            assert "testuser" in login
            assert await session(manager, acquire_timeout=5) == (spid, login)
    asyncio.run(run())


def test_cancelled_checkouts_return_their_capacity():
    async def run():
        async with pool(max_size=1) as manager:
            # Cancelled mid-login, whatever stage it reached.
            for delay in (0, 0.001, 0.01, 0.05):
                attempt = asyncio.ensure_future(connect(manager))
                await asyncio.sleep(delay)
                attempt.cancel()
                try:
                    connection = await attempt
                except asyncio.CancelledError:
                    pass
                else:
                    await connection.close()

            # Cancelled while queued behind the held session.
            held = await connect(manager, acquire_timeout=10)
            spid = await scalar(held, "SELECT @@SPID")
            waiting = asyncio.ensure_future(connect(manager))
            await asyncio.sleep(0.2)
            assert not waiting.done()
            waiting.cancel()
            with pytest.raises(asyncio.CancelledError):
                await waiting
            await held.close()

            # One slot: only a fully returned capacity admits this, and the
            # session it gets is the one returned.
            again = await connect(manager, acquire_timeout=5)
            try:
                assert await scalar(again, "SELECT @@SPID") == spid
            finally:
                await again.close()
    asyncio.run(run())
