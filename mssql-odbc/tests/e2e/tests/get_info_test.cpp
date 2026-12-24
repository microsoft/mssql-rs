// Copyright (c) Microsoft Corporation. All rights reserved.
// get_info_test.cpp  –  E2E tests for SQLGetInfoW.
//
// Values are pinned against retail msodbcsql18 18.6.2.1, so parity assertions
// run unchanged on both legs of `run_e2e.sh --compare-with-msodbcsql`.
// Capability assertions that describe only this driver are skipped on the
// comparison leg and recorded in docs/sql-get-info-plan.md.
//
// This suite builds wide on Windows and narrow on Unix (see ODBC_E2E_FORCE_UNICODE
// in CMakeLists.txt), so lengths are asserted in SQLTCHAR units rather than
// hard-coded to UTF-16. On the narrow build the driver manager re-encodes the
// driver's UTF-16 output and determines what a null-pointer size probe reports.
// The truncation test calls SQLGetInfoW explicitly to check its byte-length and
// buffer-boundary contract without the driver manager's ANSI conversion.

#include "odbc_test_fixture.h"
#include "odbc_concurrent_test.h"

#include <cstdint>
#include <cstdio>
#include <random>
#include <string>
#include <vector>

#ifdef _WIN32
#include <odbcss.h>
#define POOL_RESET_CONNECTION_ATTR SQL_COPT_SS_RESET_CONNECTION
#define POOL_RESET_CONNECTION_YES SQL_RESET_YES
#else
#ifndef SQL_ATTR_RESET_CONNECTION
#define SQL_ATTR_RESET_CONNECTION 116
#endif
#ifndef SQL_RESET_CONNECTION_YES
#define SQL_RESET_CONNECTION_YES 1
#endif
#define POOL_RESET_CONNECTION_ATTR SQL_ATTR_RESET_CONNECTION
#define POOL_RESET_CONNECTION_YES SQL_RESET_CONNECTION_YES
#endif

namespace {

// Reads a wide-string info type and returns the decoded value. |rc| and the
// reported byte length are reported back so callers can assert on them.
std::string GetInfoString(SQLHDBC dbc, SQLUSMALLINT infoType, SQLRETURN* rc,
                          SQLSMALLINT* byteLen) {
    SQLTCHAR buf[4096] = {};
    SQLSMALLINT len = -1;
    *rc = SQLGetInfo(dbc, infoType, buf, static_cast<SQLSMALLINT>(sizeof(buf)), &len);
    if (byteLen) *byteLen = len;
    if (!SQL_SUCCEEDED(*rc)) return {};
    return ODBCTestUtils::ToNarrow(SqlTString(buf));
}

SQLUSMALLINT GetInfoU16(SQLHDBC dbc, SQLUSMALLINT infoType, SQLRETURN* rc,
                        SQLSMALLINT* byteLen) {
    SQLUSMALLINT value = 0xAAAA;
    SQLSMALLINT len = -1;
    *rc = SQLGetInfo(dbc, infoType, &value, sizeof(value), &len);
    if (byteLen) *byteLen = len;
    return value;
}

SQLUINTEGER GetInfoU32(SQLHDBC dbc, SQLUSMALLINT infoType, SQLRETURN* rc,
                       SQLSMALLINT* byteLen) {
    SQLUINTEGER value = 0xAAAAAAAA;
    SQLSMALLINT len = -1;
    *rc = SQLGetInfo(dbc, infoType, &value, sizeof(value), &len);
    if (byteLen) *byteLen = len;
    return value;
}

// A connection string with `extra` appended. Reuses the shared builder so the
// credential handling stays in one place. `BuildConnectionString()` returns
// `ODBC_TEST_CONNSTR` verbatim when that env var is set, which is not
// guaranteed to end in `;`, so normalize the separator here rather than
// assuming one.
SqlTString ConnStrWith(const std::string& extra) {
    std::string base = ODBCTestUtils::ToNarrow(ODBCTestUtils::BuildConnectionString());
    if (!base.empty() && base.back() != ';') base += ';';
    return ODBCTestUtils::ToSqlTStr(base + extra);
}

// Runs |sql| on |stmt| and returns the string value of its first column in the
// first row, so a test can compare an information type against what the server
// itself reports. Expects exactly that shape; a NULL reads as empty.
std::string QueryScalarString(SQLHSTMT stmt, const std::string& sql) {
    SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
    EXPECT_TRUE(SQL_SUCCEEDED(
        SQLExecDirect(stmt, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS)))
        << "failed to run: " << sql;
    EXPECT_EQ(SQL_SUCCESS, SQLFetch(stmt));

    SQLTCHAR buf[1024] = {};
    SQLLEN ind = -1;
    EXPECT_TRUE(SQL_SUCCEEDED(
        SQLGetData(stmt, 1, SQL_C_TCHAR, buf, sizeof(buf), &ind)));
    SQLFreeStmt(stmt, SQL_CLOSE);
    if (ind == SQL_NULL_DATA) return {};
    return ODBCTestUtils::ToNarrow(SqlTString(buf));
}

// Runs |sql| on |stmt| and ignores any failure — used for best-effort fixture
// setup and teardown, where a denied permission is an expected outcome.
void ExecIgnore(SQLHSTMT stmt, const std::string& sql) {
    SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
    SQLExecDirect(stmt, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS);
    SQLFreeStmt(stmt, SQL_CLOSE);
}

// Like QueryScalarString, but tolerates a query that fails or returns no row —
// used to verify best-effort fixture setup actually took effect.
std::string QueryScalarOrEmpty(SQLHSTMT stmt, const std::string& sql) {
    SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
    std::string out;
    if (SQL_SUCCEEDED(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS)) &&
        SQLFetch(stmt) == SQL_SUCCESS) {
        SQLTCHAR buf[1024] = {};
        SQLLEN ind = -1;
        if (SQL_SUCCEEDED(SQLGetData(stmt, 1, SQL_C_TCHAR, buf, sizeof(buf), &ind)) &&
            ind != SQL_NULL_DATA) {
            out = ODBCTestUtils::ToNarrow(SqlTString(buf));
        }
    }
    SQLFreeStmt(stmt, SQL_CLOSE);
    return out;
}

// A random suffix for this call's fixture names.
//
// The E2E legs share one SQL instance by design — validation-stages.yml runs
// the Linux/ARM ODBC jobs against a single `sqlInstanceMode: shared` host with
// no dependsOn serializing them — so a fixed fixture name would let one leg's
// teardown (DROP DATABASE, SET SINGLE_USER WITH ROLLBACK IMMEDIATE) destroy
// another leg's database mid-test. Drawn the same way `catalog_test.cpp` draws
// its own: 64 random bits, not a PID or a clock reading, since concurrent CI
// agents are separate containers that can share a PID and boot close enough
// together to land on a similar monotonic count.
std::string UniqueSuffix() {
    std::random_device rd;
    std::mt19937_64 gen(rd());
    std::uniform_int_distribution<uint64_t> dist;
    char buf[17] = {};
    std::snprintf(buf, sizeof(buf), "%016llx", static_cast<unsigned long long>(dist(gen)));
    return std::string(buf);
}

// A login whose database principal genuinely differs between databases, plus a
// database to observe that in.
//
// The catalog-invalidation tests cannot otherwise fail. USER_NAME() resolves
// the principal of the *calling* connection, and CI connects as `sa`
// (ODBC_TEST_UID is 'sa' on every leg) — a sysadmin maps to `dbo` in every
// database, so both sides of the comparison read "dbo" whether or not the
// driver invalidated anything. Creating a user for some *other* login does not
// help either; the test has to connect as a login that is not a sysadmin.
//
// This login owns nothing: in master it falls back to `guest`, and in the probe
// database it is the explicitly created user. Every step is best effort, and
// `ok` stays false if the environment denies any of it.
struct ProbePrincipal {
    bool ok = false;
    SqlTString connStr;
    std::string database;
    std::string login;
    std::string userName;
};

ProbePrincipal CreateProbePrincipal(SQLHSTMT stmt) {
    ProbePrincipal probe;
    const ODBCTestConfig& cfg = ODBCTestConfig::Instance();
    // The probe login's own credentials are generated here, so the suite's
    // UID/PWD are irrelevant — which also lets this run under integrated auth,
    // where the ambient login is typically a sysadmin and therefore dbo
    // everywhere. What is needed is a server plus some way to name the driver.
    if (cfg.Server().empty()) return probe;
    if (cfg.Driver().empty() && !cfg.HasDSN()) return probe;

    const std::string suffix = UniqueSuffix();
    probe.database = "odbc_un_db_" + suffix;
    probe.login = "odbc_un_login_" + suffix;
    probe.userName = "odbc_un_user_" + suffix;
    const std::string pwd = "Pr0be#" + suffix + "!aZ";

    ExecIgnore(stmt, "CREATE DATABASE [" + probe.database + "]");
    ExecIgnore(stmt, "CREATE LOGIN [" + probe.login + "] WITH PASSWORD = '" + pwd +
                         "', CHECK_POLICY = OFF, CHECK_EXPIRATION = OFF");
    ExecIgnore(stmt, "USE [" + probe.database + "]; CREATE USER [" + probe.userName +
                         "] FOR LOGIN [" + probe.login + "]");
    ExecIgnore(stmt, "USE [master]");

    // Verify rather than assume: CREATE LOGIN/USER may have been denied.
    const std::string created =
        QueryScalarOrEmpty(stmt, "SELECT name FROM [" + probe.database +
                                     "].sys.database_principals WHERE name = '" +
                                     probe.userName + "'");
    if (created != probe.userName) return probe;

    // Always SQL auth: the whole point is to authenticate as something other
    // than the ambient (sysadmin) login the suite itself connects with.
    std::string conn = cfg.HasDSN() ? ("DSN=" + cfg.DSN() + ";")
                                    : ("Driver={" + cfg.Driver() + "};");
    conn += "Server=" + cfg.Server() + ";UID=" + probe.login + ";PWD=" + pwd + ";";
    if (!cfg.TrustCert().empty()) conn += "TrustServerCertificate=" + cfg.TrustCert() + ";";
    if (!cfg.Encrypt().empty()) conn += "Encrypt=" + cfg.Encrypt() + ";";
    probe.connStr = ODBCTestUtils::ToSqlTStr(conn);
    probe.ok = true;
    return probe;
}

void DropProbePrincipal(SQLHSTMT stmt, const ProbePrincipal& probe) {
    if (probe.database.empty()) return;
    ExecIgnore(stmt, "USE [master]");
    // Safe to force here only because the name is unique to this process; a
    // shared name would roll back a concurrently-running leg's sessions.
    ExecIgnore(stmt, "ALTER DATABASE [" + probe.database + "] SET SINGLE_USER WITH ROLLBACK IMMEDIATE");
    ExecIgnore(stmt, "DROP DATABASE IF EXISTS [" + probe.database + "]");
    ExecIgnore(stmt, "DROP LOGIN [" + probe.login + "]");
}

