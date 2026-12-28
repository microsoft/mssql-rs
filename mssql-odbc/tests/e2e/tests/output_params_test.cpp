// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <algorithm>
#include <array>
#include <cstdlib>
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

    // The Windows Driver Manager exposes a driver's diagnostics after
    // SQL_NO_DATA; unixODBC drops them (see the README's output-tail note).
#ifdef _WIN32
    static constexpr bool kNoDataDiagnosticsVisible = true;
#else
    static constexpr bool kNoDataDiagnosticsVisible = false;
#endif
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
    // msodbcsql zeroes the indicator of a non-NULL value before converting it.
    EXPECT_EQ(0, length);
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
    // expose a warning after a SQL_NO_DATA fetch. Both drivers read the output
    // with the short final rowset.
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                               reinterpret_cast<SQLPOINTER>(2), 0), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLFetch(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S07");
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_EQ(SQL_NO_DATA, Exhaust());
    EXPECT_EQ(12, output);
}

// Both drivers report an output conversion on the call that reads the
// procedure's return tokens (msodbcsql 18.07.0001): the fetch that reads every
// bound column of the last row or ends a short rowset, the SQL_NO_DATA fetch
// after a row left for SQLGetData, the execute when the row set is empty, or
// the SQLMoreResults that reaches an empty final row set. The terminal
// SQLMoreResults is then a clean SQL_NO_DATA. A block cursor requested before
// execute, or a counted DONEINPROC ahead of the return tokens, moves the report
// to that terminal SQLMoreResults. A rowset filled without reading a bound
// column, including through a binding past the result's last column, leaves
// the report to the next fetch.
ODBC_TEST_F(OutputParamsTest, ExhaustedFastPathReportsConversionWarningsAndErrorsOnce) {
    struct Shape {
        const char* name;
        const char* rows;
        SQLUSMALLINT bind_column;  // 0 leaves the result unbound
        SQLULEN rowset;
        int reporting_call;  // 0 is the execute, n the nth fetch, -1 SQLMoreResults
        SQLRETURN warning_rc;
        SQLRETURN error_rc;
    };
    const Shape shapes[] = {
        {"bound last row", "SELECT 1", 1, 1, 1, SQL_SUCCESS_WITH_INFO, SQL_ERROR},
        {"row left for SQLGetData", "SELECT 1", 0, 1, 2, SQL_NO_DATA, SQL_ERROR},
        {"short rowset", "SELECT 1", 0, 2, 1, SQL_SUCCESS_WITH_INFO, SQL_SUCCESS_WITH_INFO},
        {"empty row set", "SELECT 1 WHERE 1 = 0", 1, 1, 0, SQL_SUCCESS_WITH_INFO, SQL_ERROR},
        {"empty final row set", "SELECT 1; SELECT 1 WHERE 1 = 0", 1, 1, -1,
         SQL_SUCCESS_WITH_INFO, SQL_ERROR},
        {"full unbound rowset", "SELECT 1 UNION ALL SELECT 2", 0, 2, 2, SQL_NO_DATA,
         SQL_ERROR},
        {"full rowset, binding past the last column", "SELECT 1 UNION ALL SELECT 2", 2, 2, 2,
         SQL_NO_DATA, SQL_ERROR},
    };
    int proc = 0;
    for (const auto& shape : shapes) {
        const std::string name = "#outputs" + std::to_string(++proc);
        ExecDirect("CREATE PROCEDURE " + name + " @v varchar(8) OUTPUT AS "
                   "SET NOCOUNT ON; " + shape.rows + "; SET @v='abcdefgh'");
        for (bool invalid_conversion : {false, true}) {
            SCOPED_TRACE(std::string(shape.name) + (invalid_conversion ? " 22018" : " 01004"));
            std::array<char, 4> output = {};
            SQLLEN length = -1;
            std::array<SQLINTEGER, 2> column = {-7, -7};
            std::array<SQLLEN, 2> column_length = {-7, -7};
            ASSERT_SQL_OK(SQLBindParameter(
                              stmt_, 1, SQL_PARAM_OUTPUT,
                              invalid_conversion ? SQL_C_SLONG : SQL_C_CHAR,
                              SQL_VARCHAR, 8, 0, output.data(), output.size(), &length),
                          SQL_HANDLE_STMT, stmt_);
            if (shape.bind_column != 0) {
                ASSERT_SQL_OK(SQLBindCol(stmt_, shape.bind_column, SQL_C_SLONG, column.data(), 0,
                                         column_length.data()),
                              SQL_HANDLE_STMT, stmt_);
            }
            bool failed = false;
            auto observe = [&](int call, SQLRETURN rc) {
                SCOPED_TRACE(call);
                const auto state = StmtDiagState();
                if (call != shape.reporting_call) {
                    EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA) << rc;
                    EXPECT_EQ("", state);
                    return;
                }
                EXPECT_EQ(invalid_conversion ? shape.error_rc : shape.warning_rc, rc);
                if (rc != SQL_NO_DATA || kNoDataDiagnosticsVisible) {
                    EXPECT_EQ(invalid_conversion ? "22018" : "01004", state);
                }
                failed = rc == SQL_ERROR;
            };
            observe(0, Direct("{call " + name + "(?)}"));
            if (!failed) {
                ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                           reinterpret_cast<SQLPOINTER>(shape.rowset), 0),
                              SQL_HANDLE_STMT, stmt_);
                SQLRETURN rc;
                int call = 0;
                do {
                    rc = SQLFetch(stmt_);
                    observe(++call, rc);
                } while (SQL_SUCCEEDED(rc) && call < 4);
                rc = SQLMoreResults(stmt_);
                if (shape.reporting_call == -1) {
                    observe(-1, rc);
                    if (rc == SQL_SUCCESS_WITH_INFO) {
                        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
                    }
                    rc = SQLMoreResults(stmt_);
                }
                EXPECT_EQ(SQL_NO_DATA, rc);
                EXPECT_EQ("", StmtDiagState());
            }
            if (invalid_conversion) {
                EXPECT_EQ((std::array<char, 4>{}), output);
                EXPECT_EQ(0, length);
            } else {
                EXPECT_STREQ("abc", output.data());
                EXPECT_EQ(8, length);
            }
            if (shape.bind_column == 2) {
                EXPECT_EQ((std::array<SQLINTEGER, 2>{-7, -7}), column);
                EXPECT_EQ((std::array<SQLLEN, 2>{-7, -7}), column_length);
            }
            EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                       reinterpret_cast<SQLPOINTER>(1), 0),
                          SQL_HANDLE_STMT, stmt_);
        }
    }

    // A block cursor requested before execute (SQL_ATTR_ROW_ARRAY_SIZE or
    // SQL_ROWSET_SIZE, and for a prepared statement before both SQLPrepare and
    // SQLExecute). msodbcsql asks for a server cursor, which SQL Server declines
    // for the call with 01000 (parity deviation 57), and still reads the return
    // tokens only when SQLMoreResults ends the batch, whether or not the row
    // set is empty. A size set only after SQLPrepare gets a default result set,
    // reported as in the shapes above.
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool msodbcsql = target && std::string(target) == "msodbcsql";
    struct Request {
        const char* name;
        SQLINTEGER attribute;
        bool prepared;
        bool before_prepare;
    };
    const Request requests[] = {
        {"direct array size", SQL_ATTR_ROW_ARRAY_SIZE, false, false},
        {"direct rowset size", SQL_ROWSET_SIZE, false, false},
        {"array size before prepare", SQL_ATTR_ROW_ARRAY_SIZE, true, true},
        {"array size after prepare", SQL_ATTR_ROW_ARRAY_SIZE, true, false},
    };
    for (const auto& request : requests) {
        for (const char* proc : {"#outputs1", "#outputs4"}) {
            const bool empty = std::string(proc) == "#outputs4";
            const bool deferred = !request.prepared || request.before_prepare;
            for (bool invalid_conversion : {false, true}) {
                SCOPED_TRACE(std::string(request.name) + " " + proc +
                             (invalid_conversion ? " 22018" : " 01004"));
                const std::string expected_state = invalid_conversion ? "22018" : "01004";
                std::array<char, 4> output = {};
                SQLLEN length = -1;
                ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT,
                                              invalid_conversion ? SQL_C_SLONG : SQL_C_CHAR,
                                              SQL_VARCHAR, 8, 0, output.data(), output.size(),
                                              &length),
                              SQL_HANDLE_STMT, stmt_);
                auto request_rowset = [&](SQLULEN size) {
                    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, request.attribute,
                                               reinterpret_cast<SQLPOINTER>(size), 0),
                                  SQL_HANDLE_STMT, stmt_);
                };
                const std::string call = std::string("{call ") + proc + "(?)}";
                SQLRETURN execute_rc;
                if (request.prepared) {
                    if (request.before_prepare) {
                        request_rowset(2);
                    }
                    auto text = ODBCTestUtils::ToSqlTStr(call);
                    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS),
                                  SQL_HANDLE_STMT, stmt_);
                    request_rowset(2);
                    execute_rc = SQLExecute(stmt_);
                } else {
                    request_rowset(2);
                    execute_rc = Direct(call);
                }
                // Only the call that reads the return tokens reports them.
                bool reported = false;
                auto observe = [&](bool reporting, SQLRETURN rc, SQLRETURN expected_rc) {
                    if (!reporting) {
                        EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA) << rc;
                        EXPECT_EQ("", StmtDiagState());
                        return;
                    }
                    reported = true;
                    EXPECT_EQ(expected_rc, rc);
                    if (rc != SQL_NO_DATA || kNoDataDiagnosticsVisible) {
                        EXPECT_EQ(expected_state, StmtDiagState());
                    }
                };
                if (deferred) {
                    EXPECT_EQ(msodbcsql ? SQL_SUCCESS_WITH_INFO : SQL_SUCCESS, execute_rc);
                } else {
                    observe(empty, execute_rc,
                            invalid_conversion ? SQL_ERROR : SQL_SUCCESS_WITH_INFO);
                }
                if (execute_rc != SQL_ERROR) {
                    SQLRETURN rc;
                    int fetches = 0;
                    do {
                        rc = SQLFetch(stmt_);
                        // A block fetch reports a failed output conversion
                        // as a warning, as in the short-rowset shape.
                        observe(!deferred && !empty && fetches == 0, rc, SQL_SUCCESS_WITH_INFO);
                    } while (SQL_SUCCEEDED(rc) && ++fetches < 4);
                    if (deferred) {
                        EXPECT_EQ(-1, length);
                    }
                    observe(deferred, SQLMoreResults(stmt_),
                            invalid_conversion ? SQL_ERROR : SQL_NO_DATA);
                }
                EXPECT_TRUE(reported);
                EXPECT_EQ(invalid_conversion ? 0 : 8, length);
                EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
                ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
                request_rowset(1);
            }
        }
    }

    // A count-first batch under a block cursor also reports on the terminal
    // SQLMoreResults. msodbcsql's execute lands on a separate result carrying
    // the 01000 (SQLRowCount -1) and reaches the count one SQLMoreResults later
    // than this driver (parity deviation 57).
    for (const char* rows : {"SELECT 1", "SELECT 1 WHERE 1 = 0"}) {
        const std::string name = "#outputs" + std::to_string(++proc);
        ExecDirect("CREATE PROCEDURE " + name + " @v varchar(8) OUTPUT AS "
                   "SET NOCOUNT OFF; DECLARE @t TABLE (a int); INSERT @t VALUES (1); "
                   "SET NOCOUNT ON; " + rows + "; SET @v='abcdefgh'");
        const bool empty = std::string(rows) != "SELECT 1";
        for (bool invalid_conversion : {false, true}) {
            SCOPED_TRACE(std::string("count first ") + rows +
                         (invalid_conversion ? " 22018" : " 01004"));
            std::array<char, 4> output = {};
            SQLLEN length = -1;
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT,
                                          invalid_conversion ? SQL_C_SLONG : SQL_C_CHAR,
                                          SQL_VARCHAR, 8, 0, output.data(), output.size(),
                                          &length),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                       reinterpret_cast<SQLPOINTER>(2), 0),
                          SQL_HANDLE_STMT, stmt_);
            auto positioned = [&](SQLSMALLINT expected_columns, SQLLEN expected_count) {
                SQLSMALLINT columns = -1;
                ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
                EXPECT_EQ(expected_columns, columns);
                if (expected_columns == 0) {
                    SQLLEN count = 0;
                    ASSERT_SQL_OK(SQLRowCount(stmt_, &count), SQL_HANDLE_STMT, stmt_);
                    EXPECT_EQ(expected_count, count);
                }
            };
            const SQLRETURN execute_rc = Direct("{call " + name + "(?)}");
            if (msodbcsql) {
                EXPECT_EQ(SQL_SUCCESS_WITH_INFO, execute_rc);
                EXPECT_EQ("01000", StmtDiagState());
                positioned(0, -1);
                ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
            } else {
                EXPECT_EQ(SQL_SUCCESS, execute_rc);
            }
            EXPECT_EQ("", StmtDiagState());
            positioned(0, 1);
            ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
            EXPECT_EQ("", StmtDiagState());
            positioned(1, 0);
            if (!empty) {
                EXPECT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                EXPECT_EQ("", StmtDiagState());
            }
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(-1, length);
            const SQLRETURN rc = SQLMoreResults(stmt_);
            EXPECT_EQ(invalid_conversion ? SQL_ERROR : SQL_NO_DATA, rc);
            if (invalid_conversion || kNoDataDiagnosticsVisible) {
                EXPECT_EQ(invalid_conversion ? "22018" : "01004", StmtDiagState());
            }
            EXPECT_EQ(invalid_conversion ? 0 : 8, length);
            EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                       reinterpret_cast<SQLPOINTER>(1), 0),
                          SQL_HANDLE_STMT, stmt_);
        }
    }

    // Under NOCOUNT OFF the trailing assignment's DONEINPROC carries a count
    // (SELECT-tagged), and msodbcsql stops reading there, leaving the report to
    // the terminal SQLMoreResults with or without an earlier DML count; PRINT
    // and RAISERROR do not defer, and NOCOUNT ON before the assignment reports
    // on the fetch (DmlOutputTest) (msodbcsql 18.07.0001).
    const char* counted[] = {
        "SELECT 1",
        "SELECT 1 WHERE 1 = 0",
        "INSERT @t VALUES (1); SELECT 1",
        "INSERT @t VALUES (1); SELECT 1 WHERE 1 = 0",
        "SELECT 1; INSERT @t VALUES (1); SELECT 2",
    };
    for (const char* rows : counted) {
        const std::string name = "#outputs" + std::to_string(++proc);
        ExecDirect("CREATE PROCEDURE " + name + " @v varchar(8) OUTPUT AS "
                   "SET NOCOUNT OFF; DECLARE @t TABLE (a int); " + rows +
                   "; SET @v='abcdefgh'");
        for (bool invalid_conversion : {false, true}) {
            SCOPED_TRACE(std::string("counted ") + rows +
                         (invalid_conversion ? " 22018" : " 01004"));
            std::array<char, 4> output = {};
            SQLLEN length = -1;
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT,
                                          invalid_conversion ? SQL_C_SLONG : SQL_C_CHAR,
                                          SQL_VARCHAR, 8, 0, output.data(), output.size(),
                                          &length),
                          SQL_HANDLE_STMT, stmt_);
            SQLRETURN rc = Direct("{call " + name + "(?)}");
            int results = 0;
            while (rc == SQL_SUCCESS && ++results < 6) {
                EXPECT_EQ("", StmtDiagState());
                SQLSMALLINT columns = 0;
                ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
                if (columns > 0) {
                    do {
                        rc = SQLFetch(stmt_);
                        EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA) << rc;
                        EXPECT_EQ("", StmtDiagState());
                    } while (rc == SQL_SUCCESS);
                }
                EXPECT_EQ(-1, length);
                rc = SQLMoreResults(stmt_);
            }
            EXPECT_EQ(invalid_conversion ? SQL_ERROR : SQL_NO_DATA, rc);
            if (invalid_conversion || kNoDataDiagnosticsVisible) {
                EXPECT_EQ(invalid_conversion ? "22018" : "01004", StmtDiagState());
            }
            EXPECT_EQ(invalid_conversion ? 0 : 8, length);
            EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        }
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
