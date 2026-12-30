// Copyright (c) Microsoft Corporation. All rights reserved.
// session_recovery_test.cpp  –  E2E test for the SQLExecute recovery/epoch gate.
//
// STATUS: enabled. Exercises SQLExecute-after-KILL recovery against a live
// server that negotiates Idle Connection Resiliency (SESSIONRECOVERY).
//
// Requires a configured connection (ODBC_TEST_SERVER / ODBC_TEST_CONNSTR) to a
// server that negotiates Idle Connection Resiliency (SESSIONRECOVERY) — any
// SQL Server 2014+ or Azure SQL Database.
//
// `ConnectRetryCount` as a connection-string attribute is not required — the
// driver already requests recovery via the default connect_retry_count = 1.
//
// SpidGetterIsConnectionLocal: each live connection reports its own @@SPID.
// StaleHandleAfterReconnectIsInvalidatedAndReprepared: a fresh login updates
// the cached SPID and the stale prepared handle is replaced.
// ForcedProbeSeesKilledSessionAndRecoveryClearsIt: the forced attribute sees a
// killed connection before the cached attribute does; recovery clears the verdict.
// ForcedProbeWithoutRecoveryLeavesTheFailureToTheNextRequest: the next request
// reports 08S01 and both attributes then report dead.

#include "multithreaded_tests/lifecycle_support.h"
#include "multithreaded_tests/tcp_pause_proxy.h"
#include "odbc_test_fixture.h"
#include "odbc_concurrent_test.h"

#include <chrono>
#include <initializer_list>
#include <string>
#include <thread>
#include <vector>

#ifndef SQL_ATTR_CONNECTION_DEAD
#define SQL_ATTR_CONNECTION_DEAD 1209
#endif
#ifndef SQL_COPT_SS_CONNECTION_DEAD
#define SQL_COPT_SS_CONNECTION_DEAD 1244
#endif
#ifndef SQL_COPT_SS_SPID
#define SQL_COPT_SS_SPID 1401
#endif