// An independent connection opened as the probe login. Frees itself, so a
// failed EXPECT cannot leak the handles.
struct ProbeConnection {
    SQLHENV env = SQL_NULL_HENV;
    SQLHDBC dbc = SQL_NULL_HDBC;
    SQLHSTMT stmt = SQL_NULL_HSTMT;

    bool Open(const SqlTString& connStr) {
        if (!SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_ENV, SQL_NULL_HANDLE, &env))) return false;
        SQLSetEnvAttr(env, SQL_ATTR_ODBC_VERSION,
                      reinterpret_cast<SQLPOINTER>(SQL_OV_ODBC3), 0);
        if (!SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env, &dbc))) return false;

        SQLTCHAR outStr[1024] = {};
        SQLSMALLINT outLen = 0;
        if (!SQL_SUCCEEDED(SQLDriverConnect(dbc, nullptr,
                                            const_cast<SQLTCHAR*>(connStr.c_str()), SQL_NTS,
                                            outStr, 1024, &outLen, SQL_DRIVER_NOPROMPT))) {
            return false;
        }
        // Disconnect on a post-connect failure so `false` always means "not
        // connected": the callers run DROP LOGIN while this object is still in
        // scope, and SQL Server refuses to drop a login that is still logged in.
        if (!SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_STMT, dbc, &stmt))) {
            SQLDisconnect(dbc);
            return false;
        }
        return true;
    }

    ~ProbeConnection() {
        if (stmt != SQL_NULL_HSTMT) SQLFreeHandle(SQL_HANDLE_STMT, stmt);
        if (dbc != SQL_NULL_HDBC) {
            SQLDisconnect(dbc);
            SQLFreeHandle(SQL_HANDLE_DBC, dbc);
        }
        if (env != SQL_NULL_HENV) SQLFreeHandle(SQL_HANDLE_ENV, env);
    }
};

// "1" when the current database's collation ignores case, "0" when it does not
// (_CS_ and _BIN2). Bit 0 of ComparisonStyle is IgnoreCase.
constexpr const char* kIgnoresCaseQuery =
    "SELECT CONVERT(int, COLLATIONPROPERTY(CONVERT(sysname, "
    "DATABASEPROPERTYEX(DB_NAME(), 'Collation')), 'ComparisonStyle')) & 1";

// Whether the current database's collation ignores case. Any answer other than
// "0" or "1" fails the test, so an unexpected oracle result is never read as a
// case-sensitive database.
bool CurrentDatabaseIgnoresCase(SQLHSTMT stmt) {
    const std::string answer = QueryScalarString(stmt, kIgnoresCaseQuery);
    EXPECT_TRUE(answer == "0" || answer == "1") << "unexpected oracle result: " << answer;
    return answer == "1";
}

// A database with |collation| under a name unique to this process (see
// UniqueSuffix), dropped on scope exit. When CREATE DATABASE fails, `created`
// is false with the server's reason in `error`, and `denied` says whether the
// login lacks the permission (error 262). Only a denial is a reason to skip; any
// other failure is a real one.
struct CollatedDatabase {
    SQLHSTMT stmt;
    std::string name = "odbc_idcase_" + UniqueSuffix();
    bool created = false;
    bool denied = false;
    std::string error;

    CollatedDatabase(SQLHSTMT statement, const std::string& collation) : stmt(statement) {
        SqlTString sql =
            ODBCTestUtils::ToSqlTStr("CREATE DATABASE [" + name + "] COLLATE " + collation);
        created = SQL_SUCCEEDED(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS));
        if (!created) {
            SQLTCHAR state[6] = {};
            SQLTCHAR message[1024] = {};
            SQLINTEGER native = 0;
            SQLSMALLINT length = 0;
            if (SQL_SUCCEEDED(SQLGetDiagRec(SQL_HANDLE_STMT, stmt, 1, state, &native, message,
                                            static_cast<SQLSMALLINT>(std::size(message)),
                                            &length))) {
                denied = native == 262;
                error = ODBCTestUtils::ToNarrow(SqlTString(message));
            }
        }
        SQLFreeStmt(stmt, SQL_CLOSE);
    }

    ~CollatedDatabase() {
        if (!created) return;
        ExecIgnore(stmt, "USE [master]");
        // Safe to force only because the name is unique to this process.
        ExecIgnore(stmt, "ALTER DATABASE [" + name + "] SET SINGLE_USER WITH ROLLBACK IMMEDIATE");
        SqlTString drop = ODBCTestUtils::ToSqlTStr("DROP DATABASE IF EXISTS [" + name + "]");
        if (!SQL_SUCCEEDED(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(drop.c_str()), SQL_NTS))) {
            ADD_FAILURE() << "could not drop test database " << name << ": "
                          << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
        }
        SQLFreeStmt(stmt, SQL_CLOSE);
    }
};

// SQL_IDENTIFIER_CASE and SQL_QUOTED_IDENTIFIER_CASE agree for both drivers
// while quoted identifiers are on.
void ExpectIdentifierCase(SQLHDBC dbc, SQLUSMALLINT expected, const char* when) {
    for (SQLUSMALLINT infoType : {SQL_IDENTIFIER_CASE, SQL_QUOTED_IDENTIFIER_CASE}) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(expected, GetInfoU16(dbc, infoType, &rc, &len))
            << when << ", info type " << infoType;
        EXPECT_EQ(SQL_SUCCESS, rc) << when << ", info type " << infoType;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len) << when;
    }
}

}  // namespace

class GetInfoLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }
};

ODBC_TEST_F(GetInfoLiveTest, ActiveStatementsReportsSingleConcurrentActivity) {
    static_assert(SQL_ACTIVE_STATEMENTS == SQL_MAX_CONCURRENT_ACTIVITIES);
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    EXPECT_EQ(1, GetInfoU16(dbc_, SQL_MAX_CONCURRENT_ACTIVITIES, &rc, &len));
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len);
}

// Deliberate metadata difference: parity registry entry 37 (AB#49637).
ODBC_TEST_F(GetInfoLiveTest, NeedLongDataLengthReflectsDriverContract) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool reference = target && std::string(target) == "msodbcsql";
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    EXPECT_EQ(reference ? "Y" : "N",
              GetInfoString(dbc_, SQL_NEED_LONG_DATA_LEN, &rc, &len));
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLTCHAR)), len);
}

// Benefits-from-mock-tds: round-tripping proves unknown-length input works;
// a mock could also assert the PLP unknown-total header and chunk boundaries.
ODBC_TEST_F(GetInfoLiveTest, UnknownLengthLongDataStreamsInChunks) {
    struct LongType {
        SQLSMALLINT sql_type;
        SQLSMALLINT c_type;
        const char* cast;
        bool wide;
    };
    for (const auto& type : {
             LongType{SQL_LONGVARCHAR, SQL_C_CHAR, "varchar(max)", false},
             LongType{SQL_WLONGVARCHAR, SQL_C_WCHAR, "nvarchar(max)", true},
             LongType{SQL_LONGVARBINARY, SQL_C_BINARY, "varbinary(max)", false},
         }) {
        SCOPED_TRACE(type.cast);
        std::string value = WorkerToken("long-data") + ":";
        value.resize(60000, 'x');
        std::vector<SQLCHAR> payload;
        payload.reserve(value.size() * (type.wide ? 2 : 1));
        for (unsigned char ch : value) {
            payload.push_back(ch);
            if (type.wide) payload.push_back(0);
        }
        SqlTString sql = ODBCTestUtils::ToSqlTStr(
            std::string("SELECT CONVERT(varbinary(max), CAST(? AS ") + type.cast + "))");
        ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        SQLLEN indicator = SQL_DATA_AT_EXEC;
        SQLCHAR token = 0;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, type.c_type,
                                      type.sql_type, static_cast<SQLULEN>(value.size()),
                                      0, &token, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
        SQLPOINTER requested = nullptr;
        ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &requested));
        ASSERT_EQ(&token, requested);
        for (size_t offset = 0; offset < payload.size();) {
            const size_t remaining = payload.size() - offset;
            const size_t count = remaining < 8192 ? remaining : 8192;
            ASSERT_SQL_OK(SQLPutData(stmt_, payload.data() + offset,
                                     static_cast<SQLLEN>(count)),
                          SQL_HANDLE_STMT, stmt_);
            offset += count;
        }
        ASSERT_SQL_OK(SQLParamData(stmt_, &requested), SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        std::vector<SQLCHAR> actual(payload.size());
        SQLLEN length = -1;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, actual.data(),
                                 static_cast<SQLLEN>(actual.size()), &length),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(static_cast<SQLLEN>(payload.size()), length);
        EXPECT_EQ(payload, actual);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

// AB#49809: SQL_DBMS_VER is a property of the session, not of whichever handle
// currently owns the connection. msodbcsql formats it from DBC fields set at
// login (sqlcinfo.cpp:985-1002), so it is unchanged while a statement is parked
// in SQL_NEED_DATA. Completing the sequence afterwards proves the metadata call
// did not disturb the parked execution.
ODBC_TEST_F(GetInfoLiveTest, DbmsVersionIsAnsweredDuringDataAtExecution) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    const std::string before = GetInfoString(dbc_, SQL_DBMS_VER, &rc, &len);
    ASSERT_EQ(SQL_SUCCESS, rc);
    ASSERT_NE("00.00.0000", before);

    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT CAST(? AS varchar(max))");
    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    SQLLEN indicator = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    // SQL_VARCHAR with ColumnSize 0 declares varchar(max), so the value streams
    // with no known total, as in execute_test.cpp.
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                                   0, 0, &token, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER requested = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &requested));
    char first[] = "dbms-";
    ASSERT_SQL_OK(SQLPutData(stmt_, first, 5), SQL_HANDLE_STMT, stmt_);

    SQLSMALLINT during_len = -1;
    EXPECT_EQ(before, GetInfoString(dbc_, SQL_DBMS_VER, &rc, &during_len));
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(len, during_len);

    char second[] = "ver";
    ASSERT_SQL_OK(SQLPutData(stmt_, second, 3), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &requested), SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    SQLCHAR value[16] = {0};
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, value, sizeof(value), &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(8, length);
    EXPECT_STREQ("dbms-ver", reinterpret_cast<const char*>(value));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
}

// ===================================================================
// Identity strings
// ===================================================================

// SQL_SERVER_NAME is the name the server reports for itself, taken from the
// ServerName field of the INFO tokens sent at login.
//
// Deliberately NOT compared against @@SERVERNAME. The two differ on a host that
// was renamed after SQL Server was installed, because @@SERVERNAME keeps the
// name recorded at setup until sp_dropserver/sp_addserver is run while the
// token carries the running instance's actual name. The Windows CI agent is
// exactly that case -- SQL_SERVER_NAME reported "4fdcda98c000000" against
// @@SERVERNAME "hvyuptkn" -- and retail msodbcsql18 reported the same pair, so
// equality is not a property of either driver. Cross-driver agreement on the
// value is covered by the --compare-with-msodbcsql parity run.
TEST_F(GetInfoLiveTest, ServerNameIsReportedAndStable) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    std::string serverName = GetInfoString(dbc_, SQL_SERVER_NAME, &rc, &len);
    ASSERT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_FALSE(serverName.empty()) << "SQL_SERVER_NAME must not be empty";
    EXPECT_EQ(static_cast<SQLSMALLINT>(serverName.size() * sizeof(SQLTCHAR)), len);

    // Cached connection state, so repeated reads must not drift.
    SQLSMALLINT len2 = -1;
    std::string again = GetInfoString(dbc_, SQL_SERVER_NAME, &rc, &len2);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(serverName, again);
    EXPECT_EQ(len, len2);
}

