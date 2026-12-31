// Copyright (c) Microsoft Corporation. All rights reserved.
// attributes_test.cpp  -  Tests for the ODBC connection and statement
//                         attributes mssql-python depends on.
//
// SQL_ATTR_QUERY_TIMEOUT and SQL_ATTR_CURRENT_CATALOG are cutover blockers:
// cursor.timeout maps to the first, and the connection-pool check-in path plus
// `Connection.setcatalog` map to the second. The rest of the statement
// attributes reach the driver through the SQLSetStmtAttr pass-through surface
// (plan §4.10). Every assertion here was measured against msodbcsql 18 first,
// so the suite doubles as the parity contract for
// `run_e2e.ps1 -CompareWithMsodbcsql`.
//
// Query timeout:
//   1.  QueryTimeoutDefaultsToNoLimit      - statement default is 0
//   2.  QueryTimeoutRoundTrips             - set 30, read back 30
//   3.  QueryTimeoutAtCapIsSilent          - 0xFFFE accepted without a warning
//   4.  QueryTimeoutPastCapIsClamped       - 0x10000 -> 0xFFFE + 01S02
//   5.  ConnectionQueryTimeoutFansOut      - existing statements see the change
//   6.  ConnectionQueryTimeoutIsInherited  - statements allocated later see it
//   7.  ConnectionQueryTimeoutIsWriteOnly  - SQLGetConnectAttr -> HY092
//   8.  ConnectionQueryTimeoutClamps       - 0x10000 -> 01S02
//
// Current catalog:
//   9.  CurrentCatalogReportsConnectedDb   - get matches DB_NAME()
//   10. SetCurrentCatalogSwitchesDatabase  - USE round trip + 5701 info message
//   11. SetCurrentCatalogIsCaseInsensitive - same db, different case -> no-op
//   12. SetCurrentCatalogDefaultIsNoOp     - "(Default)" leaves the db alone
//   13. SetCurrentCatalogUnknownDbFails    - HY024, database unchanged
//   14. SetCurrentCatalogEmptyFails        - HY024
//   15. SetCurrentCatalogTooLongFails      - > 128 chars -> HY024
//   16. SetCurrentCatalogNegativeLenFails  - cbValue = -7 -> HY090
//   17. CurrentCatalogTracksRawUseStatement- ENVCHANGE is observed
//   18. CurrentCatalogTruncatesWithInfo    - short buffer -> 01004 + full length
//   19. CurrentCatalogLengthQuery          - null buffer returns the length
//   20. SetCurrentCatalogRejectsOpenCursor - 24000
//   21. SetCurrentCatalogKeepsTransaction  - @@TRANCOUNT survives the switch
//   22. SetCurrentCatalogQuotesIdentifier  - injection attempt stays one name
//   23. PreConnectDefaultCatalogIsNotASentinel - "(Default)" only means
//                                            "no change" once connected
//   23b.PreConnectEmptyCatalogUsesLoginDefault - empty means server default
//
// Attribute rejection policy:
//   24. UnknownStatementAttributeIsInvalidIdentifier   - HY092
//   25. UnknownConnectionAttributeIsInvalidIdentifier  - HY092
//   26. StatementOnlyAttributeIsRejectedOnAConnection  - scope-keyed HY092
//   27. ConnectionOnlyAttributeIsRejectedOnAStatement  - the mirror image
//   28. RowNumberIsNotSettable                         - operation-keyed HY092
//   29. EveryImplementedStatementAttributeIsAnswered   - no unexpected HY092/HYC00
//   30. UnimplementedConnectionAttributeIsNotImplemented - HYC00 on the get path
//   31. HostileAttributePayloadDoesNotFault            - HYC00, session survives
//   32. KeystoreDataGetIsRecognizedNotUnknown          - recognized on both, never HY092
//
// Remaining statement attributes:
//   33. StatementAttributeDefaultsMatchMsodbcsql       - four defaults are not 0
//   34. StatementAttributesRoundTrip                   - written values survive
//   34b.MetadataIdTrueIsNotImplemented                 - HYC00, state stays false
//   35. RowsetSizeIsIndependentOfRowArraySize          - 9 and 27 are not aliases
//   36. MaxLengthIsSubstitutedWithAWarning             - below minimum -> 8000 + 01S02
//   37. KeysetSizeIsRefusedWithAWarning                - non-zero -> 01S02, stays 0
//   38. SimulateCursorOnlyAcceptsUnique                - anything else -> 01S02
//   39. CursorSensitivityUnspecifiedNormalisesToInsensitive - silent normalisation
//   40. CursorScrollableAgreesWithCursorType           - one setting, two names
//   41. RowNumberRequiresAnOpenCursor                  - 24000 off a row
//   42. MaxRowsBoundsTheResultSet                      - the cap is enforced
//   43. MaxRowsAppliesToEachResultSet                  - per result set, not per stmt
//   44. MaxRowsCutoffLeavesTheCursorOffTheRow          - cap end == natural end
//   45. MaxRowsBoundsCatalogResultSets                 - the cap reaches SQLTables too
//   46. ParamBindOffsetShiftsTheBoundBuffers           - the offset is honored
//
// SQL Server vendor statement attributes (SQL_SOPT_SS_*):
//   47. VendorStatementAttributeDefaultsMatchMsodbcsql - four defaults are not 0
//   48. VendorBooleanAttributesRejectOutOfRangeValues  - driver-sourced HY024
//   49. VendorRangeAttributesAcceptTheirWholeRange     - masks, not enumerations
//   50. QueryNotificationTimeoutRejectsZeroAndKeepsItsValue - 0 is not "no limit"
//   51. ColumnEncryptionRefusesEveryValue              - HY024, not HY092
//   52. VendorGetOnlyAttributesAreNotSettable          - HY092, not HY024
//   53. CurrentCommandTracksTheResultSetOrdinal        - per execute, not a flag
//   54. QueryNotificationStringsFollowTheByteLengthContract - bytes, not chars
//   54b.QueryNotificationNullNtsSetClearsWithoutFault   - safe divergence
//   55. IntegerGetsReportTheValueWidth                 - StringLength on success
//   56. CurrentCommandAdvancesThroughNonRowResults     - DML counts too
//   57. QueryNotificationStringsRejectBadNegativeLengths - only SQL_NTS
//   58. QueryNotificationTimeoutCeilingIsIntMax        - INT_MAX, not SQLULEN
//
// SQL Server vendor connection attributes (`SQL_COPT_SS_*`):
//   59. EncryptAttributeOutranksTheKeyword              - attribute wins both ways
//   60. OutOfRangeEncryptValueNormalizesToOn             - 7 becomes effective 1
//   61. VendorConnectionAttributesAreRejectedAfterConnect - HY011 after connect
//   62. VendorAttributeGetReportsTheEffectiveSetting     - negotiated values
//   63. MultiSubnetFailoverReportsTheEffectiveSetting    - keyword and attr precedence
//   64. TnirOffIsAcceptedAndOnIsUnsupported              - off accepted; on HYC00
//   65. ConnectionIntegerGetsReportTheValueWidth         - StringLength is four
//   66. UserDataReadsBackItsLow32Bits      - low 32 bits, StringLength 4
//   67. UserDataSurvivesDisconnect         - pre-connect set; reconnect where
//                                            the Driver Manager retains the DBC
//   68. ConnectRetryGettersReportTheKeywordValues        - 16-bit values, length 2
//   69. ConnectRetryGettersRequireAConnection            - 08003 while disconnected
//   70. ConnectRetryAttributesAreNotSettable             - HY092 after connect
//   71. ServerSpnAttributeOutranksTheKeyword             - connected default, precedence,
//                                                          and HY011 on a connected set
//   72. ApplicationIntentAttributeOutranksTheKeyword     - connected default, precedence and
//                                                          spelling; connected set is HY011
//   73. AuthenticationAttributeOutranksTheKeyword        - mode code wins; HY011
//                                                          after connect
//   74. SpidGetterMatchesServerSession                   - @@SPID, 4-byte value and length-only
//                                                          read, HY092 on set, preserves active fetch
//   75. AttachDbFileNameReachesTheServer                 - missing file fails login by
//                                                          keyword or attribute; empty
//                                                          attribute suppresses the keyword
//   76. AttachDbFileNameAttributeOutranksTheKeyword      - named attach, data, readback and HY011;
//                                                          needs database creation rights

#include "odbc_test_fixture.h"
#include "odbc_concurrent_test.h"
#include "odbc_sql_server_types.h"

#include <algorithm>
#include <cctype>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <functional>
#include <random>
#include <utility>
#include <vector>
#include <string>
#include <string_view>

#ifndef SQL_ATTR_CURRENT_CATALOG
#define SQL_ATTR_CURRENT_CATALOG 109
#endif

namespace {

// msodbcsql caps the timeout at 0xFFFE and reports 01S02 above it
// (sqlcmisc.cpp:3988). Larger requests are clamped, never rejected.
constexpr SQLULEN kMaxQueryTimeout = 0xfffe;

// SQL Server's sysname limit; longer catalog names are rejected outright.
constexpr size_t kSysnameLen = 128;

// -- attribute identifiers used only to exercise the rejection policy --------
//
// Values measured against msodbcsql 18 rather than assumed; see
// `docs/attributes_plan.md` §8 for the sweep that produced them.

// Statement-only. msodbcsql's connection switch has no arm for it, because it
// falls outside the ODBC 2.x statement-option fan-out band (0-12, 29).
constexpr SQLINTEGER kRowArraySizeAttr = 27;

// Connection-only (SQL_ATTR_ENLIST_IN_DTC). Rejected on a statement handle.
constexpr SQLINTEGER kEnlistInDtcAttr = 1207;

// SQL_ROWSET_SIZE - the ODBC 2.x rowset size. It has no SQL_ATTR_ alias in
// sqlext.h, and msodbcsql keeps it in a slot of its own rather than aliasing
// SQL_ATTR_ROW_ARRAY_SIZE (Variation 35).
constexpr SQLINTEGER kRowsetSizeAttr = 9;

// SQL_SOPT_SS_* - the SQL Server vendor statement attributes (slice S6).
// They share the 1225-1238 band with the SQL_COPT_SS_* connection attributes,
// so recognition is keyed by scope as well as identifier: 1232 is
// DEFER_PREPARE on a statement and PRESERVE_CURSORS on a connection.
constexpr SQLINTEGER kSsTextptrLogging = 1225;
constexpr SQLINTEGER kSsCurrentCommand = 1226;
constexpr SQLINTEGER kSsHiddenColumns = 1227;
constexpr SQLINTEGER kSsNobrowsetable = 1228;
constexpr SQLINTEGER kSsRegionalize = 1229;
constexpr SQLINTEGER kSsCursorOptions = 1230;
constexpr SQLINTEGER kSsNocountStatus = 1231;
constexpr SQLINTEGER kSsDeferPrepare = 1232;
constexpr SQLINTEGER kSsQnTimeout = 1233;
constexpr SQLINTEGER kSsQnMsgtext = 1234;
constexpr SQLINTEGER kSsQnOptions = 1235;
constexpr SQLINTEGER kSsParamFocus = 1236;
constexpr SQLINTEGER kSsNameScope = 1237;
constexpr SQLINTEGER kSsColumnEncryption = 1238;

// SQL_ATTR_ROW_NUMBER - readable but not settable on msodbcsql, which makes it
// the statement-side mirror of the connection-side SQL_ATTR_QUERY_TIMEOUT
// asymmetry that Variation 13 pins down.
constexpr SQLINTEGER kRowNumberAttr = 14;

// SQL_COPT_SS_MARS_ENABLED - readable on msodbcsql. MARS is a deferred feature
// here (plan §4.12), and "is MARS available?" is exactly the question a caller
// needs a distinguishable answer to.
constexpr SQLINTEGER kMarsEnabledAttr = 1224;

// SQL_COPT_SS_CEKEYSTOREDATA - on the set path msodbcsql dereferences the
// pointer as a struct without validating it, so a caller passing a plain buffer
// faults the process. This driver must refuse it cleanly instead. The get path
// is safe on both and answers HY010 there, so it is asserted on both drivers.
constexpr SQLINTEGER kCekeystoreDataAttr = 1252;

SQLRETURN SetAccessMode(SQLHDBC dbc, SQLUINTEGER mode) {
    return SQLSetConnectAttr(dbc, SQL_ATTR_ACCESS_MODE,
                             reinterpret_cast<SQLPOINTER>(
                                 static_cast<uintptr_t>(mode)), 0);
}

// Reads into an SQLULEN: before connect the Windows Driver Manager answers
// itself and writes 8 bytes once the application has set the attribute.
SQLUINTEGER GetAccessMode(SQLHDBC dbc) {
    SQLULEN mode = 0xdeadbeef;
    EXPECT_SQL_OK(SQLGetConnectAttr(dbc, SQL_ATTR_ACCESS_MODE, &mode,
                                    sizeof(mode), nullptr),
                  SQL_HANDLE_DBC, dbc);
    return static_cast<SQLUINTEGER>(mode);
}

std::string GetDataSourceReadOnly(SQLHDBC dbc) {
    SQLTCHAR value[2] = {};
    SQLSMALLINT length = -1;
    EXPECT_SQL_OK(SQLGetInfo(dbc, SQL_DATA_SOURCE_READ_ONLY, value,
                             sizeof(value), &length),
                  SQL_HANDLE_DBC, dbc);
    EXPECT_EQ(static_cast<SQLSMALLINT>(sizeof(SQLTCHAR)), length);
    return ODBCTestUtils::ToNarrow(SqlTString(value));
}

SQLRETURN ExecAccessModeSql(SQLHSTMT stmt, const std::string& sql) {
    SqlTString text = ODBCTestUtils::ToSqlTStr(sql);
    return SQLExecDirect(stmt, text.data(), SQL_NTS);
}

TEST(AttachDbFileConnectionStringTest, ConvertsNonAsciiCredentialsToUtf16) {
    EXPECT_TRUE(ODBCTestUtils::ToSqlWStr({}).empty());
    SqlTString client_text;
#if defined(UNICODE) || defined(_UNICODE)
    for (const auto unit : std::u16string(u"Uid=caf\u00e9;Pwd=pa\u00f1o;")) {
        client_text.push_back(static_cast<SQLTCHAR>(unit));
    }
#else
    const std::string utf8 = "Uid=caf\xC3\xA9;Pwd=pa\xC3\xB1o;";
    bool used_default = false;
    const auto client_bytes = ODBCTestUtils::Utf8ToNativeClient(utf8, &used_default);
    if (used_default) {
        GTEST_SKIP() << "The native client encoding cannot represent the test credentials";
    }
    client_text.assign(client_bytes.begin(), client_bytes.end());
#endif
    EXPECT_EQ(std::u16string(u"Uid=caf\u00e9;Pwd=pa\u00f1o;"),
              ODBCTestUtils::ToSqlWStr(client_text));
}

struct AccessModeConnection {
    SQLHDBC dbc = SQL_NULL_HDBC;
    SQLHSTMT stmt = SQL_NULL_HSTMT;

    ~AccessModeConnection() {
        if (stmt != SQL_NULL_HSTMT) SQLFreeHandle(SQL_HANDLE_STMT, stmt);
        if (dbc != SQL_NULL_HDBC) {
            SQLDisconnect(dbc);
            SQLFreeHandle(SQL_HANDLE_DBC, dbc);
        }
    }
};

// Only a successfully created, randomly named database is ever dropped.
struct AccessModeDatabase {
    SQLHSTMT admin;
    std::string name;
    bool created = false;

    explicit AccessModeDatabase(SQLHSTMT stmt, const char* prefix = "odbc_access_mode_")
        : admin(stmt) {
        std::random_device rd;
        std::mt19937_64 generator(rd());
        char suffix[17] = {};
        std::snprintf(suffix, sizeof(suffix), "%016llx",
                      static_cast<unsigned long long>(generator()));
        name = prefix + std::string(suffix);
    }

    ~AccessModeDatabase() {
        if (!created) return;
        SQLFreeStmt(admin, SQL_CLOSE);
        EXPECT_SQL_OK(ExecAccessModeSql(admin, "USE [master]"),
                      SQL_HANDLE_STMT, admin);
        SQLFreeStmt(admin, SQL_CLOSE);
        EXPECT_SQL_OK(ExecAccessModeSql(admin, "DROP DATABASE [" + name + "]"),
                      SQL_HANDLE_STMT, admin);
        SQLFreeStmt(admin, SQL_CLOSE);
    }
};

} // namespace

class AttributesTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "No connection configured";
        }
        Connect();
    }

    // --- query timeout ------------------------------------------------------

    SQLRETURN SetStmtTimeout(SQLHSTMT hstmt, SQLULEN seconds) {
        return SQLSetStmtAttr(hstmt, SQL_ATTR_QUERY_TIMEOUT,
                              reinterpret_cast<SQLPOINTER>(seconds), 0);
    }

    SQLULEN GetStmtTimeout(SQLHSTMT hstmt) {
        SQLULEN out = 0xdeadbeef;
        SQLRETURN rc = SQLGetStmtAttr(hstmt, SQL_ATTR_QUERY_TIMEOUT, &out,
                                      sizeof(out), nullptr);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, hstmt);
        return out;
    }

    SQLRETURN SetConnTimeout(SQLULEN seconds) {
        return SQLSetConnectAttr(dbc_, SQL_ATTR_QUERY_TIMEOUT,
                                 reinterpret_cast<SQLPOINTER>(seconds), 0);
    }

    // --- current catalog ----------------------------------------------------

    SQLRETURN SetCatalog(const std::string& name) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(name);
        return SQLSetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG,
                                 const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS);
    }

    /// Read SQL_ATTR_CURRENT_CATALOG into a generously sized buffer.
    std::string GetCatalog() {
        SQLTCHAR buf[256] = {};
        SQLINTEGER len = -1;
        SQLRETURN rc = SQLGetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG, buf,
                                         sizeof(buf), &len);
        EXPECT_SQL_OK(rc, SQL_HANDLE_DBC, dbc_);
        return ODBCTestUtils::ToNarrow(SqlTString(buf));
    }

    /// The database the server actually thinks the session is using. The
    /// attribute is driver-side state; this is ground truth.
    std::string DbName() { return ScalarString("SELECT DB_NAME()"); }

    std::string ScalarString(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(wide.c_str()),
                                     SQL_NTS);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLTCHAR buf[256] = {};
        SQLLEN ind = 0;
        rc = SQLGetData(stmt_, 1, SQL_C_TCHAR, buf, sizeof(buf), &ind);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        SQLCloseCursor(stmt_);
        return ODBCTestUtils::ToNarrow(SqlTString(buf));
    }

    SQLINTEGER ScalarInt(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(wide.c_str()),
                                     SQL_NTS);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLINTEGER value = -1;
        SQLLEN ind = 0;
        rc = SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), &ind);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        SQLCloseCursor(stmt_);
        return value;
    }

    /// A database guaranteed to exist and to differ from the current one, so a
    /// switch is a real round trip rather than the case-insensitive short
    /// circuit.
    std::string OtherDatabase() {
        std::string current = DbName();
        for (char& c : current) {
            c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
        }
        return current == "master" ? "tempdb" : "master";
    }

    static bool EqualsIgnoreCase(const std::string& a, const std::string& b) {
        if (a.size() != b.size()) {
            return false;
        }
        for (size_t i = 0; i < a.size(); ++i) {
            if (std::tolower(static_cast<unsigned char>(a[i])) !=
                std::tolower(static_cast<unsigned char>(b[i]))) {
                return false;
            }
        }
        return true;
    }

    // --- remaining statement attributes -------------------------------------

    SQLRETURN SetStmtULen(SQLINTEGER attribute, SQLULEN value) {
        return SQLSetStmtAttr(stmt_, attribute,
                              reinterpret_cast<SQLPOINTER>(value), 0);
    }

    SQLULEN GetStmtULen(SQLINTEGER attribute) {
        SQLULEN out = 0xdeadbeef;
        SQLRETURN rc =
            SQLGetStmtAttr(stmt_, attribute, &out, sizeof(out), nullptr);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        return out;
    }

    /// Rows a `SELECT` actually hands back, which is what SQL_ATTR_MAX_ROWS has
    /// to bound. Counted through SQLFetch rather than a server-side aggregate,
    /// because the cap is a driver-side promise.
    int FetchedRowCount(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        EXPECT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(wide.c_str()),
                                    SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        int rows = 0;
        while (SQL_SUCCEEDED(SQLFetch(stmt_))) {
            ++rows;
        }
        SQLCloseCursor(stmt_);
        return rows;
    }

    void CheckReadOnlyDatabaseAndRawUse(bool streaming);

    void CheckAccessModeDuringStream(bool infoFirst, const std::string& token) {
        ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "USE [tempdb]"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SetAccessMode(dbc_, SQL_MODE_READ_ONLY),
                      SQL_HANDLE_DBC, dbc_);
        ASSERT_SQL_OK(ExecAccessModeSql(
                          stmt_, "WITH access_rows(n) AS (SELECT 1 UNION ALL "
                                 "SELECT n + 1 FROM access_rows WHERE n < 256) "
                                 "SELECT n, '" + token +
                                     "', REPLICATE(CAST('x' AS varchar(max)), 8000) "
                                     "FROM access_rows OPTION (MAXRECURSION 0)"),
                      SQL_HANDLE_STMT, stmt_);
        if (infoFirst) {
            EXPECT_EQ("N", GetDataSourceReadOnly(dbc_));
            EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(dbc_));
        } else {
            EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(dbc_));
            EXPECT_EQ("N", GetDataSourceReadOnly(dbc_));
        }
        for (SQLINTEGER expected = 1; expected <= 256; ++expected) {
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLINTEGER row = 0;
            SQLLEN length = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &row,
                                     sizeof(row), &length),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(expected, row);
            SQLCHAR value[128] = {};
            ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_CHAR, value,
                                     sizeof(value), &length),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(token, reinterpret_cast<const char*>(value));
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
};

ODBC_TEST_F(AttributesTest, AccessModeReadOnlyHintAllowsDml) {
    ASSERT_SQL_OK(SetAccessMode(dbc_, SQL_MODE_READ_ONLY),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(dbc_));
    EXPECT_EQ("N", GetDataSourceReadOnly(dbc_));

    const std::string token = WorkerToken("access-mode");
    ASSERT_SQL_OK(ExecAccessModeSql(
                      stmt_, "SET NOCOUNT ON; CREATE TABLE #access_mode_hint "
                             "(value varchar(128)); INSERT INTO #access_mode_hint "
                             "VALUES ('before'); UPDATE #access_mode_hint SET value = '" +
                                 token + "'"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(token, ScalarString("SELECT value FROM #access_mode_hint"));
    ASSERT_SQL_OK(ExecAccessModeSql(
                      stmt_, "DELETE FROM #access_mode_hint; DROP TABLE #access_mode_hint"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SetAccessMode(dbc_, SQL_MODE_READ_WRITE),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_MODE_READ_WRITE, GetAccessMode(dbc_));
    EXPECT_EQ("N", GetDataSourceReadOnly(dbc_));
}

ODBC_TEST_F(AttributesTest, AccessModeInvalidValuePreservesMode) {
    ASSERT_SQL_OK(SetAccessMode(dbc_, SQL_MODE_READ_ONLY),
                  SQL_HANDLE_DBC, dbc_);
    std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
    EXPECT_EQ(SQL_ERROR, SetAccessMode(dbc_, 2));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY024");
    EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(dbc_));
}

// Benefits-from-mock-tds: pin the secondary metadata connection and absence of
// metadata SQL on the occupied session; live E2E proves uninterrupted fetching.
ODBC_TEST_F(AttributesTest, AccessModeColdGetPreservesStreamingCursor) {
    // SpawnConnection omits the session's trust settings (deviation 31).
    SKIP_IF_COMPARING_MSODBCSQL();
    CheckAccessModeDuringStream(false, WorkerToken("access-attr"));
}

// Benefits-from-mock-tds: pin that SQLGetInfo and SQLGetConnectAttr share one
// database-read-only lookup rather than opening two secondary connections.
ODBC_TEST_F(AttributesTest, AccessModeColdGetInfoPreservesStreamingCursor) {
    // SpawnConnection omits the session's trust settings (deviation 31).
    SKIP_IF_COMPARING_MSODBCSQL();
    CheckAccessModeDuringStream(true, WorkerToken("access-info"));
}

// Connect/disconnect scenarios deliberately stay out of ODBC_TEST_F modes.
TEST_F(AttributesTest, AccessModePreConnectRoundTripsAndSurvivesConnect) {
    for (SQLUINTEGER mode : {SQL_MODE_READ_WRITE, SQL_MODE_READ_ONLY}) {
        SCOPED_TRACE(mode);
        AccessModeConnection connection;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &connection.dbc),
                      SQL_HANDLE_ENV, env_);
        EXPECT_EQ(SQL_MODE_READ_WRITE, GetAccessMode(connection.dbc));
        ASSERT_SQL_OK(SetAccessMode(connection.dbc, mode),
                      SQL_HANDLE_DBC, connection.dbc);
        EXPECT_EQ(mode, GetAccessMode(connection.dbc));
        SqlTString connstr = ODBCTestUtils::BuildConnectionString();
        ASSERT_SQL_OK(SQLDriverConnect(connection.dbc, nullptr, connstr.data(),
                                       SQL_NTS, nullptr, 0, nullptr,
                                       SQL_DRIVER_NOPROMPT),
                      SQL_HANDLE_DBC, connection.dbc);
        EXPECT_EQ(mode, GetAccessMode(connection.dbc));
        EXPECT_EQ("N", GetDataSourceReadOnly(connection.dbc));
    }
}

// Benefits-from-mock-tds: driver_connect.rs checks the actual LOGIN7 fields.
// Uses a private DBC to exercise pre-connect attribute replay by the DM.
TEST_F(AttributesTest, RegisteredApplicationIsAPreConnectUnsignedSmallInt) {
    constexpr SQLINTEGER attr = SQL_COPT_SS_REGISTERED_APPLICATION;
    SQLUSMALLINT output[] = {0xffff, 0xcafe};
    SQLINTEGER length = -1;
    const char* target = std::getenv("ODBC_TEST_TARGET");
    if (target && std::string(target) == "msodbcsql") {
        SQLCHAR version[32] = {};
        ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                      SQL_HANDLE_DBC, dbc_);
        const std::string build(reinterpret_cast<const char*>(version));
        if (build == "18.06.0002" || build == "18.07.0001") {
            ASSERT_EQ(SQL_ERROR, SQLGetConnectAttrW(dbc_, attr, output, 2, &length));
            EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");
            return;
        }
    }

    ASSERT_SQL_OK(SQLGetConnectAttrW(dbc_, attr, output, 2, &length), SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(0, output[0]);
    EXPECT_EQ(0xcafe, output[1]);
    EXPECT_EQ(2, length);

    AccessModeConnection connection;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &connection.dbc), SQL_HANDLE_ENV, env_);
    const SQLHDBC dbc = connection.dbc;
    ASSERT_SQL_OK(SQLSetConnectAttrW(dbc, attr,
                                     reinterpret_cast<SQLPOINTER>(SQL_REGISTERED_APPLICATION_PYTHON_DJANGO),
                                     SQL_IS_UINTEGER), SQL_HANDLE_DBC, dbc);
    auto connstr = ODBCTestUtils::BuildConnectionString();
    ASSERT_SQL_OK(SQLDriverConnect(dbc, nullptr, connstr.data(), SQL_NTS, nullptr, 0, nullptr,
                                   SQL_DRIVER_NOPROMPT), SQL_HANDLE_DBC, dbc);
    ASSERT_EQ(SQL_ERROR, SQLSetConnectAttrW(dbc, attr, nullptr, SQL_IS_UINTEGER));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HY011");

    auto check = [&](auto get, SQLINTEGER size) {
        output[0] = 0xffff;
        length = -1;
        ASSERT_SQL_OK(get(dbc, attr, output, size, &length), SQL_HANDLE_DBC, dbc);
        EXPECT_EQ(3, output[0]);
        EXPECT_EQ(0xcafe, output[1]);
        EXPECT_EQ(2, length);
    };
    check(SQLGetConnectAttrW, 2);
    check(SQLGetConnectAttrW, SQL_IS_USMALLINT);
    check(SQLGetConnectAttrA, SQL_IS_USMALLINT);
#ifdef _WIN32
    // A positive size makes the Windows DM convert the ID as text. Only the
    // single byte it reports is defined, not the rest of the SQLUSMALLINT.
    SQLCHAR text[] = {0xff, 0xff, 0xca};
    length = -1;
    ASSERT_SQL_OK(SQLGetConnectAttrA(dbc, attr, text, 2, &length), SQL_HANDLE_DBC, dbc);
    EXPECT_EQ(1, length);
    EXPECT_EQ(3, text[0]);
    EXPECT_EQ(0xca, text[2]);
#endif
}

// Creates only a private database, and skips when provisioning is unavailable.
// Connection and database guards unwind on fatal assertions as well as skips.
void AttributesTest::CheckReadOnlyDatabaseAndRawUse(bool streaming) {
    const auto& config = ODBCTestConfig::Instance();
    if (config.HasConnStr() || config.HasDSN()) {
        GTEST_SKIP() << "Read-only login probe needs generated DSN-less settings";
    }
    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "USE [master]"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    AccessModeDatabase database(stmt_);
    SQLRETURN rc = ExecAccessModeSql(stmt_, "CREATE DATABASE [" + database.name + "]");
    if (!SQL_SUCCEEDED(rc)) {
        const std::string reason = ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        GTEST_SKIP() << "CREATE DATABASE unavailable: " << reason;
    }
    database.created = true;
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    rc = ExecAccessModeSql(stmt_, "ALTER DATABASE [" + database.name + "] SET READ_ONLY");
    if (!SQL_SUCCEEDED(rc)) {
        const std::string reason = ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        GTEST_SKIP() << "Private READ_ONLY database unavailable: " << reason;
    }
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    std::string base = ODBCTestUtils::ToNarrow(ODBCTestUtils::BuildConnectionString());
    const size_t start = base.find("Database=");
    ASSERT_NE(std::string::npos, start);
    const size_t end = base.find(';', start);
    ASSERT_NE(std::string::npos, end);
    base.replace(start, end - start, "Database=" + database.name);

    for (SQLUINTEGER requested : {SQL_MODE_READ_WRITE, SQL_MODE_READ_ONLY}) {
        SCOPED_TRACE(requested);
        AccessModeConnection connection;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &connection.dbc),
                      SQL_HANDLE_ENV, env_);
        ASSERT_SQL_OK(SetAccessMode(connection.dbc, requested),
                      SQL_HANDLE_DBC, connection.dbc);
        EXPECT_EQ(requested, GetAccessMode(connection.dbc));
        SqlTString connstr = ODBCTestUtils::ToSqlTStr(base);
        ASSERT_SQL_OK(SQLDriverConnect(connection.dbc, nullptr, connstr.data(),
                                       SQL_NTS, nullptr, 0, nullptr,
                                       SQL_DRIVER_NOPROMPT),
                      SQL_HANDLE_DBC, connection.dbc);
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, connection.dbc, &connection.stmt),
                      SQL_HANDLE_DBC, connection.dbc);
        if (streaming) {
            ASSERT_SQL_OK(ExecAccessModeSql(
                              connection.stmt,
                              "WITH access_rows(n) AS (SELECT 1 UNION ALL "
                              "SELECT n + 1 FROM access_rows WHERE n < 256) "
                              "SELECT n, REPLICATE(CAST('x' AS varchar(max)), 8000) "
                              "FROM access_rows OPTION (MAXRECURSION 0)"),
                          SQL_HANDLE_STMT, connection.stmt);
        }
        if (requested == SQL_MODE_READ_WRITE) {
            EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(connection.dbc));
            EXPECT_EQ("Y", GetDataSourceReadOnly(connection.dbc));
        } else {
            EXPECT_EQ("Y", GetDataSourceReadOnly(connection.dbc));
            EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(connection.dbc));
        }
        if (streaming) {
            for (SQLINTEGER expected = 1; expected <= 256; ++expected) {
                ASSERT_EQ(SQL_SUCCESS, SQLFetch(connection.stmt));
                SQLINTEGER row = 0;
                SQLLEN length = 0;
                ASSERT_SQL_OK(SQLGetData(connection.stmt, 1, SQL_C_SLONG, &row,
                                         sizeof(row), &length),
                              SQL_HANDLE_STMT, connection.stmt);
                EXPECT_EQ(expected, row);
            }
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(connection.stmt));
            ASSERT_SQL_OK(SQLFreeStmt(connection.stmt, SQL_CLOSE),
                          SQL_HANDLE_STMT, connection.stmt);
        }
        EXPECT_EQ(SQL_ERROR, SetAccessMode(connection.dbc, SQL_MODE_READ_WRITE));
        EXPECT_SQLSTATE(SQL_HANDLE_DBC, connection.dbc, "HY024");
        EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(connection.dbc));

        ASSERT_SQL_OK(ExecAccessModeSql(connection.stmt, "USE [master]"),
                      SQL_HANDLE_STMT, connection.stmt);
        ASSERT_SQL_OK(SQLFreeStmt(connection.stmt, SQL_CLOSE),
                      SQL_HANDLE_STMT, connection.stmt);
        EXPECT_EQ(requested, GetAccessMode(connection.dbc));
        EXPECT_EQ("N", GetDataSourceReadOnly(connection.dbc));

        ASSERT_SQL_OK(ExecAccessModeSql(connection.stmt, "USE [" + database.name + "]"),
                      SQL_HANDLE_STMT, connection.stmt);
        ASSERT_SQL_OK(SQLFreeStmt(connection.stmt, SQL_CLOSE),
                      SQL_HANDLE_STMT, connection.stmt);
        EXPECT_EQ("Y", GetDataSourceReadOnly(connection.dbc));
        EXPECT_EQ(SQL_MODE_READ_ONLY, GetAccessMode(connection.dbc));
        ASSERT_SQL_OK(SetAccessMode(connection.dbc, SQL_MODE_READ_ONLY),
                      SQL_HANDLE_DBC, connection.dbc);
    }
}

TEST_F(AttributesTest, AccessModeTracksReadOnlyDatabaseAndRawUse) {
    CheckReadOnlyDatabaseAndRawUse(false);
}

// Benefits-from-mock-tds: verify the cold secondary lookup targets the read-only
// catalog without sending metadata SQL on the original streaming session.
TEST_F(AttributesTest, AccessModeTracksReadOnlyDatabaseDuringStream) {
    // Keep idle-session and USE coverage on both legs; isolate deviation 31.
    SKIP_IF_COMPARING_MSODBCSQL();
    CheckReadOnlyDatabaseAndRawUse(true);
}

TEST_F(AttributesTest, ClientConnectionIdIsAStringAndStableWithinTheConnection) {
    constexpr SQLINTEGER clientConnectionId = 1233;
    SQLWCHAR first[37] = {};
    SQLINTEGER bytes = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttrW(dbc_, clientConnectionId, first,
                                             sizeof(first), &bytes));
    ASSERT_EQ(72, bytes);
    EXPECT_EQ(0, first[36]);
    for (size_t i = 0; i < 36; ++i) {
        if (i == 8 || i == 13 || i == 18 || i == 23) {
            EXPECT_EQ('-', first[i]);
        } else {
            EXPECT_TRUE((first[i] >= '0' && first[i] <= '9') ||
                        (first[i] >= 'A' && first[i] <= 'F'));
        }
    }
    SQLWCHAR second[37] = {};
    ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttrW(dbc_, clientConnectionId, second,
                                             sizeof(second), &bytes));
    EXPECT_EQ(0, std::memcmp(first, second, sizeof(first)));
}

