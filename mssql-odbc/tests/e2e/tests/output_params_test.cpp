// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <algorithm>
#include <array>
#include <iterator>
#include <string>

class OutputParamsTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection());
        Connect();
        SQLCHAR version[32] = {};
        ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                      SQL_HANDLE_DBC, dbc_);
        RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    }

    SQLRETURN Direct(const std::string& sql, SQLHSTMT stmt = SQL_NULL_HSTMT) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt == SQL_NULL_HSTMT ? stmt_ : stmt,
                             const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    void BindInt(SQLUSMALLINT ordinal, SQLINTEGER& value, SQLLEN& length) {
        ASSERT_SQL_OK(SQLBindParameter(stmt_, ordinal, SQL_PARAM_OUTPUT,
                                      SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                      &value, 0, &length),
                      SQL_HANDLE_STMT, stmt_);
    }

    SQLRETURN Exhaust(SQLRETURN rc = SQL_SUCCESS) {
        while (rc == SQL_SUCCESS) rc = SQLMoreResults(stmt_);
        return rc;
    }

    void FetchOnlyRow() {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER row = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &row, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(1, row);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    }
};

// Benefits-from-mock-tds: assert the return tokens are captured before the
// connection's client is published idle, not just the later buffer contents.
ODBC_TEST_F(OutputParamsTest, PendingValuesSurviveAnotherStatementUsingTheConnection) {
    ExecDirect("CREATE PROCEDURE #outputs @v int OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v=73; RETURN 19");
    SQLINTEGER status = -1, output = -1;
    SQLLEN status_length = -1, output_length = -1;
    BindInt(1, status, status_length);
    BindInt(2, output, output_length);
    ASSERT_SQL_OK(Direct("{?=call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, status);
    FetchOnlyRow();

    SQLHSTMT other = AllocStmt();
    ASSERT_NE(nullptr, other);
    ASSERT_SQL_OK(Direct("SELECT 2", other), SQL_HANDLE_STMT, other);
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(73, output);
    EXPECT_EQ(19, status);
    EXPECT_EQ(sizeof(SQLINTEGER), output_length);
    EXPECT_EQ(sizeof(SQLINTEGER), status_length);
    output = -2;
    status = -2;
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(-2, output);
    EXPECT_EQ(-2, status);
    FreeStmt(other);
}

ODBC_TEST_F(OutputParamsTest, ResetBindingsDiscardsPendingWrites) {
    ExecDirect("CREATE PROCEDURE #outputs @v int OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v=73");
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    BindInt(1, output, length);
    ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, output);
    // Change bindings before fetching can consume the RPC return tokens.
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    FetchOnlyRow();
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, length);
}

ODBC_TEST_F(OutputParamsTest, NonAsciiCharacterOutputUsesNativeClientEncoding) {
    ExecDirect("CREATE PROCEDURE #native_output @v nvarchar(16) OUTPUT AS "
               "SET NOCOUNT ON; SET @v=NCHAR(233)+NCHAR(8364)+NCHAR(241)");
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("\xC3\xA9\xE2\x82\xAC\xC3\xB1");
    std::array<SQLCHAR, 64> output;
    output.fill(0xCC);
    SQLLEN length = -99;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                  SQL_WVARCHAR, 16, 0, output.data(),
                                  output.size(), &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NO_DATA, Exhaust(Direct("{call #native_output(?)}")));
    ASSERT_EQ(static_cast<SQLLEN>(expected.size()), length);
    EXPECT_EQ(expected, std::string(reinterpret_cast<const char*>(output.data()), expected.size()));
    EXPECT_EQ(0, output[expected.size()]);
    EXPECT_EQ(0xCC, output[expected.size() + 1]);
}

