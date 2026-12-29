// Copyright (c) Microsoft Corporation. All rights reserved.
// numeric_text_truncation_test.cpp  –  E2E parity for decimal, numeric, money,
// smallmoney, the integers and bit delivered into a bound SQL_C_CHAR or
// SQL_C_WCHAR buffer, or a procedure output parameter, that is too small for
// the whole value (AB#52262).
//
// msodbcsql does not simply cut the text off. It first drops trailing
// fractional zeros and then a trailing decimal point, which may make the value
// fit (SQL_SUCCESS); it reports 22003 when the integer digits cannot fit; and
// it delivers "0" for a sub-one value in the smallest buffers. An integer fits
// whole or is 22003. The rules are listed with `fit_text` in
// mssql-odbc/src/conversion/numeric_text.rs.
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
//   5. WcharDecimalIntegerOverflowIsOutOfRange   - registry entry 58: msodbcsql
//      returns SQL_SUCCESS with digits cut off, this driver 22003; asserted
//      per leg.
//   6. OutputParameterDecimalTruncatesLikeMsodbcsql - procedure output
//      parameters follow the same rules: zero-strip fit, 01004 prefix, 22003;
//      both legs.
//   7. IntegersAndBitFitWholeOrAreOutOfRange      - tinyint, smallint, int,
//      bigint and bit: exact fit succeeds, one character short is 22003, on
//      both targets and through an output parameter (not bit); both legs.
//   8. IntegerDigitsExactlyFillingTheBuffer       - the shapes of msodbcsql's
//      own CursorsODBC tests 99-101: the fraction is cut with 01004; both legs.
//   9. VariantAndDefaultTargetDecimalsTruncateTheSameWay - a sql_variant
//      decimal, and SQL_C_DEFAULT on a decimal column; both legs.
//  10. BlockFetchReportsTheOutOfRangeRowOnly       - a 22003 row in a 3-row
//      rowset is SQL_ROW_ERROR while its neighbours are delivered; both legs.
//  11. RangeEndsTruncateLikeMsodbcsql              - money's maximum and
//      numeric(38,38); both legs.
//
// SQLGetData follows the same rules (AB#52304), and msodbcsql does not return
// these values in parts: after a 01004 the next call on the column is an empty
// SQL_SUCCESS (length 0, for any target type), then SQL_NO_DATA; after a 22003
// the next call is SQL_NO_DATA for any type the number converts to.
//  12. GetDataTruncatesLikeMsodbcsql              - fit, zero-strip fit, prefix
//      with 01004, "0" substitution, 22003 and BufferLength 0, then the
//      follow-up calls, for every type on both targets, in five row shapes: one
//      column, nine columns, a MAX column after, a MAX column before, and a
//      sql_variant; both legs.
//  13. GetDataAfterTruncationFindsNothingLeft     - follow-ups after a 01004
//      into a 0-byte buffer (01004, still drained), SQL_C_SLONG and
//      SQL_C_BINARY (empty success), integer, bit and double targets the value
//      is out of range for (empty success), SQL_C_TYPE_DATE (07006, still
//      drained); after a 22003 a type the number converts to is SQL_NO_DATA;
//      both legs.
//  14. GetDataTruncationDoesNotLeakIntoTheNextValue - after a 01004 with no
//      follow-up, the next row, SQLCloseCursor or SQL_CLOSE plus re-execute
//      read the same ordinal whole; both legs.
//  15. GetDataWcharDecimalIntegerOverflow          - registry entry 58 through
//      SQLGetData; asserted per leg.
//  16. GetDataDefaultTruncationFollowUp            - registry entry 59: after a
//      SQL_C_DEFAULT 01004, msodbcsql answers SQL_NO_DATA, this driver an
//      empty success first; asserted per leg.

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

    // The terminated text in `buf`, narrowed from UTF-16 for SQL_C_WCHAR. A
    // missing terminator fails the test instead of reading past the buffer.
    static std::string DeliveredText(SQLSMALLINT target, const unsigned char (&buf)[64]) {
        const size_t unit = target == SQL_C_WCHAR ? 2 : 1;
        std::string text;
        for (size_t i = 0; i + unit <= sizeof(buf); i += unit) {
            const unsigned value = unit == 2 ? (buf[i] | (buf[i + 1] << 8)) : buf[i];
            if (value == 0) {
                return text;
            }
            text.push_back(static_cast<char>(value));
        }
        ADD_FAILURE() << "no terminator within the buffer";
        return text;
    }

    // The terminated text in a narrow buffer; like `DeliveredText`, a missing
    // terminator fails the test instead of reading past the buffer.
    template <size_t N>
    static std::string NarrowText(const char (&buf)[N]) {
        const size_t length = strnlen(buf, N);
        if (length == N) {
            ADD_FAILURE() << "no terminator within the buffer";
        }
        return std::string(buf, length);
    }

    // One SQLGetData call and what it should return. `text` is checked when a
    // character call succeeds into room for a terminator; `indicator` whenever
    // the call succeeds.
    struct GetDataCall {
        SQLSMALLINT target;
        SQLLEN buffer_length;
        SQLRETURN rc;
        const char* sqlstate;
        const char* text;
        SQLLEN indicator;
    };

    void ExpectGetData(SQLUSMALLINT column, const GetDataCall& c) {
        SCOPED_TRACE("SQLGetData type " + std::to_string(c.target) + " into " +
                     std::to_string(c.buffer_length));
        unsigned char buf[64];
        std::memset(buf, 0xA5, sizeof(buf));
        SQLLEN ind = -12345;
        SQLRETURN rc = SQLGetData(stmt_, column, c.target, buf, c.buffer_length, &ind);
        EXPECT_EQ(c.rc, rc);
        if (c.sqlstate[0] != '\0') {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, c.sqlstate);
        }
        if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
            return;
        }
        // SQL_C_DEFAULT is SQL_C_CHAR for these types.
        const SQLSMALLINT text_target = c.target == SQL_C_DEFAULT ? SQL_C_CHAR : c.target;
        const SQLLEN unit = text_target == SQL_C_WCHAR ? 2 : 1;
        if ((text_target == SQL_C_CHAR || text_target == SQL_C_WCHAR) && c.buffer_length >= unit) {
            EXPECT_EQ(c.text, DeliveredText(text_target, buf));
        }
        EXPECT_EQ(c.indicator, ind);
    }

    // Where the number sits in the row decides which path delivers it.
    enum class RowShape { alone, wide, max_after, max_before, variant };

    // Executes `expr` in `shape`, fetches the row and returns the number's
    // column, having read any column before it.
    SQLUSMALLINT OpenNumberRow(RowShape shape, const std::string& expr) {
        std::string sql;
        switch (shape) {
        case RowShape::alone:
            sql = "SELECT " + expr;
            break;
        case RowShape::wide:
            sql = "SELECT " + expr + ", 1, 2, 3, 4, 5, 6, 7, 8";
            break;
        case RowShape::max_after:
            sql = "SELECT " + expr + ", CAST(REPLICATE('x', 10) AS VARCHAR(MAX))";
            break;
        case RowShape::max_before:
            sql = "SELECT CAST(REPLICATE('x', 10) AS VARCHAR(MAX)), " + expr;
            break;
        case RowShape::variant:
            sql = "SELECT CAST(" + expr + " AS SQL_VARIANT)";
            break;
        }
        SCOPED_TRACE(sql);
        EXPECT_SQL_OK(ExecDirect(sql), SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        if (shape != RowShape::max_before) {
            return 1;
        }
        char lob[32];
        SQLLEN lob_ind = 0;
        EXPECT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, lob, sizeof(lob), &lob_ind),
                      SQL_HANDLE_STMT, stmt_);
        return 2;
    }

    // `first`, then what msodbcsql answers next: after a 01004 an empty
    // success and then SQL_NO_DATA, otherwise SQL_NO_DATA.
    void ExpectGetDataThenFollowUps(SQLUSMALLINT column, const GetDataCall& first) {
        ExpectGetData(column, first);
        if (first.rc == SQL_SUCCESS_WITH_INFO) {
            ExpectGetData(column, {first.target, 64, SQL_SUCCESS, "", "", 0});
        }
        ExpectGetData(column, {first.target, 64, SQL_NO_DATA, "", "", 0});
    }

    static bool ComparingMsodbcsql() {
        const char* target = std::getenv("ODBC_TEST_TARGET");
        return target && std::string(target) == "msodbcsql";
    }

    // Writes `value` back through a procedure output parameter of `sql_type`.
    void CheckOutput(const std::string& sql_type, SQLSMALLINT param_type, const char* value,
                     SQLSMALLINT target, SQLLEN buffer_length, SQLRETURN expected_rc,
                     const char* sqlstate, const char* text, SQLLEN indicator) {
        SCOPED_TRACE(sql_type + " " + value + " into " + std::to_string(buffer_length));
        ExecDirect("IF OBJECT_ID('tempdb..#number_out') IS NOT NULL DROP PROCEDURE #number_out");
        ASSERT_SQL_OK(ExecDirect("CREATE PROCEDURE #number_out @p " + sql_type +
                                 " OUTPUT AS SET @p = " + value),
                      SQL_HANDLE_STMT, stmt_);
        unsigned char buf[64];
        std::memset(buf, 0xA5, sizeof(buf));
        SQLLEN ind = -12345;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, target, param_type, 18, 4, buf,
                                       buffer_length, &ind),
                      SQL_HANDLE_STMT, stmt_);
        SQLRETURN rc = ExecDirect("{call #number_out(?)}");
        EXPECT_EQ(expected_rc, rc);
        if (sqlstate[0] != '\0') {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, sqlstate);
        }
        if (rc != SQL_ERROR) {
            EXPECT_EQ(text, DeliveredText(target, buf));
            EXPECT_EQ(indicator, ind);
        }
        SQLFreeStmt(stmt_, SQL_CLOSE);
        SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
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
    EXPECT_EQ("12.34", NarrowText(buf));
    EXPECT_EQ(5, ind);

    SQLINTEGER value = 0;
    SQLLEN value_ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &value, sizeof(value), &value_ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(7, value);
    SQLCloseCursor(stmt_);
}