// A connection of its own whose session a test kills from stmt_.
struct Victim {
    SQLHDBC dbc = SQL_NULL_HDBC;
    SQLHSTMT stmt = SQL_NULL_HSTMT;
    bool connected = false;
    ~Victim() {
        if (stmt != SQL_NULL_HSTMT) SQLFreeHandle(SQL_HANDLE_STMT, stmt);
        if (connected) SQLDisconnect(dbc);
        if (dbc != SQL_NULL_HDBC) SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
};

class SessionRecoveryLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection())
            << "No connection configured – set ODBC_TEST_SERVER or "
               "ODBC_TEST_CONNSTR";
        Connect();
    }

    SQLRETURN Prepare(const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLPrepare(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    // Execute |sql| on |h|, read column 1 of the first row as a string, and
    // close the cursor. For single-value probe queries (@@SPID, SERVERPROPERTY).
    // Reads as SQL_C_CHAR: SQLGetData does not yet implement the integer C
    // types (SQL_C_SLONG returns HYC00).
    std::string GetStringScalar(SQLHSTMT h, const std::string& sql) {
        SqlTString tsql = ODBCTestUtils::ToSqlTStr(sql);
        EXPECT_SQL_OK(
            SQLExecDirect(h, const_cast<SQLTCHAR*>(tsql.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, h);
        EXPECT_SQL_OK(SQLFetch(h), SQL_HANDLE_STMT, h);
        SQLCHAR buf[128] = {0};
        SQLLEN ind = 0;
        EXPECT_SQL_OK(SQLGetData(h, 1, SQL_C_CHAR, buf, sizeof(buf), &ind),
                      SQL_HANDLE_STMT, h);
        SQLFreeStmt(h, SQL_CLOSE);
        return std::string(reinterpret_cast<const char*>(buf));
    }

    // Read column 1 of the current row on stmt_ as a string (cursor already
    // positioned via SQLFetch).
    std::string ReadCurrentCol1() {
        SQLCHAR buf[128] = {0};
        SQLLEN ind = 0;
        EXPECT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind),
                      SQL_HANDLE_STMT, stmt_);
        return std::string(reinterpret_cast<const char*>(buf));
    }

    // Connect |victim| with |prefix| ahead of the configured connection string.
    // A repeated keyword takes its first value, so the prefix wins over the
    // same keyword in the configured string.
    void ConnectVictim(Victim& victim, const std::string& prefix) {
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &victim.dbc), SQL_HANDLE_ENV, env_);
        SqlTString connstr =
            ODBCTestUtils::ToSqlTStr(prefix) + ODBCTestUtils::BuildConnectionString();
        SQLTCHAR outStr[1024] = {};
        SQLSMALLINT outLen = 0;
        ASSERT_SQL_OK(
            SQLDriverConnect(victim.dbc, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                             static_cast<SQLSMALLINT>(connstr.size()), outStr,
                             static_cast<SQLSMALLINT>(sizeof(outStr) / sizeof(SQLTCHAR)),
                             &outLen, SQL_DRIVER_NOPROMPT),
            SQL_HANDLE_DBC, victim.dbc);
        victim.connected = true;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, victim.dbc, &victim.stmt),
                      SQL_HANDLE_DBC, victim.dbc);
    }

    // KILL the victim's session from stmt_ and wait until the server has
    // dropped its physical connection.
    void KillVictim(const Victim& victim) {
        const std::string spid = GetStringScalar(victim.stmt, "SELECT @@SPID");
        ASSERT_FALSE(spid.empty());
        const std::string connect_time = GetStringScalar(
            victim.stmt,
            "SELECT CONVERT(varchar(30), connect_time, 121) "
            "FROM sys.dm_exec_connections WHERE session_id = @@SPID");
        ASSERT_FALSE(connect_time.empty());

        ExecDirect("KILL " + spid);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        // KILL returns before the session is gone. SPIDs are reused, so match
        // the connection by its connect_time too.
        const std::string remaining_sql =
            "SELECT COUNT(*) FROM sys.dm_exec_connections WHERE session_id = " + spid +
            " AND CONVERT(varchar(30), connect_time, 121) = '" + connect_time + "'";
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(10);
        std::string remaining;
        while ((remaining = GetStringScalar(stmt_, remaining_sql)) != "0" &&
               std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        ASSERT_EQ("0", remaining) << "the killed session's connection is still open";
    }

    static SQLUINTEGER GetSpid(SQLHDBC dbc) {
        SQLUINTEGER value = 0;
        EXPECT_SQL_OK(SQLGetConnectAttr(dbc, SQL_COPT_SS_SPID, &value, sizeof(value), nullptr),
                      SQL_HANDLE_DBC, dbc);
        return value;
    }

    static SQLUINTEGER DeadAttr(SQLHDBC dbc, SQLINTEGER attribute) {
        SQLUINTEGER value = 0xFFFFFFFF;
        SQLINTEGER len = -1;
        EXPECT_SQL_OK(SQLGetConnectAttr(dbc, attribute, &value, sizeof(value), &len),
                      SQL_HANDLE_DBC, dbc);
        EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(value)), len);
        return value;
    }

    // Poll SQL_COPT_SS_CONNECTION_DEAD until it reports the dead socket. The
    // server has closed the connection, but the reset may still be in flight.
    static SQLUINTEGER ProbeUntilDead(SQLHDBC dbc) {
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(10);
        SQLUINTEGER probed;
        while ((probed = DeadAttr(dbc, SQL_COPT_SS_CONNECTION_DEAD)) != SQL_CD_TRUE &&
               std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        return probed;
    }

    // Open an independent connection and KILL |spid|, discarding the target
    // session (and its server-side prepared handles) on the server.
    void KillSpidFromSecondConnection(const std::string& spid) {
        SQLHDBC killer_dbc = SQL_NULL_HDBC;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &killer_dbc),
                      SQL_HANDLE_ENV, env_);

        SqlTString connstr = ODBCTestUtils::BuildConnectionString();
        SQLTCHAR outStr[1024] = {};
        SQLSMALLINT outLen = 0;
        ASSERT_SQL_OK(
            SQLDriverConnect(
                killer_dbc, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                static_cast<SQLSMALLINT>(connstr.size()), outStr,
                static_cast<SQLSMALLINT>(sizeof(outStr) / sizeof(SQLTCHAR)),
                &outLen, SQL_DRIVER_NOPROMPT),
            SQL_HANDLE_DBC, killer_dbc);

        SQLHSTMT killer_stmt = SQL_NULL_HSTMT;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, killer_dbc, &killer_stmt),
                      SQL_HANDLE_DBC, killer_dbc);

        std::string kill = "KILL " + spid;
        SqlTString tkill = ODBCTestUtils::ToSqlTStr(kill);
        EXPECT_SQL_OK(
            SQLExecDirect(killer_stmt, const_cast<SQLTCHAR*>(tkill.c_str()),
                          SQL_NTS),
            SQL_HANDLE_STMT, killer_stmt);

        SQLFreeHandle(SQL_HANDLE_STMT, killer_stmt);
        SQLDisconnect(killer_dbc);
        SQLFreeHandle(SQL_HANDLE_DBC, killer_dbc);
    }
};