ODBC_TEST_F(OutputParamsTest, RebindingRedirectsPendingWrites) {
    ExecDirect("CREATE PROCEDURE #outputs @v int OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v=73");
    SQLINTEGER old_output = -1, new_output = -2;
    SQLLEN old_length = -1, new_length = -2;
    BindInt(1, old_output, old_length);
    ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, old_output);
    BindInt(1, new_output, new_length);
    FetchOnlyRow();
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(-1, old_output);
    EXPECT_EQ(-1, old_length);
    EXPECT_EQ(73, new_output);
    EXPECT_EQ(sizeof(SQLINTEGER), new_length);
}

ODBC_TEST_F(OutputParamsTest, CurrentBindOffsetDisplacesAllDescriptorPointers) {
    ExecDirect("CREATE PROCEDURE #outputs @v int OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v=73");
    std::array<SQLINTEGER, 4> values = {-1, -1, -1, -1};
    std::array<SQLLEN, 2> indicators = {-1, -1}, lengths = {-1, -1};
    SQLLEN offset = 0;
    BindInt(1, values[0], indicators[0]);
    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 1, SQL_DESC_OCTET_LENGTH_PTR, lengths.data(), 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_PARAM_BIND_OFFSET_PTR, &offset, 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, values[0]);
    offset = sizeof(SQLLEN);
    FetchOnlyRow();
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(-1, values[0]);
    EXPECT_EQ(73, values[sizeof(SQLLEN) / sizeof(SQLINTEGER)]);
    EXPECT_EQ(-1, indicators[0]);
    EXPECT_EQ(-1, lengths[0]);
    EXPECT_EQ(0, indicators[1]);
    EXPECT_EQ(sizeof(SQLINTEGER), lengths[1]);
}

// AB#49060: outputs are written after the result sets, so the APD offset
// pointer in force then (not at execute) decides where they land.
ODBC_TEST_F(OutputParamsTest, WriteBackFollowsAnApdOffsetPointerRepointedAfterExecute) {
    const SQLRETURN created = Direct("CREATE PROCEDURE #outputs @v int OUTPUT AS "
                                     "SET NOCOUNT ON; SELECT 1; SET @v=73");
    if (!SQL_SUCCEEDED(created)) {
        const std::string error = ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        SCOPED_TRACE(error);
        ASSERT_EQ(SQL_NO_DATA, Exhaust());
        SQLHSTMT probe = AllocStmt();
        ASSERT_NE(nullptr, probe) << error;
        ASSERT_SQL_OK(Direct(
                          "SELECT CONCAT('spid=', @@SPID, ' version=', "
                          "CONVERT(varchar(32), SERVERPROPERTY('ProductVersion')), "
                          "' visible_object_id=', OBJECT_ID('tempdb..#outputs'), "
                          "' catalog_name=', name, ' catalog_object_id=', object_id) "
                          "FROM (VALUES (1)) AS anchor(n) LEFT JOIN tempdb.sys.objects "
                          "ON name LIKE '#outputs%'",
                          probe),
                      SQL_HANDLE_STMT, probe);
        std::string catalog;
        SQLRETURN fetched;
        while ((fetched = SQLFetch(probe)) != SQL_NO_DATA) {
            ASSERT_SQL_OK(fetched, SQL_HANDLE_STMT, probe);
            std::array<SQLCHAR, 512> row = {};
            SQLLEN length = 0;
            ASSERT_SQL_OK(SQLGetData(probe, 1, SQL_C_CHAR, row.data(),
                                    static_cast<SQLLEN>(row.size()), &length),
                          SQL_HANDLE_STMT, probe);
            catalog.append(reinterpret_cast<const char*>(row.data())).append("\n");
        }
        FAIL() << "Procedure creation failed: " << error << "\n" << catalog;
    }
    std::array<SQLINTEGER, 4> values = {-1, -1, -1, -1};
    std::array<SQLLEN, 2> indicators = {-1, -1};
    SQLLEN none = 0;
    SQLLEN one_slot = sizeof(SQLLEN);
    BindInt(1, values[0], indicators[0]);
    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_OFFSET_PTR, &none, 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_OFFSET_PTR, &one_slot, 0),
                  SQL_HANDLE_DESC, apd);
    FetchOnlyRow();
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(-1, values[0]) << "the pointer in force at execute is not the one used";
    EXPECT_EQ(73, values[sizeof(SQLLEN) / sizeof(SQLINTEGER)]);
    EXPECT_EQ(-1, indicators[0]);
    EXPECT_EQ(sizeof(SQLINTEGER), indicators[1]);
}