// SQL_USER_NAME is the database principal — USER_NAME() — not the login the
// connection authenticated as. The two differ for contained users, for schemas
// owned via AUTHORIZATION, and for every integrated or Entra login, where the
// connection string carries no UID at all.
//
// Benefits-from-mock-tds: the repeated read below can only show the value does
// not drift; it cannot see whether the second SQLGetInfo went back to the
// server, because issuing SELECT USER_NAME() twice reports the same name. A
// byte-level mock TDS server would let this assert that exactly one request was
// sent for two reads. Pinned meanwhile by the Rust unit test
// `user_name_is_queried_lazily_then_served_from_the_cache`, which re-registers a
// different answer and proves the second read never reaches the server.
TEST_F(GetInfoLiveTest, UserNameIsReported) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    std::string userName = GetInfoString(dbc_, SQL_USER_NAME, &rc, &len);
    ASSERT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(userName.size() * sizeof(SQLTCHAR)), len);
    EXPECT_FALSE(userName.empty())
        << "a connected session always maps to a database principal";

    EXPECT_EQ(QueryScalarString(stmt_, "SELECT USER_NAME()"), userName);

    // Cached on the connection, so repeated reads must not drift.
    SQLSMALLINT len2 = -1;
    EXPECT_EQ(userName, GetInfoString(dbc_, SQL_USER_NAME, &rc, &len2));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(len, len2);
}

// The value is database-scoped, so switching catalogs through the attribute
// must re-resolve it rather than keep reporting the old database's principal.
//
// Runs on a dedicated non-sysadmin connection — see CreateProbePrincipal for
// why the suite's own `sa` connection cannot observe this at all.
TEST_F(GetInfoLiveTest, UserNameFollowsTheCurrentCatalog) {
    ProbePrincipal probe = CreateProbePrincipal(stmt_);
    if (!probe.ok) {
        DropProbePrincipal(stmt_, probe);
        GTEST_SKIP() << "could not create a login whose principal differs by database; "
                        "the assertions below could not fail without one";
    }

    {
        ProbeConnection probeConn;
        if (!probeConn.Open(probe.connStr)) {
            DropProbePrincipal(stmt_, probe);
            GTEST_SKIP() << "probe login could not connect";
        }

        SQLRETURN rc = SQL_ERROR;
        std::string before = GetInfoString(probeConn.dbc, SQL_USER_NAME, &rc, nullptr);
        EXPECT_TRUE(SQL_SUCCEEDED(rc));

        SqlTString target = ODBCTestUtils::ToSqlTStr(probe.database);
        EXPECT_TRUE(SQL_SUCCEEDED(SQLSetConnectAttr(probeConn.dbc, SQL_ATTR_CURRENT_CATALOG,
                                                    const_cast<SQLTCHAR*>(target.c_str()),
                                                    SQL_NTS)))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, probeConn.dbc);

        std::string serverTruth = QueryScalarOrEmpty(probeConn.stmt, "SELECT USER_NAME()");
        std::string afterSwitch = GetInfoString(probeConn.dbc, SQL_USER_NAME, &rc, nullptr);
        EXPECT_TRUE(SQL_SUCCEEDED(rc));
        EXPECT_EQ(serverTruth, afterSwitch);
        EXPECT_EQ(probe.userName, afterSwitch);
        // The discriminating assertion: only a driver that actually invalidated
        // its cache can report the new database's principal.
        EXPECT_NE(before, afterSwitch);
    }

    DropProbePrincipal(stmt_, probe);
}

// The same invalidation has to hold for a USE the driver did not issue: the
// server reports it with an ENVCHANGE, which is exactly what msodbcsql keys its
// own refresh on (sqlctokn.cpp ENV_DATABASE -> CONN_ST_REFRESH_UDT).
TEST_F(GetInfoLiveTest, UserNameFollowsARawUseStatement) {
    ProbePrincipal probe = CreateProbePrincipal(stmt_);
    if (!probe.ok) {
        DropProbePrincipal(stmt_, probe);
        GTEST_SKIP() << "could not create a login whose principal differs by database; "
                        "the assertions below could not fail without one";
    }

    {
        ProbeConnection probeConn;
        if (!probeConn.Open(probe.connStr)) {
            DropProbePrincipal(stmt_, probe);
            GTEST_SKIP() << "probe login could not connect";
        }

        SQLRETURN rc = SQL_ERROR;
        std::string before = GetInfoString(probeConn.dbc, SQL_USER_NAME, &rc, nullptr);
        EXPECT_TRUE(SQL_SUCCEEDED(rc));

        ExecIgnore(probeConn.stmt, "USE [" + probe.database + "]");

        std::string serverTruth = QueryScalarOrEmpty(probeConn.stmt, "SELECT USER_NAME()");
        std::string afterUse = GetInfoString(probeConn.dbc, SQL_USER_NAME, &rc, nullptr);
        EXPECT_TRUE(SQL_SUCCEEDED(rc));
        EXPECT_EQ(serverTruth, afterUse);
        EXPECT_EQ(probe.userName, afterUse);
        EXPECT_NE(before, afterUse)
            << "a USE the driver did not issue must still invalidate the cache";
    }

    DropProbePrincipal(stmt_, probe);
}

// The lookup is internal: it must not leave records on the connection for the
// application to trip over. msodbcsql runs it on its hidden driver statement
// and frees any records with it.
TEST_F(GetInfoLiveTest, UserNameLeavesNoDiagnostics) {
    SQLRETURN rc = SQL_ERROR;
    GetInfoString(dbc_, SQL_USER_NAME, &rc, nullptr);
    ASSERT_EQ(SQL_SUCCESS, rc) << "a plain read must not even warn";

    SQLWCHAR state[6] = {};
    SQLINTEGER native = 0;
    SQLWCHAR message[256] = {};
    SQLSMALLINT messageLen = 0;
    EXPECT_EQ(SQL_NO_DATA, SQLGetDiagRecW(SQL_HANDLE_DBC, dbc_, 1, state, &native,
                                          message, 256, &messageLen));
}

// An open transaction is not a reason to refuse: msodbcsql only sidesteps the
// connection when it is *busy*, and runs the lookup inline otherwise.
TEST_F(GetInfoLiveTest, UserNameIsReportedInsideAnOpenTransaction) {
    ASSERT_TRUE(SQL_SUCCEEDED(SQLSetConnectAttr(
        dbc_, SQL_ATTR_AUTOCOMMIT,
        reinterpret_cast<SQLPOINTER>(SQL_AUTOCOMMIT_OFF), 0)));

    // Opens the transaction; the cursor is drained so the connection is idle.
    EXPECT_EQ("1", QueryScalarString(stmt_, "SELECT CAST(1 AS VARCHAR(1))"));

    SQLRETURN rc = SQL_ERROR;
    std::string userName = GetInfoString(dbc_, SQL_USER_NAME, &rc, nullptr);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(QueryScalarString(stmt_, "SELECT USER_NAME()"), userName);

    EXPECT_TRUE(SQL_SUCCEEDED(SQLEndTran(SQL_HANDLE_DBC, dbc_, SQL_ROLLBACK)));
    EXPECT_TRUE(SQL_SUCCEEDED(SQLSetConnectAttr(
        dbc_, SQL_ATTR_AUTOCOMMIT,
        reinterpret_cast<SQLPOINTER>(SQL_AUTOCOMMIT_ON), 0)));
}

// Truncation follows the same contract as every other string information type:
// 01004, a NUL-terminated partial value, and the full length still reported.
TEST_F(GetInfoLiveTest, UserNameTruncatesWithTheFullLengthReported) {
    // Establish the expected length with SQLGetInfoW itself. The narrow value
    // from GetInfoString is UTF-8 on Unix, whose byte count is not the UTF-16
    // count SQLGetInfoW reports — "análisis" is 9 UTF-8 bytes but 8 UTF-16
    // units — so deriving one from the other fails for a non-ASCII principal.
    SQLSMALLINT fullLen = -1;
    ASSERT_TRUE(SQL_SUCCEEDED(
        SQLGetInfoW(dbc_, SQL_USER_NAME, nullptr, 0, &fullLen)));
    ASSERT_GE(fullLen, static_cast<SQLSMALLINT>(2 * sizeof(SQLWCHAR)))
        << "need a value long enough to truncate";

    SQLWCHAR buf[2] = {0xFFFF, 0xFFFF};
    SQLSMALLINT len = -1;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetInfoW(dbc_, SQL_USER_NAME, buf, sizeof(buf), &len));
    EXPECT_EQ(fullLen, len);
    EXPECT_EQ(0, buf[1]) << "the partial value must still be terminated";
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "01004");
}

// SQL_DATA_SOURCE_NAME is empty for a DSN-less connection and the DSN otherwise.
TEST_F(GetInfoLiveTest, DataSourceNameMatchesConnectionMethod) {
    SQLRETURN rc = SQL_ERROR;
    std::string dsn = GetInfoString(dbc_, SQL_DATA_SOURCE_NAME, &rc, nullptr);
    ASSERT_TRUE(SQL_SUCCEEDED(rc));

    const ODBCTestConfig& cfg = ODBCTestConfig::Instance();
    // A full override ignores ODBC_TEST_DSN and may name a DSN of its own, so
    // neither branch below describes the connection that was actually made.
    if (cfg.HasConnStr()) {
        GTEST_SKIP() << "ODBC_TEST_CONNSTR overrides ODBC_TEST_DSN";
    }
    if (cfg.HasDSN()) {
        EXPECT_EQ(cfg.DSN(), dsn);
    } else {
        EXPECT_TRUE(dsn.empty()) << "DSN-less connection reported '" << dsn << "'";
    }
}

// ===================================================================
// Fixed values shared with msodbcsql18
// ===================================================================

TEST_F(GetInfoLiveTest, CatalogAndSchemaTerms) {
    SQLRETURN rc = SQL_ERROR;
    EXPECT_EQ("database", GetInfoString(dbc_, SQL_CATALOG_TERM, &rc, nullptr));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(".", GetInfoString(dbc_, SQL_CATALOG_NAME_SEPARATOR, &rc, nullptr));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ("owner", GetInfoString(dbc_, SQL_SCHEMA_TERM, &rc, nullptr));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
}