TEST_F(AttributesTest, ClientConnectionIdSupportsLengthAndTruncationAndRejectsSet) {
    constexpr SQLINTEGER clientConnectionId = 1233;
    SQLINTEGER bytes = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttrW(dbc_, clientConnectionId, nullptr, 0, &bytes));
    EXPECT_EQ(72, bytes);
    SQLWCHAR shortBuffer[4] = {};
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetConnectAttrW(dbc_, clientConnectionId, shortBuffer,
                                 sizeof(shortBuffer), &bytes));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "01004");
    EXPECT_EQ(72, bytes);
    EXPECT_EQ(0, shortBuffer[3]);
    EXPECT_EQ(SQL_ERROR, SQLSetConnectAttrW(dbc_, clientConnectionId, nullptr, 0));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");
}

TEST_F(AttributesTest, ClientConnectionIdNegativeLengthReportsTruncation) {
    constexpr SQLINTEGER clientConnectionId = 1233;
    SQLWCHAR buffer[37] = {};
    SQLINTEGER bytes = -1;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetConnectAttrW(dbc_, clientConnectionId, buffer, -2, &bytes));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "01004");
    EXPECT_EQ(72, bytes);
}

// ===========================================================================
// SQL_ATTR_QUERY_TIMEOUT
// ===========================================================================

// -------------------------------------------------------------------
// Variation 1 - ODBC's documented default is 0, meaning "no limit".
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryTimeoutDefaultsToNoLimit) {
    EXPECT_EQ(0u, GetStmtTimeout(stmt_));
}

// -------------------------------------------------------------------
// Variation 2 - plain round trip; this is the only path mssql-python's
// cursor.timeout uses.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryTimeoutRoundTrips) {
    EXPECT_SQL_OK(SetStmtTimeout(stmt_, 30), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(30u, GetStmtTimeout(stmt_));
}

// -------------------------------------------------------------------
// Variation 3 - exactly at the cap: accepted with no diagnostic.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryTimeoutAtCapIsSilent) {
    EXPECT_EQ(SQL_SUCCESS, SetStmtTimeout(stmt_, kMaxQueryTimeout));
    EXPECT_EQ(kMaxQueryTimeout, GetStmtTimeout(stmt_));
}

// -------------------------------------------------------------------
// Variation 4 - past the cap: clamped and reported, never rejected. A
// rejection would break callers that pass a "very large" sentinel.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryTimeoutPastCapIsClamped) {
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetStmtTimeout(stmt_, 0x10000));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S02");
    EXPECT_EQ(kMaxQueryTimeout, GetStmtTimeout(stmt_));
}

// -------------------------------------------------------------------
// Variation 5 - setting on the connection rewrites statements that already
// exist (sqlcmisc.cpp:2879).
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectionQueryTimeoutFansOut) {
    SQLHSTMT other = AllocStmt();
    ASSERT_NE(other, nullptr);

    EXPECT_SQL_OK(SetConnTimeout(17), SQL_HANDLE_DBC, dbc_);

    EXPECT_EQ(17u, GetStmtTimeout(stmt_));
    EXPECT_EQ(17u, GetStmtTimeout(other));
}

// -------------------------------------------------------------------
// Variation 6 - and becomes the default for statements allocated afterwards
// (sqlcfunc.cpp:173).
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectionQueryTimeoutIsInherited) {
    EXPECT_SQL_OK(SetConnTimeout(23), SQL_HANDLE_DBC, dbc_);

    SQLHSTMT fresh = AllocStmt();
    ASSERT_NE(fresh, nullptr);
    EXPECT_EQ(23u, GetStmtTimeout(fresh));
}

// -------------------------------------------------------------------
// Variation 7 - the connection accepts the attribute but will not return it:
// msodbcsql has no DBC get arm for it, so it falls through to HY092.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectionQueryTimeoutIsWriteOnly) {
    EXPECT_SQL_OK(SetConnTimeout(11), SQL_HANDLE_DBC, dbc_);

    SQLULEN out = 0;
    EXPECT_EQ(SQL_ERROR, SQLGetConnectAttr(dbc_, SQL_ATTR_QUERY_TIMEOUT, &out,
                                           sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");
}

// -------------------------------------------------------------------
// Variation 8 - the connection clamps with the same warning as a statement.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectionQueryTimeoutClamps) {
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetConnTimeout(0x10000));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "01S02");
    EXPECT_EQ(kMaxQueryTimeout, GetStmtTimeout(stmt_));
}

// ===========================================================================
// SQL_ATTR_CURRENT_CATALOG
// ===========================================================================

// -------------------------------------------------------------------
// Variation 9 - after connecting, the attribute agrees with the server.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCatalogReportsConnectedDb) {
    EXPECT_TRUE(EqualsIgnoreCase(GetCatalog(), DbName()))
        << "attribute=" << GetCatalog() << " DB_NAME()=" << DbName();
}

// -------------------------------------------------------------------
// Variation 10 - a real switch issues USE and surfaces the server's 5701
// "Changed database context" info message.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogSwitchesDatabase) {
    const std::string target = OtherDatabase();

    SQLRETURN rc = SetCatalog(target);
    ASSERT_SQL_OK(rc, SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_TRUE(ODBCTestUtils::HasDiagState(SQL_HANDLE_DBC, dbc_, "01000"));

    EXPECT_TRUE(EqualsIgnoreCase(target, DbName()));
    EXPECT_TRUE(EqualsIgnoreCase(target, GetCatalog()));
}

// -------------------------------------------------------------------
// Variation 11 - SQL Server database names are case insensitive, so setting
// the current database under a different case is a no-op. Not short
// circuiting would cost a round trip on every pool check-in.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogIsCaseInsensitive) {
    std::string current = DbName();
    std::string shouted = current;
    for (char& c : shouted) {
        c = static_cast<char>(std::toupper(static_cast<unsigned char>(c)));
    }

    EXPECT_EQ(SQL_SUCCESS, SetCatalog(shouted));
    EXPECT_TRUE(EqualsIgnoreCase(current, DbName()));
}

// -------------------------------------------------------------------
// Variation 12 - "(Default)" is the documented "leave it alone" sentinel.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogDefaultIsNoOp) {
    const std::string before = DbName();
    EXPECT_EQ(SQL_SUCCESS, SetCatalog("(Default)"));
    EXPECT_EQ(before, DbName());
}

// -------------------------------------------------------------------
// Variation 13 - a missing database fails with HY024, not the 08004 the
// error-number map would give: msodbcsql overwrites the state for this path
// (sqlcmisc.cpp:1873). The session must keep working on the old database.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogUnknownDbFails) {
    const std::string before = DbName();

    EXPECT_EQ(SQL_ERROR, SetCatalog("no_such_db_2f8c1a"));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY024");

    EXPECT_EQ(before, DbName());
    EXPECT_TRUE(EqualsIgnoreCase(before, GetCatalog()));
}

// -------------------------------------------------------------------
// Variation 14 - an empty name is not "reset to default".
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogEmptyFails) {
    const std::string before = DbName();
    EXPECT_EQ(SQL_ERROR, SetCatalog(""));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY024");
    EXPECT_EQ(before, DbName());
}

// -------------------------------------------------------------------
// Variation 15 - longer than sysname is rejected before any round trip.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogTooLongFails) {
    EXPECT_EQ(SQL_ERROR, SetCatalog(std::string(kSysnameLen + 1, 'x')));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY024");
}

// -------------------------------------------------------------------
// Variation 16 - a negative length that is not SQL_NTS is a buffer-length
// error (HY090), distinct from an invalid value.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogNegativeLenFails) {
    SqlTString wide = ODBCTestUtils::ToSqlTStr("master");
    SQLRETURN rc = SQLSetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG,
                                     const_cast<SQLTCHAR*>(wide.c_str()), -7);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY090");
}

// -------------------------------------------------------------------
// Variation 17 - the attribute reflects the session, not just what was set
// through it: a raw USE has to move it too (TDS ENVCHANGE).
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCatalogTracksRawUseStatement) {
    const std::string target = OtherDatabase();

    SqlTString sql = ODBCTestUtils::ToSqlTStr("USE [" + target + "]");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()),
                                SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    SQLCloseCursor(stmt_);

    EXPECT_TRUE(EqualsIgnoreCase(target, GetCatalog()));
}

// -------------------------------------------------------------------
// Variation 18 - a short buffer truncates with 01004 but still reports the
// full length in bytes, so a caller can size a second call correctly.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCatalogTruncatesWithInfo) {
    const std::string full = GetCatalog();
    ASSERT_GE(full.size(), 3u);

    SQLTCHAR buf[3] = {};
    SQLINTEGER len = -1;
    SQLRETURN rc = SQLGetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG, buf,
                                     sizeof(buf), &len);

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "01004");
    EXPECT_EQ(static_cast<SQLINTEGER>(full.size() * sizeof(SQLTCHAR)), len);
    // Room for two characters plus the terminator.
    EXPECT_EQ(full.substr(0, 2), ODBCTestUtils::ToNarrow(SqlTString(buf)));
}

// -------------------------------------------------------------------
// Variation 19 - the standard "ask for the length first" probe.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCatalogLengthQuery) {
    const std::string full = GetCatalog();

    SQLINTEGER len = -1;
    SQLRETURN rc = SQLGetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG, nullptr, 0,
                                     &len);
    EXPECT_SQL_OK(rc, SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(static_cast<SQLINTEGER>(full.size() * sizeof(SQLTCHAR)), len);
}

// -------------------------------------------------------------------
// Variation 20 - an open cursor blocks the switch with 24000. Allowing it
// would invalidate the rows still being read.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogRejectsOpenCursor) {
    const std::string before = DbName();
    // Resolve the target before opening the cursor: the helper runs its own
    // query on stmt_, which the open cursor would block.
    const std::string target = OtherDatabase();

    SqlTString sql =
        ODBCTestUtils::ToSqlTStr("SELECT TOP 10 object_id FROM sys.objects");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()),
                                SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_ERROR, SetCatalog(target));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "24000");

    SQLCloseCursor(stmt_);
    EXPECT_EQ(before, DbName());
}

// -------------------------------------------------------------------
// Variation 21 - an open transaction is preserved across the switch. USE
// does not implicitly commit, and neither driver rejects the call.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogKeepsTransaction) {
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_ATTR_AUTOCOMMIT,
                                    reinterpret_cast<SQLPOINTER>(
                                        SQL_AUTOCOMMIT_OFF),
                                    0),
                  SQL_HANDLE_DBC, dbc_);

    ASSERT_EQ(1, ScalarInt("SELECT @@TRANCOUNT"));

    const std::string target = OtherDatabase();
    ASSERT_SQL_OK(SetCatalog(target), SQL_HANDLE_DBC, dbc_);

    EXPECT_TRUE(EqualsIgnoreCase(target, DbName()));
    EXPECT_EQ(1, ScalarInt("SELECT @@TRANCOUNT"));

    SQLEndTran(SQL_HANDLE_DBC, dbc_, SQL_ROLLBACK);
    SQLSetConnectAttr(dbc_, SQL_ATTR_AUTOCOMMIT,
                      reinterpret_cast<SQLPOINTER>(SQL_AUTOCOMMIT_ON), 0);
}

// -------------------------------------------------------------------
// Variation 22 - the name is bracket-quoted, so a payload that would be a
// second statement in raw SQL stays a single (missing) identifier.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SetCurrentCatalogQuotesIdentifier) {
    const std::string before = DbName();

    EXPECT_EQ(SQL_ERROR, SetCatalog("tempdb]; SELECT 1--"));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY024");

    EXPECT_EQ(before, DbName());
}

// -------------------------------------------------------------------
// Variation 23 - "(Default)" is only a sentinel once connected. Before
// connect it is stored like any other name, so the login fails on it just
// as it would on a database that does not exist. msodbcsql uses the string
// only in its DSN-setup dialog (DEFAULT_STRING, sqlsrv.h:2065), never as a
// pre-connect attribute value, and both drivers were measured to reject it.
// -------------------------------------------------------------------
TEST_F(AttributesTest, PreConnectDefaultCatalogIsNotASentinel) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.Server().empty() || cfg.Driver().empty()) {
        GTEST_SKIP() << "Needs an explicit server/driver to omit DATABASE";
    }

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));

    SqlTString sentinel = ODBCTestUtils::ToSqlTStr("(Default)");
    EXPECT_TRUE(SQL_SUCCEEDED(SQLSetConnectAttr(
        dbc, SQL_ATTR_CURRENT_CATALOG, sentinel.data(), SQL_NTS)));

    // No DATABASE keyword: the connection string would otherwise outrank the
    // attribute and hide what the sentinel does.
    std::string cs = "DRIVER={" + cfg.Driver() + "};SERVER=" + cfg.Server() + ";";
    if (!cfg.TrustCert().empty()) {
        cs += "TrustServerCertificate=" + cfg.TrustCert() + ";";
    }
    cs += cfg.HasCredentials()
              ? "UID=" + cfg.Uid() + ";PWD=" + cfg.Pwd() + ";"
              : "Trusted_Connection=Yes;";

    SqlTString conn = ODBCTestUtils::ToSqlTStr(cs);
    SQLTCHAR out[1024] = {};
    SQLSMALLINT out_len = 0;
    SQLRETURN ret = SQLDriverConnect(dbc, nullptr, conn.data(), SQL_NTS, out,
                                     1024, &out_len, SQL_DRIVER_NOPROMPT);

    // The server refuses the login rather than silently falling back, so a
    // caller that meant "use the login default" learns it did not happen.
    EXPECT_FALSE(SQL_SUCCEEDED(ret));
    if (SQL_SUCCEEDED(ret)) {
        SQLDisconnect(dbc);
    }
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// -------------------------------------------------------------------
// Variation 23b - before connect, an empty current catalog means "use the
// login's default database". Both drivers accept the attribute and connect.
// -------------------------------------------------------------------
TEST_F(AttributesTest, PreConnectEmptyCatalogUsesLoginDefault) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN() || cfg.Server().empty() ||
        cfg.Driver().empty()) {
        GTEST_SKIP() << "Needs generated DSN-less connection settings";
    }

    std::string cs =
        ODBCTestUtils::ToNarrow(ODBCTestUtils::BuildConnectionString());
    const size_t database = cs.find("Database=");
    ASSERT_NE(std::string::npos, database);
    const size_t delimiter = cs.find(';', database);
    ASSERT_NE(std::string::npos, delimiter);
    cs.erase(database, delimiter - database + 1);

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));

    // Windows' generic API resolves to W, matching mssql-python. On Unix,
    // unixODBC caches this as ANSI until the DSN-less string identifies the
    // driver, then replays it through the driver's unsuffixed setter.
    SQLTCHAR empty[] = {0};
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc, SQL_ATTR_CURRENT_CATALOG, empty, SQL_NTS),
                  SQL_HANDLE_DBC, dbc);

    SqlTString conn = ODBCTestUtils::ToSqlTStr(cs);
    SQLTCHAR out[1024] = {};
    SQLSMALLINT out_len = 0;
    ASSERT_SQL_OK(SQLDriverConnect(dbc, nullptr, conn.data(), SQL_NTS, out, 1024,
                                   &out_len, SQL_DRIVER_NOPROMPT),
                  SQL_HANDLE_DBC, dbc);

    SQLTCHAR catalog[256] = {};
    SQLINTEGER catalog_len = -1;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc, SQL_ATTR_CURRENT_CATALOG, catalog,
                                    sizeof(catalog), &catalog_len),
                  SQL_HANDLE_DBC, dbc);
    EXPECT_GT(catalog_len, 0);
    EXPECT_FALSE(ODBCTestUtils::ToNarrow(SqlTString(catalog)).empty());

    SQLDisconnect(dbc);
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// ===========================================================================
// Attribute rejection policy (§4.10 pass-through hardening)
//
// mssql-python forwards arbitrary identifiers through `attrs_before` and
// `set_attr` without filtering, so the answer to "is this an attribute at all?"
// is part of the contract. Variations 24-28 are pure parity: both drivers must
// agree. Variations 29-31 assert behavior that is deliberately this driver's
// own, because msodbcsql implements the attribute (or faults on it). Variation
// 32 runs on both but expects a different SQLSTATE from each, asserting only
// the shared half of the contract: a recognized id is never HY092.
// ===========================================================================