TEST_F(SessionRecoveryLiveTest, SpidGetterIsConnectionLocal) {
    Victim second;
    ASSERT_NO_FATAL_FAILURE(ConnectVictim(second, ""));

    const std::string first_spid = GetStringScalar(stmt_, "SELECT @@SPID");
    const std::string second_spid = GetStringScalar(second.stmt, "SELECT @@SPID");
    ASSERT_NE(first_spid, second_spid);
    EXPECT_EQ(first_spid, std::to_string(GetSpid(dbc_)));
    EXPECT_EQ(second_spid, std::to_string(GetSpid(second.dbc)));
}

// Prepare + execute (caches a handle), kill the owning session, then execute
// again: the driver must transparently reconnect, invalidate the stale handle,
// re-prepare, and return the fresh result.
//
// Benefits-from-mock-tds: a mock TDS server could assert the stale prepared
// handle is not executed and a fresh sp_prepexec fires, which the returned
// result alone cannot verify.
TEST_F(SessionRecoveryLiveTest, StaleHandleAfterReconnectIsInvalidatedAndReprepared) {
    // 1. Record the owning session's SPID (the KILL target) and its physical
    //    connect time. A transparent reconnect performs a fresh login with a
    //    later connect_time; unlike @@SPID (which SQL Server reuses once a SPID
    //    is freed), connect_time reliably distinguishes the recovered session.
    std::string original_spid = GetStringScalar(stmt_, "SELECT @@SPID");
    ASSERT_FALSE(original_spid.empty());
    const std::string kConnectTimeSql =
        "SELECT CONVERT(varchar(30), connect_time, 121) "
        "FROM sys.dm_exec_connections WHERE session_id = @@SPID";
    std::string original_connect_time = GetStringScalar(stmt_, kConnectTimeSql);
    ASSERT_FALSE(original_connect_time.empty());

    // 2. Prepare + execute a parameterized statement so the driver caches a
    //    server prepared-statement handle (sp_prepexec) on this session.
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);
    std::vector<SQLCHAR> value = {'7', '\0'};
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(
        SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                         value.size(), 0, value.data(),
                         static_cast<SQLLEN>(value.size()), &ind),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("7", ReadCurrentCol1());
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // 3. Kill the owning session from a second connection — the server discards
    //    the prepared handle along with the session.
    KillSpidFromSecondConnection(original_spid);

    // 4. Let the server tear the session down so the next use observes a dead
    //    connection and triggers transparent recovery.
    std::this_thread::sleep_for(std::chrono::seconds(1));

    // 5. Re-execute the SAME prepared statement. The driver must reconnect (new
    //    session, bumped epoch), detect the cached handle belongs to the dead
    //    session, scrub + re-prepare, and run on the new session — never firing
    //    the stale handle (no 8179).
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("7", ReadCurrentCol1());
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Read the cache before issuing another query on the recovered connection.
    // SQL Server can reuse a freed SPID, so compare it to the new session's ID.
    const auto recovered_spid = GetSpid(dbc_);
    EXPECT_EQ(GetStringScalar(stmt_, "SELECT @@SPID"), std::to_string(recovered_spid));

    // 6. Confirm a real transparent reconnect happened: the recovered session is
    //    a fresh physical login, so its connect_time is later than the original.
    //    (@@SPID is not used here — SQL Server reuses freed SPIDs, so it can
    //    repeat across a genuine reconnect.)
    std::string new_connect_time = GetStringScalar(stmt_, kConnectTimeSql);
    ASSERT_FALSE(new_connect_time.empty());
    EXPECT_NE(original_connect_time, new_connect_time)
        << "expected a fresh physical login (later connect_time) after "
           "transparent reconnect";
}

