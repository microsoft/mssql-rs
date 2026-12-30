// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_test_fixture.h"

#include <chrono>
#include <cstdio>
#include <cstring>
#include <functional>
#include <future>
#include <pthread.h>
#include <thread>

#ifndef SQL_COPT_SS_CONNECTION_DEAD
#define SQL_COPT_SS_CONNECTION_DEAD 1244
#endif

// Keep this in its own executable so the first connection also exercises cold
// TLS initialization. Unlike a direct Rust call, unixODBC consumes stack too.
class SmallStackConnectTest : public ODBCTest {
protected:
#ifdef ODBC_E2E_RELEASE_DRIVER
    static constexpr size_t kStackBytes = 128 * 1024;
#else
    static constexpr size_t kStackBytes = 512 * 1024;
#endif

    // Runs `body` to completion on a thread whose whole stack is kStackBytes.
    static void RunOnSmallStack(std::function<void()> body) {
        std::fprintf(stderr, "Starting ODBC test worker with a %zu-byte stack\n", kStackBytes);
        std::packaged_task<void()> operation(std::move(body));
        auto result = operation.get_future();
        pthread_attr_t attributes;
        ASSERT_EQ(0, pthread_attr_init(&attributes));
        const int configured = pthread_attr_setstacksize(&attributes, kStackBytes);
        pthread_t worker;
        const int started = configured == 0
            ? pthread_create(&worker, &attributes, [](void* argument) -> void* {
                  (*static_cast<std::packaged_task<void()>*>(argument))();
                  return nullptr;
              }, &operation)
            : configured;
        EXPECT_EQ(0, pthread_attr_destroy(&attributes));
        ASSERT_EQ(0, started);
        ASSERT_EQ(0, pthread_join(worker, nullptr));
        result.get();
    }

    // Column 1 of the first row of |sql| on |stmt|, as text.
    static std::string Scalar(SQLHSTMT stmt, const std::string& sql) {
        const SqlTString text = ODBCTestUtils::ToSqlTStr(sql);
        EXPECT_SQL_OK(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt);
        EXPECT_SQL_OK(SQLFetch(stmt), SQL_HANDLE_STMT, stmt);
        SQLCHAR value[128] = {};
        SQLLEN length = 0;
        EXPECT_SQL_OK(SQLGetData(stmt, 1, SQL_C_CHAR, value, sizeof(value), &length),
                      SQL_HANDLE_STMT, stmt);
        SQLFreeStmt(stmt, SQL_CLOSE);
        const char* text_value = reinterpret_cast<const char*>(value);
        const size_t text_length = strnlen(text_value, sizeof(value));
        EXPECT_LT(text_length, sizeof(value)) << "driver left the buffer unterminated";
        EXPECT_EQ(static_cast<SQLLEN>(text_length), length);
        return std::string(text_value, text_length);
    }

    // KILLs session |spid| from a second connection and waits until the server
    // has dropped it and dbc_ sees its socket dead. SPIDs are reused, so the
    // connection is matched by its connect_time too.
    void KillFromSecondConnection(const std::string& spid, const std::string& connect_time) {
        SQLHDBC admin = SQL_NULL_HDBC;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &admin), SQL_HANDLE_ENV, env_);
        const SqlTString connstr = ODBCTestUtils::BuildConnectionString();
        ASSERT_SQL_OK(SQLDriverConnect(admin, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                                       static_cast<SQLSMALLINT>(connstr.size()), nullptr, 0,
                                       nullptr, SQL_DRIVER_NOPROMPT),
                      SQL_HANDLE_DBC, admin);
        SQLHSTMT stmt = SQL_NULL_HSTMT;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, admin, &stmt), SQL_HANDLE_DBC, admin);
        const SqlTString kill = ODBCTestUtils::ToSqlTStr("KILL " + spid);
        EXPECT_SQL_OK(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(kill.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt);
        SQLFreeStmt(stmt, SQL_CLOSE);
        const std::string remaining_sql =
            "SELECT COUNT(*) FROM sys.dm_exec_connections WHERE session_id = " + spid +
            " AND CONVERT(varchar(30), connect_time, 121) = '" + connect_time + "'";
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(10);
        std::string remaining;
        while ((remaining = Scalar(stmt, remaining_sql)) != "0" &&
               std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        SQLFreeHandle(SQL_HANDLE_STMT, stmt);
        SQLDisconnect(admin);
        SQLFreeHandle(SQL_HANDLE_DBC, admin);
        ASSERT_EQ("0", remaining) << "the killed session's connection is still open";

        // Without this the next statement can race the server's reset and fail
        // 08S01 instead of recovering.
        SQLUINTEGER dead = SQL_CD_FALSE;
        while (std::chrono::steady_clock::now() < deadline) {
            ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_COPT_SS_CONNECTION_DEAD, &dead,
                                            sizeof(dead), nullptr),
                          SQL_HANDLE_DBC, dbc_);
            if (dead == SQL_CD_TRUE) break;
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
        }
        ASSERT_EQ(static_cast<SQLUINTEGER>(SQL_CD_TRUE), dead);
    }
};