// -------------------------------------------------------------------
// Variation 24 - an identifier that is not an attribute in any scope is
// HY092 on a statement, on both drivers.
// -------------------------------------------------------------------
TEST_F(AttributesTest, UnknownStatementAttributeIsInvalidIdentifier) {
    EXPECT_EQ(SQL_ERROR,
              SQLSetStmtAttr(stmt_, kUnknownAttribute,
                             reinterpret_cast<SQLPOINTER>(1), 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY092");

    SQLULEN out = 0;
    EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, kUnknownAttribute, &out,
                                        sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY092");
}

// -------------------------------------------------------------------
// Variation 25 - the same identifier on a connection. Asserted after
// connect: before connect the Driver Manager buffers the call and the
// driver never sees it, so pre-connect proves nothing about either.
// -------------------------------------------------------------------
TEST_F(AttributesTest, UnknownConnectionAttributeIsInvalidIdentifier) {
    EXPECT_EQ(SQL_ERROR,
              SQLSetConnectAttr(dbc_, kUnknownAttribute,
                                reinterpret_cast<SQLPOINTER>(1), 0));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");

    SQLULEN out = 0;
    EXPECT_EQ(SQL_ERROR, SQLGetConnectAttr(dbc_, kUnknownAttribute, &out,
                                           sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");
}

// -------------------------------------------------------------------
// Variation 26 - recognition is scoped. SQL_ATTR_ROW_ARRAY_SIZE is a real
// statement attribute, but it sits outside the ODBC 2.x statement-option
// band that msodbcsql fans out from a connection, so on a connection it is
// as unknown as garbage.
// -------------------------------------------------------------------
TEST_F(AttributesTest, StatementOnlyAttributeIsRejectedOnAConnection) {
    EXPECT_EQ(SQL_ERROR,
              SQLSetConnectAttr(dbc_, kRowArraySizeAttr,
                                reinterpret_cast<SQLPOINTER>(10), 0));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");
}

// -------------------------------------------------------------------
// Variation 27 - the mirror image: a connection-only attribute on a
// statement handle. Vendor ranges overlap between the two scopes, so this
// is the case a flat identifier table would get wrong.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectionOnlyAttributeIsRejectedOnAStatement) {
    EXPECT_EQ(SQL_ERROR,
              SQLSetStmtAttr(stmt_, kEnlistInDtcAttr,
                             reinterpret_cast<SQLPOINTER>(0), 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY092");
}

// -------------------------------------------------------------------
// Variation 28 - recognition is keyed by operation as well as scope.
// SQL_ATTR_ROW_NUMBER is readable but not settable, so the set path
// rejects an identifier the get path accepts.
// -------------------------------------------------------------------
TEST_F(AttributesTest, RowNumberIsNotSettable) {
    EXPECT_EQ(SQL_ERROR,
              SQLSetStmtAttr(stmt_, kRowNumberAttr,
                             reinterpret_cast<SQLPOINTER>(1), 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY092");
}

// -------------------------------------------------------------------
// Variation 29 - every statement attribute msodbcsql recognizes on the
// set path is recognized here too. Before slice S6 this variation held
// the opposite: an attribute msodbcsql accepted and this driver answered
// with HYC00. SQL_ATTR_METADATA_ID is the one deliberate exception while
// identifier-mode catalog matching is pending, and Variation 34b pins it.
// A new unimplemented row still fails here rather than reaching an
// application as an unexplained HYC00.
//
// Recognition is asserted independently of the value, because 21 of these
// reject the probe value with HY024; what must never come back is HY092
// ("no such attribute") or HYC00 ("known but unavailable").
//
// SQL_ATTR_ASYNC_STMT_EVENT (29) is deliberately absent: the Driver
// Manager answers it itself with HY118 for any driver that does not
// advertise asynchronous notification, so it never reaches either
// driver's set path and cannot be compared here.
//
// The descriptor-handle attributes (SQL_ATTR_APP_ROW_DESC and its three
// neighbours, 10010-10013) are absent for a different reason: their value
// is a handle, and msodbcsql dereferences it without checking, so probing
// them with a placeholder access-violates inside the driver. Recognition
// of those is covered by the get path instead.
// -------------------------------------------------------------------
TEST_F(AttributesTest, EveryImplementedStatementAttributeIsAnswered) {
    const SQLINTEGER attributes[] = {
        -2,   -1,   0,    1,    2,    3,    4,    5,    6,    7,
        8,    9,    10,   11,   12,   15,   16,   17,   18,   19,
        20,   21,   22,   23,   24,   25,   26,   27,   1225, 1227,
        1228, 1229, 1230, 1232, 1233, 1234, 1235, 1236, 1237, 1238,
    };

    for (SQLINTEGER attribute : attributes) {
        SCOPED_TRACE(attribute);
        SQLRETURN rc = SetStmtULen(attribute, 1);
        if (SQL_SUCCEEDED(rc)) {
            continue;
        }
        const std::string state =
            ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
        EXPECT_NE("HY092", state) << "identifier not recognized";
        EXPECT_NE("HYC00", state) << "recognized but not implemented";
    }
}

// -------------------------------------------------------------------
// Variation 30 - the connection-side equivalent, on the get path. MARS is
// deferred here, so a caller probing for it gets "not implemented" rather
// than "no such attribute" and can fall back deliberately.
// -------------------------------------------------------------------
TEST_F(AttributesTest, UnimplementedConnectionAttributeIsNotImplemented) {
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLULEN out = 0;
    EXPECT_EQ(SQL_ERROR, SQLGetConnectAttr(dbc_, kMarsEnabledAttr, &out,
                                           sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HYC00");
}

// -------------------------------------------------------------------
// Variation 31 - msodbcsql reads SQL_COPT_SS_CEKEYSTOREDATA as a struct
// with no validation and faults on a plain buffer. Refusing it is the
// whole point of routing unimplemented identifiers through a table
// instead of a pointer read, so this runs on this driver only - the
// msodbcsql leg would take down the test binary.
// -------------------------------------------------------------------
TEST_F(AttributesTest, HostileAttributePayloadDoesNotFault) {
    SKIP_IF_COMPARING_MSODBCSQL();

    unsigned char payload[8] = {};
    EXPECT_EQ(SQL_ERROR,
              SQLSetConnectAttr(dbc_, kCekeystoreDataAttr, payload,
                                sizeof(payload)));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HYC00");

    // Still usable afterwards: a rejected attribute must not disturb the
    // session.
    EXPECT_FALSE(DbName().empty());
}

// -------------------------------------------------------------------
// Variation 32 - the get half of the same identifier. This one does run
// on both drivers: msodbcsql only faults on the set path, and answers the
// get with HY010 ("function sequence error" - no keystore provider has
// been selected). The states differ, but the contract this table exists
// to enforce is the one both must satisfy: 1252 is a real attribute, so
// neither driver may claim it does not exist.
// -------------------------------------------------------------------
TEST_F(AttributesTest, KeystoreDataGetIsRecognizedNotUnknown) {
    unsigned char out[64] = {};
    SQLINTEGER written = 0;
    EXPECT_EQ(SQL_ERROR, SQLGetConnectAttr(dbc_, kCekeystoreDataAttr, out,
                                           sizeof(out), &written));

    // The shared assertion: recognized, therefore not HY092.
    const std::string state =
        ODBCTestUtils::GetDiagState(SQL_HANDLE_DBC, dbc_);
    EXPECT_NE("HY092", state);

    const char* target = std::getenv("ODBC_TEST_TARGET");
    if (target && std::string(target) == "msodbcsql") {
        // No keystore provider selected, so the sequence is wrong.
        EXPECT_EQ("HY010", state);
    } else {
        // Always Encrypted is deferred, so the feature is what is missing.
        EXPECT_EQ("HYC00", state);
    }

    EXPECT_FALSE(DbName().empty());
}

// ===========================================================================
// Remaining statement attributes
//
// mssql-python does not set these itself, but pyodbc-shaped code and ORMs do,
// and SQLSetStmtAttr is a pass-through surface (plan §4.10). Every default and
// every warning below was measured against msodbcsql 18 first.
// ===========================================================================

// -------------------------------------------------------------------
// Variation 33 - the defaults a caller reads before deciding whether to
// change anything. Four of them are non-zero, so answering a blanket 0
// would send an application down a different branch on each driver.
// -------------------------------------------------------------------
TEST_F(AttributesTest, StatementAttributeDefaultsMatchMsodbcsql) {
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_NOSCAN));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_MAX_ROWS));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_MAX_LENGTH));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_ASYNC_ENABLE));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_KEYSET_SIZE));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_USE_BOOKMARKS));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_ENABLE_AUTO_IPD));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_METADATA_ID));

    // The four that are not zero.
    EXPECT_EQ(1u, GetStmtULen(kRowsetSizeAttr));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_SC_UNIQUE),
              GetStmtULen(SQL_ATTR_SIMULATE_CURSOR));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_RD_ON),
              GetStmtULen(SQL_ATTR_RETRIEVE_DATA));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_INSENSITIVE),
              GetStmtULen(SQL_ATTR_CURSOR_SENSITIVITY));
}

// -------------------------------------------------------------------
// Variation 34 - a written value has to survive the round trip. Silently
// discarding the write and answering the default is the failure mode this
// slice exists to remove: it looks like success at the call site.
// -------------------------------------------------------------------
TEST_F(AttributesTest, StatementAttributesRoundTrip) {
    struct AttrCase {
        SQLINTEGER attribute;
        SQLULEN value;
    };
    const AttrCase cases[] = {
        {SQL_ATTR_NOSCAN, SQL_NOSCAN_ON},
        {SQL_ATTR_ASYNC_ENABLE, SQL_ASYNC_ENABLE_OFF},
        {SQL_ATTR_RETRIEVE_DATA, SQL_RD_ON},
        {SQL_ATTR_USE_BOOKMARKS, SQL_UB_VARIABLE},
        {SQL_ATTR_ENABLE_AUTO_IPD, SQL_FALSE},
        {SQL_ATTR_METADATA_ID, SQL_FALSE},
        {SQL_ATTR_PARAM_BIND_TYPE, 16},
        {kRowsetSizeAttr, 10},
    };
    for (const AttrCase& c : cases) {
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(c.attribute, c.value))
            << "set " << c.attribute;
        EXPECT_EQ(c.value, GetStmtULen(c.attribute))
            << "readback " << c.attribute;
    }
}

// -------------------------------------------------------------------
// Variation 34b - identifier matching is not implemented yet. Succeeding here
// would silently keep pattern semantics, so this driver reports HYC00 and keeps
// the readable state false until the catalog path can honor SQL_TRUE.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MetadataIdTrueIsNotImplemented) {
    SKIP_IF_COMPARING_MSODBCSQL();

    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_METADATA_ID, SQL_FALSE));
    EXPECT_EQ(SQLULEN{SQL_FALSE}, GetStmtULen(SQL_ATTR_METADATA_ID));

    EXPECT_EQ(SQL_ERROR, SetStmtULen(SQL_ATTR_METADATA_ID, SQL_TRUE));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");
    EXPECT_EQ(SQLULEN{SQL_FALSE}, GetStmtULen(SQL_ATTR_METADATA_ID));
}

// -------------------------------------------------------------------
// Variation 35 - SQL_ROWSET_SIZE (9) and SQL_ATTR_ROW_ARRAY_SIZE (27)
// have overlapping documentation but separate storage on msodbcsql.
// Aliasing them would silently resize an application's rowset.
// -------------------------------------------------------------------
TEST_F(AttributesTest, RowsetSizeIsIndependentOfRowArraySize) {
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(kRowsetSizeAttr, 7));
    EXPECT_EQ(7u, GetStmtULen(kRowsetSizeAttr));
    EXPECT_EQ(1u, GetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE));

    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE, 5));
    EXPECT_EQ(5u, GetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE));
    EXPECT_EQ(7u, GetStmtULen(kRowsetSizeAttr));
}

// -------------------------------------------------------------------
// Variation 36 - zero is unlimited; 8000 is the smallest non-zero cap.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxLengthIsSubstitutedWithAWarning) {
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_LENGTH, 0));
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_MAX_LENGTH));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetStmtULen(SQL_ATTR_MAX_LENGTH, 100));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S02");
    EXPECT_EQ(8000u, GetStmtULen(SQL_ATTR_MAX_LENGTH));
}

// -------------------------------------------------------------------
// Variation 37 - keyset-driven cursors are not available, so a non-zero
// keyset size is reported as changed and the attribute stays at 0. A
// caller that reads it back learns the cursor is not keyset-driven.
// -------------------------------------------------------------------
TEST_F(AttributesTest, KeysetSizeIsRefusedWithAWarning) {
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_KEYSET_SIZE, 0));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetStmtULen(SQL_ATTR_KEYSET_SIZE, 10));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S02");
    EXPECT_EQ(0u, GetStmtULen(SQL_ATTR_KEYSET_SIZE));
}

// -------------------------------------------------------------------
// Variation 38 - the only cursor simulation on offer is SQL_SC_UNIQUE,
// which is also the default. Asking for a different one is answered with
// the substitution warning, not an error.
// -------------------------------------------------------------------
TEST_F(AttributesTest, SimulateCursorOnlyAcceptsUnique) {
    EXPECT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_SIMULATE_CURSOR, SQL_SC_UNIQUE));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_SC_UNIQUE),
              GetStmtULen(SQL_ATTR_SIMULATE_CURSOR));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SetStmtULen(SQL_ATTR_SIMULATE_CURSOR, SQL_SC_NON_UNIQUE));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S02");
    EXPECT_EQ(static_cast<SQLULEN>(SQL_SC_UNIQUE),
              GetStmtULen(SQL_ATTR_SIMULATE_CURSOR));
}

// -------------------------------------------------------------------
// Variation 39 - SQL_ATTR_CURSOR_SENSITIVITY defaults to SQL_INSENSITIVE
// and normalises SQL_UNSPECIFIED to it silently: "I don't care" is
// answered with what the driver actually does, with no diagnostic.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CursorSensitivityUnspecifiedNormalisesToInsensitive) {
    EXPECT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_CURSOR_SENSITIVITY, SQL_UNSPECIFIED));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_INSENSITIVE),
              GetStmtULen(SQL_ATTR_CURSOR_SENSITIVITY));

    EXPECT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_CURSOR_SENSITIVITY, SQL_INSENSITIVE));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_INSENSITIVE),
              GetStmtULen(SQL_ATTR_CURSOR_SENSITIVITY));
}

// -------------------------------------------------------------------
// Variation 40 - SQL_ATTR_CURSOR_SCROLLABLE is the boolean face of
// SQL_ATTR_CURSOR_TYPE, so the two must never disagree. That invariant is
// asserted on both drivers; the reachable values differ, because
// msodbcsql really does have scrollable cursors and this driver does not
// (the same divergence Variation 26's cursor-type sibling records).
// -------------------------------------------------------------------
TEST_F(AttributesTest, CursorScrollableAgreesWithCursorType) {
    EXPECT_EQ(static_cast<SQLULEN>(SQL_NONSCROLLABLE),
              GetStmtULen(SQL_ATTR_CURSOR_SCROLLABLE));
    EXPECT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_CURSOR_SCROLLABLE, SQL_NONSCROLLABLE));
    EXPECT_EQ(static_cast<SQLULEN>(SQL_NONSCROLLABLE),
              GetStmtULen(SQL_ATTR_CURSOR_SCROLLABLE));

    const SQLRETURN rc = SetStmtULen(SQL_ATTR_CURSOR_SCROLLABLE, SQL_SCROLLABLE);
    const SQLULEN scrollable = GetStmtULen(SQL_ATTR_CURSOR_SCROLLABLE);
    const SQLULEN cursor_type = GetStmtULen(SQL_ATTR_CURSOR_TYPE);

    // The shared invariant: scrollability and cursor type are one setting.
    EXPECT_EQ(scrollable == static_cast<SQLULEN>(SQL_NONSCROLLABLE),
              cursor_type == static_cast<SQLULEN>(SQL_CURSOR_FORWARD_ONLY));

    const char* target = std::getenv("ODBC_TEST_TARGET");
    if (target && std::string(target) == "msodbcsql") {
        EXPECT_EQ(SQL_SUCCESS, rc);
        EXPECT_EQ(static_cast<SQLULEN>(SQL_SCROLLABLE), scrollable);
    } else {
        // Only forward-only cursors exist here, so the request is reported
        // as changed rather than silently accepted and ignored.
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
        EXPECT_EQ(static_cast<SQLULEN>(SQL_NONSCROLLABLE), scrollable);
    }
}

// -------------------------------------------------------------------
// Variation 41 - SQL_ATTR_ROW_NUMBER reports the cursor position, so it
// is only answerable while there is one. Returning 0 for "no cursor"
// would be indistinguishable from a legitimate position.
// -------------------------------------------------------------------
TEST_F(AttributesTest, RowNumberRequiresAnOpenCursor) {
    SQLULEN out = 0xdeadbeef;

    // No cursor at all.
    EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, kRowNumberAttr, &out,
                                        sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");

    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 1 UNION ALL SELECT 2");
    EXPECT_SQL_OK(
        SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
        SQL_HANDLE_STMT, stmt_);

    // Executed, but not yet positioned on a row.
    EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, kRowNumberAttr, &out,
                                        sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");

    // Positioned: answerable. Forward-only cursors do not track an absolute
    // row number, so both drivers report 0 rather than a running count.
    EXPECT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0u, GetStmtULen(kRowNumberAttr));

    // And unanswerable again once the cursor is gone.
    SQLCloseCursor(stmt_);
    EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, kRowNumberAttr, &out,
                                        sizeof(out), nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");
}

// -------------------------------------------------------------------
// Variation 42 - SQL_ATTR_MAX_ROWS is the one attribute in this group
// that changes what comes back over the wire, so it is asserted on rows
// rather than on a read-back.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxRowsBoundsTheResultSet) {
    const std::string sql =
        "SELECT TOP 10 object_id FROM sys.objects ORDER BY object_id";
    ASSERT_EQ(10, FetchedRowCount(sql));

    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 3));
    EXPECT_EQ(3u, GetStmtULen(SQL_ATTR_MAX_ROWS));
    EXPECT_EQ(3, FetchedRowCount(sql));

    // A cap above the row count is not a cap.
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 50));
    EXPECT_EQ(10, FetchedRowCount(sql));

    // 0 is the documented "unlimited", not "no rows".
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 0));
    EXPECT_EQ(10, FetchedRowCount(sql));
}