// A data-at-execution sequence that dies on the wire cannot be retracted: the
// half-written RPC is already partly on the socket, and EOM | IGNORE only
// retracts a message the server has not finished reading. The driver therefore
// drops the transport (TdsClient::abort_streamed_write). The *session* survives
// that, though: the aborted sequence clears the open-batch flag and hands the
// client back to the connection, so the next execute sees a dead socket and
// recovers through the same check_and_reconnect path every other command uses.
TEST_F(SessionRecoveryLiveTest, ConnectionRecoversAfterDataAtExecutionDiesOnTheWire) {
    // Measured divergence: msodbcsql does not reconnect afterwards, so the
    // fresh statement below keeps failing 08S01 there. That is recovery
    // policy, not specific to data-at-execution.
    SKIP_IF_COMPARING_MSODBCSQL();

    const std::string kConnectTimeSql =
        "SELECT CONVERT(varchar(30), connect_time, 121) "
        "FROM sys.dm_exec_connections WHERE session_id = @@SPID";
    std::string original_spid = GetStringScalar(stmt_, "SELECT @@SPID");
    ASSERT_FALSE(original_spid.empty());
    std::string original_connect_time = GetStringScalar(stmt_, kConnectTimeSql);
    ASSERT_FALSE(original_connect_time.empty());

    // Park a streamed parameter: SQLExecute returns SQL_NEED_DATA and
    // SQLParamData opens the parameter for data.
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);
    std::vector<SQLCHAR> buffer(64 * 1024, 'x');
    // SQL_DATA_AT_EXEC, not SQL_LEN_DATA_AT_EXEC(n): a declared length would make
    // the driver reject an over-long chunk locally with 22026, and the chunk
    // below would never reach the socket.
    SQLLEN ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(
        SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 0,
                         0, buffer.data(), 0, &ind),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER token = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &token));

    // Kill the session out from under the parked request. The sequence is now
    // unfinishable: the RPC prefix is already framed and the socket is gone.
    KillSpidFromSecondConnection(original_spid);
    std::this_thread::sleep_for(std::chrono::seconds(1));

    // The sequence must fail -- the socket is gone -- but which call reports it
    // is not fixed. The chunk is handed to the socket inside SQLPutData
    // (write_streamed_chunk), so the loss surfaces on whichever call first
    // touches a connection the local TCP stack has already given up on, which
    // depends on send-buffer space and on whether the peer's reset has been
    // processed yet. Observed both ways: SQL_ERROR from SQLPutData on Windows,
    // and SQL_SUCCESS there followed by SQL_ERROR from SQLParamData on Linux.
    // Nothing below depends on which one it was.
    SQLRETURN rc =
        SQLPutData(stmt_, buffer.data(), static_cast<SQLLEN>(buffer.size()));
    if (rc != SQL_ERROR) {
        rc = SQLParamData(stmt_, &token);
    }
    ASSERT_EQ(SQL_ERROR, rc);

    // 08S01 holds whichever call failed. 22026 or HY010 would mean the driver
    // rejected the call locally and the aborted-transport path this test
    // exists for never ran.
    EXPECT_EQ("08S01", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    // The sequence is over and the client is back on the connection. A fresh
    // statement must reconnect transparently rather than inheriting the dead
    // socket.
    SQLHSTMT probe = SQL_NULL_HSTMT;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &probe), SQL_HANDLE_DBC,
                  dbc_);
    std::string recovered_connect_time = GetStringScalar(probe, kConnectTimeSql);
    EXPECT_FALSE(recovered_connect_time.empty())
        << "the connection did not recover after the streamed write aborted";
    EXPECT_NE(original_connect_time, recovered_connect_time)
        << "expected a fresh physical login after the aborted streamed write";
    SQLFreeHandle(SQL_HANDLE_STMT, probe);
}