ODBC_TEST_F(OutputParamsTest, OutputConversionErrorsReachTheApiReturnCode) {
    ExecDirect("CREATE PROCEDURE #outputs @v varchar(8) OUTPUT AS "
               "SET NOCOUNT ON; SET @v='invalid'");
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_SLONG,
                                  SQL_VARCHAR, 8, 0, &output, 0, &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_ERROR, Exhaust(Direct("{call #outputs(?)}")));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22018");
    EXPECT_EQ(-1, output);
}

ODBC_TEST_F(OutputParamsTest, IndicatorOnlyOutputBinding) {
    ExecDirect("CREATE PROCEDURE #indicator @v int OUTPUT AS SET NOCOUNT ON; SET @v=73");
    SQLLEN length = -2;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_SLONG,
                                  SQL_INTEGER, 0, 0, nullptr, 0, &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NO_DATA, Exhaust(Direct("{call #indicator(?)}")));
    EXPECT_EQ(sizeof(SQLINTEGER), length);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Direct("ALTER PROCEDURE #indicator @v int OUTPUT AS SET NOCOUNT ON; SET @v=NULL"),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NO_DATA, Exhaust(Direct("{call #indicator(?)}")));
    EXPECT_EQ(SQL_NULL_DATA, length);
}

ODBC_TEST_F(OutputParamsTest, NullOutputsPreserveCharacterBuffers) {
    struct Source {
        const char* name;
        SQLSMALLINT type;
    };
    for (const auto& source : {Source{"VARCHAR(8)", SQL_VARCHAR},
                               Source{"NVARCHAR(8)", SQL_WVARCHAR}}) {
        SCOPED_TRACE(source.name);
        ExecDirect("CREATE PROCEDURE #null_outputs @v " + std::string(source.name) +
                   " OUTPUT AS SET NOCOUNT ON; SET @v=NULL");
        for (SQLSMALLINT target : {SQL_C_CHAR, SQL_C_WCHAR}) {
            SCOPED_TRACE(target);
            std::array<unsigned char, 32> buffer;
            buffer.fill(0x7E);
            const auto untouched = buffer;
            SQLLEN indicator = -99;
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, target,
                                          source.type, 8, 0, buffer.data(),
                                          buffer.size(), &indicator),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(SQL_NO_DATA, Exhaust(Direct("{call #null_outputs(?)}")));
            EXPECT_EQ(SQL_NULL_DATA, indicator);
            EXPECT_EQ(untouched, buffer);
            ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_RESET_PARAMS));
            ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
        }
        ExecDirect("DROP PROCEDURE #null_outputs");
    }
}

ODBC_TEST_F(OutputParamsTest, IndicatorOnlyCharacterOutputIgnoresBufferLength) {
    ExecDirect("CREATE PROCEDURE #indicator @v varchar(8) OUTPUT AS SET NOCOUNT ON; SET @v='hello'");
    SQLLEN length = -2;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                  SQL_VARCHAR, 8, 0, nullptr, 128, &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, Exhaust(Direct("{call #indicator(?)}")));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(5, length);
}

ODBC_TEST_F(OutputParamsTest, StringTruncationReachesTheApiReturnCode) {
    ExecDirect("CREATE PROCEDURE #outputs @v varchar(8) OUTPUT AS "
               "SET NOCOUNT ON; SET @v='abcdefgh'");
    char output[4] = {};
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                  SQL_VARCHAR, 8, 0, output, sizeof(output), &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, Exhaust(Direct("{call #outputs(?)}")));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_STREQ("abc", output);
    EXPECT_EQ(8, length);
}