// -------------------------------------------------------------------
// Variation 43 - the cap applies per result set, not per statement, so a
// batch returns up to MAX_ROWS rows from each. Counting across the whole
// batch instead would truncate every result set after the first.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxRowsAppliesToEachResultSet) {
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 2));

    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT TOP 5 object_id FROM sys.objects ORDER BY object_id; "
        "SELECT TOP 5 object_id FROM sys.objects ORDER BY object_id");
    EXPECT_SQL_OK(
        SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
        SQL_HANDLE_STMT, stmt_);

    int first = 0;
    while (SQL_SUCCEEDED(SQLFetch(stmt_))) {
        ++first;
    }
    EXPECT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);

    int second = 0;
    while (SQL_SUCCEEDED(SQLFetch(stmt_))) {
        ++second;
    }
    SQLCloseCursor(stmt_);

    EXPECT_EQ(2, first);
    EXPECT_EQ(2, second);
}

// -------------------------------------------------------------------
// Variation 44 - stopping at SQL_ATTR_MAX_ROWS must leave the cursor in the
// same state as running off the end of the result set: off the row, with
// SQL_ATTR_ROW_NUMBER and SQLGetData both reporting 24000. A driver that
// short-circuits the fetch without invalidating the row stream would keep
// the last row readable past SQL_NO_DATA, so an application looping on
// SQLFetch and then reading columns would see one phantom row here and not
// on msodbcsql.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxRowsCutoffLeavesTheCursorOffTheRow) {
    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT TOP 4 object_id FROM sys.objects ORDER BY object_id");

    // State after the cap cuts the third fetch off, and after the fourth fetch
    // of a two-row-capped set would have run out anyway: both must match the
    // state at the natural end of an uncapped set.
    struct Case {
        SQLULEN max_rows;
        int fetches;
        const char* label;
    } const cases[] = {
        {2, 3, "cap cutoff"},
        {0, 5, "natural end"},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.label);
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, c.max_rows));
        EXPECT_SQL_OK(
            SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, stmt_);

        SQLRETURN last = SQL_SUCCESS;
        for (int i = 0; i < c.fetches; ++i) {
            last = SQLFetch(stmt_);
        }
        EXPECT_EQ(SQL_NO_DATA, last);

        SQLULEN row = 0xdeadbeef;
        EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, SQL_ATTR_ROW_NUMBER, &row,
                                            sizeof(row), nullptr));
        EXPECT_EQ("24000", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

        SQLINTEGER value = 0;
        SQLLEN indicator = 0;
        EXPECT_EQ(SQL_ERROR,
                  SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value),
                             &indicator));
        EXPECT_EQ("24000", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

        SQLCloseCursor(stmt_);
    }
}

// -------------------------------------------------------------------
// 45. MAX_ROWS bounds catalog result sets as well.
//
// Catalog functions are metadata RPCs whose rows come back through the
// ordinary fetch path, and msodbcsql caps them exactly like a query. A
// driver that special-cased catalog cursors would return more rows than
// the application asked for.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxRowsBoundsCatalogResultSets) {
    struct Case {
        const char* label;
        std::function<SQLRETURN()> call;
    };
    const Case cases[] = {
        {"SQLTables", [&] {
             return SQLTables(stmt_, nullptr, 0, nullptr, 0, nullptr, 0,
                              nullptr, 0);
         }},
        {"SQLColumns", [&] {
             return SQLColumns(stmt_, nullptr, 0, nullptr, 0, nullptr, 0,
                               nullptr, 0);
         }},
        {"SQLGetTypeInfo", [&] {
             return SQLGetTypeInfo(stmt_, SQL_ALL_TYPES);
         }},
    };

    auto count_open_cursor = [&] {
        int rows = 0;
        while (SQL_SUCCEEDED(SQLFetch(stmt_))) {
            ++rows;
        }
        return rows;
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.label);
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 2));
        ASSERT_SQL_OK(c.call(), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(2, count_open_cursor());
        SQLCloseCursor(stmt_);
    }

    // And the cap really was the reason: without it there is more to read.
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 0));
    ASSERT_SQL_OK(SQLGetTypeInfo(stmt_, SQL_ALL_TYPES), SQL_HANDLE_STMT, stmt_);
    EXPECT_GT(count_open_cursor(), 2);
    SQLCloseCursor(stmt_);
}

// -------------------------------------------------------------------
// 46. SQL_ATTR_PARAM_BIND_OFFSET_PTR shifts the bound buffers.
//
// The attribute stores a pointer to an SQLLEN, and the driver adds that
// many bytes to the parameter's value pointer and its length/indicator
// pointer at execute time. Accepting the attribute and ignoring it would
// silently send the wrong value, so this checks the parameter the server
// actually received rather than a round-trip of the attribute.
//
// Both buffers advance by one offset, so they are laid out in a single
// struct whose size is the stride.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ParamBindOffsetShiftsTheBoundBuffers) {
#pragma pack(push, 8)
    struct Slot {
        SQLLEN indicator;
        char text[8];
    };
#pragma pack(pop)

    Slot slots[2] = {};
    slots[0].indicator = 4;
    std::memcpy(slots[0].text, "AAAA", 4);
    slots[1].indicator = 4;
    std::memcpy(slots[1].text, "BBBB", 4);

    const SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT ? AS v");

    struct Case {
        SQLLEN offset;
        const char* expected;
    };
    const Case cases[] = {
        {0, "AAAA"},
        {static_cast<SQLLEN>(sizeof(Slot)), "BBBB"},
        {0, "AAAA"},  // and it is not sticky
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.offset);
        SQLLEN offset = c.offset;
        EXPECT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_PARAM_BIND_OFFSET_PTR,
                                     &offset, 0),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                       SQL_VARCHAR, 8, 0, slots[0].text,
                                       sizeof(slots[0].text),
                                       &slots[0].indicator),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(
            SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        char received[32] = {};
        SQLLEN got = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, received,
                                 sizeof(received), &got),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_STREQ(c.expected, received);

        SQLCloseCursor(stmt_);
        SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
    }
}


// -------------------------------------------------------------------
// Variation 47 - the SQL Server vendor statement attributes have
// defaults, and four of them are not 0. A caller that assumes a
// zero-initialised block reads TEXTPTR_LOGGING, NOCOUNT_STATUS and
// DEFER_PREPARE as "off" when the driver has them on, and sees a
// query-notification timeout of 0 rather than the five-day default.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorStatementAttributeDefaultsMatchMsodbcsql) {
    struct Case {
        SQLINTEGER attribute;
        SQLULEN expected;
        const char* label;
    } const cases[] = {
        {kSsTextptrLogging, 1, "TEXTPTR_LOGGING"},
        {kSsCurrentCommand, 0, "CURRENT_COMMAND"},
        {kSsHiddenColumns, 0, "HIDDEN_COLUMNS"},
        {kSsNobrowsetable, 0, "NOBROWSETABLE"},
        {kSsRegionalize, 0, "REGIONALIZE"},
        {kSsCursorOptions, 0, "CURSOR_OPTIONS"},
        {kSsNocountStatus, 1, "NOCOUNT_STATUS"},
        {kSsDeferPrepare, 1, "DEFER_PREPARE"},
        {kSsQnTimeout, 432000, "QUERYNOTIFICATION_TIMEOUT"},
        {kSsParamFocus, 0, "PARAM_FOCUS"},
        {kSsNameScope, 0, "NAME_SCOPE"},
        {kSsColumnEncryption, 0, "COLUMN_ENCRYPTION"},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.label);
        EXPECT_EQ(c.expected, GetStmtULen(c.attribute));
    }
}

// -------------------------------------------------------------------
// Variation 48 - the boolean vendor attributes take 0 and 1 and reject
// everything else with HY024. Unlike the standard attributes, this
// rejection comes from the driver rather than the Driver Manager, which
// does not know these identifiers and passes their values straight
// through.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorBooleanAttributesRejectOutOfRangeValues) {
    const SQLINTEGER attributes[] = {kSsTextptrLogging, kSsHiddenColumns,
                                     kSsNobrowsetable, kSsRegionalize,
                                     kSsDeferPrepare};

    for (SQLINTEGER attribute : attributes) {
        SCOPED_TRACE(attribute);
        for (SQLULEN value : {SQLULEN{0}, SQLULEN{1}}) {
            EXPECT_EQ(SQL_SUCCESS, SetStmtULen(attribute, value));
            EXPECT_EQ(value, GetStmtULen(attribute));
        }

        EXPECT_EQ(SQL_ERROR, SetStmtULen(attribute, 2));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
    }
}

// -------------------------------------------------------------------
// Variation 49 - CURSOR_OPTIONS is a three-bit mask rather than an
// enumeration, so the whole 0..7 range is legal. Treating it as a set of
// named constants would reject combinations a caller is entitled to pass.
// NAME_SCOPE is the neighbouring bounded range, capped at 3.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorRangeAttributesAcceptTheirWholeRange) {
    for (SQLULEN value = 0; value <= 7; ++value) {
        SCOPED_TRACE(value);
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(kSsCursorOptions, value));
        EXPECT_EQ(value, GetStmtULen(kSsCursorOptions));
    }
    EXPECT_EQ(SQL_ERROR, SetStmtULen(kSsCursorOptions, 8));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");

    for (SQLULEN value = 0; value <= 3; ++value) {
        SCOPED_TRACE(value);
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(kSsNameScope, value));
        EXPECT_EQ(value, GetStmtULen(kSsNameScope));
    }
    EXPECT_EQ(SQL_ERROR, SetStmtULen(kSsNameScope, 4));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
}

// -------------------------------------------------------------------
// Variation 50 - the query-notification timeout rejects 0, which is the
// opposite of the ODBC convention where 0 on a timeout means "no limit".
// A driver that copied that convention would silently accept a value
// msodbcsql refuses. A refused set also leaves the previous value alone:
// failing is not resetting.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryNotificationTimeoutRejectsZeroAndKeepsItsValue) {
    EXPECT_EQ(SQL_ERROR, SetStmtULen(kSsQnTimeout, 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
    EXPECT_EQ(SQLULEN{432000}, GetStmtULen(kSsQnTimeout));

    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(kSsQnTimeout, 60));
    EXPECT_EQ(SQL_ERROR, SetStmtULen(kSsQnTimeout, 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
    EXPECT_EQ(SQLULEN{60}, GetStmtULen(kSsQnTimeout));
}

// -------------------------------------------------------------------
// Variation 51 - COLUMN_ENCRYPTION remains unavailable. PARAM_FOCUS is
// covered by tvp_test now that focused TVP binding is supported.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ColumnEncryptionRefusesEveryValue) {
    for (SQLULEN value : {SQLULEN{0}, SQLULEN{1}, SQLULEN{2}}) {
        EXPECT_EQ(SQL_ERROR, SetStmtULen(kSsColumnEncryption, value));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
    }
    EXPECT_EQ(SQLULEN{0}, GetStmtULen(kSsColumnEncryption));
}

// -------------------------------------------------------------------
// Variation 52 - CURRENT_COMMAND and NOCOUNT_STATUS are readable but not
// settable, and the refusal is HY092 rather than the HY024 of Variation
// 49. This is the vendor-band mirror of Variation 28: recognition is
// keyed by operation, so "not settable" reads as an unknown identifier
// for the set operation, not as a bad value.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorGetOnlyAttributesAreNotSettable) {
    for (SQLINTEGER attribute : {kSsCurrentCommand, kSsNocountStatus}) {
        SCOPED_TRACE(attribute);
        EXPECT_EQ(SQL_ERROR, SetStmtULen(attribute, 0));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY092");
    }
}

// -------------------------------------------------------------------
// Variation 53 - CURRENT_COMMAND is the ordinal of the result set being
// processed, not a boolean. It starts at 0, reaches 1 on the first result
// set, advances with SQLMoreResults, holds once the batch is exhausted,
// and restarts at 1 on the next execution. Modelling it as a bare counter
// agrees on the first query and diverges on the second.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCommandTracksTheResultSetOrdinal) {
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 1; SELECT 2; SELECT 3");

    EXPECT_EQ(SQLULEN{0}, GetStmtULen(kSsCurrentCommand)) << "fresh statement";

    for (int pass = 0; pass < 2; ++pass) {
        SCOPED_TRACE(pass);
        ASSERT_SQL_OK(
            SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, stmt_);

        for (SQLULEN expected = 1; expected <= 3; ++expected) {
            EXPECT_EQ(expected, GetStmtULen(kSsCurrentCommand));
            if (expected < 3) {
                ASSERT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);
            }
        }

        // Exhausting the batch holds the last ordinal rather than clearing it,
        // and so does closing the cursor.
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(SQLULEN{3}, GetStmtULen(kSsCurrentCommand));

        SQLCloseCursor(stmt_);
        EXPECT_EQ(SQLULEN{3}, GetStmtULen(kSsCurrentCommand))
            << "close does not reset";
    }
}

// -------------------------------------------------------------------
// Variation 54 - the two query-notification attributes are the only
// string-valued statement attributes. StringLength is a byte count, so an
// explicit 6 stores three UTF-16 characters, and a truncated get reports
// the full byte width. Use W calls: unixODBC forwards vendor attribute
// buffers unchanged when routing an ANSI call to a Unicode-only driver.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryNotificationStringsFollowTheByteLengthContract) {
    SQLWCHAR buffer[32] = {};
    SQLINTEGER written = -1;

    // Both default to empty.
    for (SQLINTEGER attribute : {kSsQnMsgtext, kSsQnOptions}) {
        SCOPED_TRACE(attribute);
        written = -1;
        EXPECT_SQL_OK(SQLGetStmtAttrW(stmt_, attribute, buffer, sizeof(buffer),
                                     &written),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(0, written);
    }

    std::basic_string<SQLWCHAR> value = {'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j'};
    SQLWCHAR* msg = value.data();
    const SQLINTEGER value_bytes =
        static_cast<SQLINTEGER>(value.size() * sizeof(SQLWCHAR));

    // A NUL-terminated set round-trips, and the two are independent.
    EXPECT_EQ(SQL_SUCCESS, SQLSetStmtAttrW(stmt_, kSsQnMsgtext, msg, SQL_NTS));
    written = -1;
    EXPECT_SQL_OK(
        SQLGetStmtAttrW(stmt_, kSsQnMsgtext, buffer, sizeof(buffer), &written),
        SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(value_bytes, written);
    EXPECT_EQ(value, std::basic_string<SQLWCHAR>(buffer));

    written = -1;
    EXPECT_SQL_OK(
        SQLGetStmtAttrW(stmt_, kSsQnOptions, buffer, sizeof(buffer), &written),
        SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, written) << "options untouched by a msgtext set";

    // StringLength on the set path is bytes, not UTF-16 units.
    EXPECT_EQ(SQL_SUCCESS, SQLSetStmtAttrW(stmt_, kSsQnMsgtext, msg, 6));
    std::memset(buffer, 0, sizeof(buffer));
    written = -1;
    EXPECT_SQL_OK(
        SQLGetStmtAttrW(stmt_, kSsQnMsgtext, buffer, sizeof(buffer), &written),
        SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(6, written);
    EXPECT_EQ(value.substr(0, 6 / sizeof(SQLWCHAR)), std::basic_string<SQLWCHAR>(buffer));

    // A short buffer truncates with 01004 but still reports the full width, so
    // a caller can size a second call from the first one's answer. A null
    // pointer is the documented length-only query.
    EXPECT_EQ(SQL_SUCCESS, SQLSetStmtAttrW(stmt_, kSsQnMsgtext, msg, SQL_NTS));
    written = -1;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetStmtAttrW(stmt_, kSsQnMsgtext, buffer, 10, &written));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(value_bytes, written);

    written = -1;
    EXPECT_EQ(SQL_SUCCESS,
              SQLGetStmtAttrW(stmt_, kSsQnMsgtext, nullptr, 0, &written));
    EXPECT_EQ(value_bytes, written);

    // A null set pointer with a zero byte count clears either value. This is
    // distinct from a null get pointer above, which only asks for the current
    // length.
    for (SQLINTEGER attribute : {kSsQnMsgtext, kSsQnOptions}) {
        ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, msg, SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, nullptr, 0),
                      SQL_HANDLE_STMT, stmt_);

        std::memset(buffer, 0, sizeof(buffer));
        written = -1;
        ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, attribute, buffer, sizeof(buffer),
                                     &written),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(0, written);
        EXPECT_EQ(SQLWCHAR{0}, buffer[0]);
    }
}

TEST_F(AttributesTest, QueryNotificationWideStringsAcceptByteOffsets) {
    const SQLWCHAR value[] = {'a', 0xD83D, 0xDE00, 0};
    alignas(SQLWCHAR) unsigned char storage[sizeof(value) + 1] = {};
    std::memcpy(storage + 1, value, sizeof(value));
    SQLPOINTER input = storage + 1;
    ASSERT_NE(uintptr_t{0}, reinterpret_cast<uintptr_t>(input) % alignof(SQLWCHAR));
    const SQLINTEGER bytes = sizeof(value) - sizeof(SQLWCHAR);

    for (SQLINTEGER attribute : {kSsQnMsgtext, kSsQnOptions}) {
        SCOPED_TRACE(attribute);
        for (SQLINTEGER length : {SQLINTEGER{SQL_NTS}, bytes}) {
            SCOPED_TRACE(length);
            ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, input, length),
                          SQL_HANDLE_STMT, stmt_);
            SQLWCHAR buffer[8] = {};
            SQLINTEGER written = -1;
            ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, attribute, buffer,
                                          sizeof(buffer), &written),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(bytes, written);
            EXPECT_EQ(std::basic_string<SQLWCHAR>(value),
                      std::basic_string<SQLWCHAR>(buffer));
        }
    }
}

// msodbcsql 18.6.2.1 dereferences the null value while validating SQL_NTS and
// access-violates. mssql-odbc handles the input safely and clears the value.
TEST_F(AttributesTest, QueryNotificationNullNtsSetClearsWithoutFault) {
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLWCHAR text[] = {'s', 'e', 'e', 'd', 0};
    SQLWCHAR buffer[16] = {};

    for (SQLINTEGER attribute : {kSsQnMsgtext, kSsQnOptions}) {
        ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, text, SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, nullptr, SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);

        SQLINTEGER written = -1;
        ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, attribute, buffer, sizeof(buffer),
                                     &written),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(0, written);
        EXPECT_EQ(SQLWCHAR{0}, buffer[0]);
    }
}