static void CheckRecoveryDiagnostics(SQLHENV env, const char* retries, const char* interval,
                                     SQLULEN timeout, std::initializer_list<const char*> states) {
    const auto& config = ODBCTestConfig::Instance();
    if (!config.HasSqlAuth() || config.HasConnStr() ||
        config.Server().find('\\') != std::string::npos) {
        GTEST_SKIP() << "Recovery relay requires a direct TCP ODBC_TEST_SERVER and SQL login";
    }

    TcpPauseProxy proxy(config.Server());
    lifecycle::Connection victim(env);
    std::string error;
    const auto connection = lifecycle::ConnStrWith(
        lifecycle::BaseConnStr(), {{"Server", "127.0.0.1," + std::to_string(proxy.Port())},
                                   {"ConnectRetryCount", retries}, {"ConnectRetryInterval", interval}});
    ASSERT_TRUE(victim.Open(connection, error)) << error;
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(victim.dbc(), SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, victim.dbc());
    testing::Test::RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    ASSERT_TRUE(lifecycle::CheckToken(victim.stmt(), 42, error)) << error;
    // A refused connect can take the full login timeout on retail.
    ASSERT_SQL_OK(SQLSetConnectAttr(victim.dbc(), SQL_ATTR_LOGIN_TIMEOUT,
                                    reinterpret_cast<SQLPOINTER>(3), 0),
                  SQL_HANDLE_DBC, victim.dbc());
    const auto stmt = victim.stmt();
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt, SQL_ATTR_QUERY_TIMEOUT, reinterpret_cast<SQLPOINTER>(timeout), 0),
                  SQL_HANDLE_STMT, stmt);
    proxy.BreakIdleConnection();

    // Pass both idle probe windows (parity entry 55): 1 s after the last
    // response here and 5 ms on msodbcsql. An earlier send tests plain I/O.
    std::this_thread::sleep_for(std::chrono::milliseconds(1250));
    for (const char* call : {"first execute", "second execute"}) {
        SCOPED_TRACE(call);
        ASSERT_EQ(SQL_ERROR, lifecycle::ExecDirect(stmt, "SELECT 1"));
        SCOPED_TRACE(ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt));
        SQLTCHAR state[6] = {};
        SQLINTEGER native = 0;
        SQLSMALLINT record = 1;
        for (const char* expected : states) {
            ASSERT_SQL_OK(SQLGetDiagRec(SQL_HANDLE_STMT, stmt, record, state, &native, nullptr,
                                        0, nullptr),
                          SQL_HANDLE_STMT, stmt);
            EXPECT_EQ(expected, ODBCTestUtils::ToNarrow(SqlTString(state)));
            EXPECT_EQ(0, native);
            ++record;
        }
        EXPECT_EQ(SQL_NO_DATA, SQLGetDiagRec(SQL_HANDLE_STMT, stmt, record, state, &native,
                                             nullptr, 0, nullptr));
    }
}

// Benefits-from-mock-tds: count the recovery attempts independently of the
// diagnostics. The relay refuses the connection before login.
TEST_F(ODBCTest, ExhaustedRecoveryReportsLinkFailureThenIMC01) {
    CheckRecoveryDiagnostics(env_, "1", "1", 15, {"08S01", "IMC01"});
}