// Registry entry 58. msodbcsql reports 22003 for these integer digits through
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
    const struct {
        const char* value;
        SQLSMALLINT target;
        SQLLEN buffer_length;
        SQLRETURN rc;
        const char* sqlstate;
        const char* text;
        SQLLEN indicator;
    } cases[] = {
        {"12.3400", SQL_C_CHAR, 6, SQL_SUCCESS, "", "12.34", 5},
        {"12.3400", SQL_C_CHAR, 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7},
        {"1234567.0000", SQL_C_CHAR, 7, SQL_ERROR, "22003", "", 0},
        {"0.5", SQL_C_CHAR, 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 5},
        {"12.3400", SQL_C_WCHAR, 12, SQL_SUCCESS, "", "12.34", 10},
        {"12.3400", SQL_C_WCHAR, 8, SQL_SUCCESS_WITH_INFO, "01004", "12", 14},
    };
    for (const auto& c : cases) {
        CheckOutput("DECIMAL(18,4)", SQL_DECIMAL, c.value, c.target, c.buffer_length, c.rc,
                    c.sqlstate, c.text, c.indicator);
    }
}

// An integer has no fraction to give up: it fits whole or is 22003, through
// SQL_C_WCHAR as well (unlike a decimal, see entry 58).
ODBC_TEST_F(NumericTextTruncationLiveTest, IntegersAndBitFitWholeOrAreOutOfRange) {
    const struct {
        const char* type;
        SQLSMALLINT param_type;
        const char* value;
    } values[] = {
        {"TINYINT", SQL_TINYINT, "200"},
        {"SMALLINT", SQL_SMALLINT, "-12345"},
        {"INT", SQL_INTEGER, "12345"},
        {"BIGINT", SQL_BIGINT, "-1234567890123"},
        {"BIT", SQL_BIT, "1"},
    };
    for (const auto& v : values) {
        const std::string sql = std::string("SELECT CAST(") + v.value + " AS " + v.type + ")";
        const SQLLEN length = static_cast<SQLLEN>(std::strlen(v.value));
        for (SQLSMALLINT target : {SQL_C_CHAR, SQL_C_WCHAR}) {
            const SQLLEN unit = target == SQL_C_WCHAR ? 2 : 1;
            CheckBound(target, {sql.c_str(), (length + 1) * unit, SQL_SUCCESS, "", v.value,
                                length * unit});
            CheckBound(target, {sql.c_str(), length * unit, SQL_ERROR, "22003", "", 0});
            // A character C type for an SQL_BIT parameter is not in this
            // driver's parameter conversion matrix yet (HYC00 at bind).
            if (v.param_type == SQL_BIT) {
                continue;
            }
            CheckOutput(v.type, v.param_type, v.value, target, (length + 1) * unit, SQL_SUCCESS,
                        "", v.value, length * unit);
            CheckOutput(v.type, v.param_type, v.value, target, length * unit, SQL_ERROR, "22003",
                        "", 0);
        }
    }
}