// -------------------------------------------------------------------
// Variation 55 - a successful integer get writes the value's width into
// StringLength, and a failed one leaves the caller's variable alone.
// Skipping the write on success hands back whatever was in that memory.
// -------------------------------------------------------------------
TEST_F(AttributesTest, IntegerGetsReportTheValueWidth) {
    const SQLINTEGER attributes[] = {
        SQL_ATTR_QUERY_TIMEOUT, SQL_ATTR_MAX_ROWS,       SQL_ATTR_NOSCAN,
        SQL_ATTR_CURSOR_TYPE,   SQL_ATTR_CONCURRENCY,    SQL_ATTR_ROW_ARRAY_SIZE,
        SQL_ATTR_METADATA_ID,   kSsDeferPrepare,         kSsCurrentCommand,
    };

    for (SQLINTEGER attribute : attributes) {
        SCOPED_TRACE(attribute);
        SQLULEN value = 0;
        SQLINTEGER written = -1;
        EXPECT_SQL_OK(
            SQLGetStmtAttr(stmt_, attribute, &value, sizeof(value), &written),
            SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLULEN)), written);
    }

    // SQL_ATTR_ROW_NUMBER without an open cursor fails (Variation 41), and the
    // failure must not have written a length first.
    SQLULEN value = 0;
    SQLINTEGER written = -12345;
    EXPECT_EQ(SQL_ERROR, SQLGetStmtAttr(stmt_, kRowNumberAttr, &value,
                                        sizeof(value), &written));
    EXPECT_EQ(-12345, written);
}

// -------------------------------------------------------------------
// Variation 56 - CURRENT_COMMAND counts every statement in the batch,
// not just the row-returning ones. A batch that mixes SELECTs, DML and
// PRINT still reports 1, 2, 3. Advancing the ordinal only where a
// cursor opens agrees on an all-SELECT batch and stalls on every other
// shape, which is exactly the batch a stored procedure produces.
// -------------------------------------------------------------------
TEST_F(AttributesTest, CurrentCommandAdvancesThroughNonRowResults) {
    struct Batch {
        const char* label;
        const char* sql;
    };
    const Batch batches[] = {
        {"select-dml-select",
         "SELECT 1; DECLARE @t TABLE(i INT); INSERT INTO @t VALUES(1); SELECT 2"},
        {"pure-dml",
         "DECLARE @t TABLE(i INT); INSERT INTO @t VALUES(1); "
         "INSERT INTO @t VALUES(2); INSERT INTO @t VALUES(3)"},
        {"print-select-print", "PRINT 'a'; SELECT 1; PRINT 'b'"},
    };

    for (const Batch& batch : batches) {
        SCOPED_TRACE(batch.label);
        SqlTString sql = ODBCTestUtils::ToSqlTStr(batch.sql);
        SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()),
                                     SQL_NTS);
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

        for (SQLULEN expected = 1; expected <= 3; ++expected) {
            EXPECT_EQ(expected, GetStmtULen(kSsCurrentCommand))
                << "result " << expected;
            if (expected < 3) {
                ASSERT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);
            }
        }
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(SQLULEN{3}, GetStmtULen(kSsCurrentCommand));
        SQLCloseCursor(stmt_);
    }
}

// -------------------------------------------------------------------
// Variation 57 - SQL_NTS is the only negative StringLength a character
// attribute accepts. Any other negative value is HY024 and leaves the
// stored string untouched; reading it as a terminated string instead
// would silently clear an attribute the caller never meant to write.
// Note the SQLSTATE differs from SQL_ATTR_CURRENT_CATALOG's HY090 -
// these are vendor attributes the driver validates itself.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryNotificationStringsRejectBadNegativeLengths) {
    const SQLINTEGER attributes[] = {kSsQnMsgtext, kSsQnOptions};
    SQLWCHAR seed[] = {'S', 'E', 'E', 'D', 0};
    SQLWCHAR other[] = {'R', 'E', 'P', 'L', 'A', 'C', 'E', 'D', 0};

    for (SQLINTEGER attribute : attributes) {
        SCOPED_TRACE(attribute);
        ASSERT_SQL_OK(SQLSetStmtAttrW(stmt_, attribute, seed, SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);

        for (SQLINTEGER length : {-2, -5, -100}) {
            SCOPED_TRACE(length);
            EXPECT_EQ(SQL_ERROR,
                      SQLSetStmtAttrW(stmt_, attribute, other, length));
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");

            SQLWCHAR buffer[32] = {};
            SQLINTEGER written = -1;
            EXPECT_SQL_OK(SQLGetStmtAttrW(stmt_, attribute, buffer,
                                         sizeof(buffer), &written),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(std::basic_string<SQLWCHAR>(seed),
                      std::basic_string<SQLWCHAR>(buffer));
        }
    }
}

// -------------------------------------------------------------------
// Variation 58 - the query-notification timeout tops out at INT_MAX,
// not at the full SQLULEN width the pointer slot can carry. Values
// above it are HY024 and leave the previous timeout in place.
// -------------------------------------------------------------------
TEST_F(AttributesTest, QueryNotificationTimeoutCeilingIsIntMax) {
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, kSsQnTimeout,
                                 reinterpret_cast<SQLPOINTER>(
                                     static_cast<SQLULEN>(2147483647)),
                                 0),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQLULEN{2147483647}, GetStmtULen(kSsQnTimeout));

    const SQLULEN rejected[] = {2147483648ULL, 3000000000ULL, 4294967295ULL};
    for (SQLULEN value : rejected) {
        SCOPED_TRACE(value);
        EXPECT_EQ(SQL_ERROR,
                  SQLSetStmtAttr(stmt_, kSsQnTimeout,
                                 reinterpret_cast<SQLPOINTER>(value), 0));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY024");
        EXPECT_EQ(SQLULEN{2147483647}, GetStmtULen(kSsQnTimeout))
            << "a rejected set must leave the previous value in place";
    }
}

// -------------------------------------------------------------------
// 59. MAX_ROWS truncates a rowset rather than rounding it.
//
// SQL_ATTR_MAX_ROWS was measured against single-row fetches, which leaves
// open whether the cap is a row budget or a rowset boundary. Measured on
// msodbcsql it is a budget: a cap of 5 under SQL_ATTR_ROW_ARRAY_SIZE = 4
// returns 4 rows and then a partial rowset of 1. A driver that stopped on
// the boundary instead would hand back either 8 rows or 4.
// -------------------------------------------------------------------
TEST_F(AttributesTest, MaxRowsTruncatesARowsetRatherThanRoundingIt) {
    constexpr SQLULEN kArraySize = 4;
    SQLINTEGER values[kArraySize] = {};
    SQLLEN indicators[kArraySize] = {};
    SQLULEN fetched = 0;

    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE, kArraySize));
    EXPECT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, &fetched, 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, values, sizeof(values[0]),
                             indicators),
                  SQL_HANDLE_STMT, stmt_);

    const SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT TOP 20 ROW_NUMBER() OVER (ORDER BY object_id) AS n "
        "FROM sys.objects");

    struct Case {
        SQLULEN cap;
        std::vector<SQLULEN> rowsets;
    };
    const Case cases[] = {
        {5, {4, 1}},   // the cap lands inside the second rowset
        {6, {4, 2}},   //
        {8, {4, 4}},   // and on a boundary it is simply two full rowsets
        {3, {3}},      // a cap below one rowset truncates the first
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.cap);
        EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, c.cap));
        ASSERT_SQL_OK(
            SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, stmt_);

        SQLINTEGER next = 1;
        for (SQLULEN expected : c.rowsets) {
            fetched = 0;
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(expected, fetched);
            // The rows are the next ones in order, so a short rowset is a
            // truncation and not a skip.
            for (SQLULEN i = 0; i < expected; ++i) {
                EXPECT_EQ(next++, values[i]);
            }
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        SQLCloseCursor(stmt_);
    }

    SQLFreeStmt(stmt_, SQL_UNBIND);
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_MAX_ROWS, 0));
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE, 1));
}

// ===========================================================================
// Vendor connection attributes (spec 4.2.2 / 4.10)
//
// mssql-python applies `attrs_before` unfiltered at connect, so the attribute
// forms of Encrypt / TrustServerCertificate / Trusted_Connection /
// MultiSubnetFailover / TransparentNetworkIPResolution can arrive alongside --
// or instead of -- the keywords that mean the same thing. That makes two
// things part of the contract: which one wins when they disagree, and what a
// later get reports.
//
// Both were measured against msodbcsql rather than read off a header, because
// the ranking is not uniform: these attributes beat their keyword, while
// SQL_ATTR_CURRENT_CATALOG loses to `Database=` (variation 22).
// ===========================================================================

#define SQL_COPT_SS_INTEGRATED_SECURITY 1203
#define SQL_COPT_SS_ATTACHDBFILENAME 1221
#define SQL_COPT_SS_ENCRYPT 1223
#define SQL_COPT_SS_TXN_ISOLATION 1227
#define SQL_COPT_SS_TRUST_SERVER_CERTIFICATE 1228
#define SQL_COPT_SS_SERVER_SPN 1229
#define SQL_COPT_SS_WARN_ON_CP_ERROR 1243
#define SQL_COPT_SS_APPLICATION_INTENT 1247
#define SQL_COPT_SS_MULTISUBNET_FAILOVER 1248
#define SQL_COPT_SS_TNIR 1249
#define SQL_COPT_SS_AUTHENTICATION 1255

namespace {

// A connection string with `extra` appended. Reuses the shared builder so the
// credential handling stays in one place.
SqlTString ConnStrWith(const std::string& extra) {
    return ODBCTestUtils::ToSqlTStr(
        ODBCTestUtils::ToNarrow(ODBCTestUtils::BuildConnectionString()) + extra);
}

SQLRETURN ConnectWith(SQLHDBC dbc, const std::string& extra) {
    SqlTString conn = ConnStrWith(extra);
    SQLTCHAR out[1024] = {};
    SQLSMALLINT out_len = 0;
    return SQLDriverConnect(dbc, nullptr, const_cast<SQLTCHAR*>(conn.c_str()),
                            static_cast<SQLSMALLINT>(conn.size()), out, 1024,
                            &out_len, SQL_DRIVER_NOPROMPT);
}

bool IsConnectRetryKeyword(std::string_view key) {
    while (!key.empty() &&
           std::isspace(static_cast<unsigned char>(key.front()))) {
        key.remove_prefix(1);
    }
    while (!key.empty() &&
           std::isspace(static_cast<unsigned char>(key.back()))) {
        key.remove_suffix(1);
    }

    auto equals_ignore_case = [key](std::string_view expected) {
        if (key.size() != expected.size()) return false;
        for (size_t i = 0; i < key.size(); ++i) {
            char actual = key[i];
            if (actual >= 'A' && actual <= 'Z') actual += 'a' - 'A';
            if (actual != expected[i]) return false;
        }
        return true;
    };
    return equals_ignore_case("connectretrycount") ||
           equals_ignore_case("connectretryinterval");
}

// Keep braced values intact while removing configured retry overrides.
std::string WithoutConnectRetryKeywords(std::string_view connstr) {
    std::string result;
    size_t start = 0;
    size_t equals = std::string_view::npos;
    bool in_braces = false;
    for (size_t i = 0; i <= connstr.size(); ++i) {
        if (i < connstr.size()) {
            if (in_braces) {
                if (connstr[i] == '}') {
                    if (i + 1 < connstr.size() && connstr[i + 1] == '}') {
                        ++i;
                    } else {
                        in_braces = false;
                    }
                }
                continue;
            }
            if (connstr[i] == '=' && equals == std::string_view::npos) {
                equals = i;
                in_braces = i + 1 < connstr.size() && connstr[i + 1] == '{';
            }
            if (connstr[i] != ';') continue;
        }

        if (equals == std::string_view::npos ||
            !IsConnectRetryKeyword(connstr.substr(start, equals - start))) {
            result.append(connstr.substr(start, i - start));
            if (i < connstr.size()) result.push_back(';');
        }
        start = i + 1;
        equals = std::string_view::npos;
    }
    return result;
}

SqlTString ConnectRetryConnStrWith(const std::string& extra) {
    const std::string base = WithoutConnectRetryKeywords(
        ODBCTestUtils::ToNarrow(ODBCTestUtils::BuildConnectionString()));
    return ODBCTestUtils::ToSqlTStr(extra + base);
}

TEST(ConnectRetryConnectionString, RemovesOverridesAndPreservesBracedValues) {
    EXPECT_EQ(
        "Server={host;ConnectRetryCount=5};Database=master;",
        WithoutConnectRetryKeywords(
            "Server={host;ConnectRetryCount=5};"
            "CONNECTRETRYCOUNT=7;ConnectRetryInterval=2;Database=master;"));
    EXPECT_EQ(
        "Server={a}};ConnectRetryInterval=5};Database=master;",
        WithoutConnectRetryKeywords(
            "Server={a}};ConnectRetryInterval=5};Database=master;"
            "ConnectRetryInterval=2"));
}

TEST(ConnectRetryConnectionString, TreatsBracesInPlainValuesAsLiteral) {
    EXPECT_EQ("APP=client{tag;",
              WithoutConnectRetryKeywords(
                  "APP=client{tag;ConnectRetryCount=7;ConnectRetryInterval=2;"));
    EXPECT_EQ("APP=client={tag;",
              WithoutConnectRetryKeywords(
                  "APP=client={tag;ConnectRetryCount=7;ConnectRetryInterval=2"));
}

SQLRETURN ConnectWithRetrySettings(SQLHDBC dbc, const std::string& extra) {
    const SqlTString conn = ConnectRetryConnStrWith(extra);
    SQLTCHAR out[1024] = {};
    SQLSMALLINT out_len = 0;
    return SQLDriverConnect(dbc, nullptr, const_cast<SQLTCHAR*>(conn.c_str()),
                            static_cast<SQLSMALLINT>(conn.size()), out, 1024,
                            &out_len, SQL_DRIVER_NOPROMPT);
}

// What the server says about this session, which is the only witness that an
// attribute actually reached the wire rather than merely being stored.
std::string EncryptOption(SQLHDBC dbc) {
    SQLHSTMT stmt = SQL_NULL_HSTMT;
    if (!SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_STMT, dbc, &stmt))) {
        return "(no statement)";
    }
    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT CONVERT(varchar(10), encrypt_option) "
        "FROM sys.dm_exec_connections WHERE session_id = @@SPID");
    std::string result = "(no row)";
    if (SQL_SUCCEEDED(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(sql.c_str()),
                                    SQL_NTS)) &&
        SQL_SUCCEEDED(SQLFetch(stmt))) {
        SQLTCHAR buf[32] = {};
        SQLLEN ind = 0;
        if (SQL_SUCCEEDED(SQLGetData(stmt, 1, SQL_C_TCHAR, buf, sizeof(buf),
                                     &ind))) {
            result = ODBCTestUtils::ToNarrow(SqlTString(buf));
        }
    }
    SQLFreeHandle(SQL_HANDLE_STMT, stmt);
    return result;
}

SQLUINTEGER GetVendorAttr(SQLHDBC dbc, SQLINTEGER attribute, SQLRETURN* rc) {
    SQLUINTEGER value = 0xDEAD;
    *rc = SQLGetConnectAttr(dbc, attribute, &value, SQL_IS_UINTEGER, nullptr);
    return value;
}

SQLRETURN SetVendorAttr(SQLHDBC dbc, SQLINTEGER attribute, SQLUINTEGER value) {
    return SQLSetConnectAttr(
        dbc, attribute, reinterpret_cast<SQLPOINTER>(
                            static_cast<std::uintptr_t>(value)),
        SQL_IS_UINTEGER);
}

template <typename Char>
void ExpectWideAttr(SQLHDBC dbc, SQLINTEGER attribute,
                    const std::basic_string<Char>& expected) {
    std::vector<SQLWCHAR> out(expected.size() + 1, static_cast<SQLWCHAR>(0xFFFF));
    SQLINTEGER bytes = -1;
    EXPECT_SQL_OK(SQLGetConnectAttrW(dbc, attribute, out.data(),
                                    static_cast<SQLINTEGER>(out.size() * sizeof(SQLWCHAR)), &bytes),
                  SQL_HANDLE_DBC, dbc);
    EXPECT_EQ(static_cast<SQLINTEGER>(expected.size() * sizeof(SQLWCHAR)), bytes);
    EXPECT_TRUE(std::equal(expected.begin(), expected.end(), out.begin()));
    EXPECT_EQ(0, out[expected.size()]);
}

using AttachPath = std::basic_string<SQLWCHAR>;

SQLRETURN SetAttachFile(SQLHDBC dbc, const AttachPath& path) {
    // unixODBC can defer reading a vendor attribute until SQLDriverConnect.
    // The caller owns the buffer. Include its wide NUL in the byte count so
    // the driver's unsuffixed replay recognizes wide input, including empty.
    return SQLSetConnectAttrW(dbc, SQL_COPT_SS_ATTACHDBFILENAME,
                             const_cast<SQLWCHAR*>(path.c_str()),
                             static_cast<SQLINTEGER>((path.size() + 1) * sizeof(SQLWCHAR)));
}

