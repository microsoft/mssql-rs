// Copyright (c) Microsoft Corporation. All rights reserved.
// odbc_test_fixture.h  –  Base fixture for ODBC Google Tests
//
// Provides automatic HENV / HDBC / HSTMT lifetime management,
// connection from environment variables, and assertion helpers.

#pragma once

#include "odbc_diagnostics_mutex.h"

#include <gtest/gtest.h>

#ifdef _WIN32
#include <windows.h>
#endif

#include <sql.h>
#include <sqlext.h>

// SQL_OV_ODBC3_80 was added in ODBC 3.80.  Older unixODBC headers may lack it.
#ifndef SQL_OV_ODBC3_80
#define SQL_OV_ODBC3_80 380UL
#endif

#ifndef SQL_COPT_SS_WARN_ON_CP_ERROR
#define SQL_COPT_SS_WARN_ON_CP_ERROR 1243
#endif

#include <string>
#include <vector>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <shared_mutex>

/// SQLTCHAR-based string type for ODBC API calls.
using SqlTString = std::basic_string<SQLTCHAR>;

// Not an attribute in any scope. Both drivers must answer HY092/HYC00.
// Shared here (rather than duplicated per test file) so every caller stays
// in sync if this value ever has to change; measured against msodbcsql 18,
// see docs/attributes_plan.md §8.
constexpr SQLINTEGER kUnknownAttribute = 99999;

// ---------------------------------------------------------------------------
// Assertion helper macros
// ---------------------------------------------------------------------------

// Succeed on SQL_SUCCESS or SQL_SUCCESS_WITH_INFO
#define ASSERT_SQL_OK(rc, handle_type, handle)                                 \
    do {                                                                       \
        SQLRETURN _rc = (rc);                                                  \
        ASSERT_TRUE(SQL_SUCCEEDED(_rc))        \
            << "ODBC call failed with rc=" << _rc                              \
            << "  error=" << ODBCTestUtils::GetDiagMessage(                    \
                   handle_type, handle);                                       \
    } while (0)

#define EXPECT_SQL_OK(rc, handle_type, handle)                                 \
    do {                                                                       \
        SQLRETURN _rc = (rc);                                                  \
        EXPECT_TRUE(SQL_SUCCEEDED(_rc))        \
            << "ODBC call failed with rc=" << _rc                              \
            << "  error=" << ODBCTestUtils::GetDiagMessage(                    \
                   handle_type, handle);                                       \
    } while (0)

#define ASSERT_SQL_ERROR(expr)                                                 \
    do {                                                                       \
        SQLRETURN _rc = (expr);                                                \
        ASSERT_EQ(SQL_ERROR, _rc) << #expr " expected SQL_ERROR, got " << _rc; \
    } while (0)

#define EXPECT_SQL_ERROR(expr)                                                 \
    do {                                                                       \
        SQLRETURN _rc = (expr);                                                \
        EXPECT_EQ(SQL_ERROR, _rc) << #expr " expected SQL_ERROR, got " << _rc; \
    } while (0)

// Verify the 5-char SQLSTATE on the most recent diagnostic record.
// |handle_type| is SQL_HANDLE_ENV / SQL_HANDLE_DBC / SQL_HANDLE_STMT.
#define EXPECT_SQLSTATE(handle_type, handle, expected_state)                    \
    EXPECT_EQ(std::string(expected_state),                                     \
              ODBCTestUtils::GetDiagState(handle_type, handle))

// Skip the current test on the msodbcsql leg of a --compare-with-msodbcsql run.
// The same test binary runs against both drivers; use this at the top of a test
// that asserts mssql-odbc-specific behavior the full msodbcsql driver does not
// share (e.g. a Phase-1 "HYC00 not implemented" response). The runner
// (run_e2e.sh) exports ODBC_TEST_TARGET with the driver under test; a skipped
// gtest case does not fail the binary, so the parity run stays green.
#define SKIP_IF_COMPARING_MSODBCSQL()                                          \
    do {                                                                       \
        const char* _target = std::getenv("ODBC_TEST_TARGET");                 \
        if (_target && std::string(_target) == "msodbcsql") {                  \
            GTEST_SKIP() << "mssql-odbc-specific test; skipped on msodbcsql "   \
                            "comparison leg";                                  \
        }                                                                      \
    } while (0)