// msodbcsql's CursorsODBC tests 99-101 pin this boundary: the integer digits
// exactly fill the buffer, so only the fraction is cut.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, IntegerDigitsExactlyFillingTheBuffer,
                  odbc_concurrency::kAllModes) {
    const struct {
        const char* sql;
        SQLLEN characters;
        const char* text;
        SQLLEN length;
    } cases[] = {
        {"SELECT CAST(10000.3333 AS NUMERIC(10,4))", 6, "10000", 10},
        {"SELECT CAST(100000.3333 AS DECIMAL(10,4))", 7, "100000", 11},
        {"SELECT CAST(76.5432 AS MONEY)", 3, "76", 7},
    };
    for (const auto& c : cases) {
        for (SQLSMALLINT target : {SQL_C_CHAR, SQL_C_WCHAR}) {
            const SQLLEN unit = target == SQL_C_WCHAR ? 2 : 1;
            CheckBound(target, {c.sql, c.characters * unit, SQL_SUCCESS_WITH_INFO, "01004",
                                c.text, c.length * unit});
        }
    }
}

ODBC_TEST_F_MODES(NumericTextTruncationLiveTest,
                  VariantAndDefaultTargetDecimalsTruncateTheSameWay,
                  odbc_concurrency::kAllModes) {
    const char* variant = "SELECT CAST(CAST(12.3400 AS DECIMAL(18,4)) AS SQL_VARIANT)";
    CheckBound(SQL_C_CHAR, {variant, 6, SQL_SUCCESS, "", "12.34", 5});
    CheckBound(SQL_C_CHAR, {variant, 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
    CheckBound(SQL_C_WCHAR, {variant, 8, SQL_SUCCESS_WITH_INFO, "01004", "12", 14});
    // SQL_C_DEFAULT resolves a decimal column to SQL_C_CHAR.
    const char* decimal = "SELECT CAST(12.3400 AS DECIMAL(18,4))";
    CheckBound(SQL_C_DEFAULT, {decimal, 6, SQL_SUCCESS, "", "12.34", 5});
    CheckBound(SQL_C_DEFAULT, {decimal, 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
}

ODBC_TEST_F(NumericTextTruncationLiveTest, BlockFetchReportsTheOutOfRangeRowOnly) {
    ASSERT_SQL_OK(ExecDirect("SELECT v FROM (VALUES (1, CAST(1.5 AS DECIMAL(18,4))), "
                             "(2, CAST(1234567 AS DECIMAL(18,4))), "
                             "(3, CAST(2.25 AS DECIMAL(18,4)))) AS t(o, v) ORDER BY o"),
                  SQL_HANDLE_STMT, stmt_);
    char text[3][7];
    std::memset(text, 0x5A, sizeof(text));
    SQLLEN ind[3] = {-7, -7, -7};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN fetched = 99;
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE, reinterpret_cast<SQLPOINTER>(3),
                                 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_STATUS_PTR, status, 0), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, &fetched, 0), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_CHAR, text, sizeof(text[0]), ind), SQL_HANDLE_STMT,
                  stmt_);

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLFetchScroll(stmt_, SQL_FETCH_NEXT, 0));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22003");
    EXPECT_EQ(3u, fetched);
    EXPECT_EQ(SQL_ROW_SUCCESS, status[0]);
    EXPECT_EQ(SQL_ROW_ERROR, status[1]) << "1234567 does not fit six characters";
    EXPECT_EQ(SQL_ROW_SUCCESS, status[2]);
    EXPECT_EQ("1.5000", NarrowText(text[0]));
    EXPECT_EQ("2.2500", NarrowText(text[2]));
    EXPECT_EQ(6, ind[0]);
    EXPECT_EQ(6, ind[2]);
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, RangeEndsTruncateLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    const char* money = "SELECT CAST(922337203685477.5807 AS MONEY)";
    CheckBound(SQL_C_CHAR, {money, 21, SQL_SUCCESS, "", "922337203685477.5807", 20});
    CheckBound(SQL_C_CHAR,
               {money, 20, SQL_SUCCESS_WITH_INFO, "01004", "922337203685477.580", 20});
    CheckBound(SQL_C_CHAR, {money, 16, SQL_SUCCESS_WITH_INFO, "01004", "922337203685477", 20});
    CheckBound(SQL_C_CHAR, {money, 15, SQL_ERROR, "22003", "", 0});
    const char* numeric = "SELECT CAST(0.12345678901234567890123456789012345678 AS NUMERIC(38,38))";
    CheckBound(SQL_C_CHAR,
               {numeric, 40, SQL_SUCCESS, "", ".12345678901234567890123456789012345678", 39});
    CheckBound(SQL_C_CHAR, {numeric, 39, SQL_SUCCESS_WITH_INFO, "01004",
                            ".1234567890123456789012345678901234567", 39});
    CheckBound(SQL_C_CHAR, {numeric, 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 39});
}