// Benefits-from-mock-tds: a TLS mock could verify the handshake and login packets;
// this regression measures the complete application/Driver Manager/driver stack.
TEST_F(SmallStackConnectTest, ConnectAndQueryOnSmallStack) {
    ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection())
        << "Set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";

    RunOnSmallStack([this] {
        std::fputs("Connecting on the small stack\n", stderr);
        ASSERT_NO_FATAL_FAILURE(Connect());
        std::fputs("Connected; executing SELECT 1 on the small stack\n", stderr);
        ASSERT_NO_FATAL_FAILURE(ExecDirect("SELECT 1"));
        std::fputs("Query executed; reading the row on the small stack\n", stderr);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER value = 0;
        SQLLEN length = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_LONG, &value, sizeof(value), &length),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(1, value);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(value)), length);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    });
}

// Transparent recovery reconnects inside the next statement, so its TLS
// handshake and login run beneath that statement's frames, on a stack nothing
// else has warmed. Mirrors msodbcsql's ConnResiliency "Recovery while changing
// database" (recovery.cpp:50), which also checks the restored session state.
TEST_F(SmallStackConnectTest, RecoverKilledSessionOnSmallStack) {
    ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection())
        << "Set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
    const std::string kSessionSql =
        "SELECT CONCAT(DB_NAME(), '|', s.date_format, '|', "
        "CONVERT(varchar(30), c.connect_time, 121)) "
        "FROM sys.dm_exec_sessions s JOIN sys.dm_exec_connections c "
        "ON c.session_id = s.session_id WHERE s.session_id = @@SPID";
    const std::string kRestored = "tempdb|dmy|";

    std::string spid;
    std::string before;
    RunOnSmallStack([&] {
        ASSERT_NO_FATAL_FAILURE(Connect());
        ASSERT_NO_FATAL_FAILURE(ExecDirect("USE tempdb"));
        ASSERT_NO_FATAL_FAILURE(ExecDirect("SET DATEFORMAT dmy"));
        spid = Scalar(stmt_, "SELECT @@SPID");
        before = Scalar(stmt_, kSessionSql);
    });
    ASSERT_EQ(kRestored, before.substr(0, kRestored.size())) << before;
    ASSERT_NO_FATAL_FAILURE(
        KillFromSecondConnection(spid, before.substr(kRestored.size())));

    std::string after;
    RunOnSmallStack([&] { after = Scalar(stmt_, kSessionSql); });
    EXPECT_EQ(kRestored, after.substr(0, kRestored.size())) << after;
    EXPECT_NE(before, after) << "expected a fresh login (later connect_time)";
}

// A rejected login runs TLS and LOGIN7, then turns the server's error into
// diagnostics, all on the application's stack.
// Benefits-from-mock-tds: a mock could reject at each login stage; a live server
// only rejects after LOGIN7.
TEST_F(SmallStackConnectTest, RejectedLoginOnSmallStack) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN()) {
        GTEST_SKIP() << "Builds its own connection string from ODBC_TEST_SERVER";
    }
    ASSERT_TRUE(cfg.HasConnection()) << "Set ODBC_TEST_SERVER";
    std::string bad = "Driver={" + cfg.Driver() + "};Server=" + cfg.Server() +
                      ";UID=nonexistent_user_xyz;PWD=not_the_password" +
                      ";TrustServerCertificate=" + cfg.TrustCert();
    if (!cfg.Encrypt().empty()) {
        bad += ";Encrypt=" + cfg.Encrypt();
    }
    const SqlTString connstr = ODBCTestUtils::ToSqlTStr(bad);

    RunOnSmallStack([&] {
        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc), SQL_HANDLE_ENV, env_);
        std::fputs("Connecting with an invalid login on the small stack\n", stderr);
        const SQLRETURN rc = SQLDriverConnect(
            dbc, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
            static_cast<SQLSMALLINT>(connstr.size()), nullptr, 0, nullptr,
            SQL_DRIVER_NOPROMPT);
        std::fputs("Login attempt returned; checking diagnostics on the small stack\n", stderr);
        EXPECT_SQL_ERROR(rc);
        EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "28000");
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    });
}
