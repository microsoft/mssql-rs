// Copyright (c) Microsoft Corporation. All rights reserved.
// num_result_cols_test.cpp  –  E2E tests for SQLNumResultCols.
//
// Verifies:
//   1. NullHandle                          - SQL_NULL_HSTMT → SQL_INVALID_HANDLE
//   2. FreshStatementReturnsSequenceError  - no active stmt → DM HY010
//   3. SelectReturnsProjectedColumnCount   - SELECT with 3 cols → colCount = 3
//   4. DmlReturnsZeroColumns               - CREATE/INSERT → colCount = 0
//   5. NullOutPtrIsTolerated               - null ColumnCountPtr → SQL_SUCCESS
//   6. MultiStatementBatchReportsFirstResultSet - SELECT 1; SELECT 1,2,3 → colCount = 1,
//      also from SQLColAttribute, SQLDescribeCol and the IRD once SQLMoreResults
//      ends the prepared batch

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <cstdlib>
#include <string>

// SQLNumResultCols with SQL_NULL_HSTMT — DM rejects before driver.
TEST(NumResultColsTest, NullHandle) {
    SQLSMALLINT colCount = -1;
    SQLRETURN rc = SQLNumResultCols(SQL_NULL_HSTMT, &colCount);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

class NumResultColsLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured - set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }
};

// The Driver Manager answers HY010 before the driver runs, for msodbcsql too.
// Called directly, both drivers report HY007; the unit tests in
// src/api/num_result_cols.rs and src/api/cancel.rs cover that path.
ODBC_TEST_F_MODES(NumResultColsLiveTest, FreshStatementReturnsSequenceError,
                  odbc_concurrency::kAllModes) {
    SQLSMALLINT colCount = -1;
    // The DM's HY010 is cleaned up before unixODBC takes its statement lock.
    std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
    SQLRETURN rc = SQLNumResultCols(stmt_, &colCount);
    EXPECT_SQL_ERROR(rc);
    {
        std::string state = ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
        EXPECT_TRUE(state == "HY010") << "state=" << state;
    }
    SQLULEN timeout = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(NumResultColsLiveTest, SelectReturnsProjectedColumnCount,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS INT) AS i, CAST('abc' AS VARCHAR(10)) AS v, CAST(N'xy' AS NVARCHAR(12)) AS n");

    SQLSMALLINT colCount = -1;
    SQLRETURN rc = SQLNumResultCols(stmt_, &colCount);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, colCount);

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F(NumResultColsLiveTest, DmlReturnsZeroColumns) {
    ExecDirect("CREATE TABLE #num_result_cols_t(i int); INSERT INTO #num_result_cols_t VALUES (1);");

    SQLSMALLINT colCount = -1;
    SQLRETURN rc = SQLNumResultCols(stmt_, &colCount);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, colCount);
}

ODBC_TEST_F_MODES(NumResultColsLiveTest, NullOutPtrIsTolerated, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS i");

    SQLRETURN rc = SQLNumResultCols(stmt_, nullptr);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    SQLCloseCursor(stmt_);
}

// Multi-statement batch: SQLNumResultCols reflects the *current* result set
// only. Until SQLMoreResults advances to the next set, it must report the
// first SELECT's column count (1), not the second's (3).
ODBC_TEST_F_MODES(NumResultColsLiveTest, MultiStatementBatchReportsFirstResultSet,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS a; SELECT 1 AS a, 2 AS b, 3 AS c");

    SQLSMALLINT colCount = -1;
    SQLRETURN rc = SQLNumResultCols(stmt_, &colCount);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, colCount);

    SQLCloseCursor(stmt_);

    // After a direct batch ends, msodbcsql answers the IRD with HY007; this
    // driver reports an empty IRD (AB#52131). unixODBC rejects the read itself
    // once the statement is back in S1, for both drivers.
    ExecDirect("SELECT 1 AS a; SELECT 1 AS a, 2 AS b, 3 AS c");
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    {
        SQLHDESC ird = SQL_NULL_HDESC;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_ROW_DESC, &ird, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        SQLSMALLINT ird_count = -1;
        const SQLRETURN ird_rc =
            SQLGetDescField(ird, 0, SQL_DESC_COUNT, &ird_count, 0, nullptr);
        const char* target = std::getenv("ODBC_TEST_TARGET");
        bool rejected = target && std::string(target) == "msodbcsql";
#ifndef _WIN32
        rejected = true;
#endif
        if (rejected) {
            EXPECT_EQ(SQL_ERROR, ird_rc);
            EXPECT_EQ("HY007", ODBCTestUtils::GetDiagState(SQL_HANDLE_DESC, ird));
        } else {
            EXPECT_EQ(SQL_SUCCESS, ird_rc);
            EXPECT_EQ(0, ird_count);
        }
    }

    // Once SQLMoreResults ends a prepared batch, msodbcsql answers from the
    // prepared description (sqlcdesc.cpp GetIRDField): the first result set.
    auto batch = ODBCTestUtils::ToSqlTStr("SELECT 1 AS a; SELECT 1 AS a, 2 AS b, 3 AS c");
    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(batch.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    ASSERT_SQL_OK(SQLNumResultCols(stmt_, &colCount), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, colCount);
    ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    colCount = -1;
    ASSERT_SQL_OK(SQLNumResultCols(stmt_, &colCount), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, colCount);
    // The other describe calls read the same description.
    SQLLEN count = -1;
    ASSERT_SQL_OK(SQLColAttribute(stmt_, 0, SQL_DESC_COUNT, nullptr, 0, nullptr, &count),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, count);
    SQLHDESC ird = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_ROW_DESC, &ird, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    SQLSMALLINT ird_count = -1;
    ASSERT_SQL_OK(SQLGetDescField(ird, 0, SQL_DESC_COUNT, &ird_count, 0, nullptr),
                  SQL_HANDLE_DESC, ird);
    EXPECT_EQ(1, ird_count);
    SQLTCHAR name[16] = {};
    SQLSMALLINT name_length = 0;
    ASSERT_SQL_OK(SQLColAttribute(stmt_, 1, SQL_DESC_NAME, name, sizeof(name), &name_length,
                                  nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("a", ODBCTestUtils::ToNarrow(SqlTString(name)));
    SQLSMALLINT data_type = 0;
    ASSERT_SQL_OK(SQLDescribeCol(stmt_, 1, name, 16, &name_length, &data_type, nullptr,
                                 nullptr, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("a", ODBCTestUtils::ToNarrow(SqlTString(name)));
    EXPECT_EQ(SQL_INTEGER, data_type);
    EXPECT_SQL_ERROR(SQLColAttribute(stmt_, 2, SQL_DESC_NAME, name, sizeof(name),
                                     &name_length, nullptr));
    EXPECT_EQ("07009", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
}