ODBC_TEST_F(OutputParamsTest, FractionalTruncationIsNotStringTruncation) {
    ExecDirect("CREATE PROCEDURE #outputs @v float OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v=12.75");
    SQLDOUBLE original_output = -1;
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_DOUBLE,
                                  SQL_DOUBLE, 15, 0, &original_output, 0, &length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, original_output);
    BindInt(1, output, length);
    // Drain the tail while the final rowset is nonempty: unixODBC does not
    // expose the reference driver's warning after a SQL_NO_DATA fetch.
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                               reinterpret_cast<SQLPOINTER>(2), 0), SQL_HANDLE_STMT, stmt_);
    SQLRETURN fractional_rc = SQLFetch(stmt_);
    if (StmtDiagState().empty()) fractional_rc = Exhaust();
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, fractional_rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S07");
    EXPECT_EQ(12, output);
}

ODBC_TEST_F(OutputParamsTest, ExhaustedFastPathReportsConversionWarningsAndErrorsOnce) {
    ExecDirect("CREATE PROCEDURE #outputs @v varchar(8) OUTPUT AS "
               "SET NOCOUNT ON; SELECT 1; SET @v='abcdefgh'");
    for (bool invalid_conversion : {false, true}) {
        SCOPED_TRACE(invalid_conversion);
        std::array<char, 4> output = {};
        SQLLEN length = -1;
        ASSERT_SQL_OK(SQLBindParameter(
                          stmt_, 1, SQL_PARAM_OUTPUT,
                          invalid_conversion ? SQL_C_SLONG : SQL_C_CHAR,
                          SQL_VARCHAR, 8, 0, output.data(), output.size(), &length),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(Direct("{call #outputs(?)}"), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                   reinterpret_cast<SQLPOINTER>(2), 0), SQL_HANDLE_STMT, stmt_);
        const SQLRETURN expected = invalid_conversion ? SQL_ERROR : SQL_SUCCESS_WITH_INFO;
        int outcomes = 0;
        // Inspect diagnostics at the call that consumes the return tokens:
        // retail msodbcsql can do that during fetch, before SQLMoreResults.
        auto observe = [&](SQLRETURN rc) {
            const auto state = StmtDiagState();
            if (!state.empty()) {
                EXPECT_EQ(invalid_conversion ? "22018" : "01004", state);
                EXPECT_EQ(expected, rc);
                ++outcomes;
            } else {
                EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA);
            }
        };
        SQLRETURN rc;
        do {
            rc = SQLFetch(stmt_);
            observe(rc);
        } while (SQL_SUCCEEDED(rc));
        rc = SQLMoreResults(stmt_);
        observe(rc);
        EXPECT_TRUE(rc == expected || rc == SQL_NO_DATA);
        EXPECT_EQ(1, outcomes);
        if (invalid_conversion) {
            EXPECT_EQ((std::array<char, 4>{}), output);
        } else {
            EXPECT_STREQ("abc", output.data());
            EXPECT_EQ(8, length);
        }
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// Run-unique inputs, outputs, an input/output value and a return status through
// one procedure executed twice, so under the concurrent modes a value written
// into another worker's buffer, or left from the previous execute, fails here.
// The procedure is named per worker and iteration and recreated by a retried
// /SharedDbc attempt, so workers sharing a session never share it.
ODBC_TEST_F_MODES(OutputParamsTest, RunUniqueOutputParametersReturnToTheirOwnBuffers,
                  odbc_concurrency::kAllModes) {
    const std::string proc =
        "#outputs_w" + std::to_string(Worker()) + "_i" + std::to_string(Iteration());
    const SQLRETURN dropped =
        Direct("IF OBJECT_ID('tempdb.." + proc + "') IS NOT NULL DROP PROCEDURE " + proc);
    ASSERT_TRUE(dropped == SQL_SUCCESS || dropped == SQL_NO_DATA)
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Direct("CREATE PROCEDURE " + proc +
                         " @i int, @t nvarchar(64), @o int OUTPUT, @s nvarchar(80) OUTPUT,"
                         " @io int OUTPUT AS SET NOCOUNT ON; SET @o = @i * 2 + 1;"
                         " SET @s = @t + N'!'; SET @io = @io + 7; RETURN @i"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER status = 0, input = 0, output = 0, in_out = 0;
    SQLWCHAR text[65] = {};
    SQLWCHAR result[81] = {};
    SQLLEN status_length = 0, input_length = 0, text_length = SQL_NTS;
    SQLLEN output_length = 0, result_length = 0, in_out_length = 0;
    const SqlTString call =
        ODBCTestUtils::ToSqlTStr("{? = call " + proc + "(?, ?, ?, ?, ?)}");
    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(call.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &status, 0, &status_length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &input, 0, &input_length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_WCHAR, SQL_WVARCHAR, 64, 0,
                                   text, sizeof(text), &text_length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_OUTPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &output, 0, &output_length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 5, SQL_PARAM_OUTPUT, SQL_C_WCHAR, SQL_WVARCHAR, 80, 0,
                                   result, sizeof(result), &result_length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 6, SQL_PARAM_INPUT_OUTPUT, SQL_C_SLONG, SQL_INTEGER,
                                   10, 0, &in_out, 0, &in_out_length),
                  SQL_HANDLE_STMT, stmt_);

    for (int round = 0; round < 2; ++round) {
        SCOPED_TRACE(round);
        const std::string token = WorkerToken("output") + "-r" + std::to_string(round);
        input = (Worker() * 1000 + Iteration() % 1000) * 10 + round;
        std::fill(std::begin(text), std::end(text), SQLWCHAR{0});
        std::copy(token.begin(), token.end(), text);
        std::fill(std::begin(result), std::end(result), SQLWCHAR{0});
        status = output = -1;
        in_out = input + 3;
        status_length = output_length = result_length = -1;
        in_out_length = 0;

        const SQLRETURN rc = SQLExecute(stmt_);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA)
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_NO_DATA, Exhaust(rc));
        EXPECT_EQ(input, status);
        EXPECT_EQ(input * 2 + 1, output);
        EXPECT_EQ(input + 10, in_out);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), status_length);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), output_length);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), in_out_length);
        const std::string expected = token + "!";
        ASSERT_EQ(static_cast<SQLLEN>(expected.size() * sizeof(SQLWCHAR)), result_length);
        EXPECT_TRUE(std::equal(expected.begin(), expected.end(), result)) << "nvarchar output";
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Direct("DROP PROCEDURE " + proc), SQL_HANDLE_STMT, stmt_);
}

