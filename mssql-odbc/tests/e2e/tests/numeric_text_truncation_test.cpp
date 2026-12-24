// Copyright (c) Microsoft Corporation. All rights reserved.
// numeric_text_truncation_test.cpp  –  E2E parity for decimal, numeric, money
// and smallmoney delivered into a bound SQL_C_CHAR or SQL_C_WCHAR buffer that
// is too small for the whole value (AB#52262).
//
// msodbcsql does not simply cut the text off. It first drops trailing
// fractional zeros and then a trailing decimal point, which may make the value
// fit (SQL_SUCCESS); it reports 22003 when the integer digits cannot fit; and
// it delivers "0" for a sub-one value in the smallest buffers. The rules are
// listed with `fit_text` in mssql-odbc/src/conversion/numeric_text.rs.
//
// Tests and expected outcomes:
//   1. BoundDecimalToCharTruncatesLikeMsodbcsql - zero-strip fit, prefix with
//      01004, "0" substitution, 22003; both legs.
//   2. BoundMoneyToCharTruncatesLikeMsodbcsql   - money keeps a trailing point
//      and reports 22003 on its integer width; both legs.
//   3. BoundDecimalToWcharTruncatesLikeMsodbcsql - the same rules in UTF-16
//      units, lengths in bytes; both legs.
//   4. PartiallyBoundDecimalTruncatesLikeMsodbcsql - a row whose last column is
//      unbound takes the column-at-a-time path; same outcome, and the unbound
//      column is still readable through SQLGetData; both legs.
//   5. WcharDecimalIntegerOverflowIsOutOfRange   - registry entry 57: msodbcsql
//      returns SQL_SUCCESS with digits cut off, this driver 22003; asserted
//      per leg.
//   6. OutputParameterDecimalTruncatesLikeMsodbcsql - procedure output
//      parameters follow the same rules: zero-strip fit, 01004 prefix, 22003;
//      both legs.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <cstdlib>
#include <cstring>
#include <string>

namespace {

// One bound delivery and what it should produce. `text` and `indicator` are
// checked only when the fetch succeeds; after 22003 ODBC leaves both undefined.
struct TruncationCase {
    const char* sql;
    SQLLEN buffer_length;
    SQLRETURN rc;
    const char* sqlstate;
    const char* text;
    SQLLEN indicator;
};

}  // namespace

class NumericTextTruncationLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }

    SQLRETURN ExecDirect(const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    // Binds column 1 of `c.sql` as `target` and fetches its one row.
    void CheckBound(SQLSMALLINT target, const TruncationCase& c) {
        SCOPED_TRACE(std::string(c.sql) + " into " + std::to_string(c.buffer_length));
        ASSERT_SQL_OK(ExecDirect(c.sql), SQL_HANDLE_STMT, stmt_);
        unsigned char buf[64];
        std::memset(buf, 0xA5, sizeof(buf));
        SQLLEN ind = -12345;
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, target, buf, c.buffer_length, &ind), SQL_HANDLE_STMT,
                      stmt_);
        SQLRETURN rc = SQLFetch(stmt_);
        EXPECT_EQ(c.rc, rc);
        if (c.sqlstate[0] != '\0') {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, c.sqlstate);
        }
        if (rc != SQL_ERROR) {
            EXPECT_EQ(c.text, DeliveredText(target, buf));
            EXPECT_EQ(c.indicator, ind);
        }
        SQLCloseCursor(stmt_);
        SQLFreeStmt(stmt_, SQL_UNBIND);
    }

    // The NUL-terminated text in `buf`, narrowed from UTF-16 for SQL_C_WCHAR.
    static std::string DeliveredText(SQLSMALLINT target, const unsigned char* buf) {
        std::string text;
        if (target == SQL_C_WCHAR) {
            for (const unsigned char* unit = buf; unit[0] != 0 || unit[1] != 0; unit += 2) {
                text.push_back(static_cast<char>(unit[0] | (unit[1] << 8)));
            }
        } else {
            text = reinterpret_cast<const char*>(buf);
        }
        return text;
    }
};

ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, BoundDecimalToCharTruncatesLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    const TruncationCase cases[] = {
        // Fits once trailing fractional zeros (and then the point) are dropped.
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 6, SQL_SUCCESS, "", "12.34", 5},
        {"SELECT CAST(1234567.0000 AS DECIMAL(18,4))", 9, SQL_SUCCESS, "", "1234567", 7},
        // A prefix with the full length; a trailing point is not delivered.
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7},
        {"SELECT CAST(123.4567 AS DECIMAL(18,4))", 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 8},
        {"SELECT CAST(-0.1234 AS DECIMAL(18,4))", 6, SQL_SUCCESS_WITH_INFO, "01004", "-.123", 6},
        // A sub-one value in the smallest buffers.
        {"SELECT CAST(0.5 AS DECIMAL(18,4))", 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 5},
        {"SELECT CAST(-0.5 AS DECIMAL(18,4))", 3, SQL_SUCCESS_WITH_INFO, "01004", "0", 6},
        {"SELECT CAST(0 AS DECIMAL(18,4))", 2, SQL_SUCCESS, "", "0", 1},
        // Integer digits that cannot fit.
        {"SELECT CAST(1234567.0000 AS DECIMAL(18,4))", 7, SQL_ERROR, "22003", "", 0},
        {"SELECT CAST(12345 AS DECIMAL(10,0))", 5, SQL_ERROR, "22003", "", 0},
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 1, SQL_ERROR, "22003", "", 0},
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 0, SQL_ERROR, "22003", "", 0},
        // NUMERIC takes the same path.
        {"SELECT CAST(12.5 AS NUMERIC(38,10))", 5, SQL_SUCCESS, "", "12.5", 4},
    };
    for (const auto& c : cases) {
        CheckBound(SQL_C_CHAR, c);
    }
}

ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, BoundMoneyToCharTruncatesLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    const TruncationCase cases[] = {
        {"SELECT CAST(12.34 AS MONEY)", 6, SQL_SUCCESS, "", "12.34", 5},
        {"SELECT CAST(12.0000 AS MONEY)", 3, SQL_SUCCESS, "", "12", 2},
        // Unlike a decimal, money's truncated prefix keeps its point.
        {"SELECT CAST(12.34 AS MONEY)", 4, SQL_SUCCESS_WITH_INFO, "01004", "12.", 7},
        {"SELECT CAST(-12.3 AS SMALLMONEY)", 5, SQL_SUCCESS_WITH_INFO, "01004", "-12.", 8},
        {"SELECT CAST(-0.5 AS MONEY)", 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 6},
        // Money reports 22003 whenever its integer part cannot fit.
        {"SELECT CAST(12.34 AS MONEY)", 2, SQL_ERROR, "22003", "", 0},
        {"SELECT CAST(-12.3 AS SMALLMONEY)", 3, SQL_ERROR, "22003", "", 0},
    };
    for (const auto& c : cases) {
        CheckBound(SQL_C_CHAR, c);
    }
}

ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, BoundDecimalToWcharTruncatesLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    const TruncationCase cases[] = {
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 12, SQL_SUCCESS, "", "12.34", 10},
        // An odd byte count rounds down to whole UTF-16 units.
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 13, SQL_SUCCESS, "", "12.34", 10},
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 8, SQL_SUCCESS_WITH_INFO, "01004", "12", 14},
        {"SELECT CAST(-0.5 AS MONEY)", 4, SQL_SUCCESS_WITH_INFO, "01004", "0", 12},
        {"SELECT CAST(12.34 AS MONEY)", 4, SQL_ERROR, "22003", "", 0},
        {"SELECT CAST(12.3400 AS DECIMAL(18,4))", 3, SQL_ERROR, "22003", "", 0},
    };
    for (const auto& c : cases) {
        CheckBound(SQL_C_WCHAR, c);
    }
}