// Capabilities a reduced SQL engine (the azure-sql-db-server container used for
// Linux ARM) can lack. DB_CAPABILITIES lists the missing ones and is set only by
// the pipeline's capability probe, so tests on a full SQL Server never skip.
// Keep in sync with .pipeline/scripts/probe-sql-capabilities.sh.
namespace odbc_capability {

inline bool IsKnown(const std::string& name) {
    static const char* const kKnown[] = {
        "use_database",      "cross_database_reference", "alter_database",
        "create_schema",     "login_system_db",          "system_dbs_listed",
        "alias_type_names",  "utf8_binary_fetch",
    };
    for (const char* known : kKnown) {
        if (name == known) {
            return true;
        }
    }
    return false;
}

// Names in DB_CAPABILITIES; an unknown name is a configuration error.
inline std::vector<std::string> Declared() {
    std::vector<std::string> names;
    const char* env = std::getenv("DB_CAPABILITIES");
    std::string word;
    for (const char* c = env ? env : ""; ; ++c) {
        if (*c == ',' || *c == ' ' || *c == '\0') {
            if (!word.empty()) {
                names.push_back(word);
                word.clear();
            }
            if (*c == '\0') {
                break;
            }
        } else {
            word += *c;
        }
    }
    return names;
}

// Records the skip in DB_CAPABILITY_SKIP_LOG for the pipeline's allow-list check.
inline void LogSkip(const std::string& capability) {
    const ::testing::TestInfo* info = ::testing::UnitTest::GetInstance()->current_test_info();
    const char* log = std::getenv("DB_CAPABILITY_SKIP_LOG");
    if (!log || !info) {
        return;
    }
    std::string test = std::string(info->test_suite_name()) + "." + info->name();
    // Concurrency modes add a "/Mode" suffix; the allow-list names the base test.
    test = test.substr(0, test.find('/'));
    FILE* f = std::fopen(log, "a");
    if (f) {
        std::fprintf(f, "%s mssql-odbc::%s\n", capability.c_str(), test.c_str());
        std::fclose(f);
    }
}

}  // namespace odbc_capability

// Skips the current test when the server declared `capability` missing through
// DB_CAPABILITIES. Skips only on a declared capability, never on an error code;
// an unknown name fails the test.
#define REQUIRE_CAPABILITY(capability)                                     \
    do {                                                                   \
        const std::string _cap = (capability);                             \
        if (!odbc_capability::IsKnown(_cap)) {                             \
            GTEST_FAIL() << "unknown capability " << _cap;                 \
        }                                                                  \
        for (const std::string& _missing : odbc_capability::Declared()) {  \
            if (!odbc_capability::IsKnown(_missing)) {                     \
                GTEST_FAIL() << "DB_CAPABILITIES names unknown capability "\
                       << _missing;                                        \
            }                                                              \
            if (_missing == _cap) {                                        \
                odbc_capability::LogSkip(_cap);                            \
                GTEST_SKIP() << "server lacks capability " << _cap;        \
            }                                                              \
        }                                                                  \
    } while (0)

// ---------------------------------------------------------------------------
// Forward declarations
// ---------------------------------------------------------------------------
class ODBCTestConfig;

// ---------------------------------------------------------------------------
// ODBCTestUtils  –  free helper functions
// ---------------------------------------------------------------------------
class ODBCTestUtils {
public:
    /// Retrieve the SQLSTATE string from the most recent diagnostic record.
    static std::string GetDiagState(SQLSMALLINT handleType, SQLHANDLE handle);

    /// Return true if |state| appears on ANY diagnostic record for the handle.
    ///
    /// Prefer this over GetDiagState when checking for a connection-string
    /// parse warning (01S00): on a successful connect the server posts its own
    /// 01000 "changed database context/language" info messages, and driver
    /// implementations differ on ordering. msodbcsql 18 appends the 01S00 parse
    /// warning AFTER the server messages (record #3), while mssql-odbc posts it
    /// first (record #1). GetDiagState only reads record #1, so it cannot see a
    /// warning that the server messages push further down the list.
    static bool HasDiagState(SQLSMALLINT handleType, SQLHANDLE handle,
                             const std::string& state);

    /// Retrieve the full diagnostic message text.
    static std::string GetDiagMessage(SQLSMALLINT handleType, SQLHANDLE handle);

    /// Build a connection string from ODBCTestConfig.
    static SqlTString BuildConnectionString(bool include_database = true);

    /// Convert narrow string to SQLTCHAR string (for ODBC API calls).
    static SqlTString ToSqlTStr(const std::string& s);