SQLRETURN ConnectWithAttachFile(SQLHDBC dbc, const AttachPath* keyword_path,
                                const std::string& database = {}) {
    const auto base = ODBCTestUtils::BuildConnectionString(false);
    const auto wide_base = ODBCTestUtils::ToSqlWStr(base);
    AttachPath conn(wide_base.begin(), wide_base.end());
    if (!database.empty()) {
        const auto segment = "Database=" + database + ";";
        conn.append(segment.begin(), segment.end());
    }
    if (keyword_path != nullptr) {
        const std::u16string key = u"AttachDBFileName={";
        conn.append(key.begin(), key.end());
        for (const auto unit : *keyword_path) {
            conn.push_back(unit);
            if (unit == u'}') conn.push_back(unit);
        }
        conn.push_back(u'}');
        conn.push_back(u';');
    }
    std::vector<SQLWCHAR> out(1024);
    SQLSMALLINT out_len = 0;
    return SQLDriverConnectW(dbc, nullptr, conn.data(), static_cast<SQLSMALLINT>(conn.size()),
                             out.data(), static_cast<SQLSMALLINT>(out.size()), &out_len,
                             SQL_DRIVER_NOPROMPT);
}

// Restore the detached files if the test fails before reconnecting, so the
// database guard can drop only the files it created.
struct RestoreDetachedDatabase {
    SQLHSTMT admin;
    AttachPath sql;
    bool detached = false;

    ~RestoreDetachedDatabase() {
        if (!detached) return;
        SQLFreeStmt(admin, SQL_CLOSE);
        EXPECT_SQL_OK(SQLExecDirectW(admin, sql.data(), SQL_NTS), SQL_HANDLE_STMT, admin);
        SQLFreeStmt(admin, SQL_CLOSE);
    }
};

// Connected readback reports the resolved value. Disconnected readback is not
// asserted: Driver Managers answer it with 08003 before calling the driver, so
// retention is covered by vendor_get_uses_effective_values_only_while_connected.
void CheckStringLoginAttribute(SQLHENV env, SQLINTEGER attribute,
                               const std::string& attr_value,
                               const std::string& keyword,
                               const std::string& keyword_value,
                               const std::string& default_value) {
    for (const auto& c : {std::pair{false, false}, std::pair{true, false},
                          std::pair{false, true}, std::pair{true, true}}) {
        const auto [set_attribute, set_keyword] = c;
        SCOPED_TRACE(testing::Message() << "attribute=" << set_attribute
                                       << " keyword=" << set_keyword);
        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env, &dbc)));
        std::vector<SQLWCHAR> input(attr_value.begin(), attr_value.end());
        input.push_back(0);
        const auto input_bytes = static_cast<SQLINTEGER>((input.size() - 1) * sizeof(SQLWCHAR));
        if (set_attribute) {
            EXPECT_SQL_OK(SQLSetConnectAttrW(dbc, attribute, input.data(), input_bytes),
                          SQL_HANDLE_DBC, dbc);
        }
        const SQLRETURN connected = ConnectWith(dbc, set_keyword ? keyword : "");
        EXPECT_SQL_OK(connected, SQL_HANDLE_DBC, dbc);
        if (SQL_SUCCEEDED(connected)) {
            const auto& expected =
                set_attribute ? attr_value : (set_keyword ? keyword_value : default_value);
            ExpectWideAttr(dbc, attribute, expected);
            EXPECT_EQ(SQL_ERROR, SQLSetConnectAttrW(dbc, attribute, input.data(), input_bytes));
            EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HY011");
            EXPECT_SQL_OK(SQLDisconnect(dbc), SQL_HANDLE_DBC, dbc);
        }
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

}  // namespace

TEST_F(AttributesTest, ServerSpnAttributeOutranksTheKeyword) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN() || !cfg.HasCredentials()) {
        GTEST_SKIP() << "Requires explicit SQL credentials; synthetic SPNs are not valid for integrated login";
    }
    CheckStringLoginAttribute(env_, SQL_COPT_SS_SERVER_SPN, "MSSQLSvc/attribute.example:1433",
                              "ServerSPN=MSSQLSvc/keyword.example:1433;",
                              "MSSQLSvc/keyword.example:1433", "");
}

TEST_F(AttributesTest, ApplicationIntentAttributeOutranksTheKeyword) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN()) {
        GTEST_SKIP() << "Requires a connection string without a preexisting ApplicationIntent";
    }
    CheckStringLoginAttribute(env_, SQL_COPT_SS_APPLICATION_INTENT, "rEaDoNlY",
                              "ApplicationIntent=ReadWrite;", "ReadWrite", "READWRITE");
}

TEST_F(AttributesTest, AuthenticationAttributeOutranksTheKeyword) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN() || !cfg.HasCredentials()) {
        GTEST_SKIP() << "Requires explicit SQL credentials";
    }
    constexpr SQLUINTEGER sql_password = 1;
    for (const auto& c : {std::pair{true, ""}, std::pair{false, "Authentication=SqlPassword;"},
                          std::pair{true, "Authentication=ActiveDirectoryPassword;"}}) {
        const auto [set_attribute, keyword] = c;
        SCOPED_TRACE(testing::Message() << "attribute=" << set_attribute << " keyword=" << keyword);
        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        if (set_attribute) {
            EXPECT_SQL_OK(SetVendorAttr(dbc, SQL_COPT_SS_AUTHENTICATION, sql_password), SQL_HANDLE_DBC, dbc);
        }
        const SQLRETURN connected = ConnectWith(dbc, keyword);
        EXPECT_SQL_OK(connected, SQL_HANDLE_DBC, dbc);
        if (SQL_SUCCEEDED(connected)) {
            SQLRETURN rc = SQL_ERROR;
            EXPECT_EQ(sql_password, GetVendorAttr(dbc, SQL_COPT_SS_AUTHENTICATION, &rc));
            EXPECT_SQL_OK(rc, SQL_HANDLE_DBC, dbc);
            EXPECT_EQ(SQL_ERROR, SetVendorAttr(dbc, SQL_COPT_SS_AUTHENTICATION, 0));
            EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HY011");
            SQLDisconnect(dbc);
        }
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

// -------------------------------------------------------------------
// Variations 75-76 - AttachDBFileName and SQL_COPT_SS_ATTACHDBFILENAME reach
// LOGIN7. A file the server cannot attach fails the login, which proves the
// path is sent rather than ignored; an explicit empty attribute suppresses the
// keyword, as in msodbcsql. (Driver Managers reject a NULL value with HY024
// before the driver sees it, so the empty string stands in for NULL here.)
// -------------------------------------------------------------------
TEST_F(AttributesTest, AttachDbFileNameReachesTheServer) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN()) {
        GTEST_SKIP() << "Requires the generated connection string, whose Database segment is dropped";
    }
    const std::string missing_ascii = "C:\\mssql_rs_ab52144_missing\\missing.mdf";
    const AttachPath missing(missing_ascii.begin(), missing_ascii.end());
    const AttachPath empty;
    struct Case {
        const char* name;
        const AttachPath* attribute;
        const AttachPath* keyword;
        bool succeeds;
    };
    for (const Case& c : {Case{"keyword", nullptr, &missing, false},
                          Case{"attribute", &missing, nullptr, false},
                          Case{"empty attribute over keyword", &empty, &missing, true}}) {
        SCOPED_TRACE(c.name);
        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        if (c.attribute != nullptr) {
            EXPECT_SQL_OK(SetAttachFile(dbc, *c.attribute), SQL_HANDLE_DBC, dbc);
        }
        const SQLRETURN connected = ConnectWithAttachFile(dbc, c.keyword);
        if (c.succeeds) {
            EXPECT_SQL_OK(connected, SQL_HANDLE_DBC, dbc);
            if (SQL_SUCCEEDED(connected)) {
                ExpectWideAttr(dbc, SQL_COPT_SS_ATTACHDBFILENAME, empty);
                SQLDisconnect(dbc);
            }
        } else {
            EXPECT_EQ(SQL_ERROR, connected);
            // 15350 is SQL Server's auto-named attach failure, not a local
            // connection-string or Driver Manager diagnostic.
            constexpr SQLINTEGER kAttachFailed = 15350;
            bool saw_attach_error = false;
            for (SQLSMALLINT record = 1; ; ++record) {
                SQLINTEGER native = 0;
                if (!SQL_SUCCEEDED(SQLGetDiagRecW(SQL_HANDLE_DBC, dbc, record, nullptr, &native,
                                                  nullptr, 0, nullptr))) {
                    break;
                }
                if (native == kAttachFailed) {
                    saw_attach_error = true;
                    break;
                }
            }
            EXPECT_TRUE(saw_attach_error) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
            if (SQL_SUCCEEDED(connected)) {
                SQLDisconnect(dbc);
            }
        }
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

TEST_F(AttributesTest, AttachDbFileNameAttributeOutranksTheKeyword) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN()) {
        GTEST_SKIP() << "Requires generated DSN-less settings to select the new database";
    }
    if (ScalarString("SELECT CASE WHEN IS_SRVROLEMEMBER('sysadmin') = 1 "
                     "OR IS_SRVROLEMEMBER('dbcreator') = 1 THEN 'yes' ELSE 'no' END") != "yes") {
        GTEST_SKIP() << "Requires sysadmin or dbcreator to create and attach a private database";
    }

    AccessModeDatabase database(stmt_, "odbc_attach_");
    const std::string name = "[" + database.name + "]";
    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "USE [master]"), SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "CREATE DATABASE " + name), SQL_HANDLE_STMT, stmt_);
    database.created = true;
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "CREATE TABLE " + name + ".dbo.attach_probe (n int)"),
                  SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "INSERT INTO " + name + ".dbo.attach_probe VALUES (42)"),
                  SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "SELECT physical_name FROM " + name +
                                   ".sys.database_files WHERE file_id = 1"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLWCHAR file[4097] = {};
    SQLLEN bytes = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR, file, sizeof(file), &bytes));
    ASSERT_GT(bytes, 0);
    ASSERT_LT(static_cast<size_t>(bytes), sizeof(file));
    const AttachPath path(file, static_cast<size_t>(bytes) / sizeof(SQLWCHAR));
    SQLFreeStmt(stmt_, SQL_CLOSE);

    const std::string restore_prefix = "CREATE DATABASE " + name + " ON (FILENAME=N'";
    AttachPath restore_sql(restore_prefix.begin(), restore_prefix.end());
    for (const auto unit : path) {
        restore_sql.push_back(unit);
        if (unit == u'\'') restore_sql.push_back(unit);
    }
    const std::string restore_suffix = "') FOR ATTACH";
    restore_sql.append(restore_suffix.begin(), restore_suffix.end());
    RestoreDetachedDatabase restore{stmt_, std::move(restore_sql)};

    const std::string missing_ascii = "C:\\mssql_rs_ab52144_missing\\missing.mdf";
    const AttachPath missing(missing_ascii.begin(), missing_ascii.end());
    for (const bool set_attribute : {false, true}) {
        SCOPED_TRACE(testing::Message() << "attribute=" << set_attribute);
        ASSERT_SQL_OK(ExecAccessModeSql(stmt_, "EXEC master.dbo.sp_detach_db N'" + database.name + "'"),
                      SQL_HANDLE_STMT, stmt_);
        restore.detached = true;
        SQLFreeStmt(stmt_, SQL_CLOSE);

        AccessModeConnection connection;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &connection.dbc)));
        const auto dbc = connection.dbc;
        if (set_attribute) {
            ASSERT_SQL_OK(SetAttachFile(dbc, path), SQL_HANDLE_DBC, dbc);
        }
        const SQLRETURN connected =
            ConnectWithAttachFile(dbc, set_attribute ? &missing : &path, database.name);
        if (SQL_SUCCEEDED(connected)) {
            restore.detached = false;
        }
        ASSERT_SQL_OK(connected, SQL_HANDLE_DBC, dbc);
        ExpectWideAttr(dbc, SQL_COPT_SS_ATTACHDBFILENAME, path);
        EXPECT_EQ(SQL_ERROR, SetAttachFile(dbc, path));
        EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HY011");

        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_STMT, dbc, &connection.stmt)));
        ASSERT_SQL_OK(ExecAccessModeSql(connection.stmt, "SELECT n FROM dbo.attach_probe"),
                      SQL_HANDLE_STMT, connection.stmt);
        ASSERT_SQL_OK(SQLFetch(connection.stmt), SQL_HANDLE_STMT, connection.stmt);
        SQLINTEGER value = 0;
        ASSERT_SQL_OK(SQLGetData(connection.stmt, 1, SQL_C_SLONG, &value, sizeof(value), nullptr),
                      SQL_HANDLE_STMT, connection.stmt);
        EXPECT_EQ(42, value);
    }
}

// -------------------------------------------------------------------
// Variation 59 - SQL_COPT_SS_ENCRYPT outranks the Encrypt keyword in both
// directions. The getter pins both outcomes, while sys.dm_exec_connections
// proves the setting reached the wire when the server permits encryption off.
// -------------------------------------------------------------------
TEST_F(AttributesTest, EncryptAttributeOutranksTheKeyword) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (!cfg.Encrypt().empty()) {
        GTEST_SKIP() << "ODBC_TEST_ENCRYPT would add a competing keyword";
    }

    SQLHDBC probe = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &probe)));
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(probe, "Encrypt=no;")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, probe);

    const std::string baseline = EncryptOption(probe);
    ASSERT_TRUE(baseline == "TRUE" || baseline == "FALSE") << baseline;
    SQLRETURN probe_rc = SQL_ERROR;
    EXPECT_EQ(baseline == "TRUE" ? 1u : 0u,
              GetVendorAttr(probe, SQL_COPT_SS_ENCRYPT, &probe_rc));
    EXPECT_TRUE(SQL_SUCCEEDED(probe_rc));
    SQLDisconnect(probe);
    SQLFreeHandle(SQL_HANDLE_DBC, probe);

    if (baseline == "TRUE") {
        GTEST_SKIP() << "the server forces encryption, so neither precedence "
                        "direction is observable on the wire";
    }

    struct Case {
        const char* keyword;
        SQLUINTEGER attr;
        const char* expected;
    };
    // The keyword and the attribute always disagree, so whichever wins is
    // unambiguous.
    const Case cases[] = {
        {"Encrypt=no;", 1, "TRUE"},
        {"Encrypt=yes;", 0, "FALSE"},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(std::string(c.keyword) + " attr=" + std::to_string(c.attr));

        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        EXPECT_TRUE(SQL_SUCCEEDED(SetVendorAttr(dbc, SQL_COPT_SS_ENCRYPT, c.attr)));

        ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, c.keyword)))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

        SQLRETURN rc = SQL_ERROR;
        EXPECT_EQ(c.attr, GetVendorAttr(dbc, SQL_COPT_SS_ENCRYPT, &rc));
        EXPECT_TRUE(SQL_SUCCEEDED(rc));

        EXPECT_EQ(c.expected, EncryptOption(dbc));

        SQLDisconnect(dbc);
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

// -------------------------------------------------------------------
// Variation 60 - an out-of-range SQL_COPT_SS_ENCRYPT value is normalized, not
// rejected. msodbcsql connects encrypted for 3, 7 and -1, and reading the
// attribute back afterwards returns 1 rather than the value that was set, so
// the driver reports the effective setting.
// -------------------------------------------------------------------
TEST_F(AttributesTest, OutOfRangeEncryptValueNormalizesToOn) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (!cfg.Encrypt().empty()) {
        GTEST_SKIP() << "ODBC_TEST_ENCRYPT would add a competing keyword";
    }

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    EXPECT_TRUE(SQL_SUCCEEDED(SetVendorAttr(dbc, SQL_COPT_SS_ENCRYPT, 7)))
        << "an out-of-range value is accepted, not HY024";

    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
    EXPECT_EQ("TRUE", EncryptOption(dbc));

    SQLRETURN rc = SQL_ERROR;
    EXPECT_EQ(1u, GetVendorAttr(dbc, SQL_COPT_SS_ENCRYPT, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    SQLDisconnect(dbc);
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// -------------------------------------------------------------------
// Variation 61 - each selects something the handshake fixes: the transport,
// the certificate policy, the credential, or how the TCP connect walks the
// server's addresses. A late set could never apply, and both drivers reject
// it with HY011 rather than accepting it and silently doing nothing.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorConnectionAttributesAreRejectedAfterConnect) {
    for (SQLINTEGER attribute : {SQL_COPT_SS_ENCRYPT,
                                 SQL_COPT_SS_TRUST_SERVER_CERTIFICATE,
                                 SQL_COPT_SS_INTEGRATED_SECURITY,
                                 SQL_COPT_SS_MULTISUBNET_FAILOVER,
                                 SQL_COPT_SS_TNIR}) {
        SCOPED_TRACE(attribute);

        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "")))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

        EXPECT_FALSE(SQL_SUCCEEDED(SetVendorAttr(dbc, attribute, 1)));
        EXPECT_NE(std::string::npos,
                  ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc)
                      .find("HY011"));

        SQLDisconnect(dbc);
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