// Leaving the last column unbound moves bound delivery onto the
// column-at-a-time path, which must truncate the same way.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, PartiallyBoundDecimalTruncatesLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(12.3400 AS DECIMAL(18,4)) AS d, 7 AS i"),
                  SQL_HANDLE_STMT, stmt_);
    char buf[16];
    std::memset(buf, 0x5A, sizeof(buf));
    SQLLEN ind = -12345;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_CHAR, buf, 6, &ind), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_STREQ("12.34", buf);
    EXPECT_EQ(5, ind);

    SQLINTEGER value = 0;
    SQLLEN value_ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &value, sizeof(value), &value_ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(7, value);
    SQLCloseCursor(stmt_);
}

// Registry entry 57. msodbcsql reports 22003 for these integer digits through
// SQL_C_CHAR but delivers them cut off, with SQL_SUCCESS, through SQL_C_WCHAR;
// this driver reports 22003 for both. Asserted per leg so a msodbcsql build
// that changes this fails here.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, WcharDecimalIntegerOverflowIsOutOfRange,
                  odbc_concurrency::kAllModes) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool comparing_msodbcsql = target && std::string(target) == "msodbcsql";
    if (comparing_msodbcsql) {
        CheckBound(SQL_C_WCHAR,
                   {"SELECT CAST(12345 AS DECIMAL(10,0))", 6, SQL_SUCCESS, "", "12", 4});
        CheckBound(SQL_C_WCHAR, {"SELECT CAST(1234567.0000 AS DECIMAL(18,4))", 14, SQL_SUCCESS,
                                 "", "123456", 12});
    } else {
        CheckBound(SQL_C_WCHAR,
                   {"SELECT CAST(12345 AS DECIMAL(10,0))", 6, SQL_ERROR, "22003", "", 0});
        CheckBound(SQL_C_WCHAR, {"SELECT CAST(1234567.0000 AS DECIMAL(18,4))", 14, SQL_ERROR,
                                 "22003", "", 0});
    }
}

// Procedure output parameters are written back by the same conversion. The
// procedure is per connection, so the default modes (no shared DBC) apply.
ODBC_TEST_F(NumericTextTruncationLiveTest, OutputParameterDecimalTruncatesLikeMsodbcsql) {
    struct OutputCase {
        const char* value;
        SQLSMALLINT target;
        SQLLEN buffer_length;
        SQLRETURN rc;
        const char* sqlstate;
        const char* text;
        SQLLEN indicator;
    };
    const OutputCase cases[] = {
        {"12.3400", SQL_C_CHAR, 6, SQL_SUCCESS, "", "12.34", 5},
        {"12.3400", SQL_C_CHAR, 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7},
        {"1234567.0000", SQL_C_CHAR, 7, SQL_ERROR, "22003", "", 0},
        {"0.5", SQL_C_CHAR, 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 5},
        {"12.3400", SQL_C_WCHAR, 12, SQL_SUCCESS, "", "12.34", 10},
        {"12.3400", SQL_C_WCHAR, 8, SQL_SUCCESS_WITH_INFO, "01004", "12", 14},
    };
    for (const auto& c : cases) {
        SCOPED_TRACE(std::string(c.value) + " into " + std::to_string(c.buffer_length));
        ExecDirect("IF OBJECT_ID('tempdb..#numeric_out') IS NOT NULL DROP PROCEDURE #numeric_out");
        ASSERT_SQL_OK(ExecDirect(std::string("CREATE PROCEDURE #numeric_out @p DECIMAL(18,4) "
                                             "OUTPUT AS SET @p = ") +
                                 c.value),
                      SQL_HANDLE_STMT, stmt_);
        unsigned char buf[32];
        std::memset(buf, 0xA5, sizeof(buf));
        SQLLEN ind = -12345;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, c.target, SQL_DECIMAL, 18, 4,
                                       buf, c.buffer_length, &ind),
                      SQL_HANDLE_STMT, stmt_);
        SQLRETURN rc = ExecDirect("{call #numeric_out(?)}");
        EXPECT_EQ(c.rc, rc);
        if (c.sqlstate[0] != '\0') {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, c.sqlstate);
        }
        if (rc != SQL_ERROR) {
            EXPECT_EQ(c.text, DeliveredText(c.target, buf));
            EXPECT_EQ(c.indicator, ind);
        }
        SQLFreeStmt(stmt_, SQL_CLOSE);
        SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
    }
}