    /// Decode SQLTCHAR client bytes and preserve wide code units as UTF-16.
    static std::u16string ToSqlWStr(const SqlTString& s);

    /// Convert SQLTCHAR string to narrow string (for logging).
    static std::string ToNarrow(const SqlTString& s);

    /// Expected SQL_C_CHAR output, not parameter input: Windows ACP or the
    /// supported Unix LC_CTYPE encoding (UTF-8 fallback for C/unknown locales).
    /// Throws on invalid UTF-8 or a failed platform conversion.
    static std::string Utf8ToNativeClient(const std::string& utf8,
                                          bool* usedDefault = nullptr);

    /// Convert UTF-8 test text to an explicit Windows code page or supported iconv code page.
    static std::string Utf8ToCodePage(const std::string& utf8, unsigned codePage,
                                      bool* usedDefault = nullptr);

    /// Decode complete client bytes independently of the driver. Zero uses the
    /// native client code page; explicit code pages support isolated test overrides.
    static std::string ClientBytesToUtf8(const std::string& bytes, unsigned codePage = 0);

    /// True when the host can produce |codePage| bytes for Utf8ToCodePage. Unix
    /// iconv converters vary by libc and package: musl before 1.2.5 has no
    /// cp932, and RHEL needs glibc-gconv-extra for CP932 and CP1251.
    static bool HasCodePageConverter(unsigned codePage);
};

// ---------------------------------------------------------------------------
// ODBCTestConfig  –  connection info from environment variables
// ---------------------------------------------------------------------------
//   ODBC_TEST_DSN          – DSN name           (if set, connects via SQLConnect/DSN=)
//   ODBC_TEST_SERVER       – server hostname     (required when no DSN/CONNSTR)
//   ODBC_TEST_DATABASE     – database name       (default: tempdb)
//   ODBC_TEST_UID          – login               (optional – omit for integrated auth)
//   ODBC_TEST_PWD          – password            (optional)
//   ODBC_TEST_DRIVER       – driver name         (default: ODBC Driver 18 for SQL Server)
//   ODBC_TEST_CONNSTR      – full override conn string (if set, other vars ignored)
//   ODBC_TEST_TRUST_CERT   – TrustServerCertificate (default: Yes)
//   ODBC_TEST_ENCRYPT      – Encrypt value (e.g. Optional, Mandatory, Strict; default: empty = driver default)
// ---------------------------------------------------------------------------
class ODBCTestConfig {
public:
    static ODBCTestConfig& Instance();

    const std::string& DSN()         const { return dsn_; }
    const std::string& Server()      const { return server_; }
    const std::string& Database()    const { return database_; }
    const std::string& Uid()         const { return uid_; }
    const std::string& Pwd()         const { return pwd_; }
    const std::string& Driver()      const { return driver_; }
    const std::string& ConnStr()     const { return connstr_; }
    const std::string& TrustCert()   const { return trust_cert_; }
    const std::string& Encrypt()     const { return encrypt_; }

    bool HasDSN()         const { return !dsn_.empty(); }
    bool HasCredentials() const { return !uid_.empty(); }
    bool HasConnStr()     const { return !connstr_.empty(); }

    /// True only when every field needed to build a SQL-auth login string from
    /// scratch is present. The connection-string parser-parity tests assemble
    /// their own strings from Server()/Uid()/Pwd() and corrupt individual auth
    /// tokens, so they require all three. A suite configured via ODBC_TEST_CONNSTR,
    /// a DSN, or integrated auth legitimately leaves Uid/Pwd empty, so those tests
    /// must skip rather than build a broken empty-credential string and fail.
    /// NOTE: tactical guard – a capability-based test framework is tracked separately.
    bool HasSqlAuth() const {
        return !server_.empty() && !uid_.empty() && !pwd_.empty();
    }

    /// Returns true if ANY connection method is configured.
    bool HasConnection()  const { return HasConnStr() || HasDSN() || !server_.empty(); }

private:
    ODBCTestConfig();
    static std::string GetEnv(const char* name, const char* fallback = "");

    std::string dsn_;
    std::string server_;
    std::string database_;
    std::string uid_;
    std::string pwd_;
    std::string driver_;
    std::string connstr_;
    std::string trust_cert_;
    std::string encrypt_;
};

