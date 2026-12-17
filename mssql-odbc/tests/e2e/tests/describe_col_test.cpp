// Copyright (c) Microsoft Corporation. All rights reserved.
// describe_col_test.cpp  –  E2E tests for SQLDescribeColW.
//
// Verifies:
//   1.  NullHandle                          - SQL_NULL_HSTMT → SQL_INVALID_HANDLE
//   2.  FreshStatementReturnsSequenceError  - no active stmt → HY010
//   3.  BasicMetadata                       - INT/VARCHAR/NVARCHAR cols → name + type + size
//   4.  NameTruncationReturnsInfo           - short name buf → SUCCESS_WITH_INFO + 01004 + full length
//   5.  InvalidColumnOrdinal                - column 0 (bookmark) and past-end → 07009
//   6.  DecimalAndNumericPrecisionAndScale  - DECIMAL/NUMERIC preserve distinct SQL type codes
//   7.  NullableFlag                        - sys.objects.name (NOT NULL) vs principal_id (NULL)
//   8.  DateTime2AndDateTimeOffset          - datetime2 → SQL_TYPE_TIMESTAMP, datetimeoffset → -155
//   9.  NVarCharColumnSizeIsCharCount       - NVARCHAR(100) → colSize=100 (chars, not bytes)
//  10.  ClrUdtColumnsReportSqlSsUdt          - CLR UDT type, size, scale, and nullability
//  11.  UnicodeNamesAndSurrogateTruncation  - BMP/supplementary names and UTF-16 truncation

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"
#include "odbc_sql_server_types.h"

#include <algorithm>
#include <iterator>
#include <string>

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

} // namespace

// SQLDescribeColW with SQL_NULL_HSTMT — DM rejects before driver.
TEST(DescribeColTest, NullHandle) {
    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;
    SQLRETURN rc = SQLDescribeCol(
        SQL_NULL_HSTMT,
        1,
        nullptr,
        0,
        nullptr,
        &dataType,
        &colSize,
        &decDigits,
        &nullable);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

class DescribeColLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }
};