// Every output type the driver can declare that a RETURNVALUE carries as a
// fixed-length or INTN/FLTN/BITN/GUID value, after a row set and with a NULL
// round between two valued ones, so a stale or misdecoded output fails here.
// These are the outputs mssql-tds reads from a buffered procedure tail without
// its async parser; the others take that parser and are covered above.
ODBC_TEST_F(OutputParamsTest, FixedWidthOutputsAfterARowSetRoundTripWithNulls) {
    SQLCHAR null_round = 0;
    SQLCHAR ti = 0, b = 0;
    SQLSMALLINT si = 0;
    SQLINTEGER i = 0;
    SQLBIGINT bi = 0;
    SQLREAL r = 0;
    SQLDOUBLE f = 0;
    SQLGUID g = {};
    std::array<SQLLEN, 9> lengths = {};
    // The outputs are assigned before the row set, so their RETURNVALUEs
    // follow its DONEINPROC directly, as sp_prepexec's own @handle does.
    const SqlTString call = ODBCTestUtils::ToSqlTStr(
        "SET NOCOUNT ON; DECLARE @null bit = ?; SELECT"
        " ? = CASE @null WHEN 0 THEN 200 END, ? = CASE @null WHEN 0 THEN -30000 END,"
        " ? = CASE @null WHEN 0 THEN -2000000000 END,"
        " ? = CASE @null WHEN 0 THEN -9000000000000000000 END,"
        " ? = CASE @null WHEN 0 THEN 1.5 END, ? = CASE @null WHEN 0 THEN -2.25 END,"
        " ? = CASE @null WHEN 0 THEN 1 END,"
        " ? = CASE @null WHEN 0 THEN '6F9619FF-8B86-D011-B42D-00C04FC964FF' END;"
        " SELECT 7 AS r");
    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(call.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    struct Binding {
        SQLSMALLINT direction, c_type, sql_type;
        SQLPOINTER value;
    };
    const std::array<Binding, 9> bindings = {{
        {SQL_PARAM_INPUT, SQL_C_BIT, SQL_BIT, &null_round},
        {SQL_PARAM_OUTPUT, SQL_C_UTINYINT, SQL_TINYINT, &ti},
        {SQL_PARAM_OUTPUT, SQL_C_SSHORT, SQL_SMALLINT, &si},
        {SQL_PARAM_OUTPUT, SQL_C_SLONG, SQL_INTEGER, &i},
        {SQL_PARAM_OUTPUT, SQL_C_SBIGINT, SQL_BIGINT, &bi},
        {SQL_PARAM_OUTPUT, SQL_C_FLOAT, SQL_REAL, &r},
        {SQL_PARAM_OUTPUT, SQL_C_DOUBLE, SQL_FLOAT, &f},
        {SQL_PARAM_OUTPUT, SQL_C_BIT, SQL_BIT, &b},
        {SQL_PARAM_OUTPUT, SQL_C_GUID, SQL_GUID, &g},
    }};
    for (SQLUSMALLINT n = 0; n < bindings.size(); ++n) {
        const Binding& binding = bindings[n];
        ASSERT_SQL_OK(SQLBindParameter(stmt_, n + 1, binding.direction, binding.c_type,
                                       binding.sql_type, 0, 0, binding.value, 0, &lengths[n]),
                      SQL_HANDLE_STMT, stmt_);
    }

    for (const bool nulls : {false, true, false}) {
        SCOPED_TRACE(nulls ? "NULL round" : "valued round");
        null_round = nulls ? 1 : 0;
        ti = b = 0xAA;
        si = 0x5A5A;
        i = bi = -1;
        r = f = -1;
        g = {};
        lengths.fill(-7);
        lengths[0] = 0;

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER row = 0;
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, &row, 0, nullptr), SQL_HANDLE_STMT,
                      stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(7, row);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        EXPECT_EQ(SQL_NO_DATA, Exhaust());

        if (nulls) {
            for (size_t n = 1; n < lengths.size(); ++n) {
                EXPECT_EQ(SQL_NULL_DATA, lengths[n]) << "parameter " << n + 1;
            }
        } else {
            EXPECT_EQ(200, ti);
            EXPECT_EQ(-30000, si);
            EXPECT_EQ(-2000000000, i);
            EXPECT_EQ(-9000000000000000000LL, bi);
            EXPECT_EQ(1.5f, r);
            EXPECT_EQ(-2.25, f);
            EXPECT_EQ(1, b);
            EXPECT_EQ(0x6F9619FFu, g.Data1);
            EXPECT_EQ(0x8B86, g.Data2);
            EXPECT_EQ(0xD011, g.Data3);
            const std::array<unsigned char, 8> tail = {0xB4, 0x2D, 0x00, 0xC0,
                                                       0x4F, 0xC9, 0x64, 0xFF};
            EXPECT_TRUE(std::equal(tail.begin(), tail.end(), g.Data4)) << "GUID Data4";
            const std::array<SQLLEN, 8> sizes = {1, 2, 4, 8, 4, 8, 1, sizeof(SQLGUID)};
            for (size_t n = 0; n < sizes.size(); ++n) {
                EXPECT_EQ(sizes[n], lengths[n + 1]) << "parameter " << n + 2;
            }
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
}