TEST_F(GetInfoLiveTest, YesNoCapabilities) {
    struct Case { SQLUSMALLINT infoType; const char* expected; const char* name; };
    const Case cases[] = {
        {SQL_ACCESSIBLE_TABLES,      "Y", "SQL_ACCESSIBLE_TABLES"},
        {SQL_ACCESSIBLE_PROCEDURES,  "Y", "SQL_ACCESSIBLE_PROCEDURES"},
        {SQL_PROCEDURES,             "Y", "SQL_PROCEDURES"},
        {SQL_EXPRESSIONS_IN_ORDERBY, "Y", "SQL_EXPRESSIONS_IN_ORDERBY"},
        {SQL_DATA_SOURCE_READ_ONLY,  "N", "SQL_DATA_SOURCE_READ_ONLY"},
    };
    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        std::string value = GetInfoString(dbc_, c.infoType, &rc, &len);
        EXPECT_TRUE(SQL_SUCCEEDED(rc)) << c.name;
        EXPECT_EQ(c.expected, value) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLTCHAR)), len) << c.name;
    }
}

// Non-row arrays return an aggregate count. Retail msodbcsql 18.6.2.1
// advertises SQL_PARC_BATCH instead, so this assertion remains driver-specific.
TEST_F(GetInfoLiveTest, ParamArrayCapabilities) {
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;

    EXPECT_EQ(static_cast<SQLUINTEGER>(SQL_PARC_NO_BATCH),
              GetInfoU32(dbc_, SQL_PARAM_ARRAY_ROW_COUNTS, &rc, &len));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);
}

TEST_F(GetInfoLiveTest, ParamArraySelectsAreNavigable) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    EXPECT_EQ(static_cast<SQLUINTEGER>(SQL_PAS_BATCH),
              GetInfoU32(dbc_, SQL_PARAM_ARRAY_SELECTS, &rc, &len));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);
}

TEST_F(GetInfoLiveTest, IdentifierLimitsAreSysnameWidth) {
    for (SQLUSMALLINT infoType : {SQL_MAX_COLUMN_NAME_LEN, SQL_MAX_SCHEMA_NAME_LEN,
                                  SQL_MAX_TABLE_NAME_LEN}) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        SQLUSMALLINT value = GetInfoU16(dbc_, infoType, &rc, &len);
        EXPECT_TRUE(SQL_SUCCEEDED(rc)) << "info_type " << infoType;
        EXPECT_EQ(128, value) << "info_type " << infoType;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len)
            << "info_type " << infoType;
    }
}

TEST_F(GetInfoLiveTest, MaxStatementLenAndConformance) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    SQLUINTEGER packetSize = 0;

    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_PACKET_SIZE, &packetSize,
                                    SQL_IS_UINTEGER, nullptr),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(128u * packetSize, GetInfoU32(dbc_, SQL_MAX_STATEMENT_LEN, &rc, &len));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);

    EXPECT_EQ(static_cast<SQLUINTEGER>(SQL_SC_SQL92_ENTRY),
              GetInfoU32(dbc_, SQL_SQL_CONFORMANCE, &rc, &len));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);
}

// The other parity checks in this file re-derive their expectation from
// SQLGetConnectAttr(SQL_ATTR_PACKET_SIZE), which reads the exact same stored
// value SQLGetInfo does here — so on this driver `128*x == 128*x` passes
// regardless of what x actually is, and the shared default connection string
// never sets `PacketSize=`, so none of them exercise that keyword. Open a
// second connection with an explicit, non-default `PacketSize=` and assert
// the literal expected number, so a regression in either the connection's
// resolved packet size or SQLGetInfo's derivation would be caught.
//
// mssql-odbc-specific: skipped on the msodbcsql comparison leg. Measured
// against retail msodbcsql18 18.6.2.1 over an encrypted connection, it
// reports a *smaller* value than requested here (16192, not 16384) —
// contradicting the "never the negotiated value" claim in
// docs/sql-get-info-plan.md, which was derived from static source reading
// and evidently misses a TLS-driven reduction path. mssql-odbc's own design
// (always the requested/configured size, proven independent of negotiation
// by the `Encrypt=no` mock-server unit test in driver_connect.rs) has no
// such reduction, so the literal expectation only holds for this driver.
// See the divergence table entry for `SQL_MAX_STATEMENT_LEN` et al.
TEST_F(GetInfoLiveTest, MaxLengthsUseTheConnectionStringPacketSize) {
    SKIP_IF_COMPARING_MSODBCSQL();
    constexpr SQLUINTEGER kRequestedPacketSize = 16384;

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc), SQL_HANDLE_ENV, env_);
    SqlTString connstr = ConnStrWith("PacketSize=" + std::to_string(kRequestedPacketSize));
    SQLTCHAR outStr[1024] = {};
    SQLSMALLINT outLen = 0;
    ASSERT_SQL_OK(SQLDriverConnect(dbc, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                                   static_cast<SQLSMALLINT>(connstr.size()), outStr,
                                   static_cast<SQLSMALLINT>(sizeof(outStr) / sizeof(SQLTCHAR)),
                                   &outLen, SQL_DRIVER_NOPROMPT),
                  SQL_HANDLE_DBC, dbc);

    SQLUINTEGER packetSize = 0;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc, SQL_ATTR_PACKET_SIZE, &packetSize, SQL_IS_UINTEGER,
                                    nullptr),
                  SQL_HANDLE_DBC, dbc);
    EXPECT_EQ(kRequestedPacketSize, packetSize)
        << "SQLGetConnectAttr must report the connection string's PacketSize=, not a "
           "negotiated or default value";

    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    for (SQLUSMALLINT infoType :
         {SQL_MAX_STATEMENT_LEN, SQL_MAX_CHAR_LITERAL_LEN, SQL_MAX_BINARY_LITERAL_LEN}) {
        EXPECT_EQ(128u * kRequestedPacketSize, GetInfoU32(dbc, infoType, &rc, &len))
            << "info_type " << infoType;
        EXPECT_TRUE(SQL_SUCCEEDED(rc)) << "info_type " << infoType;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << "info_type " << infoType;
    }

    SQLDisconnect(dbc);
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

TEST_F(GetInfoLiveTest, KeywordsAndSpecialCharacters) {
    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;

    std::string keywords = GetInfoString(dbc_, SQL_KEYWORDS, &rc, &len);
    ASSERT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(static_cast<SQLSMALLINT>(keywords.size() * sizeof(SQLTCHAR)), len);
    // A bare comma-separated list; applications split on ',' verbatim.
    EXPECT_EQ(std::string::npos, keywords.find(", "));
    EXPECT_NE(std::string::npos, keywords.find("NONCLUSTERED"));
    EXPECT_NE(std::string::npos, keywords.find("IDENTITY_INSERT"));

    std::string special = GetInfoString(dbc_, SQL_SPECIAL_CHARACTERS, &rc, &len);
    ASSERT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_NE(std::string::npos, special.find('#'));
    EXPECT_NE(std::string::npos, special.find('$'));
    // '@' is only legal as the first character of a variable name.
    EXPECT_EQ(std::string::npos, special.find('@'));
}