// Every SQLGetData outcome of one value, then its follow-ups, in each row
// shape. The literal answers were measured on msodbcsql 18.7.1.1.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, GetDataTruncatesLikeMsodbcsql,
                  odbc_concurrency::kAllModes) {
    const struct {
        const char* expr;
        GetDataCall first;
    } cases[] = {
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 6, SQL_SUCCESS, "", "12.34", 5}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 5, SQL_SUCCESS_WITH_INFO, "01004", "12.3", 7}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 4, SQL_SUCCESS_WITH_INFO, "01004", "12", 7}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 2, SQL_SUCCESS_WITH_INFO, "01004", "1", 7}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 1, SQL_ERROR, "22003", "", 0}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_CHAR, 0, SQL_ERROR, "22003", "", 0}},
        {"CAST(1234567.0000 AS DECIMAL(18,4))", {SQL_C_CHAR, 9, SQL_SUCCESS, "", "1234567", 7}},
        {"CAST(1234567.0000 AS DECIMAL(18,4))", {SQL_C_CHAR, 7, SQL_ERROR, "22003", "", 0}},
        {"CAST(0.5 AS DECIMAL(18,4))", {SQL_C_CHAR, 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 5}},
        {"CAST(-0.5 AS DECIMAL(18,4))", {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "0", 6}},
        {"CAST(12.5 AS NUMERIC(38,10))", {SQL_C_CHAR, 5, SQL_SUCCESS, "", "12.5", 4}},
        {"CAST(12.34 AS MONEY)", {SQL_C_CHAR, 4, SQL_SUCCESS_WITH_INFO, "01004", "12.", 7}},
        {"CAST(12.34 AS MONEY)", {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 7}},
        {"CAST(12.34 AS MONEY)", {SQL_C_CHAR, 2, SQL_ERROR, "22003", "", 0}},
        {"CAST(0.5 AS SMALLMONEY)", {SQL_C_CHAR, 2, SQL_SUCCESS_WITH_INFO, "01004", "0", 5}},
        {"CAST(12345 AS INT)", {SQL_C_CHAR, 6, SQL_SUCCESS, "", "12345", 5}},
        {"CAST(12345 AS INT)", {SQL_C_CHAR, 5, SQL_ERROR, "22003", "", 0}},
        {"CAST(1 AS BIT)", {SQL_C_CHAR, 2, SQL_SUCCESS, "", "1", 1}},
        {"CAST(1 AS BIT)", {SQL_C_CHAR, 1, SQL_ERROR, "22003", "", 0}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_WCHAR, 12, SQL_SUCCESS, "", "12.34", 10}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_WCHAR, 13, SQL_SUCCESS, "", "12.34", 10}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_WCHAR, 9, SQL_SUCCESS_WITH_INFO, "01004", "12", 14}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_WCHAR, 8, SQL_SUCCESS_WITH_INFO, "01004", "12", 14}},
        {"CAST(12.3400 AS DECIMAL(18,4))", {SQL_C_WCHAR, 3, SQL_ERROR, "22003", "", 0}},
        {"CAST(12.34 AS MONEY)", {SQL_C_WCHAR, 6, SQL_SUCCESS_WITH_INFO, "01004", "12", 14}},
        {"CAST(12.34 AS MONEY)", {SQL_C_WCHAR, 4, SQL_ERROR, "22003", "", 0}},
        {"CAST(12345 AS INT)", {SQL_C_WCHAR, 12, SQL_SUCCESS, "", "12345", 10}},
        {"CAST(12345 AS INT)", {SQL_C_WCHAR, 10, SQL_ERROR, "22003", "", 0}},
    };
    for (RowShape shape : {RowShape::alone, RowShape::wide, RowShape::max_after,
                           RowShape::max_before, RowShape::variant}) {
        for (const auto& c : cases) {
            SCOPED_TRACE(std::string(c.expr) + " shape " + std::to_string(static_cast<int>(shape)));
            const SQLUSMALLINT column = OpenNumberRow(shape, c.expr);
            ExpectGetDataThenFollowUps(column, c.first);
            SQLCloseCursor(stmt_);
        }
    }
}