// -------------------------------------------------------------------
// Variation 62 - with no attribute set at all, a get still reports the
// connection's negotiated setting, sourced from the keyword and server. This
// is not an echo of a stored value: a server that forces TLS turns
// `Encrypt=no` into an effective value of 1.
// -------------------------------------------------------------------
TEST_F(AttributesTest, VendorAttributeGetReportsTheEffectiveSetting) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (!cfg.Encrypt().empty()) {
        GTEST_SKIP() << "ODBC_TEST_ENCRYPT would add a competing keyword";
    }

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "Encrypt=no;")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

    const std::string wire_setting = EncryptOption(dbc);
    ASSERT_TRUE(wire_setting == "TRUE" || wire_setting == "FALSE")
        << wire_setting;
    const SQLUINTEGER expected_encrypt =
        wire_setting == "TRUE" ? 1u : 0u;
    const bool trust_requested =
        cfg.TrustCert() == "Yes" || cfg.TrustCert() == "yes";

    SQLRETURN rc = SQL_ERROR;
    EXPECT_EQ(expected_encrypt,
              GetVendorAttr(dbc, SQL_COPT_SS_ENCRYPT, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    EXPECT_EQ(expected_encrypt != 0 && trust_requested ? 1u : 0u,
              GetVendorAttr(dbc, SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    const SQLUINTEGER expected_integrated = cfg.HasCredentials() ? 0u : 1u;
    EXPECT_EQ(expected_integrated,
              GetVendorAttr(dbc, SQL_COPT_SS_INTEGRATED_SECURITY, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    SQLDisconnect(dbc);
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);

    // With encryption requested on, the same trust keyword reads back as on.
    if (!trust_requested) {
        return;
    }
    SQLHDBC encrypted = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &encrypted)));
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(encrypted, "Encrypt=yes;")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, encrypted);

    EXPECT_EQ("TRUE", EncryptOption(encrypted));
    EXPECT_EQ(1u, GetVendorAttr(encrypted, SQL_COPT_SS_ENCRYPT, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(1u,
              GetVendorAttr(encrypted, SQL_COPT_SS_TRUST_SERVER_CERTIFICATE, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));

    SQLDisconnect(encrypted);
    SQLFreeHandle(SQL_HANDLE_DBC, encrypted);
}

// -------------------------------------------------------------------
// Variation 63 - explicit MSF values and attribute precedence agree.
// The inherited default differs (parity-deviations entry 34). TNIR Disabled
// is not an MSF opt-out in either driver.
// -------------------------------------------------------------------
ODBC_TEST_F(AttributesTest, MultiSubnetFailoverReportsTheEffectiveSetting) {
    const auto& cfg = ODBCTestConfig::Instance();
    if (cfg.HasConnStr() || cfg.HasDSN() || cfg.Server().empty()) {
        GTEST_SKIP() << "Requires ODBC_TEST_SERVER to select an explicit TCP endpoint";
    }
    std::string server = cfg.Server();
    if (server.find(',') == std::string::npos) {
        if (server.find('\\') != std::string::npos) {
            GTEST_SKIP() << "MSF requires an explicit TCP port for a named instance";
        }
        server += ",1433";
    }
    // Address outranks Server; an explicit port avoids the local Windows
    // shared-memory exemption without changing the inherited MSF value.
    const std::string tcp_address = "Address=" + server + ";";
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool comparing_msodbcsql = target && std::string(target) == "msodbcsql";
    constexpr SQLUINTEGER kUnset = 0xFFFFFFFFu;
    struct Case {
        const char* keyword;
        SQLUINTEGER attr;
        SQLUINTEGER expected_msf;
    };
    const Case cases[] = {
        {"", kUnset, comparing_msodbcsql ? 0u : 1u},
        {"MultiSubnetFailover=No;", kUnset, 0},
        {"MultiSubnetFailover=Yes;", kUnset, 1},
        {"MultiSubnetFailover=Yes;", 0, 0},
        {"MultiSubnetFailover=No;", 1, 1},
        {"TransparentNetworkIPResolution=Disabled;", kUnset,
         comparing_msodbcsql ? 0u : 1u},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(std::string(c.keyword) + " attr=" +
                     (c.attr == kUnset ? std::string("unset")
                                       : std::to_string(c.attr)));

        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        if (c.attr != kUnset) {
            EXPECT_TRUE(
                SQL_SUCCEEDED(SetVendorAttr(dbc, SQL_COPT_SS_MULTISUBNET_FAILOVER,
                                           c.attr)));
        }
        ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, tcp_address + c.keyword)))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

        SQLRETURN rc = SQL_ERROR;
        EXPECT_EQ(c.expected_msf,
                  GetVendorAttr(dbc, SQL_COPT_SS_MULTISUBNET_FAILOVER, &rc));
        EXPECT_TRUE(SQL_SUCCEEDED(rc));

        SQLDisconnect(dbc);
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

// -------------------------------------------------------------------
// Variation 64 - TNIR is deliberately omitted (parity-deviations entry 35).
// OFF is accepted for compatibility; ON is HYC00 rather than silently ignored.
// -------------------------------------------------------------------
ODBC_TEST_F(AttributesTest, TnirOffIsAcceptedAndOnIsUnsupported) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool comparing_msodbcsql = target && std::string(target) == "msodbcsql";

    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    // The DM can cache pre-connect setters even after SQLDisconnect.
    // Exercise OFF through connect; direct exported-API tests pin ON's HYC00.
    EXPECT_TRUE(SQL_SUCCEEDED(SetVendorAttr(dbc, SQL_COPT_SS_TNIR, 0)));
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "MultiSubnetFailover=Yes;")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
    SQLRETURN rc = SQL_ERROR;
    EXPECT_EQ(0u, GetVendorAttr(dbc, SQL_COPT_SS_TNIR, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_EQ(1u, GetVendorAttr(dbc, SQL_COPT_SS_MULTISUBNET_FAILOVER, &rc));
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    EXPECT_TRUE(SQL_SUCCEEDED(SQLDisconnect(dbc)));
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);

    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    rc = ConnectWith(dbc, "TransparentNetworkIPResolution=Enabled;");
    if (comparing_msodbcsql) {
        EXPECT_TRUE(SQL_SUCCEEDED(rc))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
        SQLDisconnect(dbc);
    } else {
        EXPECT_EQ(SQL_ERROR, rc);
        EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HYC00");
    }
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// -------------------------------------------------------------------
// Variation 65 - the connection-attribute twin of variation 55: a
// successful integer get writes the value's four-byte width into
// StringLength. msodbcsql does for every one of these (GetParamValue and
// the getter's shared tail, sqlcmisc.cpp); GetVendorAttr passes a null
// length, so the variations above cannot see it.
// -------------------------------------------------------------------
ODBC_TEST_F(AttributesTest, ConnectionIntegerGetsReportTheValueWidth) {
    const SQLINTEGER attributes[] = {
        SQL_ATTR_ACCESS_MODE,
        SQL_ATTR_AUTOCOMMIT,
        SQL_ATTR_CONNECTION_TIMEOUT,
        SQL_ATTR_PACKET_SIZE,
        SQL_ATTR_TXN_ISOLATION,
        SQL_COPT_SS_TXN_ISOLATION,
        SQL_COPT_SS_WARN_ON_CP_ERROR,
        SQL_COPT_SS_ENCRYPT,
        SQL_COPT_SS_TRUST_SERVER_CERTIFICATE,
        SQL_COPT_SS_INTEGRATED_SECURITY,
        SQL_COPT_SS_MULTISUBNET_FAILOVER,
        SQL_COPT_SS_TNIR,
    };

    for (SQLINTEGER attribute : attributes) {
        SCOPED_TRACE(attribute);
        SQLUINTEGER value = 0;
        SQLINTEGER written = -1;
        EXPECT_SQL_OK(
            SQLGetConnectAttr(dbc_, attribute, &value, sizeof(value), &written),
            SQL_HANDLE_DBC, dbc_);
        EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLUINTEGER)), written);
    }
}

// ===========================================================================
// SQL_COPT_SS_USER_DATA (AB#52142)
//
// An opaque pointer-sized cookie the driver stores without validation and
// never interprets. msodbcsql's getter copies it out as a UDWORD
// (sqlcmisc.cpp), so a 64-bit caller reads back only the low 32 bits and a
// StringLength of 4, and the rest of its buffer is left untouched.
// ===========================================================================

#define SQL_COPT_SS_USER_DATA 1205

namespace {

std::uintptr_t ReadUserData(SQLHDBC dbc, SQLINTEGER* written) {
    // Prefilled so a get that writes only four bytes is distinguishable from
    // one that writes the whole pointer.
    std::uintptr_t value = 0;
    std::memset(&value, 0xA5, sizeof(value));
    EXPECT_SQL_OK(SQLGetConnectAttr(dbc, SQL_COPT_SS_USER_DATA, &value,
                                    sizeof(value), written),
                  SQL_HANDLE_DBC, dbc);
    return value;
}

std::uintptr_t LowWordOverFill(std::uintptr_t value) {
    std::uintptr_t expected = 0;
    std::memset(&expected, 0xA5, sizeof(expected));
    const auto low = static_cast<SQLUINTEGER>(value);
    std::memcpy(&expected, &low, sizeof(low));
    return expected;
}

}  // namespace

// -------------------------------------------------------------------
// Variation 66 - the default is SQL_UD_NOTSET (null), and a set on an open
// connection reads back truncated to its low 32 bits with StringLength 4.
// -------------------------------------------------------------------
ODBC_TEST_F(AttributesTest, UserDataReadsBackItsLow32Bits) {
    SQLINTEGER written = -1;
    EXPECT_EQ(LowWordOverFill(0), ReadUserData(dbc_, &written));
    EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLUINTEGER)), written);

    const std::uintptr_t cookie =
        sizeof(std::uintptr_t) == 8
            ? static_cast<std::uintptr_t>(0x123456789ABCDEF0ull)
            : static_cast<std::uintptr_t>(0x9ABCDEF0u);
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_COPT_SS_USER_DATA,
                                    reinterpret_cast<SQLPOINTER>(cookie), 0),
                  SQL_HANDLE_DBC, dbc_);

    written = -1;
    EXPECT_EQ(LowWordOverFill(cookie), ReadUserData(dbc_, &written));
    EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLUINTEGER)), written);

    // Null outputs are accepted.
    EXPECT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_COPT_SS_USER_DATA, nullptr, 0,
                                    nullptr),
                  SQL_HANDLE_DBC, dbc_);
}

// -------------------------------------------------------------------
// Variation 67 - a pre-connect set is visible once connected. The reconnect
// check is limited to Windows, whose Driver Manager retains the driver's DBC
// across SQLDisconnect. unixODBC frees that driver handle on disconnect, so a
// new driver DBC cannot retain the old handle's cookie; the driver-level
// SQLDisconnect persistence is tested directly in Rust.
// -------------------------------------------------------------------
ODBC_TEST_F(AttributesTest, UserDataSurvivesDisconnect) {
    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc, SQL_COPT_SS_USER_DATA,
                                    reinterpret_cast<SQLPOINTER>(
                                        static_cast<std::uintptr_t>(0x1111u)),
                                    0),
                  SQL_HANDLE_DBC, dbc);
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

    SQLINTEGER written = -1;
    EXPECT_EQ(LowWordOverFill(0x1111u), ReadUserData(dbc, &written));

    ASSERT_SQL_OK(SQLSetConnectAttr(dbc, SQL_COPT_SS_USER_DATA,
                                    reinterpret_cast<SQLPOINTER>(
                                        static_cast<std::uintptr_t>(0x2222u)),
                                    0),
                  SQL_HANDLE_DBC, dbc);
    EXPECT_EQ(LowWordOverFill(0x2222u), ReadUserData(dbc, &written));
    EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLUINTEGER)), written);
    EXPECT_TRUE(SQL_SUCCEEDED(SQLDisconnect(dbc)));
#if defined(_WIN32)
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

    EXPECT_EQ(LowWordOverFill(0x2222u), ReadUserData(dbc, &written));
    EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(SQLUINTEGER)), written);

    SQLDisconnect(dbc);
#endif
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// ===========================================================================
// Connection resiliency getters (SQL_COPT_SS_CONNECT_RETRY_*).
//
// Both are get-only and describe the live connection, so msodbcsql answers
// 08003 without one (sqlcmisc.cpp). The value is written as a SQLSMALLINT, and
// StringLength reports 2, whatever buffer length the caller passed. The count
// is the `ConnectRetryCount` keyword (default 1) unless the server declined
// session recovery, in which case it reads 0. The interval is the
// `ConnectRetryInterval` keyword (default 10) either way.
// ===========================================================================

#define SQL_COPT_SS_CONNECT_RETRY_COUNT 1234
#define SQL_COPT_SS_CONNECT_RETRY_INTERVAL 1235

namespace {

// Reads a retry attribute into a SQLULEN pre-filled with ones, so the caller
// can see exactly how many bytes the driver wrote.
SQLULEN GetRetryAttr(SQLHDBC dbc, SQLINTEGER attribute, SQLRETURN* rc,
                     SQLINTEGER* written) {
    SQLULEN value = ~static_cast<SQLULEN>(0);
    *written = -1;
    *rc = SQLGetConnectAttr(dbc, attribute, &value, sizeof(value), written);
    return value;
}

constexpr SQLULEN kHighFill = ~static_cast<SQLULEN>(0xFFFF);

}  // namespace

// -------------------------------------------------------------------
// Variation 68 - the retry getters report the keyword values (or the
// defaults) as a 16-bit value with StringLength 2. Only the low two bytes of
// a SQLULEN buffer change.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectRetryGettersReportTheKeywordValues) {
    struct Case {
        const char* keywords;
        SQLULEN count;
        SQLULEN interval;
    };
    const Case cases[] = {
        {"", 1, 10},
        {"ConnectRetryCount=3;ConnectRetryInterval=20;", 3, 20},
        {"ConnectRetryCount=255;ConnectRetryInterval=60;", 255, 60},
        {"ConnectRetryCount=0;ConnectRetryInterval=1;", 0, 1},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.keywords);

        SQLHDBC dbc = SQL_NULL_HDBC;
        ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
        ASSERT_TRUE(SQL_SUCCEEDED(ConnectWithRetrySettings(dbc, c.keywords)))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);

        SQLRETURN rc = SQL_ERROR;
        SQLINTEGER written = 0;
        const SQLULEN count =
            GetRetryAttr(dbc, SQL_COPT_SS_CONNECT_RETRY_COUNT, &rc, &written);
        EXPECT_EQ(SQL_SUCCESS, rc);
        EXPECT_EQ(2, written);
        EXPECT_EQ(kHighFill, count & kHighFill) << "wrote past two bytes";
        // Every server this suite targets acknowledges session recovery, so
        // the count is not zeroed here.
        EXPECT_EQ(c.count, count & 0xFFFF);

        const SQLULEN interval =
            GetRetryAttr(dbc, SQL_COPT_SS_CONNECT_RETRY_INTERVAL, &rc, &written);
        EXPECT_EQ(SQL_SUCCESS, rc);
        EXPECT_EQ(2, written);
        EXPECT_EQ(kHighFill, interval & kHighFill) << "wrote past two bytes";
        EXPECT_EQ(c.interval, interval & 0xFFFF);

        SQLDisconnect(dbc);
        SQLFreeHandle(SQL_HANDLE_DBC, dbc);
    }
}

// -------------------------------------------------------------------
// Variation 69 - without a live connection the getters fail with 08003, both
// before the first connect and after SQLDisconnect on a reusable handle.
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectRetryGettersRequireAConnection) {
    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));

    auto expect_not_connected = [&](const char* when) {
        SCOPED_TRACE(when);
        for (SQLINTEGER attribute : {SQL_COPT_SS_CONNECT_RETRY_COUNT,
                                     SQL_COPT_SS_CONNECT_RETRY_INTERVAL}) {
            SCOPED_TRACE(attribute);
            SQLRETURN rc = SQL_SUCCESS;
            SQLINTEGER written = 0;
            GetRetryAttr(dbc, attribute, &rc, &written);
            EXPECT_EQ(SQL_ERROR, rc);
            EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "08003");
        }
    };

    expect_not_connected("before connect");

    ASSERT_TRUE(SQL_SUCCEEDED(
        ConnectWithRetrySettings(dbc, "ConnectRetryCount=2;")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
    SQLRETURN rc = SQL_ERROR;
    SQLINTEGER written = 0;
    EXPECT_EQ(2u, GetRetryAttr(dbc, SQL_COPT_SS_CONNECT_RETRY_COUNT, &rc,
                               &written) & 0xFFFF);
    EXPECT_EQ(SQL_SUCCESS, rc);
    ASSERT_TRUE(SQL_SUCCEEDED(SQLDisconnect(dbc)));

    expect_not_connected("after disconnect");

    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

// -------------------------------------------------------------------
// Variation 70 - the retry attributes are get-only. Setting either one on a
// live connection fails with HY092; the keywords are the only way to
// configure them. (Before connect the Driver Manager may cache driver-specific
// attributes rather than forwarding them, so that case is unit-tested.)
// -------------------------------------------------------------------
TEST_F(AttributesTest, ConnectRetryAttributesAreNotSettable) {
    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_TRUE(SQL_SUCCEEDED(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc)));
    ASSERT_TRUE(SQL_SUCCEEDED(ConnectWith(dbc, "")))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
    for (SQLINTEGER attribute : {SQL_COPT_SS_CONNECT_RETRY_COUNT,
                                 SQL_COPT_SS_CONNECT_RETRY_INTERVAL}) {
        SCOPED_TRACE(attribute);
        EXPECT_EQ(SQL_ERROR, SetVendorAttr(dbc, attribute, 5));
        EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc, "HY092");
    }

    SQLDisconnect(dbc);
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
}

ODBC_TEST_F(AttributesTest, SpidGetterMatchesServerSession) {
    constexpr SQLINTEGER kSpidAttr = 1401;

    SQLUINTEGER spid[2] = {0, 0xDEADBEEF};
    SQLINTEGER length = -1;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, kSpidAttr, spid, 0, &length),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(4, length);
    EXPECT_EQ(0xDEADBEEFu, spid[1]);

    length = -1;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, kSpidAttr, nullptr, 0, &length),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(4, length);
    EXPECT_EQ(SQL_ERROR, SetVendorAttr(dbc_, kSpidAttr, 42));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY092");

    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT @@SPID FROM (VALUES (1), (2)) AS rows(n)");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, sql.data(), SQL_NTS), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLUINTEGER expected = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_ULONG, &expected, sizeof(expected), nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(expected, spid[0]);

    SQLUINTEGER while_fetching = 0;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, kSpidAttr, &while_fetching, sizeof(while_fetching),
                                   nullptr), SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(expected, while_fetching);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
}