// ---------------------------------------------------------------------------
// ODBCTest  –  base test fixture
// ---------------------------------------------------------------------------
// Allocates HENV in SetUp().  Call Connect() to get HDBC + HSTMT.
// TearDown() cleans up everything.
// ---------------------------------------------------------------------------
class ODBCTest : public ::testing::Test {
protected:
    // --- Handles (available after the corresponding Alloc/Connect call) ---
    SQLHENV  env_  = SQL_NULL_HENV;
    SQLHDBC  dbc_  = SQL_NULL_HDBC;
    SQLHSTMT stmt_ = SQL_NULL_HSTMT;

    // --- Lifecycle ----------------------------------------------------------
    void SetUp() override;
    void TearDown() override;

    /// Allocate HDBC + connect using env-var config.  Also allocates one HSTMT.
    void Connect();

    /// Allocate an additional HSTMT on the current connection.
    SQLHSTMT AllocStmt();

    /// Free a specific HSTMT (stmt_ is freed automatically in TearDown).
    void FreeStmt(SQLHSTMT& hstmt);

    /// Execute a SQL statement on stmt_ and assert success.
    void ExecDirect(const std::string& sql);

    /// Execute a SQL statement, ignoring errors (useful for DROP IF EXISTS).
    void ExecDirectIgnoreError(const std::string& sql);

    /// Whether the server has the native `json` type, probed on stmt_. Only
    /// error 243 ("Type json is not a defined system type") means no; any
    /// other failure, such as a busy shared connection, is reported with its
    /// diagnostic, so a /SharedDbc attempt retries rather than skipping.
    bool ServerSupportsNativeJson();

    // --- Logging ------------------------------------------------------------
    /// Print a timestamped, indented log message to stdout.
    void Log(const std::string& msg);

    // --- Helpers available to derived fixtures --------------------------------
    /// Shorthand to get diag state for stmt_.
    std::string StmtDiagState() {
        return ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
    }
    std::string DbcDiagState() {
        return ODBCTestUtils::GetDiagState(SQL_HANDLE_DBC, dbc_);
    }

    /// Lends handles owned by another fixture, before SetUp(). SetUp() then
    /// adopts |env| instead of allocating one, and Connect() adopts |dbc|
    /// (when non-null) instead of connecting; only the statement is new.
    /// TearDown() never frees lent handles. Used by odbc_concurrent_test.h.
    void LendHandles(SQLHENV env, SQLHDBC dbc) {
        lent_env_ = env;
        lent_dbc_ = dbc;
    }

    // Only idle cancellation uses this gate; running-command cancellation must
    // remain concurrent with the executing call. The Driver Manager lets
    // SQLCancel through its per-handle lock, so without the gate it can overlap
    // an observer's STMT diagnostic read inside the driver. msodbcsql holds
    // csStmt for that read, and SQLCancel decides idle vs cross-thread with
    // TryEnter on csStmt (sqlcmisc.cpp:754), so the idle cancel leaves the
    // cursor open and the next command finds the connection busy. Both drivers
    // take the gate so the legs run the same interleavings.
    SQLRETURN CancelIdleStatement() {
        const auto requested = std::chrono::steady_clock::now();
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        const auto locked = std::chrono::steady_clock::now();
        const SQLRETURN rc = SQLCancel(stmt_);
        idle_cancel_lock_wait_ = locked - requested;
        idle_cancel_call_ = std::chrono::steady_clock::now() - locked;
        return rc;
    }
    // A slow idle cancel under SharedStmt can be time spent waiting for the
    // observers' shared locks rather than in SQLCancel; add this to timing
    // assertions so a failure says which.
    std::string IdleCancelTiming() const {
        using std::chrono::duration_cast;
        using std::chrono::milliseconds;
        return "idle cancel: lock_wait_ms=" +
               std::to_string(duration_cast<milliseconds>(idle_cancel_lock_wait_).count()) +
               " sqlcancel_ms=" +
               std::to_string(duration_cast<milliseconds>(idle_cancel_call_).count());
    }
    OdbcDiagnosticsMutex diagnostics_mutex_;

private:
    SQLHENV lent_env_ = SQL_NULL_HENV;
    SQLHDBC lent_dbc_ = SQL_NULL_HDBC;
    std::vector<SQLHSTMT> extra_stmts_;
    std::chrono::steady_clock::time_point test_start_;
    std::chrono::steady_clock::duration idle_cancel_lock_wait_{};
    std::chrono::steady_clock::duration idle_cancel_call_{};
};