TEST_F(GetInfoLiveTest, WorkItem48149StringValuesMatchMsodbcsql) {
    struct Case { SQLUSMALLINT infoType; const char* expected; const char* name; };
    const Case cases[] = {
        {SQL_SEARCH_PATTERN_ESCAPE, "\\", "SQL_SEARCH_PATTERN_ESCAPE"},
        {SQL_DESCRIBE_PARAMETER, "Y", "SQL_DESCRIBE_PARAMETER"},
        {SQL_MULT_RESULT_SETS, "Y", "SQL_MULT_RESULT_SETS"},
        {SQL_PROCEDURE_TERM, "stored procedure", "SQL_PROCEDURE_TERM"},
        {SQL_TABLE_TERM, "table", "SQL_TABLE_TERM"},
        {SQL_CATALOG_NAME, "Y", "SQL_CATALOG_NAME"},
        {SQL_COLUMN_ALIAS, "Y", "SQL_COLUMN_ALIAS"},
        {SQL_LIKE_ESCAPE_CLAUSE, "Y", "SQL_LIKE_ESCAPE_CLAUSE"},
        {SQL_ORDER_BY_COLUMNS_IN_SELECT, "N", "SQL_ORDER_BY_COLUMNS_IN_SELECT"},
        {SQL_OUTER_JOINS, "F", "SQL_OUTER_JOINS"},
        {SQL_XOPEN_CLI_YEAR, "1995", "SQL_XOPEN_CLI_YEAR"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoString(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(strlen(c.expected) * sizeof(SQLTCHAR)), len)
            << c.name;
    }
}

TEST_F(GetInfoLiveTest, WorkItem48149U16ValuesMatchMsodbcsql) {
    struct Case { SQLUSMALLINT infoType; SQLUSMALLINT expected; const char* name; };
    const Case cases[] = {
        {SQL_CONCAT_NULL_BEHAVIOR, SQL_CB_NULL, "SQL_CONCAT_NULL_BEHAVIOR"},
        {SQL_NULL_COLLATION, SQL_NC_LOW, "SQL_NULL_COLLATION"},
        {SQL_CORRELATION_NAME, SQL_CN_ANY, "SQL_CORRELATION_NAME"},
        {SQL_GROUP_BY, SQL_GB_GROUP_BY_CONTAINS_SELECT, "SQL_GROUP_BY"},
        {SQL_MAX_CATALOG_NAME_LEN, 128, "SQL_MAX_CATALOG_NAME_LEN"},
        {SQL_MAX_COLUMNS_IN_GROUP_BY, 0, "SQL_MAX_COLUMNS_IN_GROUP_BY"},
        {SQL_MAX_COLUMNS_IN_INDEX, 16, "SQL_MAX_COLUMNS_IN_INDEX"},
        {SQL_MAX_COLUMNS_IN_ORDER_BY, 0, "SQL_MAX_COLUMNS_IN_ORDER_BY"},
        {SQL_MAX_COLUMNS_IN_SELECT, 4096, "SQL_MAX_COLUMNS_IN_SELECT"},
        {SQL_MAX_COLUMNS_IN_TABLE, 1024, "SQL_MAX_COLUMNS_IN_TABLE"},
        {SQL_MAX_IDENTIFIER_LEN, 128, "SQL_MAX_IDENTIFIER_LEN"},
        {SQL_MAX_TABLES_IN_SELECT, 32, "SQL_MAX_TABLES_IN_SELECT"},
        {SQL_MAX_USER_NAME_LEN, 128, "SQL_MAX_USER_NAME_LEN"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU16(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len) << c.name;
    }
}

TEST_F(GetInfoLiveTest, WorkItem48149SqlCapabilitiesMatchMsodbcsql) {
    SQLUINTEGER packetSize = 0;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_PACKET_SIZE, &packetSize,
                                    SQL_IS_UINTEGER, nullptr),
                  SQL_HANDLE_DBC, dbc_);

    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; const char* name; };
    const Case cases[] = {
        {SQL_BATCH_ROW_COUNT, SQL_BRC_EXPLICIT, "SQL_BATCH_ROW_COUNT"},
        {SQL_BATCH_SUPPORT,
         SQL_BS_SELECT_EXPLICIT | SQL_BS_ROW_COUNT_EXPLICIT | SQL_BS_SELECT_PROC |
             SQL_BS_ROW_COUNT_PROC,
         "SQL_BATCH_SUPPORT"},
        {SQL_ALTER_TABLE, 0x00009869, "SQL_ALTER_TABLE"},
        {SQL_CATALOG_USAGE,
         SQL_CU_DML_STATEMENTS | SQL_CU_PROCEDURE_INVOCATION | SQL_CU_TABLE_DEFINITION,
         "SQL_CATALOG_USAGE"},
        {SQL_QUALIFIER_USAGE,
         SQL_QU_DML_STATEMENTS | SQL_QU_PROCEDURE_INVOCATION | SQL_QU_TABLE_DEFINITION,
         "SQL_QUALIFIER_USAGE"},
        {SQL_CREATE_ASSERTION, 0, "SQL_CREATE_ASSERTION"},
        {SQL_DDL_INDEX, SQL_DI_CREATE_INDEX | SQL_DI_DROP_INDEX, "SQL_DDL_INDEX"},
        {SQL_OJ_CAPABILITIES,
         SQL_OJ_LEFT | SQL_OJ_RIGHT | SQL_OJ_FULL | SQL_OJ_NESTED | SQL_OJ_NOT_ORDERED |
             SQL_OJ_INNER | SQL_OJ_ALL_COMPARISON_OPS,
         "SQL_OJ_CAPABILITIES"},
        {SQL_SCHEMA_USAGE,
         SQL_SU_DML_STATEMENTS | SQL_SU_PROCEDURE_INVOCATION | SQL_SU_TABLE_DEFINITION |
             SQL_SU_INDEX_DEFINITION | SQL_SU_PRIVILEGE_DEFINITION,
         "SQL_SCHEMA_USAGE"},
        {SQL_OWNER_USAGE,
         SQL_OU_DML_STATEMENTS | SQL_OU_PROCEDURE_INVOCATION | SQL_OU_TABLE_DEFINITION |
             SQL_OU_INDEX_DEFINITION | SQL_OU_PRIVILEGE_DEFINITION,
         "SQL_OWNER_USAGE"},
        {SQL_SUBQUERIES,
         SQL_SQ_COMPARISON | SQL_SQ_EXISTS | SQL_SQ_IN | SQL_SQ_QUANTIFIED |
             SQL_SQ_CORRELATED_SUBQUERIES,
         "SQL_SUBQUERIES"},
        {SQL_UNION, SQL_U_UNION | SQL_U_UNION_ALL, "SQL_UNION"},
        {SQL_MAX_BINARY_LITERAL_LEN, 128u * packetSize, "SQL_MAX_BINARY_LITERAL_LEN"},
        {SQL_MAX_CHAR_LITERAL_LEN, 128u * packetSize, "SQL_MAX_CHAR_LITERAL_LEN"},
        {SQL_MAX_ROW_SIZE, 8060, "SQL_MAX_ROW_SIZE"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU32(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.name;
    }
}

TEST_F(GetInfoLiveTest, WorkItem48149CapabilitiesDescribeThisDriver) {
    SKIP_IF_COMPARING_MSODBCSQL();

    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; const char* name; };
    const Case cases[] = {
        {SQL_ASYNC_MODE, SQL_AM_NONE, "SQL_ASYNC_MODE"},
        {SQL_DYNAMIC_CURSOR_ATTRIBUTES1, 0, "SQL_DYNAMIC_CURSOR_ATTRIBUTES1"},
        {SQL_DYNAMIC_CURSOR_ATTRIBUTES2, 0, "SQL_DYNAMIC_CURSOR_ATTRIBUTES2"},
        {SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES1, SQL_CA1_NEXT,
         "SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES1"},
        {SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES2,
         SQL_CA2_READ_ONLY_CONCURRENCY | SQL_CA2_MAX_ROWS_SELECT,
         "SQL_FORWARD_ONLY_CURSOR_ATTRIBUTES2"},
        {SQL_KEYSET_CURSOR_ATTRIBUTES1, 0, "SQL_KEYSET_CURSOR_ATTRIBUTES1"},
        {SQL_KEYSET_CURSOR_ATTRIBUTES2, 0, "SQL_KEYSET_CURSOR_ATTRIBUTES2"},
        {SQL_STATIC_CURSOR_ATTRIBUTES1, 0, "SQL_STATIC_CURSOR_ATTRIBUTES1"},
        {SQL_STATIC_CURSOR_ATTRIBUTES2, 0, "SQL_STATIC_CURSOR_ATTRIBUTES2"},
        {SQL_BOOKMARK_PERSISTENCE, 0, "SQL_BOOKMARK_PERSISTENCE"},
        {SQL_CURSOR_SENSITIVITY, SQL_UNSPECIFIED, "SQL_CURSOR_SENSITIVITY"},
        {SQL_SCROLL_OPTIONS, SQL_SO_FORWARD_ONLY, "SQL_SCROLL_OPTIONS"},
        // AB#46384: {fn CONVERT}/{fn CAST} and {fn TIMESTAMPADD}/{fn
        // TIMESTAMPDIFF} are translated and forwarded to the server.
        {SQL_CONVERT_FUNCTIONS, 0x00000003u, "SQL_CONVERT_FUNCTIONS"},
        {SQL_TIMEDATE_ADD_INTERVALS, 0x000001FFu, "SQL_TIMEDATE_ADD_INTERVALS"},
        {SQL_TIMEDATE_DIFF_INTERVALS, 0x000001FFu, "SQL_TIMEDATE_DIFF_INTERVALS"},
        {SQL_FETCH_DIRECTION, SQL_FD_FETCH_NEXT, "SQL_FETCH_DIRECTION"},
        {SQL_POSITIONED_STATEMENTS, 0, "SQL_POSITIONED_STATEMENTS"},
        {SQL_SCROLL_CONCURRENCY, SQL_SCCO_READ_ONLY, "SQL_SCROLL_CONCURRENCY"},
        {SQL_STATIC_SENSITIVITY, 0, "SQL_STATIC_SENSITIVITY"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU32(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.name;
    }
}

// AB#47996: conversion-support masks. Values from msodbcsql's
// `SQLGetInfoTable` (`sqlcinfo.cpp`), assembled from the same `SQL_CVT_*`
// groupings the classic driver uses. Compared against retail 18.6.2.1.
TEST_F(GetInfoLiveTest, WorkItem47996ConversionMasksMatchMsodbcsql) {
    constexpr SQLUINTEGER kBinaryCvt = SQL_CVT_BINARY | SQL_CVT_VARBINARY;
    constexpr SQLUINTEGER kIntCvt =
        SQL_CVT_BIGINT | SQL_CVT_INTEGER | SQL_CVT_SMALLINT | SQL_CVT_TINYINT;
    constexpr SQLUINTEGER kFloatCvt = SQL_CVT_FLOAT | SQL_CVT_REAL;
    constexpr SQLUINTEGER kWCharCvt = SQL_CVT_WCHAR | SQL_CVT_WVARCHAR;
    constexpr SQLUINTEGER kCharCvt = SQL_CVT_CHAR | SQL_CVT_VARCHAR;
    constexpr SQLUINTEGER kNumericCvt = SQL_CVT_DECIMAL | SQL_CVT_NUMERIC;
    constexpr SQLUINTEGER kTextCvt = SQL_CVT_LONGVARCHAR | SQL_CVT_WLONGVARCHAR;
    constexpr SQLUINTEGER kCharSpt = kBinaryCvt | kIntCvt | kFloatCvt | kCharCvt |
                                     kWCharCvt | SQL_CVT_DECIMAL | SQL_CVT_BIT |
                                     kNumericCvt | SQL_CVT_TIMESTAMP | kTextCvt |
                                     SQL_CVT_LONGVARBINARY | SQL_CVT_GUID;
    constexpr SQLUINTEGER kBinarySpt = kBinaryCvt | kIntCvt | kCharCvt | kWCharCvt |
                                       SQL_CVT_LONGVARBINARY | kNumericCvt;
    constexpr SQLUINTEGER kNumberSpt = kBinaryCvt | kIntCvt | kFloatCvt | kCharCvt |
                                       kWCharCvt | SQL_CVT_DECIMAL | SQL_CVT_BIT |
                                       kNumericCvt;
    constexpr SQLUINTEGER kApxnumSpt = kIntCvt | kFloatCvt | kCharCvt | kWCharCvt |
                                       SQL_CVT_DECIMAL | SQL_CVT_BIT | kNumericCvt;
    constexpr SQLUINTEGER kBitSpt = kBinaryCvt | kIntCvt | kFloatCvt | kCharCvt |
                                    kWCharCvt | SQL_CVT_BIT | kNumericCvt;
    constexpr SQLUINTEGER kGuidSpt = kCharCvt | kWCharCvt | SQL_CVT_GUID;
    constexpr SQLUINTEGER kLongVarcharSpt = kCharCvt | kWCharCvt | kTextCvt;
    constexpr SQLUINTEGER kLongVarbinarySpt = kBinaryCvt | SQL_CVT_LONGVARBINARY;
    constexpr SQLUINTEGER kTimestampSpt =
        kBinaryCvt | kCharCvt | kWCharCvt | SQL_CVT_TIMESTAMP;

    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; const char* name; };
    const Case cases[] = {
        {SQL_CONVERT_BIGINT, kNumberSpt, "SQL_CONVERT_BIGINT"},
        {SQL_CONVERT_BINARY, kBinarySpt, "SQL_CONVERT_BINARY"},
        {SQL_CONVERT_BIT, kBitSpt, "SQL_CONVERT_BIT"},
        {SQL_CONVERT_CHAR, kCharSpt, "SQL_CONVERT_CHAR"},
        {SQL_CONVERT_DECIMAL, kNumberSpt, "SQL_CONVERT_DECIMAL"},
        {SQL_CONVERT_FLOAT, kApxnumSpt, "SQL_CONVERT_FLOAT"},
        {SQL_CONVERT_GUID, kGuidSpt, "SQL_CONVERT_GUID"},
        {SQL_CONVERT_INTEGER, kNumberSpt, "SQL_CONVERT_INTEGER"},
        {SQL_CONVERT_LONGVARBINARY, kLongVarbinarySpt, "SQL_CONVERT_LONGVARBINARY"},
        {SQL_CONVERT_LONGVARCHAR, kLongVarcharSpt, "SQL_CONVERT_LONGVARCHAR"},
        {SQL_CONVERT_NUMERIC, kNumberSpt, "SQL_CONVERT_NUMERIC"},
        {SQL_CONVERT_REAL, kApxnumSpt, "SQL_CONVERT_REAL"},
        {SQL_CONVERT_SMALLINT, kNumberSpt, "SQL_CONVERT_SMALLINT"},
        {SQL_CONVERT_TIMESTAMP, kTimestampSpt, "SQL_CONVERT_TIMESTAMP"},
        {SQL_CONVERT_TINYINT, kNumberSpt, "SQL_CONVERT_TINYINT"},
        {SQL_CONVERT_VARBINARY, kBinarySpt, "SQL_CONVERT_VARBINARY"},
        {SQL_CONVERT_VARCHAR, kCharSpt, "SQL_CONVERT_VARCHAR"},
        {SQL_CONVERT_WCHAR, kCharSpt, "SQL_CONVERT_WCHAR"},
        {SQL_CONVERT_WVARCHAR, kCharSpt, "SQL_CONVERT_WVARCHAR"},
        {SQL_CONVERT_WLONGVARCHAR, kLongVarcharSpt, "SQL_CONVERT_WLONGVARCHAR"},
        {SQL_CONVERT_DATE, 0u, "SQL_CONVERT_DATE"},
        {SQL_CONVERT_DOUBLE, 0u, "SQL_CONVERT_DOUBLE"},
        {SQL_CONVERT_TIME, 0u, "SQL_CONVERT_TIME"},
        {SQL_CONVERT_INTERVAL_DAY_TIME, 0u, "SQL_CONVERT_INTERVAL_DAY_TIME"},
        {SQL_CONVERT_INTERVAL_YEAR_MONTH, 0u, "SQL_CONVERT_INTERVAL_YEAR_MONTH"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU32(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.name;
    }
}

// AB#47996: supported-SQL, driver, and limit masks that carry a `SQLUINTEGER`.
TEST_F(GetInfoLiveTest, WorkItem47996U32ValuesMatchMsodbcsql) {
    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; const char* name; };
    const Case cases[] = {
        {SQL_AGGREGATE_FUNCTIONS, SQL_AF_ALL, "SQL_AGGREGATE_FUNCTIONS"},
        {SQL_CREATE_TABLE, SQL_CT_CREATE_TABLE, "SQL_CREATE_TABLE"},
        {SQL_DROP_TABLE, SQL_DT_DROP_TABLE, "SQL_DROP_TABLE"},
        {SQL_DROP_VIEW, SQL_DV_DROP_VIEW, "SQL_DROP_VIEW"},
        {SQL_CREATE_SCHEMA, SQL_CS_CREATE_SCHEMA | SQL_CS_AUTHORIZATION,
         "SQL_CREATE_SCHEMA"},
        {SQL_INDEX_KEYWORDS, SQL_IK_ALL, "SQL_INDEX_KEYWORDS"},
        {SQL_INSERT_STATEMENT,
         SQL_IS_INSERT_LITERALS | SQL_IS_INSERT_SEARCHED | SQL_IS_SELECT_INTO,
         "SQL_INSERT_STATEMENT"},
        {SQL_INFO_SCHEMA_VIEWS,
         SQL_ISV_CHECK_CONSTRAINTS | SQL_ISV_COLUMN_DOMAIN_USAGE |
             SQL_ISV_COLUMN_PRIVILEGES | SQL_ISV_COLUMNS |
             SQL_ISV_CONSTRAINT_COLUMN_USAGE | SQL_ISV_CONSTRAINT_TABLE_USAGE |
             SQL_ISV_DOMAIN_CONSTRAINTS | SQL_ISV_DOMAINS | SQL_ISV_KEY_COLUMN_USAGE |
             SQL_ISV_REFERENTIAL_CONSTRAINTS | SQL_ISV_SCHEMATA |
             SQL_ISV_TABLE_CONSTRAINTS | SQL_ISV_TABLE_PRIVILEGES | SQL_ISV_TABLES |
             SQL_ISV_VIEW_COLUMN_USAGE | SQL_ISV_VIEW_TABLE_USAGE | SQL_ISV_VIEWS,
         "SQL_INFO_SCHEMA_VIEWS"},
        {SQL_STANDARD_CLI_CONFORMANCE, SQL_SCC_ISO92_CLI,
         "SQL_STANDARD_CLI_CONFORMANCE"},
        {SQL_MAX_INDEX_SIZE, 900u, "SQL_MAX_INDEX_SIZE"},
        {SQL_ALTER_DOMAIN, 0u, "SQL_ALTER_DOMAIN"},
        {SQL_CREATE_DOMAIN, 0u, "SQL_CREATE_DOMAIN"},
        {SQL_DROP_SCHEMA, 0u, "SQL_DROP_SCHEMA"},
        {SQL_DATETIME_LITERALS, 0u, "SQL_DATETIME_LITERALS"},
        {SQL_CREATE_VIEW, SQL_CV_CREATE_VIEW | SQL_CV_CHECK_OPTION, "SQL_CREATE_VIEW"},
        // Zero-mask capability types msodbcsql still answers.
        {SQL_CREATE_CHARACTER_SET, 0u, "SQL_CREATE_CHARACTER_SET"},
        {SQL_CREATE_COLLATION, 0u, "SQL_CREATE_COLLATION"},
        {SQL_CREATE_TRANSLATION, 0u, "SQL_CREATE_TRANSLATION"},
        {SQL_DROP_ASSERTION, 0u, "SQL_DROP_ASSERTION"},
        {SQL_DROP_CHARACTER_SET, 0u, "SQL_DROP_CHARACTER_SET"},
        {SQL_DROP_COLLATION, 0u, "SQL_DROP_COLLATION"},
        {SQL_DROP_DOMAIN, 0u, "SQL_DROP_DOMAIN"},
        {SQL_DROP_TRANSLATION, 0u, "SQL_DROP_TRANSLATION"},
        // SQL-92 capability masks.
        {SQL_SQL92_GRANT, SQL_SG_WITH_GRANT_OPTION, "SQL_SQL92_GRANT"},
        {SQL_SQL92_REVOKE, SQL_SR_GRANT_OPTION_FOR, "SQL_SQL92_REVOKE"},
        {SQL_SQL92_PREDICATES,
         SQL_SP_BETWEEN | SQL_SP_COMPARISON | SQL_SP_EXISTS | SQL_SP_IN |
             SQL_SP_ISNOTNULL | SQL_SP_ISNULL | SQL_SP_LIKE |
             SQL_SP_QUANTIFIED_COMPARISON,
         "SQL_SQL92_PREDICATES"},
        {SQL_SQL92_RELATIONAL_JOIN_OPERATORS,
         SQL_SRJO_CROSS_JOIN | SQL_SRJO_FULL_OUTER_JOIN | SQL_SRJO_INNER_JOIN |
             SQL_SRJO_LEFT_OUTER_JOIN | SQL_SRJO_RIGHT_OUTER_JOIN | SQL_SRJO_UNION_JOIN,
         "SQL_SQL92_RELATIONAL_JOIN_OPERATORS"},
        {SQL_SQL92_ROW_VALUE_CONSTRUCTOR,
         SQL_SRVC_VALUE_EXPRESSION | SQL_SRVC_NULL | SQL_SRVC_DEFAULT |
             SQL_SRVC_ROW_SUBQUERY,
         "SQL_SQL92_ROW_VALUE_CONSTRUCTOR"},
        {SQL_SQL92_STRING_FUNCTIONS, SQL_SSF_LOWER | SQL_SSF_UPPER,
         "SQL_SQL92_STRING_FUNCTIONS"},
        {SQL_SQL92_VALUE_EXPRESSIONS,
         SQL_SVE_CASE | SQL_SVE_CAST | SQL_SVE_COALESCE | SQL_SVE_NULLIF,
         "SQL_SQL92_VALUE_EXPRESSIONS"},
        {SQL_SQL92_DATETIME_FUNCTIONS, 0u, "SQL_SQL92_DATETIME_FUNCTIONS"},
        {SQL_SQL92_FOREIGN_KEY_DELETE_RULE, 0u, "SQL_SQL92_FOREIGN_KEY_DELETE_RULE"},
        {SQL_SQL92_FOREIGN_KEY_UPDATE_RULE, 0u, "SQL_SQL92_FOREIGN_KEY_UPDATE_RULE"},
        {SQL_SQL92_NUMERIC_VALUE_FUNCTIONS, 0u, "SQL_SQL92_NUMERIC_VALUE_FUNCTIONS"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU32(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.name;
    }
}

// AB#47996: capability-ledger values that describe this driver rather than
// msodbcsql. Async is unimplemented (`SQL_ASYNC_MODE = SQL_AM_NONE`), so no
// async statements are advertised; the interface conformance is 0, not the
// Level 2 msodbcsql claims, because the Core set itself is not fully met
// (`SQLGetCursorName`/`SQLSetCursorName` are unimplemented) let alone the Level
// 2 `SQLSetPos`/`SQLBulkOperations` surface. Both intentionally diverge from
// retail, so the comparison leg is skipped.
TEST_F(GetInfoLiveTest, WorkItem47996CapabilitiesDescribeThisDriver) {
    SKIP_IF_COMPARING_MSODBCSQL();

    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; const char* name; };
    const Case cases[] = {
        {SQL_MAX_ASYNC_CONCURRENT_STATEMENTS, 0u,
         "SQL_MAX_ASYNC_CONCURRENT_STATEMENTS"},
        {SQL_ODBC_INTERFACE_CONFORMANCE, 0u,
         "SQL_ODBC_INTERFACE_CONFORMANCE"},
        // SQLSetPos is unimplemented (planned Phase 10), so this driver
        // advertises no positioned operations or lock types, unlike retail.
        {SQL_POS_OPERATIONS, 0u, "SQL_POS_OPERATIONS"},
        {SQL_LOCK_TYPES, 0u, "SQL_LOCK_TYPES"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU32(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.name;
    }
}

// AB#49810: SQL_GETDATA_EXTENSIONS. msodbcsql adds SQL_GD_ANY_COLUMN,
// SQL_GD_ANY_ORDER and SQL_GD_BOUND only when SQL_COPT_SS_GETDATA_EXTENSIONS is
// set (sqlcinfo.cpp:784-800), which defaults off, so by default neither driver
// claims them, under ODBC 3.8 or 3.0.
TEST_F(GetInfoLiveTest, GetDataExtensionsLeaveTheOptInBitsClear) {
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", reinterpret_cast<const char*>(version));

    ProbeConnection odbc3;
    ASSERT_TRUE(odbc3.Open(ODBCTestUtils::BuildConnectionString()))
        << "ODBC 3.0 connection failed: "
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, odbc3.dbc);

    const SQLUINTEGER optIn = SQL_GD_ANY_COLUMN | SQL_GD_ANY_ORDER | SQL_GD_BOUND;
    for (SQLHDBC dbc : {static_cast<SQLHDBC>(dbc_), odbc3.dbc}) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(0u, GetInfoU32(dbc, SQL_GETDATA_EXTENSIONS, &rc, &len) & optIn);
        EXPECT_EQ(SQL_SUCCESS, rc);
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);
    }
}

// This driver implements no SQL_GD_* extension, so it reports 0 under both ODBC
// versions; the GetDataExtensions* tests in get_data_test.cpp show each
// refusal. msodbcsql reports SQL_GD_BLOCK, plus SQL_GD_OUTPUT_PARAMS for an
// ODBC 3.8 application, which this driver lacks (capability ledger in
// docs/sql-get-info-plan.md), so the msodbcsql run is skipped.
TEST_F(GetInfoLiveTest, GetDataExtensionsDescribeThisDriver) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ProbeConnection odbc3;
    ASSERT_TRUE(odbc3.Open(ODBCTestUtils::BuildConnectionString()))
        << "ODBC 3.0 connection failed: "
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, odbc3.dbc);

    for (SQLHDBC dbc : {static_cast<SQLHDBC>(dbc_), odbc3.dbc}) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(0u, GetInfoU32(dbc, SQL_GETDATA_EXTENSIONS, &rc, &len));
        EXPECT_EQ(SQL_SUCCESS, rc);
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len);
    }
}

