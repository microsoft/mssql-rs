// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <array>
#include <cstdlib>
#include <cstring>
#include <initializer_list>
#include <string>

class CallRoutingTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection());
        Connect();
    }

    SQLRETURN Direct(const std::string& sql) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    SQLRETURN Prepare(const std::string& sql) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLPrepare(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    void BindInt(SQLUSMALLINT ordinal, SQLSMALLINT direction,
                 SQLINTEGER& value, SQLLEN& length) {
        ASSERT_SQL_OK(SQLBindParameter(stmt_, ordinal, direction, SQL_C_SLONG,
                                      SQL_INTEGER, 10, 0, &value, 0, &length),
                      SQL_HANDLE_STMT, stmt_);
    }

    void SetParameterName(SQLSMALLINT ordinal, const std::string& name) {
        SQLHDESC ipd = SQL_NULL_HDESC;
        ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        std::basic_string<SQLWCHAR> wide_name(name.begin(), name.end());
        ASSERT_SQL_OK(SQLSetDescFieldW(ipd, ordinal, SQL_DESC_NAME,
                                      wide_name.data(), SQL_NTS),
                      SQL_HANDLE_DESC, ipd);
    }

    void Exhaust() {
        SQLRETURN rc;
        while (SQL_SUCCEEDED(rc = SQLMoreResults(stmt_))) {}
        ASSERT_EQ(SQL_NO_DATA, rc) << StmtDiagState();
    }
};

ODBC_TEST_F(CallRoutingTest, OutputOnlyIgnoresDestinationContents) {
    ExecDirect("CREATE PROCEDURE #route @v varchar(8) OUTPUT AS SET @v='ok'");
    for (bool with_indicator : {true, false}) {
        SCOPED_TRACE(with_indicator);
        std::array<char, 8> value;
        value.fill('x');
        SQLLEN length = SQL_DATA_AT_EXEC;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                      SQL_VARCHAR, value.size(), 0, value.data(),
                                      value.size(), with_indicator ? &length : nullptr),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(Direct("{call #route(?)}"), SQL_HANDLE_STMT, stmt_);
        Exhaust();
        EXPECT_EQ(std::string("ok"), value.data());
        if (with_indicator) EXPECT_EQ(2, length);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// Benefits-from-mock-tds: assert named text RPC declarations for both streamed
// and buffered DAE, rather than just the result and return-value round trip.
ODBC_TEST_F(CallRoutingTest, DataAtExecutionKeepsNamedArgumentsAndReturnVariable) {
    ExecDirect("CREATE PROCEDURE #route @v varchar(max) AS "
               "SELECT @v; RETURN 37");
    for (SQLSMALLINT sql_type : {SQL_VARCHAR, SQL_INTEGER}) {
        for (bool returns_status : {false, true}) {
            SCOPED_TRACE(sql_type);
            SCOPED_TRACE(returns_status);
            SQLINTEGER status = -1;
            SQLLEN status_length = SQL_DATA_AT_EXEC;
            if (returns_status) BindInt(1, SQL_PARAM_OUTPUT, status, status_length);
            char token = 0;
            SQLLEN length = SQL_DATA_AT_EXEC;
            ASSERT_SQL_OK(SQLBindParameter(stmt_, returns_status ? 2 : 1,
                                          SQL_PARAM_INPUT, SQL_C_CHAR, sql_type,
                                          sql_type == SQL_INTEGER ? 10 : 0, 0,
                                          &token, 0, &length),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_NEED_DATA, Direct(returns_status
                ? "{?=call #route(?)}" : "{call #route(?)}")) << StmtDiagState();
            SQLPOINTER requested = nullptr;
            ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &requested));
            EXPECT_EQ(&token, requested);
            char payload[] = "42";
            ASSERT_SQL_OK(SQLPutData(stmt_, payload, 2), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLParamData(stmt_, &requested), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            char result[8] = {};
            SQLLEN result_length = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, result, sizeof(result),
                                    &result_length), SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(std::string("42"), result);
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            Exhaust();
            if (returns_status) {
                EXPECT_EQ(37, status);
                EXPECT_EQ(sizeof(SQLINTEGER), status_length);
            }
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
        }
    }
}

