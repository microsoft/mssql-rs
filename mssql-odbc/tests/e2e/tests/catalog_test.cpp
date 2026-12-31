// Copyright (c) Microsoft Corporation. All rights reserved.
// catalog_test.cpp  –  E2E tests for the ODBC catalog functions: SQLTables,
// SQLColumns, SQLPrimaryKeys, SQLForeignKeys, SQLSpecialColumns,
// SQLStatistics, SQLProcedures.
//
// Tests that require a live SQL Server are gated by ODBCTestConfig::HasConnection().

#include "odbc_test_fixture.h"

#include <cstdint>
#include <cstdio>
#include <iterator>
#include <random>
#include <string>
#include <vector>

namespace {

std::basic_string<SQLWCHAR> ToSqlWString(const std::u16string& value) {
    return {value.begin(), value.end()};
}

std::u16string FromSqlWString(const SQLWCHAR* value, size_t capacity) {
    std::u16string result;
    for (size_t i = 0; i < capacity && value[i] != 0; ++i) {
        result.push_back(static_cast<char16_t>(value[i]));
    }
    return result;
}

SQLRETURN ExecDirectW(SQLHSTMT stmt, const std::u16string& sql) {
    std::basic_string<SQLWCHAR> wide_sql = ToSqlWString(sql);
    return SQLExecDirectW(stmt, wide_sql.data(), SQL_NTS);
}

// Reads a column's name via SQLDescribeCol and returns it as a narrow string.
std::string DescribeColName(SQLHSTMT stmt, SQLUSMALLINT column) {
    SQLTCHAR name[128] = {};
    SQLSMALLINT nameLen = 0;
    SQLSMALLINT dataType = 0;
    SQLULEN columnSize = 0;
    SQLSMALLINT decimalDigits = 0;
    SQLSMALLINT nullable = 0;
    SQLRETURN rc = SQLDescribeCol(stmt, column, name,
                                  static_cast<SQLSMALLINT>(sizeof(name) / sizeof(SQLTCHAR)),
                                  &nameLen, &dataType, &columnSize, &decimalDigits, &nullable);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    return ODBCTestUtils::ToNarrow(SqlTString(name));
}

// Reads a column's Nullable flag via SQLDescribeCol (SQL_NO_NULLS /
// SQL_NULLABLE / SQL_NULLABLE_UNKNOWN), exercising the same SQLDescribeCol
// call as DescribeColName so ClearNullable coverage doesn't need a second
// round trip.
SQLSMALLINT DescribeColNullable(SQLHSTMT stmt, SQLUSMALLINT column) {
    SQLTCHAR name[128] = {};
    SQLSMALLINT nameLen = 0;
    SQLSMALLINT dataType = 0;
    SQLULEN columnSize = 0;
    SQLSMALLINT decimalDigits = 0;
    SQLSMALLINT nullable = 0;
    SQLRETURN rc = SQLDescribeCol(stmt, column, name,
                                  static_cast<SQLSMALLINT>(sizeof(name) / sizeof(SQLTCHAR)),
                                  &nameLen, &dataType, &columnSize, &decimalDigits, &nullable);
    EXPECT_TRUE(SQL_SUCCEEDED(rc));
    return nullable;
}

// Drains a cursor to completion and returns the number of rows fetched.
int DrainRows(SQLHSTMT stmt) {
    int rows = 0;
    SQLRETURN rc;
    while ((rc = SQLFetch(stmt)) == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO) {
        ++rows;
    }
    EXPECT_EQ(SQL_NO_DATA, rc);
    return rows;
}

// A per-process random suffix appended to the catalog tests' fixture table
// names. These are permanent tables (unlike every other e2e test file's
// #temp tables — sp_tables et al. would report mangled names for a temp
// table), dropped and recreated in SetUp/TearDown, so two concurrent runs
// against the same database (two CI legs, or a developer running locally
// alongside CI) would otherwise delete each other's fixtures mid-test.
// Memoized in a function-local static so every call within one process
// shares the same suffix.
const std::string& UniqueSuffix() {
    static const std::string suffix = [] {
        std::random_device rd;
        std::mt19937_64 gen(rd());
        std::uniform_int_distribution<uint64_t> dist;
        char buf[17] = {};
        std::snprintf(buf, sizeof(buf), "%016llx", static_cast<unsigned long long>(dist(gen)));
        return std::string(buf);
    }();
    return suffix;
}

} // namespace