// AB#47996: information types that carry a `SQLUSMALLINT`.
TEST_F(GetInfoLiveTest, WorkItem47996U16ValuesMatchMsodbcsql) {
    struct Case { SQLUSMALLINT infoType; SQLUSMALLINT expected; const char* name; };
    const Case cases[] = {
        {SQL_ACTIVE_ENVIRONMENTS, 0, "SQL_ACTIVE_ENVIRONMENTS"},
        {SQL_FILE_USAGE, SQL_FILE_NOT_SUPPORTED, "SQL_FILE_USAGE"},
        {SQL_CATALOG_LOCATION, SQL_QL_START, "SQL_CATALOG_LOCATION"},
        {SQL_NON_NULLABLE_COLUMNS, SQL_NNC_NON_NULL, "SQL_NON_NULLABLE_COLUMNS"},
        {SQL_MAX_CURSOR_NAME_LEN, 128, "SQL_MAX_CURSOR_NAME_LEN"},
        {SQL_MAX_PROCEDURE_NAME_LEN, 134, "SQL_MAX_PROCEDURE_NAME_LEN"},
        // AB#49811: deprecated ODBC 2.x identifier, a static entry in msodbcsql.
        {SQL_ODBC_SAG_CLI_CONFORMANCE, SQL_OSCC_NOT_COMPLIANT, "SQL_ODBC_SAG_CLI_CONFORMANCE"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoU16(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len) << c.name;
    }
}

// AB#47996: information types that carry a one-character `Y`/`N` string.
TEST_F(GetInfoLiveTest, WorkItem47996StringValuesMatchMsodbcsql) {
    struct Case { SQLUSMALLINT infoType; const char* expected; const char* name; };
    const Case cases[] = {
        {SQL_ROW_UPDATES, "N", "SQL_ROW_UPDATES"},
        {SQL_MAX_ROW_SIZE_INCLUDES_LONG, "N", "SQL_MAX_ROW_SIZE_INCLUDES_LONG"},
        {SQL_INTEGRITY, "Y", "SQL_INTEGRITY"},
    };

    for (const Case& c : cases) {
        SQLRETURN rc = SQL_ERROR;
        SQLSMALLINT len = -1;
        EXPECT_EQ(c.expected, GetInfoString(dbc_, c.infoType, &rc, &len)) << c.name;
        EXPECT_EQ(SQL_SUCCESS, rc) << c.name;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLTCHAR)), len) << c.name;
    }
}