// What is left after a 01004 is nothing, whatever the next call asks for; a
// target the number cannot convert to is still refused first.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, GetDataAfterTruncationFindsNothingLeft,
                  odbc_concurrency::kAllModes) {
    const std::string decimal = "CAST(12.3400 AS DECIMAL(18,4))";
    for (RowShape shape : {RowShape::alone, RowShape::wide, RowShape::max_after}) {
        SCOPED_TRACE(static_cast<int>(shape));
        SQLUSMALLINT column = OpenNumberRow(shape, decimal);
        ExpectGetData(column, {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
        ExpectGetData(column, {SQL_C_CHAR, 0, SQL_SUCCESS_WITH_INFO, "01004", "", 0});
        ExpectGetData(column, {SQL_C_CHAR, 1, SQL_SUCCESS, "", "", 0});
        ExpectGetData(column, {SQL_C_CHAR, 64, SQL_NO_DATA, "", "", 0});
        SQLCloseCursor(stmt_);

        for (SQLSMALLINT then : {SQL_C_SLONG, SQL_C_BINARY, SQL_C_WCHAR}) {
            column = OpenNumberRow(shape, decimal);
            ExpectGetData(column, {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
            ExpectGetData(column, {then, 16, SQL_SUCCESS, "", "", 0});
            ExpectGetData(column, {SQL_C_CHAR, 64, SQL_NO_DATA, "", "", 0});
            SQLCloseCursor(stmt_);
        }

        // Out of range for each of these targets, and still nothing to convert.
        for (SQLSMALLINT then : {SQL_C_STINYINT, SQL_C_SSHORT, SQL_C_BIT, SQL_C_DOUBLE}) {
            column = OpenNumberRow(shape, "CAST(12345678901.5 AS DECIMAL(18,1))");
            ExpectGetData(column,
                          {SQL_C_CHAR, 12, SQL_SUCCESS_WITH_INFO, "01004", "12345678901", 13});
            ExpectGetData(column, {then, 16, SQL_SUCCESS, "", "", 0});
            ExpectGetData(column, {SQL_C_CHAR, 64, SQL_NO_DATA, "", "", 0});
            SQLCloseCursor(stmt_);
        }

        column = OpenNumberRow(shape, decimal);
        ExpectGetData(column, {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
        ExpectGetData(column, {SQL_C_TYPE_DATE, 16, SQL_ERROR, "07006", "", 0});
        ExpectGetData(column, {SQL_C_CHAR, 64, SQL_SUCCESS, "", "", 0});
        ExpectGetData(column, {SQL_C_CHAR, 64, SQL_NO_DATA, "", "", 0});
        SQLCloseCursor(stmt_);

        for (SQLSMALLINT then : {SQL_C_CHAR, SQL_C_SLONG}) {
            column = OpenNumberRow(shape, "CAST(1234567.0000 AS DECIMAL(18,4))");
            ExpectGetData(column, {SQL_C_CHAR, 3, SQL_ERROR, "22003", "", 0});
            ExpectGetData(column, {then, 64, SQL_NO_DATA, "", "", 0});
            SQLCloseCursor(stmt_);
        }
    }
}

// A truncated value left without its follow-up must not colour the next value
// read at the same ordinal.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, GetDataTruncationDoesNotLeakIntoTheNextValue,
                  odbc_concurrency::kAllModes) {
    const std::string two_rows = "SELECT v FROM (VALUES (1, CAST(12.3400 AS DECIMAL(18,4))), "
                                 "(2, CAST(56.7800 AS DECIMAL(18,4)))) AS t(o, v) ORDER BY o";
    ASSERT_SQL_OK(ExecDirect(two_rows), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectGetData(1, {SQL_C_CHAR, 3, SQL_SUCCESS_WITH_INFO, "01004", "12", 7});
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectGetData(1, {SQL_C_CHAR, 64, SQL_SUCCESS, "", "56.7800", 7});
    SQLCloseCursor(stmt_);

    for (bool close_cursor : {true, false}) {
        SCOPED_TRACE(close_cursor ? "SQLCloseCursor" : "SQLFreeStmt(SQL_CLOSE)");
        ASSERT_SQL_OK(ExecDirect(two_rows), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        ExpectGetData(1, {SQL_C_WCHAR, 6, SQL_SUCCESS_WITH_INFO, "01004", "12", 14});
        if (close_cursor) {
            ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
        } else {
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        }
        ASSERT_SQL_OK(ExecDirect(two_rows), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        ExpectGetData(1, {SQL_C_WCHAR, 64, SQL_SUCCESS, "", "12.3400", 14});
        SQLCloseCursor(stmt_);
    }
}

// Registry entry 58 through SQLGetData. Asserted per leg so a msodbcsql build
// that changes this fails here.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, GetDataWcharDecimalIntegerOverflow,
                  odbc_concurrency::kAllModes) {
    OpenNumberRow(RowShape::alone, "CAST(1234567.0000 AS DECIMAL(18,4))");
    if (ComparingMsodbcsql()) {
        ExpectGetData(1, {SQL_C_WCHAR, 14, SQL_SUCCESS, "", "123456", 12});
    } else {
        ExpectGetData(1, {SQL_C_WCHAR, 14, SQL_ERROR, "22003", "", 0});
    }
    ExpectGetData(1, {SQL_C_WCHAR, 64, SQL_NO_DATA, "", "", 0});
    SQLCloseCursor(stmt_);
}

// Registry entry 59. msodbcsql marks a SQL_C_DEFAULT read done even when it
// truncated, so its next call is SQL_NO_DATA; this driver resolves the default
// to SQL_C_CHAR first and answers like SQL_C_CHAR. Asserted per leg.
ODBC_TEST_F_MODES(NumericTextTruncationLiveTest, GetDataDefaultTruncationFollowUp,
                  odbc_concurrency::kAllModes) {
    for (const char* expr : {"CAST(12.3400 AS DECIMAL(18,4))", "CAST(12.34 AS MONEY)"}) {
        SCOPED_TRACE(expr);
        OpenNumberRow(RowShape::alone, expr);
        ExpectGetData(1, {SQL_C_DEFAULT, 4, SQL_SUCCESS_WITH_INFO, "01004",
                          std::string(expr).find("MONEY") != std::string::npos ? "12." : "12", 7});
        if (!ComparingMsodbcsql()) {
            ExpectGetData(1, {SQL_C_DEFAULT, 64, SQL_SUCCESS, "", "", 0});
        }
        ExpectGetData(1, {SQL_C_DEFAULT, 64, SQL_NO_DATA, "", "", 0});
        SQLCloseCursor(stmt_);
    }
}