// The Driver Manager answers HY010 before the driver runs, for msodbcsql too.
// Called directly, both drivers report 07005; the unit tests in
// src/api/describe_col.rs and src/api/cancel.rs cover that path.
ODBC_TEST_F_MODES(DescribeColLiveTest, FreshStatementReturnsSequenceError,
                  odbc_concurrency::kAllModes) {
    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    // The DM's HY010 is cleaned up before unixODBC takes its statement lock.
    std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    EXPECT_SQL_ERROR(rc);
    {
        std::string state = ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
        EXPECT_TRUE(state == "HY010") << "state=" << state;
    }
    SQLULEN timeout = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(DescribeColLiveTest, BasicMetadata, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS INT) AS i, CAST('abc' AS VARCHAR(10)) AS v, CAST(N'xy' AS NVARCHAR(12)) AS n");

    SQLTCHAR name[32] = {};
    SQLSMALLINT nameLen = 0;
    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, name, 32, &nameLen, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("i", ODBCTestUtils::ToNarrow(SqlTString(name)));
    EXPECT_EQ(SQL_INTEGER, dataType);
    EXPECT_GT(colSize, 0u);

    std::fill(std::begin(name), std::end(name), 0);
    rc = SQLDescribeCol(
        stmt_, 2, name, 32, &nameLen, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("v", ODBCTestUtils::ToNarrow(SqlTString(name)));
    EXPECT_EQ(SQL_VARCHAR, dataType);
    EXPECT_GE(colSize, 10u);

    std::fill(std::begin(name), std::end(name), 0);
    rc = SQLDescribeCol(
        stmt_, 3, name, 32, &nameLen, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("n", ODBCTestUtils::ToNarrow(SqlTString(name)));
    EXPECT_EQ(SQL_WVARCHAR, dataType);
    EXPECT_GE(colSize, 12u);

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(DescribeColLiveTest, NameTruncationReturnsInfo, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS this_is_a_long_column_name");

    SQLTCHAR name[8] = {};
    SQLSMALLINT nameLen = 0;
    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, name, 8, &nameLen, &dataType, &colSize, &decDigits, &nullable);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    // Per spec, *NameLengthPtr is the untruncated character length of the column name.
    EXPECT_EQ(sizeof("this_is_a_long_column_name") - 1, nameLen);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: a mock could inject COLMETADATA names directly and
// verify the wide metadata path independently of SQL Server's identifier parser.
ODBC_TEST_F_MODES(DescribeColLiveTest, UnicodeNamesAndSurrogateTruncation,
                  odbc_concurrency::kAllModes) {
    const std::u16string sql =
        u"SELECT 1 AS [a\u4E2D\u6587], 2 AS [x\U0001F600z]";
    std::basic_string<SQLWCHAR> wide_sql = ToSqlWString(sql);
    ASSERT_SQL_OK(SQLExecDirectW(stmt_, wide_sql.data(), SQL_NTS), SQL_HANDLE_STMT, stmt_);

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;
    SQLSMALLINT nameLength = 0;
    SQLWCHAR name[8] = {};

    ASSERT_SQL_OK(SQLDescribeColW(stmt_, 1, name, 8, &nameLength, &dataType, &colSize,
                                  &decDigits, &nullable),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(u"a\u4E2D\u6587", FromSqlWString(name, std::size(name)));
    EXPECT_EQ(3, nameLength);

    std::fill(std::begin(name), std::end(name), 0);
    ASSERT_SQL_OK(SQLDescribeColW(stmt_, 2, name, 8, &nameLength, &dataType, &colSize,
                                  &decDigits, &nullable),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(u"x\U0001F600z", FromSqlWString(name, std::size(name)));
    EXPECT_EQ(4, nameLength);

    SQLWCHAR shortBmpName[2] = {};
    SQLRETURN rc = SQLDescribeColW(stmt_, 1, shortBmpName, 2, &nameLength, &dataType,
                                   &colSize, &decDigits, &nullable);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_EQ(u"a", FromSqlWString(shortBmpName, std::size(shortBmpName)));
    EXPECT_EQ(3, nameLength);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    SQLWCHAR splitPairName[3] = {};
    rc = SQLDescribeColW(stmt_, 2, splitPairName, 3, &nameLength, &dataType, &colSize,
                         &decDigits, &nullable);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_EQ(u"x", FromSqlWString(splitPairName, std::size(splitPairName)).substr(0, 1));
    EXPECT_EQ(static_cast<SQLWCHAR>(0xD83D), splitPairName[1]);
    EXPECT_EQ(4, nameLength);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    SQLCloseCursor(stmt_);
}

// Both column 0 (reserved as the bookmark column without bookmarks enabled)
// and ordinals past the last column must be rejected with 07009
// (invalid descriptor index).
ODBC_TEST_F_MODES(DescribeColLiveTest, InvalidColumnOrdinal, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS i");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    {
        // unixODBC posts ordinal 0's 07009 itself; see FreshStatementReturnsSequenceError.
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        for (SQLUSMALLINT ordinal : {SQLUSMALLINT{0}, SQLUSMALLINT{2}}) {
            SCOPED_TRACE("ordinal=" + std::to_string(ordinal));
            SQLRETURN rc = SQLDescribeCol(stmt_, ordinal, nullptr, 0, nullptr, &dataType,
                                          &colSize, &decDigits, &nullable);
            EXPECT_SQL_ERROR(rc);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
        }
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }

    SQLCloseCursor(stmt_);
}

// A result without columns is not a cursor specification, so ordinals past
// zero report 07005 from both drivers (msodbcsql's GetIRDRec finds no
// selection). unixODBC answers in state S4 itself with HY010
// (DriverManager/SQLDescribeCol.c), before either driver runs.
ODBC_TEST_F_MODES(DescribeColLiveTest, NoColumnResultIsNotCursorSpecification,
                  odbc_concurrency::kAllModes) {
    ExecDirect("DECLARE @unused INT");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    {
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        for (SQLUSMALLINT ordinal : {SQLUSMALLINT{1}, SQLUSMALLINT{2}}) {
            SCOPED_TRACE("ordinal=" + std::to_string(ordinal));
            SQLRETURN rc = SQLDescribeCol(stmt_, ordinal, nullptr, 0, nullptr, &dataType,
                                          &colSize, &decDigits, &nullable);
            EXPECT_SQL_ERROR(rc);
#ifdef _WIN32
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07005");
#else
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");
#endif
        }
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F_MODES(DescribeColLiveTest, DecimalAndNumericPrecisionAndScale,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(3.14 AS DECIMAL(10,2)) AS d, CAST(6.28 AS NUMERIC(12,3)) AS n, 1.5 AS "
        "literal");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_DECIMAL, dataType);
    EXPECT_EQ(10u, colSize);
    EXPECT_EQ(2, decDigits);

    rc = SQLDescribeCol(
        stmt_, 2, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NUMERIC, dataType);
    EXPECT_EQ(12u, colSize);
    EXPECT_EQ(3, decDigits);

    rc = SQLDescribeCol(
        stmt_, 3, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NUMERIC, dataType);
    EXPECT_EQ(2u, colSize);
    EXPECT_EQ(1, decDigits);

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(DescribeColLiveTest, NullableFlag, odbc_concurrency::kAllModes) {
    // Use sys.objects: `name` is NVARCHAR(128) NOT NULL, `principal_id` is INT NULL.
    // Stable across SQL Server versions, no DDL needed.
    ExecDirect("SELECT TOP 1 name, principal_id FROM sys.objects");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT notNullCol = 0;
    SQLSMALLINT nullableCol = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &notNullCol);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    rc = SQLDescribeCol(
        stmt_, 2, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullableCol);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_NO_NULLS, notNullCol);
    EXPECT_EQ(SQL_NULLABLE, nullableCol);

    SQLCloseCursor(stmt_);
}

// datetime2 has no ODBC core equivalent for sub-second precision, but maps to
// SQL_TYPE_TIMESTAMP. datetimeoffset is SQL Server-specific → SQL_SS_TIMESTAMPOFFSET (-155).
ODBC_TEST_F_MODES(DescribeColLiveTest, DateTime2AndDateTimeOffset, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(SYSDATETIME() AS DATETIME2) AS dt2, "
               "CAST(SYSDATETIMEOFFSET() AS DATETIMEOFFSET) AS dto");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_TYPE_TIMESTAMP, dataType);

    rc = SQLDescribeCol(
        stmt_, 2, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SS_TIMESTAMPOFFSET, dataType);

    SQLCloseCursor(stmt_);
}

// ColumnSize for character types is in characters, not bytes. NVARCHAR(100) on the wire
// occupies 200 bytes but must be reported as 100.
ODBC_TEST_F_MODES(DescribeColLiveTest, NVarCharColumnSizeIsCharCount, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(N'x' AS NVARCHAR(100)) AS n");

    SQLSMALLINT dataType = 0;
    SQLULEN colSize = 0;
    SQLSMALLINT decDigits = 0;
    SQLSMALLINT nullable = 0;

    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, &colSize, &decDigits, &nullable);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_WVARCHAR, dataType);
    EXPECT_EQ(100u, colSize);

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(DescribeColLiveTest, ClrUdtColumnsReportSqlSsUdt, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(NULL AS geography) AS geography_col, "
               "CAST(NULL AS geometry) AS geometry_col, "
               "CAST(NULL AS hierarchyid) AS hierarchyid_col");

    struct UdtColumn {
        SQLUSMALLINT ordinal;
        SQLULEN size;
    };
    const UdtColumn columns[] = {
        {1, 0},
        {2, 0},
        {3, 892},
    };

    for (const auto& column : columns) {
        SQLSMALLINT dataType = 0;
        SQLULEN colSize = 0;
        SQLSMALLINT decDigits = -1;
        SQLSMALLINT nullable = SQL_NULLABLE_UNKNOWN;
        SQLRETURN rc = SQLDescribeCol(
            stmt_,
            column.ordinal,
            nullptr,
            0,
            nullptr,
            &dataType,
            &colSize,
            &decDigits,
            &nullable);
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_SS_UDT, dataType) << "column=" << column.ordinal;
        EXPECT_EQ(column.size, colSize) << "column=" << column.ordinal;
        EXPECT_EQ(0, decDigits) << "column=" << column.ordinal;
        EXPECT_EQ(SQL_NULLABLE, nullable) << "column=" << column.ordinal;
    }

    SQLCloseCursor(stmt_);
}