// AB#47996: `SQL_COLLATION_SEQ` names three server code pages (1252, 850, 437)
// derived from the database collation and is empty for every other. Expected is
// computed from the connected database's code page so the assertion holds on
// any server collation, and the compare leg pins it against retail.
TEST_F(GetInfoLiveTest, WorkItem47996CollationSeqMatchesServerCodePage) {
    SQLHSTMT stmt = SQL_NULL_HANDLE;
    ASSERT_EQ(SQL_SUCCESS, SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &stmt));
    const SqlTString query = ODBCTestUtils::ToSqlTStr(
        "SELECT COLLATIONPROPERTY(CAST(DATABASEPROPERTYEX(DB_NAME(),'Collation')"
        " AS nvarchar(128)),'CodePage')");
    ASSERT_EQ(SQL_SUCCESS,
              SQLExecDirect(stmt, const_cast<SQLTCHAR*>(query.c_str()), SQL_NTS));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt));
    SQLINTEGER codePage = 0;
    SQLLEN ind = 0;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLGetData(stmt, 1, SQL_C_SLONG, &codePage,
                                         sizeof(codePage), &ind)));
    SQLFreeHandle(SQL_HANDLE_STMT, stmt);

    const char* expected = "";
    if (codePage == 1252) {
        expected = "ISO 8859-1";
    } else if (codePage == 850) {
        expected = "Code page 850";
    } else if (codePage == 437) {
        expected = "Code page 437";
    }

    SQLRETURN rc = SQL_ERROR;
    SQLSMALLINT len = -1;
    EXPECT_EQ(expected, GetInfoString(dbc_, SQL_COLLATION_SEQ, &rc, &len));
    EXPECT_EQ(SQL_SUCCESS, rc);
}

TEST_F(GetInfoLiveTest, DatabaseNameMatchesCurrentCatalog) {
    SQLRETURN rc = SQL_ERROR;
    std::string database = GetInfoString(dbc_, SQL_DATABASE_NAME, &rc, nullptr);
    ASSERT_EQ(SQL_SUCCESS, rc);
    EXPECT_FALSE(database.empty());

    SQLTCHAR currentCatalog[256] = {};
    SQLINTEGER len = -1;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG, currentCatalog,
                                    sizeof(currentCatalog), &len),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(ODBCTestUtils::ToNarrow(SqlTString(currentCatalog)), database);
}

TEST_F(GetInfoLiveTest, DatabaseNameTracksCurrentCatalogChange) {
    REQUIRE_CAPABILITY("use_database");
    SQLRETURN rc = SQL_ERROR;
    std::string original = GetInfoString(dbc_, SQL_DATABASE_NAME, &rc, nullptr);
    ASSERT_EQ(SQL_SUCCESS, rc);
    const std::string target = original == "master" ? "tempdb" : "master";
    SqlTString catalog = ODBCTestUtils::ToSqlTStr(target);

    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG,
                                    const_cast<SQLTCHAR*>(catalog.c_str()), SQL_NTS),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(target, GetInfoString(dbc_, SQL_DATABASE_NAME, &rc, nullptr));
    EXPECT_EQ(SQL_SUCCESS, rc);
}

// AB#49812: the identifier case follows the login database's collation, so the
// suite may run against a case-sensitive ODBC_TEST_DATABASE.
ODBC_TEST_F(GetInfoLiveTest, IdentifierCaseMatchesTheLoginDatabase) {
    const SQLUSMALLINT expected =
        CurrentDatabaseIgnoresCase(stmt_) ? SQL_IC_MIXED : SQL_IC_SENSITIVE;
    ExpectIdentifierCase(dbc_, expected, "login database");
}

// The identifier-case tests below stay plain TEST_F: they set the connection's
// sticky flag, which nothing short of a new connection clears, so a rerun on
// the same DBC would start case-sensitive. Some also open their own connections
// or reset the pooled session (mssql-odbc.instructions.md, ODBC_TEST_F).

// AB#49812: both drivers answer SQL_IC_SENSITIVE once the connection has used a
// database whose collation compares case-sensitively, and keep answering it
// after moving back: msodbcsql sets the flag from each database collation and
// never clears it (sqlcinfo.cpp:1082-1094, sqlctokn.cpp:2994-2998). The flag
// belongs to the connection, so a fresh one starts case-insensitive again.
TEST_F(GetInfoLiveTest, IdentifierCaseFollowsACaseSensitiveDatabase) {
    if (!CurrentDatabaseIgnoresCase(stmt_)) {
        GTEST_SKIP() << "the login database is case-sensitive, so every connection starts "
                        "at SQL_IC_SENSITIVE; IdentifierCaseMatchesTheLoginDatabase covers it";
    }
    const std::string loginDatabase = QueryScalarString(stmt_, "SELECT DB_NAME()");
    CollatedDatabase cs(stmt_, "Latin1_General_CS_AS");
    if (cs.denied) GTEST_SKIP() << "CREATE DATABASE permission denied: " << cs.error;
    ASSERT_TRUE(cs.created) << "CREATE DATABASE failed: " << cs.error;
    ExpectIdentifierCase(dbc_, SQL_IC_MIXED, "case-insensitive login database");

    ExecDirect("USE [" + cs.name + "]");
    EXPECT_EQ("0", QueryScalarString(stmt_, kIgnoresCaseQuery));
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "after USE of a _CS_ database");

    ExecDirect("USE [" + loginDatabase + "]");
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "after USE back to the login database");

    ProbeConnection other;
    ASSERT_TRUE(other.Open(ODBCTestUtils::BuildConnectionString()))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, other.dbc);
    ExpectIdentifierCase(other.dbc, SQL_IC_MIXED, "a fresh connection");
    SqlTString catalog = ODBCTestUtils::ToSqlTStr(cs.name);
    ASSERT_SQL_OK(SQLSetConnectAttr(other.dbc, SQL_ATTR_CURRENT_CATALOG,
                                    const_cast<SQLTCHAR*>(catalog.c_str()), SQL_NTS),
                  SQL_HANDLE_DBC, other.dbc);
    ExpectIdentifierCase(other.dbc, SQL_IC_SENSITIVE, "after SQL_ATTR_CURRENT_CATALOG");
}

// A connection that logs in to a binary-collation (_BIN2) database reports
// SQL_IC_SENSITIVE before it runs anything. Asked before the first query, so
// the answer comes from the login collation alone.
TEST_F(GetInfoLiveTest, IdentifierCaseIsSensitiveOnLoginToABinaryDatabase) {
    CollatedDatabase bin2(stmt_, "Latin1_General_BIN2");
    if (bin2.denied) GTEST_SKIP() << "CREATE DATABASE permission denied: " << bin2.error;
    ASSERT_TRUE(bin2.created) << "CREATE DATABASE failed: " << bin2.error;

    // The first Database= keyword wins, per SQLDriverConnect.
    ProbeConnection direct;
    ASSERT_TRUE(direct.Open(ODBCTestUtils::ToSqlTStr("Database=" + bin2.name + ";") +
                            ODBCTestUtils::BuildConnectionString()))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, direct.dbc);
    ExpectIdentifierCase(direct.dbc, SQL_IC_SENSITIVE, "login to a _BIN2 database");
    EXPECT_EQ(bin2.name, QueryScalarString(direct.stmt, "SELECT DB_NAME()"));
}

// msodbcsql sets the flag while reading the batch's tokens, so the USE ahead of
// an open result already counts before the cursor is read or closed.
TEST_F(GetInfoLiveTest, IdentifierCaseCountsAUseAheadOfAnOpenResult) {
    if (!CurrentDatabaseIgnoresCase(stmt_)) {
        GTEST_SKIP() << "the login database is case-sensitive";
    }
    CollatedDatabase cs(stmt_, "Latin1_General_CS_AS");
    if (cs.denied) GTEST_SKIP() << "CREATE DATABASE permission denied: " << cs.error;
    ASSERT_TRUE(cs.created) << "CREATE DATABASE failed: " << cs.error;

    ExecDirect("USE [" + cs.name + "]; SELECT 1 UNION ALL SELECT 2");
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "on the USE's result");
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    SQLSMALLINT columns = 0;
    ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(1, columns);
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "with the SELECT's cursor open");
    EXPECT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "on the first row");
    EXPECT_EQ(SQL_SUCCESS, SQLFetch(stmt_)) << "cursor must survive SQLGetInfo";
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "after closing the cursor");
}