// Benefits-from-mock-tds: verify that the second login never starts.
TEST_F(ODBCTest, RecoveryQueryDeadlineReportsOnlyHYT00) {
    CheckRecoveryDiagnostics(env_, "2", "10", 5, {"HYT00"});
}

// Without session recovery, the first execute after a KILL reads the reset
// socket and the second finds the connection already known dead. Both are
// 08S01, as on msodbcsql (AB#50903).
ODBC_TEST_F(SessionRecoveryLiveTest, KilledSessionWithoutRecoveryReports08S01) {
    Victim victim;
    ASSERT_NO_FATAL_FAILURE(ConnectVictim(victim, "ConnectRetryCount=0;"));
    ASSERT_NO_FATAL_FAILURE(KillVictim(victim));

    const SqlTString select = ODBCTestUtils::ToSqlTStr("SELECT 1");
    for (const char* call : {"first execute", "second execute"}) {
        SCOPED_TRACE(call);
        EXPECT_EQ(SQL_ERROR,
                  SQLExecDirect(victim.stmt, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS));
        EXPECT_EQ("08S01", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, victim.stmt));
        SQLFreeStmt(victim.stmt, SQL_CLOSE);
    }
}

// SQL_COPT_SS_CONNECTION_DEAD probes the socket regardless of the liveness
// window, so it sees the KILL right away, while SQL_ATTR_CONNECTION_DEAD keeps
// its cached FALSE. The probe's verdict sends the next request through
// recovery, which then clears it (AB#52138).
ODBC_TEST_F(SessionRecoveryLiveTest, ForcedProbeSeesKilledSessionAndRecoveryClearsIt) {
    Victim victim;
    ASSERT_NO_FATAL_FAILURE(ConnectVictim(victim, "ConnectRetryCount=1;"));
    EXPECT_EQ(SQL_CD_FALSE, DeadAttr(victim.dbc, SQL_COPT_SS_CONNECTION_DEAD));
    ASSERT_NO_FATAL_FAILURE(KillVictim(victim));

    ASSERT_EQ(SQL_CD_TRUE, ProbeUntilDead(victim.dbc));
    EXPECT_EQ(SQL_CD_FALSE, DeadAttr(victim.dbc, SQL_ATTR_CONNECTION_DEAD));

    EXPECT_EQ("1", GetStringScalar(victim.stmt, "SELECT 1"));
    EXPECT_EQ(SQL_CD_FALSE, DeadAttr(victim.dbc, SQL_COPT_SS_CONNECTION_DEAD));
    EXPECT_EQ(SQL_CD_FALSE, DeadAttr(victim.dbc, SQL_ATTR_CONNECTION_DEAD));
}

// Without recovery a dead probe does not fail anything by itself: the next
// request still goes out, fails with 08S01, and only then do both attributes
// read TRUE.
ODBC_TEST_F(SessionRecoveryLiveTest, ForcedProbeWithoutRecoveryLeavesTheFailureToTheNextRequest) {
    Victim victim;
    ASSERT_NO_FATAL_FAILURE(ConnectVictim(victim, "ConnectRetryCount=0;"));
    ASSERT_NO_FATAL_FAILURE(KillVictim(victim));

    ASSERT_EQ(SQL_CD_TRUE, ProbeUntilDead(victim.dbc));
    EXPECT_EQ(SQL_CD_FALSE, DeadAttr(victim.dbc, SQL_ATTR_CONNECTION_DEAD));

    const SqlTString select = ODBCTestUtils::ToSqlTStr("SELECT 1");
    EXPECT_EQ(SQL_ERROR,
              SQLExecDirect(victim.stmt, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS));
    EXPECT_EQ("08S01", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, victim.stmt));
    SQLFreeStmt(victim.stmt, SQL_CLOSE);
    EXPECT_EQ(SQL_CD_TRUE, DeadAttr(victim.dbc, SQL_COPT_SS_CONNECTION_DEAD));
    EXPECT_EQ(SQL_CD_TRUE, DeadAttr(victim.dbc, SQL_ATTR_CONNECTION_DEAD));
}