// ===================================================================
// Tests that don't need a server connection
// ===================================================================

TEST(CatalogTest, TablesNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLTables(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0, nullptr, 0));
}

TEST(CatalogTest, ColumnsNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLColumns(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0, nullptr, 0));
}

TEST(CatalogTest, PrimaryKeysNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLPrimaryKeys(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0));
}

TEST(CatalogTest, ForeignKeysNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLForeignKeys(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0, nullptr, 0,
                              nullptr, 0, nullptr, 0));
}

TEST(CatalogTest, StatisticsNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLStatistics(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0, SQL_INDEX_ALL,
                            SQL_QUICK));
}

TEST(CatalogTest, SpecialColumnsNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLSpecialColumns(SQL_NULL_HSTMT, SQL_BEST_ROWID, nullptr, 0, nullptr, 0, nullptr, 0,
                                SQL_SCOPE_CURROW, SQL_NO_NULLS));
}

TEST(CatalogTest, ProceduresNullHandle) {
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLProcedures(SQL_NULL_HSTMT, nullptr, 0, nullptr, 0, nullptr, 0));
}

// ===================================================================
// Tests that require a live SQL Server
// ===================================================================

class CatalogLiveTest : public ODBCTest {
protected:
    virtual SQLUINTEGER OdbcVersion() const { return SQL_OV_ODBC3_80; }

    // Permanent tables (unlike other e2e files' #temp tables — catalog
    // functions need a table sp_tables et al. can actually report by name).
    // A per-process suffix (UniqueSuffix() above) keeps them collision-free
    // between concurrent runs against the same database.
    static inline const std::string kParentTable = "odbc_e2e_catalog_parent_" + UniqueSuffix();
    static inline const std::string kChildTable = "odbc_e2e_catalog_child_" + UniqueSuffix();

    // Name of a throwaway database created by a single test (currently only
    // TablesFindsCreatedTableInEscapedCatalogName). Tracked here rather than
    // dropped inline at the end of that test so an assertion failure
    // (ASSERT_* returns early) still gets it cleaned up in TearDown().
    std::string pending_db_to_drop_;

    // Extra throwaway tables (beyond kParentTable/kChildTable) a single test
    // creates and wants dropped in TearDown() regardless of how the test
    // exits, same rationale as pending_db_to_drop_.
    std::vector<std::string> pending_tables_to_drop_;
    std::vector<std::u16string> pending_unicode_tables_to_drop_;

    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        ASSERT_SQL_OK(SQLSetEnvAttr(env_, SQL_ATTR_ODBC_VERSION,
                                    reinterpret_cast<SQLPOINTER>(OdbcVersion()), 0),
                      SQL_HANDLE_ENV, env_);
        Connect();
        DropTestTables();
        ExecDirect(
            "CREATE TABLE " + kParentTable +
            " ("
            "  id INT NOT NULL PRIMARY KEY,"
            "  name VARCHAR(50) NOT NULL,"
            "  note VARCHAR(50) NULL"
            ")");
        ExecDirect("CREATE UNIQUE INDEX ix_" + kParentTable + "_name ON " + kParentTable +
                   "(name)");
        ExecDirect(
            "CREATE TABLE " + kChildTable +
            " ("
            "  id INT NOT NULL PRIMARY KEY,"
            "  parent_id INT NOT NULL REFERENCES " +
            kParentTable + "(id)"
            ")");
    }

    void TearDown() override {
        if (dbc_ != SQL_NULL_HDBC) {
            DropTestTables();
            for (const auto& table : pending_tables_to_drop_) {
                ExecDirectIgnoreError("DROP TABLE IF EXISTS " + table);
            }
            for (const auto& table : pending_unicode_tables_to_drop_) {
                ExecDirectW(stmt_, u"DROP TABLE IF EXISTS [" + table + u"]");
            }
            if (!pending_db_to_drop_.empty()) {
                ExecDirectIgnoreError("DROP DATABASE IF EXISTS " + pending_db_to_drop_);
            }
        }
        ODBCTest::TearDown();
    }

    void DropTestTables() {
        ExecDirectIgnoreError("DROP TABLE IF EXISTS " + kChildTable);
        ExecDirectIgnoreError("DROP TABLE IF EXISTS " + kParentTable);
    }
};