// A pool's check-in reset returns the session to its login database, but the
// flag is the connection's: msodbcsql never clears it, so the next borrower
// still sees SQL_IC_SENSITIVE.
TEST_F(GetInfoLiveTest, IdentifierCaseSurvivesAPooledConnectionReset) {
    if (!CurrentDatabaseIgnoresCase(stmt_)) {
        GTEST_SKIP() << "the login database is case-sensitive";
    }
    const std::string loginDatabase = QueryScalarString(stmt_, "SELECT DB_NAME()");
    CollatedDatabase cs(stmt_, "Latin1_General_CS_AS");
    if (cs.denied) GTEST_SKIP() << "CREATE DATABASE permission denied: " << cs.error;
    ASSERT_TRUE(cs.created) << "CREATE DATABASE failed: " << cs.error;

    ExecDirect("USE [" + cs.name + "]");
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, POOL_RESET_CONNECTION_ATTR,
                                    reinterpret_cast<SQLPOINTER>(
                                        static_cast<SQLULEN>(POOL_RESET_CONNECTION_YES)),
                                    SQL_IS_UINTEGER),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(loginDatabase, QueryScalarString(stmt_, "SELECT DB_NAME()"))
        << "the reset must have reached the server";
    ExpectIdentifierCase(dbc_, SQL_IC_SENSITIVE, "after a pooled connection reset");
}

// msodbcsql reports SQL_DESC_CASE_SENSITIVE for a char or varchar column from
// the connection's case-sensitivity flag rather than the column's collation
// (sqlctokn.cpp:1019-1040); nchar and nvarchar keep the column's own bit.
TEST_F(GetInfoLiveTest, VarcharColumnCaseSensitivityFollowsTheConnection) {
    if (!CurrentDatabaseIgnoresCase(stmt_)) {
        GTEST_SKIP() << "the login database is case-sensitive";
    }
    const std::string loginDatabase = QueryScalarString(stmt_, "SELECT DB_NAME()");
    CollatedDatabase cs(stmt_, "Latin1_General_CS_AS");
    if (cs.denied) GTEST_SKIP() << "CREATE DATABASE permission denied: " << cs.error;
    ASSERT_TRUE(cs.created) << "CREATE DATABASE failed: " << cs.error;

    auto columnCaseSensitivity = [&] {
        ExecDirect(
            "SELECT CAST('a' AS varchar(10)) COLLATE Latin1_General_CS_AS, "
            "CAST(N'a' AS nvarchar(10)) COLLATE Latin1_General_CS_AS, "
            "CAST('a' AS varchar(max)) COLLATE Latin1_General_CI_AS, "
            "CAST(N'a' AS nvarchar(10)) COLLATE Latin1_General_CI_AS, "
            "CAST('a' AS char(10)) COLLATE Latin1_General_CS_AS, "
            "CAST('a' AS char(10)) COLLATE Latin1_General_CI_AS");
        std::vector<SQLLEN> reported;
        for (SQLUSMALLINT column = 1; column <= 6; ++column) {
            SQLLEN value = -1;
            EXPECT_SQL_OK(SQLColAttribute(stmt_, column, SQL_DESC_CASE_SENSITIVE, nullptr, 0,
                                          nullptr, &value),
                          SQL_HANDLE_STMT, stmt_);
            reported.push_back(value);
        }
        SQLFreeStmt(stmt_, SQL_CLOSE);
        return reported;
    };

    EXPECT_EQ((std::vector<SQLLEN>{SQL_FALSE, SQL_TRUE, SQL_FALSE, SQL_FALSE, SQL_FALSE,
                                   SQL_FALSE}),
              columnCaseSensitivity())
        << "case-insensitive connection";
    ExecDirect("USE [" + cs.name + "]");
    ExecDirect("USE [" + loginDatabase + "]");
    EXPECT_EQ((std::vector<SQLLEN>{SQL_TRUE, SQL_TRUE, SQL_TRUE, SQL_FALSE, SQL_TRUE, SQL_TRUE}),
              columnCaseSensitivity())
        << "after using a _CS_ database";
}

// ===================================================================
// ODBC buffer contract
// ===================================================================

// A null InfoValuePtr is a size probe: it must succeed and report a length
// without writing anything. The unit tests assert the exact byte count; on the
// narrow build the driver manager reports the driver's UTF-16 length unhalved,
// so only the shape is checked here.
TEST_F(GetInfoLiveTest, NullBufferReportsRequiredLength) {
    SQLSMALLINT probe = -1;
    SQLRETURN rc = SQLGetInfo(dbc_, SQL_KEYWORDS, nullptr, 0, &probe);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_GT(probe, 0);
}

// A short buffer must be reported as a truncation, not a silent short read.
TEST_F(GetInfoLiveTest, ShortBufferTruncatesWith01004) {
    // unixODBC 2.3.11/2.3.12 SQLGetInfoInternal reuses its expanded wide-buffer
    // length for unicode_to_ansi_copy, overrunning a short ANSI output buffer.
    // Use the wide entry point on every platform to test the driver's contract.
    SQLSMALLINT fullLen = -1;
    ASSERT_EQ(SQL_SUCCESS, SQLGetInfoW(dbc_, SQL_KEYWORDS, nullptr, 0, &fullLen));

    // Not named `small`: the Windows SDK's rpcndr.h defines that as a macro for `char`.
    struct {
        SQLWCHAR value[4];
        SQLWCHAR guard;
    } tiny = {{0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF}, 0xFFFF};
    SQLSMALLINT len = -1;
    SQLRETURN rc = SQLGetInfoW(dbc_, SQL_KEYWORDS, tiny.value, sizeof(tiny.value), &len);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_TRUE(ODBCTestUtils::HasDiagState(SQL_HANDLE_DBC, dbc_, "01004"));
    EXPECT_EQ(fullLen, len);
    EXPECT_GT(len, static_cast<SQLSMALLINT>(sizeof(tiny.value)));
    EXPECT_EQ(static_cast<SQLWCHAR>('B'), tiny.value[0]);
    EXPECT_EQ(static_cast<SQLWCHAR>('A'), tiny.value[1]);
    EXPECT_EQ(static_cast<SQLWCHAR>('C'), tiny.value[2]);
    EXPECT_EQ(0, tiny.value[3]);
    EXPECT_EQ(0xFFFF, tiny.guard);
}

// ODBC defines BufferLength only for character information. The classic
// driver's Raidpp TCSQLGetInfo::Variation_3 regressed by applying it to numeric
// results, so exercise each numeric representation used by AB#48149.
TEST_F(GetInfoLiveTest, NumericInfoIgnoresBufferLength) {
    SQLUSMALLINT smallValue = 0xAAAA;
    SQLSMALLINT len = -1;
    SQLRETURN rc = SQLGetInfo(dbc_, SQL_CONCAT_NULL_BEHAVIOR, &smallValue, 0, &len);
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(SQL_CB_NULL, smallValue);
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUSMALLINT)), len);

    struct Case { SQLUSMALLINT infoType; SQLUINTEGER expected; };
    const Case cases[] = {
        {SQL_MAX_ROW_SIZE, 8060},
        {SQL_UNION, SQL_U_UNION | SQL_U_UNION_ALL},
    };

    for (const Case& c : cases) {
        SQLUINTEGER value = 0xAAAAAAAA;
        len = -1;
        rc = SQLGetInfo(dbc_, c.infoType, &value, 0, &len);
        EXPECT_EQ(SQL_SUCCESS, rc) << c.infoType;
        EXPECT_EQ(c.expected, value) << c.infoType;
        EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLUINTEGER)), len) << c.infoType;
    }
}

// Classic Raidpp TCSQLGetInfo::Variation_1: a negative BufferLength for a
// character result is an invalid buffer length, not a size probe.
TEST_F(GetInfoLiveTest, NegativeStringBufferLengthReturnsHy090) {
    SQLWCHAR value[16] = {};
    SQLSMALLINT len = -1;
    SQLRETURN rc = SQLGetInfoW(dbc_, SQL_DRIVER_ODBC_VER, value, -10, &len);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY090");
}

TEST_F(GetInfoLiveTest, SuccessfulCallClearsPreviousDiagnostic) {
    SQLWCHAR value[16] = {};
    SQLSMALLINT len = -1;
    ASSERT_EQ(SQL_ERROR, SQLGetInfoW(dbc_, SQL_DRIVER_ODBC_VER, value, -10, &len));
    ASSERT_TRUE(ODBCTestUtils::HasDiagState(SQL_HANDLE_DBC, dbc_, "HY090"));

    ASSERT_EQ(SQL_SUCCESS,
              SQLGetInfoW(dbc_, SQL_DRIVER_ODBC_VER, value, sizeof(value), &len));

    SQLWCHAR state[6] = {};
    SQLINTEGER native = 0;
    SQLWCHAR message[256] = {};
    SQLSMALLINT messageLen = 0;
    EXPECT_EQ(SQL_NO_DATA, SQLGetDiagRecW(SQL_HANDLE_DBC, dbc_, 1, state, &native,
                                          message, 256, &messageLen));
}

// SQLGetInfo must work while a cursor is open on a non-MARS connection, and
// must leave that cursor usable.
//
// This is the *unprimed* case: nothing has asked for SQL_USER_NAME before the
// cursor is opened, so the driver has no cached principal and the connection is
// busy. mssql-odbc reports the empty string there; msodbcsql spawns a second
// connection to run its lookup rather than disturb the busy one (sqlccmd.cpp
// RefreshShilohUDTCache, bug #656241) and reports the real name. The shared
// contract — and what this test pins — is that neither may fail and neither may
// touch the cursor. The value divergence is recorded in docs/sql-get-info-plan.md.
TEST_F(GetInfoLiveTest, WorksWithAnOpenCursorAndLeavesItUsable) {
    ExecDirect("SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3");
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));

    SQLRETURN rc = SQL_ERROR;
    EXPECT_FALSE(GetInfoString(dbc_, SQL_SERVER_NAME, &rc, nullptr).empty());
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    GetInfoString(dbc_, SQL_USER_NAME, &rc, nullptr);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    EXPECT_EQ(SQL_SUCCESS, SQLFetch(stmt_)) << "cursor must survive SQLGetInfo";
    SQLCloseCursor(stmt_);
}

// The Windows Driver Manager answers a reserved information type itself with
// SQL_SUCCESS for both drivers. Unix forwards it, and both drivers return
// HY096. The Rust unit test bypasses the manager and pins the driver response.
TEST_F(GetInfoLiveTest, ReservedInfoTypeFollowsDriverManagerContract) {
    SQLUINTEGER value = 0;
    SQLSMALLINT len = -1;
    SQLRETURN rc = SQLGetInfo(dbc_, 65000, &value, sizeof(value), &len);
#ifdef _WIN32
    EXPECT_EQ(SQL_SUCCESS, rc);
#else
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY096");
#endif
}