ODBC_TEST_F(CallRoutingTest, DefaultArgumentsPreservePositions) {
    ExecDirect("CREATE PROCEDURE #route @a int=10,@b int=20,@c int=30 AS "
               "SELECT @a*100+@b*10+@c");
    SQLINTEGER first = 1, last = 3;
    SQLLEN first_length = 0, last_length = 0;
    BindInt(1, SQL_PARAM_INPUT, first, first_length);
    BindInt(2, SQL_PARAM_INPUT, last, last_length);
    for (const char* sql : {"{call #route(?,DEFAULT,?)}", "{call #route(?,,?)}"}) {
        SCOPED_TRACE(sql);
        ASSERT_SQL_OK(Direct(sql), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER result = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(303, result);
        Exhaust();
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// msodbcsql strips inline names in AddRpcSprocParameters (sqlccmd.cpp), then
// ProcessRPCData reads names from the IPD. Set both so the canonical call
// exercises Rust's text fallback and the reference driver's named RPC route.
// Benefits-from-mock-tds: verify the named EXEC text instead of positional RPC.
ODBC_TEST_F(CallRoutingTest, ReorderedNamedInputsPreserveParameterNames) {
    ExecDirect("CREATE PROCEDURE #route @a int,@b int AS SELECT @a*10+@b");
    SQLINTEGER first = 2, second = 1;
    SQLLEN first_length = 0, second_length = 0;
    for (bool prepared : {false, true}) {
        SCOPED_TRACE(prepared);
        const char* sql = "{call #route(@b = ?, @a = ?)}";
        if (prepared) {
            ASSERT_SQL_OK(Prepare(sql), SQL_HANDLE_STMT, stmt_);
        }
        BindInt(1, SQL_PARAM_INPUT, first, first_length);
        BindInt(2, SQL_PARAM_INPUT, second, second_length);
        SetParameterName(1, "@b");
        SetParameterName(2, "@a");
        if (prepared) {
            ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        } else {
            ASSERT_SQL_OK(Direct(sql), SQL_HANDLE_STMT, stmt_);
        }
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER result = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(12, result);
        Exhaust();
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// Benefits-from-mock-tds: verify OUTPUT stays attached to the named argument.
ODBC_TEST_F(CallRoutingTest, ReorderedNamedOutputsPreserveParameterNames) {
    ExecDirect("CREATE PROCEDURE #route @a int,@b int OUTPUT AS "
               "SET @b=@a*10+COALESCE(@b,0)");
    for (bool prepared : {false, true}) {
        for (SQLSMALLINT direction : {SQL_PARAM_OUTPUT, SQL_PARAM_INPUT_OUTPUT}) {
            SCOPED_TRACE(prepared);
            SCOPED_TRACE(direction);
            SQLINTEGER output = 3, input = 7;
            SQLLEN output_length = 0, input_length = 0;
            const char* sql = "{call #route(@b = ?, @a = ?)}";
            if (prepared) {
                ASSERT_SQL_OK(Prepare(sql), SQL_HANDLE_STMT, stmt_);
            }
            BindInt(1, direction, output, output_length);
            BindInt(2, SQL_PARAM_INPUT, input, input_length);
            SetParameterName(1, "@b");
            SetParameterName(2, "@a");
            if (prepared) {
                ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
            } else {
                ASSERT_SQL_OK(Direct(sql), SQL_HANDLE_STMT, stmt_);
            }
            Exhaust();
            EXPECT_EQ(direction == SQL_PARAM_OUTPUT ? 70 : 73, output);
            EXPECT_EQ(sizeof(SQLINTEGER), output_length);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        }
    }
}

// Benefits-from-mock-tds: assert the RPC name's UTF-16 length on the wire.
ODBC_TEST_F(CallRoutingTest, UnicodeProcedureNamesExecuteDirectAndPrepared) {
    for (size_t count : {2, 90}) {
        SCOPED_TRACE(count);
        const std::u16string name = u"[#" + std::u16string(count, u'\u8def') + u"]";
        const std::u16string create = u"CREATE PROCEDURE " + name +
                                     u" @a int AS SELECT @a*2";
        std::basic_string<SQLWCHAR> create_sql(create.begin(), create.end());
        ASSERT_SQL_OK(SQLExecDirectW(stmt_, create_sql.data(), SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        SQLINTEGER input = 21;
        SQLLEN input_length = 0;
        BindInt(1, SQL_PARAM_INPUT, input, input_length);
        for (bool prepared : {false, true}) {
            SCOPED_TRACE(prepared);
            const std::u16string call = u"{call " + name + u"(?)}";
            std::basic_string<SQLWCHAR> call_sql(call.begin(), call.end());
            if (prepared) {
                ASSERT_SQL_OK(SQLPrepareW(stmt_, call_sql.data(), SQL_NTS),
                              SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
            } else {
                ASSERT_SQL_OK(SQLExecDirectW(stmt_, call_sql.data(), SQL_NTS),
                              SQL_HANDLE_STMT, stmt_);
            }
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            SQLINTEGER result = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(42, result);
            Exhaust();
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F(CallRoutingTest, TextCallsAnnotateOutputArguments) {
    ExecDirect("CREATE PROCEDURE #route @a int,@b int OUTPUT AS SET @b=@a+5");
    for (bool prepared : {false, true}) {
        for (SQLSMALLINT direction : {SQL_PARAM_OUTPUT, SQL_PARAM_INPUT_OUTPUT}) {
            SCOPED_TRACE(prepared);
            SCOPED_TRACE(direction);
            SQLINTEGER output = -1;
            SQLLEN length = 0;
            BindInt(1, direction, output, length);
            if (prepared) {
                ASSERT_SQL_OK(Prepare("{call #route(7,?)}"), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
            } else {
                ASSERT_SQL_OK(Direct("{call #route(7,?)}"), SQL_HANDLE_STMT, stmt_);
            }
            Exhaust();
            EXPECT_EQ(12, output);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        }
    }
}

ODBC_TEST_F(CallRoutingTest, EmbeddedCallUsesGlobalMarkerOrdinals) {
    ExecDirect("CREATE PROCEDURE #route @a int,@b int OUTPUT AS SET @b=@a+5");
    SQLINTEGER input = 7, output = -1;
    SQLLEN input_length = 0, output_length = 0;
    BindInt(1, SQL_PARAM_INPUT, input, input_length);
    BindInt(2, SQL_PARAM_OUTPUT, output, output_length);
    ASSERT_SQL_OK(Direct("DECLARE @unused int=?; {call #route(7,?)}"),
                  SQL_HANDLE_STMT, stmt_);
    Exhaust();
    EXPECT_EQ(12, output);
}

ODBC_TEST_F(CallRoutingTest, PreparedDirectionChangesRebuildCallSite) {
    ExecDirect("CREATE PROCEDURE #route @v int OUTPUT AS SET @v=91");
    ASSERT_SQL_OK(Prepare("{call #route(?)}"), SQL_HANDLE_STMT, stmt_);
    SQLINTEGER value = 1;
    SQLLEN length = 0;
    for (SQLSMALLINT direction : {SQL_PARAM_INPUT, SQL_PARAM_OUTPUT,
                                 SQL_PARAM_INPUT_OUTPUT, SQL_PARAM_INPUT}) {
        SCOPED_TRACE(direction);
        value = 1;
        BindInt(1, direction, value, length);
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        Exhaust();
        EXPECT_EQ(direction == SQL_PARAM_INPUT ? 1 : 91, value);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F(CallRoutingTest, TextReturnAssignmentDoesNotUseWrapperStatus) {
    ExecDirect("CREATE PROCEDURE #route @v int AS RETURN @v");
    for (bool prepared : {false, true}) {
        SQLINTEGER status = -1;
        SQLLEN length = 0;
        BindInt(1, SQL_PARAM_OUTPUT, status, length);
        if (prepared) {
            ASSERT_SQL_OK(Prepare("{?=call #route(37)}"), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        } else {
            ASSERT_SQL_OK(Direct("{?=call #route(37)}"), SQL_HANDLE_STMT, stmt_);
        }
        Exhaust();
        EXPECT_EQ(37, status);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F(CallRoutingTest, PreparedOutputDoesNotInheritPriorRpcReturnMapping) {
    ExecDirect("CREATE PROCEDURE #status AS RETURN 37");
    ExecDirect("CREATE PROCEDURE #output @v int OUTPUT AS SET @v=91");
    SQLINTEGER value = -1;
    SQLLEN length = 0;
    BindInt(1, SQL_PARAM_OUTPUT, value, length);
    ASSERT_SQL_OK(Direct("{?=call #status}"), SQL_HANDLE_STMT, stmt_);
    Exhaust();
    EXPECT_EQ(37, value);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Prepare("{call #output(?)}"), SQL_HANDLE_STMT, stmt_);
    value = -1;
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    Exhaust();
    EXPECT_EQ(91, value);
}

// AB#50084: an input/output data-at-execution value before an input and an
// output argument; each output returns to its own binding. Covers sp_prepexec,
// sp_execute on the cached plan, and SQLExecDirect.
//
// Benefits-from-mock-tds: would assert the RETURNVALUE ordinals, pinned
// meanwhile by tds_client.rs::value_binding.
ODBC_TEST_F(CallRoutingTest, DataAtExecutionInputOutputPrecedesBoundAndOutputArguments) {
    ExecDirect("CREATE PROCEDURE #route @a varchar(max) OUTPUT, @n int, @o int OUTPUT AS "
               "SET @a = UPPER(@a) + CAST(@n AS varchar(11)); SET @o = @n * 2");
    char text[32] = {};
    SQLLEN text_length = SQL_DATA_AT_EXEC;
    SQLINTEGER number = 0;
    SQLLEN number_length = 0;
    SQLINTEGER output = -1;
    SQLLEN output_length = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT_OUTPUT, SQL_C_CHAR,
                                  SQL_VARCHAR, 0, 0, text, sizeof(text), &text_length),
                  SQL_HANDLE_STMT, stmt_);
    BindInt(2, SQL_PARAM_INPUT, number, number_length);
    BindInt(3, SQL_PARAM_OUTPUT, output, output_length);

    const std::string call = "{call #route(?, ?, ?)}";
    ASSERT_SQL_OK(Prepare(call), SQL_HANDLE_STMT, stmt_);
    for (int pass = 0; pass < 3; ++pass) {
        SCOPED_TRACE(pass == 0 ? "sp_prepexec" : pass == 1 ? "sp_execute" : "SQLExecDirect");
        std::memset(text, 0, sizeof(text));
        text_length = SQL_DATA_AT_EXEC;
        number = 5 + pass;
        output = -1;
        ASSERT_EQ(SQL_NEED_DATA, pass < 2 ? SQLExecute(stmt_) : Direct(call))
            << StmtDiagState();
        SQLPOINTER requested = nullptr;
        ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &requested));
        EXPECT_EQ(static_cast<SQLPOINTER>(text), requested);
        char payload[] = "abc";
        ASSERT_SQL_OK(SQLPutData(stmt_, payload, 3), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLParamData(stmt_, &requested), SQL_HANDLE_STMT, stmt_);
        Exhaust();
        const std::string expected = "ABC" + std::to_string(number);
        EXPECT_EQ(expected, std::string(text));
        EXPECT_EQ(static_cast<SQLLEN>(expected.size()), text_length);
        EXPECT_EQ(number * 2, output);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), output_length);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// A prepared {?=call} re-executed: the return status reaches the output binding
// on every execute. The plan reuse of AB#52250 is pinned by the Rust unit tests.
//
// Benefits-from-mock-tds: assert the re-executes send sp_execute on the
// retained handle rather than re-preparing translated text.
ODBC_TEST_F(CallRoutingTest, PreparedReturnStatusCallReexecutes) {
    ExecDirect("CREATE PROCEDURE #route @v int AS RETURN @v");
    SQLINTEGER status = -1, input = 0;
    SQLLEN status_length = 0, input_length = 0;
    ASSERT_SQL_OK(Prepare("{?=call #route(?)}"), SQL_HANDLE_STMT, stmt_);
    BindInt(1, SQL_PARAM_OUTPUT, status, status_length);
    BindInt(2, SQL_PARAM_INPUT, input, input_length);
    for (SQLINTEGER value : {5, 9, 5}) {
        SCOPED_TRACE(value);
        status = -1;
        input = value;
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        Exhaust();
        EXPECT_EQ(value, status);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// msodbcsql UnitTests/PrepExecRPC Variation_4: several canonical calls in one
// prepared statement, re-executed, then a re-prepare of different calls on the
// same handle.
//
// Benefits-from-mock-tds: assert the second execute reuses the handle and the
// re-prepare drops it.
ODBC_TEST_F(CallRoutingTest, PreparedMultiCallStatementsReexecuteAndReprepare) {
    ExecDirect("CREATE PROCEDURE #route_one @a int AS SELECT @a*2");
    ExecDirect("CREATE PROCEDURE #route_two AS SELECT 7");
    ExecDirect("CREATE PROCEDURE #route_three @a int,@b int AS SELECT @a*10+@b");
    auto read_ints = [this](std::initializer_list<SQLINTEGER> expected) {
        bool first = true;
        for (SQLINTEGER value : expected) {
            if (!first) {
                ASSERT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);
            }
            first = false;
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            SQLINTEGER result = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(value, result);
        }
        Exhaust();
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    };
    SQLINTEGER a = 0, b = 0, c = 0;
    SQLLEN a_length = 0, b_length = 0, c_length = 0;
    ASSERT_SQL_OK(Prepare("{call #route_one(?)};{call #route_two}"), SQL_HANDLE_STMT, stmt_);
    BindInt(1, SQL_PARAM_INPUT, a, a_length);
    for (SQLINTEGER value : {3, 4}) {
        SCOPED_TRACE(value);
        a = value;
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        read_ints({value * 2, 7});
    }

    ASSERT_SQL_OK(Prepare("{call #route_three(?,?)};{call #route_one(?)};{call #route_two}"),
                  SQL_HANDLE_STMT, stmt_);
    BindInt(2, SQL_PARAM_INPUT, b, b_length);
    BindInt(3, SQL_PARAM_INPUT, c, c_length);
    a = 1;
    b = 2;
    c = 5;
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    read_ints({12, 10, 7});
}

// A prepared {call} whose first execute fails at the server (the procedure
// does not exist yet) executes once it exists, without another SQLPrepare.
//
// Benefits-from-mock-tds: assert which request the recovering execute sends.
ODBC_TEST_F(CallRoutingTest, PreparedCallRecoversAfterServerError) {
    ASSERT_SQL_OK(Prepare("{call #route_late(?)}"), SQL_HANDLE_STMT, stmt_);
    SQLINTEGER input = 21;
    SQLLEN input_length = 0;
    BindInt(1, SQL_PARAM_INPUT, input, input_length);
    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "42000");
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    SQLHSTMT other = AllocStmt();
    auto create = ODBCTestUtils::ToSqlTStr("CREATE PROCEDURE #route_late @a int AS SELECT @a*2");
    ASSERT_SQL_OK(SQLExecDirect(other, const_cast<SQLTCHAR*>(create.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, other);
    FreeStmt(other);

    for (SQLINTEGER value : {21, 4}) {
        SCOPED_TRACE(value);
        input = value;
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER result = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(value * 2, result);
        Exhaust();
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// SQL_ATTR_NOSCAN changed between SQLPrepare and SQLExecute applies from the
// next prepare: msodbcsql substitutes escapes only in SQLPrepare
// (sqlccmd.cpp:600-617). Measured on 18.7.1.1.
//
// Skipped on mssql-odbc until AB#52256: it applies the setting in force at
// SQLExecute, so both arms below fail there.
ODBC_TEST_F(CallRoutingTest, NoscanChangedAfterPrepare) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    if (!target || std::string(target) != "msodbcsql") {
        GTEST_SKIP() << "NOSCAN is applied at SQLExecute, not SQLPrepare - AB#52256";
    }
    ExecDirect("CREATE PROCEDURE #route @a int AS SELECT @a*2");
    SQLINTEGER input = 21;
    SQLLEN input_length = 0;
    for (SQLULEN at_prepare : {SQL_NOSCAN_OFF, SQL_NOSCAN_ON}) {
        SCOPED_TRACE(at_prepare);
        const SQLULEN at_execute = at_prepare == SQL_NOSCAN_OFF ? SQL_NOSCAN_ON : SQL_NOSCAN_OFF;
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_NOSCAN,
                                     reinterpret_cast<SQLPOINTER>(at_prepare), 0),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(Prepare("{call #route(?)}"), SQL_HANDLE_STMT, stmt_);
        BindInt(1, SQL_PARAM_INPUT, input, input_length);
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_NOSCAN,
                                     reinterpret_cast<SQLPOINTER>(at_execute), 0),
                      SQL_HANDLE_STMT, stmt_);
        const SQLRETURN rc = SQLExecute(stmt_);
        if (at_prepare == SQL_NOSCAN_OFF) {
            ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            SQLINTEGER result = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &result, 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(42, result);
            Exhaust();
        } else {
            // The untranslated {call} reaches the server, which rejects it.
            EXPECT_EQ(SQL_ERROR, rc);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "42000");
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}