class CatalogOdbcVersionLiveTest
    : public CatalogLiveTest,
      public ::testing::WithParamInterface<SQLUINTEGER> {
protected:
    SQLUINTEGER OdbcVersion() const override { return GetParam(); }
};

// Benefits-from-mock-tds: request capture could assert @ODBCVer=3 on both RPCs
// and @fUsePattern=true on SQLColumns for each supported application version;
// the live test observes the resulting metadata and rows.
TEST_P(CatalogOdbcVersionLiveTest, ColumnsAndSpecialColumnsMatchOdbc3Contract) {
    SqlTString table = ODBCTestUtils::ToSqlTStr(kParentTable);
    ASSERT_SQL_OK(SQLColumns(stmt_, nullptr, 0, nullptr, 0,
                             const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS, nullptr, 0),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("COLUMN_SIZE", DescribeColName(stmt_, 7));
    EXPECT_EQ("BUFFER_LENGTH", DescribeColName(stmt_, 8));
    EXPECT_EQ("DECIMAL_DIGITS", DescribeColName(stmt_, 9));
    EXPECT_EQ(3, DrainRows(stmt_));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLSpecialColumns(stmt_, SQL_BEST_ROWID, nullptr, 0, nullptr, 0,
                                    const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS,
                                    SQL_SCOPE_CURROW, SQL_NO_NULLS),
                  SQL_HANDLE_STMT, stmt_);
    // SQLSpecialColumns renames ordinals 5/6/7, not 7/8/9 as SQLColumns does
    // (`sqlcdd.cpp:826-841`, `fNewNameCols = COL(5)|COL(6)|COL(7)`).
    EXPECT_EQ("COLUMN_SIZE", DescribeColName(stmt_, 5));
    EXPECT_EQ("BUFFER_LENGTH", DescribeColName(stmt_, 6));
    EXPECT_EQ("DECIMAL_DIGITS", DescribeColName(stmt_, 7));
    EXPECT_GT(DrainRows(stmt_), 0);
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

INSTANTIATE_TEST_SUITE_P(Odbc3And38, CatalogOdbcVersionLiveTest,
                         ::testing::Values(static_cast<SQLUINTEGER>(SQL_OV_ODBC3),
                                           static_cast<SQLUINTEGER>(SQL_OV_ODBC3_80)));

// Finds exactly the created table and reports the ODBC 3.x column names.
TEST_F(CatalogLiveTest, TablesFindsCreatedTable) {
    SqlTString name = ODBCTestUtils::ToSqlTStr(kParentTable);
    SQLRETURN rc = SQLTables(stmt_, nullptr, 0, nullptr, 0, const_cast<SQLTCHAR*>(name.c_str()),
                             SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("TABLE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("TABLE_SCHEM", DescribeColName(stmt_, 2));
    EXPECT_EQ(1, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A catalog argument naming a database that does not exist yields an empty
// result set, not an error — msodbcsql's nonexistent-catalog recovery path
// (sqlcdd.cpp DoDD(), lines 1883-1895), which this test exercises live.
//
// Benefits-from-mock-tds: this only proves the black-box outcome (0 rows, no
// error). A mock TDS server would let this assert that the qualified
// `[db].sys.sp_tables` RPC actually failed and a *second*, unqualified RPC
// with the unmatchable name filter actually fired — i.e. that the retry
// mechanism in `run_catalog` ran, not merely that some code path happened to
// return empty.
TEST_F(CatalogLiveTest, TablesNonexistentCatalogReturnsEmptyNotError) {
    SqlTString catalog = ODBCTestUtils::ToSqlTStr("odbc_e2e_definitely_missing_db");
    SQLRETURN rc = SQLTables(stmt_, const_cast<SQLTCHAR*>(catalog.c_str()), SQL_NTS, nullptr, 0,
                             nullptr, 0, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The bare "%" catalog with empty schema and table is the ODBC-mandated idiom
// for enumerating every catalog (database) the server exposes — every
// ODBC-based tool relies on it. It must not be treated as a literal (and
// here, nonexistent) catalog named "%", which would otherwise silently
// produce an empty result via the nonexistent-catalog path above instead of
// the catalog list. Every SQL Server instance has at least `master`, so this
// must return at least one row.
TEST_F(CatalogLiveTest, TablesEnumeratesCatalogsWithBarePercent) {
    SqlTString percent = ODBCTestUtils::ToSqlTStr("%");
    SqlTString empty = ODBCTestUtils::ToSqlTStr("");
    SQLRETURN rc = SQLTables(stmt_, const_cast<SQLTCHAR*>(percent.c_str()), SQL_NTS,
                             const_cast<SQLTCHAR*>(empty.c_str()), SQL_NTS,
                             const_cast<SQLTCHAR*>(empty.c_str()), SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_GE(DrainRows(stmt_), 1);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A CatalogName containing an escaped underscore (`\_`, the ODBC search-
// pattern escape for a literal `_`) must resolve to the real database of
// that name, not silently return empty via the nonexistent-catalog retry.
// Regression test for a mismatch between `qualified_proc_name` (which
// unescaped the catalog before building the three-part RPC target name) and
// `qualifier_value` (which sent the still-escaped value as the
// `@table_qualifier` RPC parameter): the two disagreeing made SQL Server
// reject the qualifier with error 15250 for a database that actually exists.
//
// No default system database name contains an escapable character (`\`,
// `_`, or `%`), so this creates and drops a small throwaway database with
// one — the `sa` login this suite connects with has full rights, and the
// database is scoped to this one test via `UniqueSuffix()`.
TEST_F(CatalogLiveTest, TablesFindsCreatedTableInEscapedCatalogName) {
    REQUIRE_CAPABILITY("cross_database_reference");
    const std::string dbName = "odbc_e2e_catalog_escape_" + UniqueSuffix();
    ExecDirectIgnoreError("DROP DATABASE IF EXISTS " + dbName);
    ExecDirect("CREATE DATABASE " + dbName);
    pending_db_to_drop_ = dbName;
    ExecDirect("CREATE TABLE [" + dbName + "].dbo.escaped_catalog_probe (id INT NOT NULL PRIMARY KEY)");

    // Escape every underscore in the database name with a backslash.
    std::string escapedDbName;
    for (char c : dbName) {
        if (c == '_') {
            escapedDbName += '\\';
        }
        escapedDbName += c;
    }

    SqlTString catalog = ODBCTestUtils::ToSqlTStr(escapedDbName);
    SqlTString table = ODBCTestUtils::ToSqlTStr("escaped_catalog_probe");
    SQLRETURN rc = SQLTables(stmt_, const_cast<SQLTCHAR*>(catalog.c_str()), SQL_NTS, nullptr, 0,
                             const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    // Must find the real row in the real database, not silently return empty
    // via the nonexistent-catalog retry path — that's the failure mode this
    // guards against.
    EXPECT_EQ(1, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// An escaped underscore (`\_`) in a TableName *pattern* argument must match
// only the literal underscore, not act as the ODBC/T-SQL single-character
// wildcard it collapses to when unescaped. Regression test for reusing
// unescape_search_pattern (correct for catalog identifiers) instead of a
// dedicated character-class conversion (correct for LIKE-based pattern
// arguments): naively stripping the backslash turns a search for the
// literal name "..._real" into a search matching "...Xreal" too, since a
// bare '_' is itself a LIKE wildcard.
TEST_F(CatalogLiveTest, TablesEscapedUnderscoreMatchesLiteralNotWildcard) {
    const std::string base = "odbc_e2e_escape_" + UniqueSuffix();
    const std::string realTable = base + "_real";  // literal underscore before "real"
    const std::string decoyTable = base + "Xreal"; // same position, 'X' instead of '_'
    ExecDirectIgnoreError("DROP TABLE IF EXISTS " + realTable);
    ExecDirectIgnoreError("DROP TABLE IF EXISTS " + decoyTable);
    ExecDirect("CREATE TABLE " + realTable + " (id INT NOT NULL PRIMARY KEY)");
    ExecDirect("CREATE TABLE " + decoyTable + " (id INT NOT NULL PRIMARY KEY)");
    pending_tables_to_drop_.push_back(realTable);
    pending_tables_to_drop_.push_back(decoyTable);

    // Escape only the underscore that precedes "real"; the pattern argument
    // reads "odbc_e2e_escape_<suffix>\_real" (a literal ODBC search-pattern
    // escape), which should resolve to the single table with a literal `_`
    // in that position, not both tables a bare `_` wildcard would match.
    const std::string escapedPattern = base + "\\_real";
    SqlTString table = ODBCTestUtils::ToSqlTStr(escapedPattern);
    SQLRETURN rc = SQLTables(stmt_, nullptr, 0, nullptr, 0, const_cast<SQLTCHAR*>(table.c_str()),
                             SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Reports the ODBC 3.x column names/positions for the renamed columns and
// finds every column of the created table.
TEST_F(CatalogLiveTest, ColumnsReportsOdbc3ColumnNamesAndAllColumns) {
    SqlTString table = ODBCTestUtils::ToSqlTStr(kParentTable);
    SQLRETURN rc = SQLColumns(stmt_, nullptr, 0, nullptr, 0, const_cast<SQLTCHAR*>(table.c_str()),
                              SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("TABLE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("TABLE_SCHEM", DescribeColName(stmt_, 2));
    EXPECT_EQ("COLUMN_SIZE", DescribeColName(stmt_, 7));
    EXPECT_EQ("BUFFER_LENGTH", DescribeColName(stmt_, 8));
    EXPECT_EQ("DECIMAL_DIGITS", DescribeColName(stmt_, 9));
    EXPECT_EQ("NUM_PREC_RADIX", DescribeColName(stmt_, 10));
    // ClearNullable: TABLE_NAME and NULLABLE are ODBC-mandated NOT NULL,
    // regardless of what sp_columns_100 itself reports for them.
    EXPECT_EQ(SQL_NO_NULLS, DescribeColNullable(stmt_, 3));  // TABLE_NAME
    EXPECT_EQ(SQL_NO_NULLS, DescribeColNullable(stmt_, 11)); // NULLABLE
    EXPECT_EQ(3, DrainRows(stmt_)); // id, name, note

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: a mock could verify the exact Unicode catalog RPC
// arguments as well as return identifiers that SQL Server may normalize.
TEST_F(CatalogLiveTest, TablesAndColumnsFindUnicodeIdentifiers) {
    const std::string suffix = UniqueSuffix();
    const std::u16string table = u"odbc_e2e_unicode_" +
                                 std::u16string(suffix.begin(), suffix.end()) + u"_\u8868";
    const std::u16string column = u"\u5217\U0001F600";
    pending_unicode_tables_to_drop_.push_back(table);

    ASSERT_SQL_OK(ExecDirectW(stmt_, u"CREATE TABLE [dbo].[" + table + u"] ([" +
                                            column + u"] INT NOT NULL)"),
                  SQL_HANDLE_STMT, stmt_);

    std::basic_string<SQLWCHAR> wide_table = ToSqlWString(table);
    SQLRETURN rc = SQLTablesW(stmt_, nullptr, 0, nullptr, 0, wide_table.data(), SQL_NTS, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLWCHAR tableName[256] = {};
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_WCHAR, tableName, sizeof(tableName), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(table, FromSqlWString(tableName, std::size(tableName)));
    EXPECT_EQ(static_cast<SQLLEN>(table.size() * sizeof(SQLWCHAR)), indicator);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    std::basic_string<SQLWCHAR> wide_column = ToSqlWString(column);
    rc = SQLColumnsW(stmt_, nullptr, 0, nullptr, 0, wide_table.data(), SQL_NTS,
                     wide_column.data(), SQL_NTS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    std::fill(std::begin(tableName), std::end(tableName), 0);
    ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_WCHAR, tableName, sizeof(tableName), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(table, FromSqlWString(tableName, std::size(tableName)));
    EXPECT_EQ(static_cast<SQLLEN>(table.size() * sizeof(SQLWCHAR)), indicator);
    SQLWCHAR columnName[256] = {};
    ASSERT_SQL_OK(SQLGetData(stmt_, 4, SQL_C_WCHAR, columnName, sizeof(columnName), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(column, FromSqlWString(columnName, std::size(columnName)));
    EXPECT_EQ(static_cast<SQLLEN>(column.size() * sizeof(SQLWCHAR)), indicator);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Finds the single-column primary key and reports the ODBC 3.x column names.
TEST_F(CatalogLiveTest, PrimaryKeysFindsIdColumn) {
    SqlTString table = ODBCTestUtils::ToSqlTStr(kParentTable);
    SQLRETURN rc = SQLPrimaryKeys(stmt_, nullptr, 0, nullptr, 0,
                                  const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("TABLE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("TABLE_SCHEM", DescribeColName(stmt_, 2));
    EXPECT_EQ(1, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Finds the child table's foreign key to the parent and reports both sides'
// ODBC 3.x column names.
TEST_F(CatalogLiveTest, ForeignKeysFindsChildReference) {
    SqlTString pkTable = ODBCTestUtils::ToSqlTStr(kParentTable);
    SqlTString fkTable = ODBCTestUtils::ToSqlTStr(kChildTable);
    SQLRETURN rc =
        SQLForeignKeys(stmt_, nullptr, 0, nullptr, 0, const_cast<SQLTCHAR*>(pkTable.c_str()),
                       SQL_NTS, nullptr, 0, nullptr, 0, const_cast<SQLTCHAR*>(fkTable.c_str()),
                       SQL_NTS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("PKTABLE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("PKTABLE_SCHEM", DescribeColName(stmt_, 2));
    EXPECT_EQ("FKTABLE_CAT", DescribeColName(stmt_, 5));
    EXPECT_EQ("FKTABLE_SCHEM", DescribeColName(stmt_, 6));
    EXPECT_EQ(1, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Supplying two different, both-valid catalog names for the PK and FK sides
// disagrees about which database the foreign key should be resolved in;
// msodbcsql forces an empty result set rather than guessing which side the
// caller meant (sqlcdd.cpp SQLForeignKeysW, lines 984-1008). `master` and
// `tempdb` are guaranteed to exist on every SQL Server instance.
TEST_F(CatalogLiveTest, ForeignKeysConflictingCatalogsReturnsEmpty) {
    SqlTString pkTable = ODBCTestUtils::ToSqlTStr(kParentTable);
    SqlTString fkTable = ODBCTestUtils::ToSqlTStr(kChildTable);
    SqlTString pkCatalog = ODBCTestUtils::ToSqlTStr("master");
    SqlTString fkCatalog = ODBCTestUtils::ToSqlTStr("tempdb");
    SQLRETURN rc = SQLForeignKeys(
        stmt_, const_cast<SQLTCHAR*>(pkCatalog.c_str()), SQL_NTS, nullptr, 0,
        const_cast<SQLTCHAR*>(pkTable.c_str()), SQL_NTS,
        const_cast<SQLTCHAR*>(fkCatalog.c_str()), SQL_NTS, nullptr, 0,
        const_cast<SQLTCHAR*>(fkTable.c_str()), SQL_NTS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, DrainRows(stmt_));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Finds both the primary key and the unique index created on the table.
TEST_F(CatalogLiveTest, StatisticsFindsIndexes) {
    SqlTString table = ODBCTestUtils::ToSqlTStr(kParentTable);
    SQLRETURN rc = SQLStatistics(stmt_, nullptr, 0, nullptr, 0,
                                 const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS, SQL_INDEX_ALL,
                                 SQL_QUICK);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("TABLE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("TABLE_SCHEM", DescribeColName(stmt_, 2));
    // At least the primary key's clustered index and the explicit unique index.
    EXPECT_GE(DrainRows(stmt_), 2);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The best-fit row identifier for a table with a primary key is that key.
TEST_F(CatalogLiveTest, SpecialColumnsFindsRowIdentifier) {
    SqlTString table = ODBCTestUtils::ToSqlTStr(kParentTable);
    SQLRETURN rc = SQLSpecialColumns(stmt_, SQL_BEST_ROWID, nullptr, 0, nullptr, 0,
                                     const_cast<SQLTCHAR*>(table.c_str()), SQL_NTS,
                                     SQL_SCOPE_CURROW, SQL_NO_NULLS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_GT(DrainRows(stmt_), 0);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Opens the stored-procedure result set with the ODBC 3.x column names, even
// when the data source has none matching (an empty result set is still valid).
TEST_F(CatalogLiveTest, ProceduresReportsOdbc3ColumnNames) {
    SQLRETURN rc = SQLProcedures(stmt_, nullptr, 0, nullptr, 0, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("PROCEDURE_CAT", DescribeColName(stmt_, 1));
    EXPECT_EQ("PROCEDURE_SCHEM", DescribeColName(stmt_, 2));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLTables replaces a prior query's result set on the same statement,
// exercising the metadata reset before the catalog RPC.
TEST_F(CatalogLiveTest, ReplacesPriorQueryResultSet) {
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 1 AS one");
    SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    rc = SQLCloseCursor(stmt_);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    rc = SQLTables(stmt_, nullptr, 0, nullptr, 0, nullptr, 0, nullptr, 0);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("TABLE_CAT", DescribeColName(stmt_, 1));

    rc = SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
}
