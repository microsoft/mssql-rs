// Copyright (c) Microsoft Corporation. All rights reserved.
// execute_test.cpp  –  E2E tests for SQLPrepare + SQLBindParameter + SQLExecute.
//
// Tests that require a live SQL Server are gated by ODBCTestConfig::HasConnection().

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <algorithm>
#include <cstring>
#include <iostream>
#include <memory>
#include <string>
#include <vector>

// ===================================================================
// Tests that don't need a server connection
// ===================================================================

TEST(ExecuteTest, ExecuteNullHandle) {
    SQLRETURN rc = SQLExecute(SQL_NULL_HSTMT);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

TEST(ExecuteTest, BindParameterNullHandle) {
    SQLCHAR value[] = "x";
    SQLLEN ind = SQL_NTS;
    SQLRETURN rc = SQLBindParameter(SQL_NULL_HSTMT, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                    SQL_VARCHAR, 1, 0, value, sizeof(value), &ind);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

// ===================================================================
// Tests that require a live SQL Server
// ===================================================================

class PrepareExecuteLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }

    // Prepare helper.
    SQLRETURN Prepare(const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLPrepare(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    // Direct-execution helper.
    SQLRETURN ExecDirect(const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    static void CleanupStatement(SQLHSTMT stmt) {
        // Do not classify a failed cleanup as a retryable body conflict.
        auto check = [&](SQLRETURN rc, const char* operation) {
            if (!SQL_SUCCEEDED(rc)) {
                std::cerr << operation << " cleanup: "
                          << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt) << '\n';
                ADD_FAILURE() << operation << " failed during statement cleanup (rc=" << rc << ")";
            }
        };
        check(SQLCancel(stmt), "SQLCancel");
        check(SQLFreeHandle(SQL_HANDLE_STMT, stmt), "SQLFreeHandle");
    }

    // Bind a narrow (SQL_C_CHAR / varchar) input parameter held in |store|.
    // |store| must outlive the SQLExecute call (bound by reference).
    SQLRETURN BindChar(SQLUSMALLINT param, std::vector<SQLCHAR>& store,
                       SQLLEN& ind) {
        return SQLBindParameter(stmt_, param, SQL_PARAM_INPUT, SQL_C_CHAR,
                                SQL_VARCHAR, store.size(), 0, store.data(),
                                static_cast<SQLLEN>(store.size()), &ind);
    }

    SQLRETURN BindNumeric(SQLUSMALLINT param, SQL_NUMERIC_STRUCT& value,
                          SQLULEN target_precision,
                          SQLSMALLINT target_scale,
                          SQLSMALLINT source_precision,
                          SQLSMALLINT source_scale) {
        SQLRETURN rc = SQLBindParameter(
            stmt_, param, SQL_PARAM_INPUT, SQL_C_NUMERIC, SQL_DECIMAL,
            target_precision, target_scale, &value, 0, nullptr);
        if (!SQL_SUCCEEDED(rc)) {
            return rc;
        }

        SQLHDESC apd = SQL_NULL_HDESC;
        rc = SQLGetStmtAttrW(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr);
        if (!SQL_SUCCEEDED(rc)) {
            return rc;
        }
        rc = SQLSetDescFieldW(
            apd, param, SQL_DESC_PRECISION,
            reinterpret_cast<SQLPOINTER>(static_cast<SQLLEN>(source_precision)), 0);
        if (!SQL_SUCCEEDED(rc)) {
            return rc;
        }
        rc = SQLSetDescFieldW(
            apd, param, SQL_DESC_SCALE,
            reinterpret_cast<SQLPOINTER>(static_cast<SQLLEN>(source_scale)), 0);
        if (!SQL_SUCCEEDED(rc)) {
            return rc;
        }
        return SQLSetDescFieldW(apd, param, SQL_DESC_DATA_PTR, &value, 0);
    }

    // Read column 1 of the current row as a narrow string.
    std::string GetColumnChar(SQLUSMALLINT col, SQLLEN* ind_out = nullptr) {
        SQLCHAR buf[512] = {0};
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, col, SQL_C_CHAR, buf, sizeof(buf), &ind);
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        if (ind_out) {
            *ind_out = ind;
        }
        if (ind == SQL_NULL_DATA) {
            return std::string();
        }
        return std::string(reinterpret_cast<const char*>(buf));
    }
};

// SQLExecute on a statement that was never prepared is a sequence error.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecuteWithoutPrepareReturnsHy010,
                  odbc_concurrency::kAllModes) {
    SQLRETURN rc = SQLExecute(stmt_);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");
}

// Prepare + execute with no parameters.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, PrepareExecuteNoParams, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT 1"), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    rc = SQLFetch(stmt_);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1", GetColumnChar(1));

    rc = SQLFetch(stmt_);
    EXPECT_EQ(SQL_NO_DATA, rc);

    rc = SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
}

// A single character parameter flows through sp_prepare/sp_execute and is
// returned verbatim.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, SingleCharParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value = {'h', 'e', 'l', 'l', 'o', '\0'};
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("hello", GetColumnChar(1));

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Data-at-execution values are sent through SQLParamData / SQLPutData while
// ordinary bound values retain their positions before and after the streamed
// marker.
// Benefits-from-mock-tds: the concatenated result only proves the server bound
// the values to the right names. A mock TDS server could assert the RPC
// actually carried three parameters, that the streamed one was declared
// varchar(max), and that its PLP chunks were framed between the two
// materialized values rather than merely resolving correctly by name.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionInterleavesWithBoundParams,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + ? + ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> first = {'a', '\0'};
    std::vector<SQLCHAR> last = {'d', '\0'};
    SQLLEN first_ind = SQL_NTS;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLLEN last_ind = SQL_NTS;
    SQLCHAR streamed_token = 0;

    ASSERT_SQL_OK(BindChar(1, first, first_ind), SQL_HANDLE_STMT, stmt_);
    // SQL_VARCHAR with ColumnSize 0 declares the streamed parameter
    // varchar(max), so the value goes on the wire as PLP -- msodbcsql treats a
    // parameter as varmax when the type is SQL_VARCHAR/SQL_WVARCHAR/
    // SQL_VARBINARY and the precision is SQL_PREC_UNLIMITED, which is 0
    // (sqlcdesc.cpp). Every streamed binding below follows the same rule.
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(3, last, last_ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);

    const char first_chunk[] = "b";
    const char second_chunk[] = "c";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first_chunk), 1),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second_chunk), 1),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("abcd", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: the result proves that both bindings reach the
// correct SQL parameters, but cannot prove the LOB packets are sent before the
// later integer is supplied. A mock could assert that wire ordering directly.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  DataAtExecutionStreamsBeforeLaterBufferedParameter,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONVERT(VARCHAR(20), DATALENGTH(?)) + ':' + "
                          "CONVERT(VARCHAR(20), ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> payload(1024 * 1024, 0xAB);
    SQLCHAR streamed_token = 0;
    SQLCHAR buffered_token = 0;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY,
                                   SQL_LONGVARBINARY, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 10, 0, &buffered_token, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    for (size_t offset = 0; offset < payload.size(); offset += 8192) {
        const auto count = std::min<size_t>(8192, payload.size() - offset);
        ASSERT_SQL_OK(SQLPutData(stmt_, payload.data() + offset,
                                 static_cast<SQLLEN>(count)),
                      SQL_HANDLE_STMT, stmt_);
    }

    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    const char integer[] = "123";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(integer), 3),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1048576:123", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: the result proves SQLExecDirect binds both values
// correctly, but cannot prove the earlier LOB streams before the later
// buffered parameter's payload is available.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  ExecDirectStreamsBeforeLaterBufferedParameter,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> payload(1024 * 1024, 0xAB);
    SQLCHAR streamed_token = 0;
    SQLCHAR buffered_token = 0;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY,
                                   SQL_LONGVARBINARY, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 10, 0, &buffered_token, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA,
              ExecDirect("SELECT CONVERT(VARCHAR(20), DATALENGTH(?)) + ':' + "
                         "CONVERT(VARCHAR(20), ?) AS v"));
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    for (size_t offset = 0; offset < payload.size(); offset += 8192) {
        const auto count = std::min<size_t>(8192, payload.size() - offset);
        ASSERT_SQL_OK(SQLPutData(stmt_, payload.data() + offset,
                                 static_cast<SQLLEN>(count)),
                      SQL_HANDLE_STMT, stmt_);
    }

    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    const char integer[] = "123";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(integer), 3),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1048576:123", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: the app-visible error and reuse prove recovery, but a
// mock could verify the request withdrawal after the early LOB bytes were sent.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  BufferedConversionFailureAfterStreamingKeepsConnectionUsable,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONVERT(VARCHAR(20), DATALENGTH(?)) + ':' + "
                          "CONVERT(VARCHAR(20), ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);
    SQLCHAR streamed_token = 0;
    SQLCHAR buffered_token = 0;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY,
                                   SQL_LONGVARBINARY, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 10, 0, &buffered_token, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> payload(20000, 0xAB);
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    ASSERT_SQL_OK(SQLPutData(stmt_, payload.data(),
                             static_cast<SQLLEN>(payload.size())),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    const char invalid_integer[] = "xyz";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(invalid_integer), 3),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_ERROR, SQLParamData(stmt_, &value_ptr));
    EXPECT_TRUE(ODBCTestUtils::HasDiagState(SQL_HANDLE_STMT, stmt_, "22018"));

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    ASSERT_SQL_OK(SQLPutData(stmt_, payload.data(),
                             static_cast<SQLLEN>(payload.size())),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    const char valid_integer[] = "123";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(valid_integer), 3),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("20000:123", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: reuse proves the cancellation drained the request;
// a mock could assert the withdrawal after the earlier LOB was streamed.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  CancelAtBufferedBoundaryAfterStreamingCanBeReused,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONVERT(VARCHAR(20), DATALENGTH(?)) + ':' + "
                          "CONVERT(VARCHAR(20), ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);
    SQLCHAR streamed_token = 0;
    SQLCHAR buffered_token = 0;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY,
                                   SQL_LONGVARBINARY, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 10, 0, &buffered_token, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> payload(20000, 0xAB);
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    ASSERT_SQL_OK(SQLPutData(stmt_, payload.data(),
                             static_cast<SQLLEN>(payload.size())),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    ASSERT_SQL_OK(SQLPutData(stmt_, payload.data(),
                             static_cast<SQLLEN>(payload.size())),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    const char valid_integer[] = "123";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(valid_integer), 3),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("20000:123", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NumericTruncationBeforeDataAtExecutionIsReported,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONVERT(VARCHAR(32), ?) + ':' + ? AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQL_NUMERIC_STRUCT numeric = {};
    numeric.precision = 3;
    numeric.scale = 2;
    numeric.sign = 1;
    numeric.val[0] = 155;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;

    ASSERT_SQL_OK(BindNumeric(1, numeric, 10, 1, 3, 2),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    ASSERT_EQ(SQL_NEED_DATA, rc)
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
#ifdef _WIN32
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S07");
#else
    // unixODBC's function_return_ex (DriverManager/__info.c) extracts driver
    // diagnostics for SQL_SUCCESS_WITH_INFO, SQL_ERROR and SQL_NO_DATA but not
    // SQL_NEED_DATA, so neither driver's 01S07 is application-visible here
    // (Linux and macOS both link unixODBC for this suite). This matches
    // msodbcsql rather than diverging from it, so it carries no
    // parity-registry entry; the decision history, sign-off and the build
    // 173710 measurement against retail msodbcsql 18.6.2.1 are in AB#47946.
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
#endif
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
    ASSERT_EQ(&streamed_token, value_ptr);
    const char chunk[] = "tail";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 4),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1.5:tail", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NumericTruncationAfterDataAtExecutionIsNotReported,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + ':' + CONVERT(VARCHAR(32), ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    SQL_NUMERIC_STRUCT numeric = {};
    numeric.precision = 3;
    numeric.scale = 2;
    numeric.sign = 1;
    numeric.val[0] = 155;
    ASSERT_SQL_OK(BindNumeric(2, numeric, 10, 1, 3, 2), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    ASSERT_EQ(SQL_NEED_DATA, rc)
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    const char chunk[] = "head";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 4),
                  SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_SUCCESS, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("head:1.5", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Two streamed parameters drive the SQLParamData loop the way applications
// actually write it: SQLParamData reports SQL_NEED_DATA once per streamed
// parameter, handing back that parameter's ParameterValuePtr as the token, and
// returns success only when the last one is closed.
//
// Every other DAE test binds a single streamed parameter, where
// end_streamed_param always completes on the first close. This is the only test
// that reaches the advance branch in SQLParamData (dae_current_idx += 1) and so
// the only one that can catch the driver stalling on the first parameter,
// skipping the second, or handing back the wrong token.
// A mixed sequence -- one parameter that must be collected whole (a fixed-width
// target has no PLP form) alongside one that streams. Parameters are offered in
// bind order, as msodbcsql offers them; the RPC opens as soon as no parameter
// still to be visited needs collecting, so the PLP-capable one bound after it
// streams rather than being held in memory.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, MixedDataAtExecutionPreservesBindOrderAndValues,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS a, ? AS b"), SQL_HANDLE_STMT, stmt_);

    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR token_buffered = 0;
    SQLCHAR token_streamed = 0;

    // Parameter 1 is fixed-width (char(4)) and must be collected; parameter 2 is
    // PLP-capable (varchar(max)) and streams once the first is in.
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_CHAR, 4, 0, &token_buffered, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token_streamed, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    SQLRETURN rc = SQLParamData(stmt_, &value_ptr);
    int iterations = 0;
    bool sent_streamed = false;
    bool sent_buffered = false;
    bool buffered_came_first = false;

    while (rc == SQL_NEED_DATA) {
        ASSERT_LT(++iterations, 10) << "SQLParamData did not terminate";
        if (value_ptr == &token_streamed) {
            EXPECT_FALSE(sent_streamed) << "streamed token offered twice";
            sent_streamed = true;
            // Two chunks, so the streamed value genuinely spans calls.
            const char first[] = "ab";
            const char second[] = "cd";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first), 2),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second), 2),
                          SQL_HANDLE_STMT, stmt_);
        } else if (value_ptr == &token_buffered) {
            EXPECT_FALSE(sent_buffered) << "buffered token offered twice";
            if (!sent_streamed) {
                buffered_came_first = true;
            }
            sent_buffered = true;
            const char chunk[] = "wxyz";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 4),
                          SQL_HANDLE_STMT, stmt_);
        } else {
            FAIL() << "SQLParamData returned an unrecognised token";
        }
        rc = SQLParamData(stmt_, &value_ptr);
    }

    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_TRUE(sent_streamed);
    EXPECT_TRUE(sent_buffered);
    // Bind order, which is what msodbcsql does too -- asserted on both legs.
    EXPECT_TRUE(buffered_came_first)
        << "parameters must be offered in bind order";

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR a[32] = {0};
    SQLCHAR b[32] = {0};
    SQLLEN a_len = 0;
    SQLLEN b_len = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, a, sizeof(a), &a_len),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_CHAR, b, sizeof(b), &b_len),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_STREQ(reinterpret_cast<const char*>(a), "wxyz");
    EXPECT_STREQ(reinterpret_cast<const char*>(b), "abcd");
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionLoopsOverMultipleStreamedParams,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + ? + ? + ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> bound_first = {'p', '\0'};
    std::vector<SQLCHAR> bound_second = {'r', '\0'};
    SQLLEN bound_first_ind = SQL_NTS;
    SQLLEN bound_second_ind = SQL_NTS;
    SQLLEN streamed_q_ind = SQL_DATA_AT_EXEC;
    SQLLEN streamed_s_ind = SQL_DATA_AT_EXEC;
    SQLCHAR token_q = 0;
    SQLCHAR token_s = 0;

    // Interleaved so the streamed parameters are not adjacent: p ? r ?
    ASSERT_SQL_OK(BindChar(1, bound_first, bound_first_ind), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token_q, 0,
                                   &streamed_q_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(3, bound_second, bound_second_ind), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token_s, 0,
                                   &streamed_s_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    SQLRETURN rc = SQLParamData(stmt_, &value_ptr);
    int iterations = 0;
    bool sent_q = false;
    bool sent_s = false;

    while (rc == SQL_NEED_DATA) {
        ASSERT_LT(++iterations, 10) << "SQLParamData did not terminate";
        if (value_ptr == &token_q) {
            EXPECT_FALSE(sent_q) << "token for parameter 2 was offered twice";
            sent_q = true;
            const char chunk[] = "q";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 1),
                          SQL_HANDLE_STMT, stmt_);
        } else if (value_ptr == &token_s) {
            EXPECT_FALSE(sent_s) << "token for parameter 4 was offered twice";
            sent_s = true;
            const char chunk[] = "s";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 1),
                          SQL_HANDLE_STMT, stmt_);
        } else {
            FAIL() << "SQLParamData returned a token matching no streamed "
                      "parameter";
        }
        rc = SQLParamData(stmt_, &value_ptr);
    }
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    // One SQL_NEED_DATA per streamed parameter, no more and no fewer.
    EXPECT_EQ(2, iterations);
    EXPECT_TRUE(sent_q);
    EXPECT_TRUE(sent_s);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("pqrs", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Data-at-execution must not cost the statement its prepared plan: the streamed
// values go into the same sp_prepexec / sp_execute the statement would have used
// with materialized values, so one prepare serves every later execute regardless
// of whether that execute streams.
//
// The third execute drops the SQL_DATA_AT_EXEC indicator without rebinding,
// which is legal -- the indicator is read per execute -- and takes the
// materialized branch through the same handle. A driver that fell back to ad-hoc
// sp_executesql for the streamed executes would still pass on values; what it
// could not do is keep the plan across the switch in both directions.
// Benefits-from-mock-tds: the values only prove each execute ran. A mock TDS
// server could assert the first execute was sp_prepexec and the next two were
// sp_execute against the same handle, which is the actual claim here.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionKeepsStatementPreparedAcrossExecutes,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> buffer(16, 0);
    SQLLEN ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, buffer.data(),
                                   static_cast<SQLLEN>(buffer.size()), &ind),
                  SQL_HANDLE_STMT, stmt_);

    // First streamed execute: prepares and executes in one round trip.
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    const char first[] = "first";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first), 5),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("first", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Second streamed execute: no re-prepare, the cached handle is reused.
    ind = SQL_DATA_AT_EXEC;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    const char second[] = "second";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second), 6),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("second", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Third execute supplies the value inline through the same binding and the
    // same prepared handle.
    const char third[] = "third";
    std::memcpy(buffer.data(), third, sizeof(third));
    ind = SQL_NTS;
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("third", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Streamed parameters are reordered on the wire -- bound values are
// materialized first and the streamed one goes last -- so the server must still
// resolve each `@Pn` to the position the application bound it at.
//
// This is the sp_execute route specifically. The sp_prepexec route carries an
// `@params` declaration string on every call, so the names are re-stated with
// the request; a cached plan carries no declaration at all, and name binding
// runs against what the server recorded at prepare time. Streaming @P2 of three
// parameters puts a value the application bound in the middle at the end of the
// wire order, and an asymmetric expression makes any misresolution change the
// result rather than cancel out.
//
// Executed twice: the first call prepares (sp_prepexec), only the second runs
// against the cached handle, which is the case under test.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionKeepsParamOrderOnCachedPlan,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + ? + ? AS v"), SQL_HANDLE_STMT, stmt_);

    char first[] = "A";
    char third[] = "C";
    SQLLEN first_ind = SQL_NTS;
    SQLLEN third_ind = SQL_NTS;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    std::vector<SQLCHAR> streamed(16, 0);

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, first, sizeof(first),
                                   &first_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, streamed.data(),
                                   static_cast<SQLLEN>(streamed.size()),
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, third, sizeof(third),
                                   &third_ind),
                  SQL_HANDLE_STMT, stmt_);

    for (int pass = 0; pass < 2; ++pass) {
        SCOPED_TRACE(pass == 0 ? "sp_prepexec" : "sp_execute (cached plan)");
        streamed_ind = SQL_DATA_AT_EXEC;

        SQLPOINTER value_ptr = nullptr;
        ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
        ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
        ASSERT_EQ(streamed.data(), static_cast<SQLCHAR*>(value_ptr));
        const char middle[] = "B";
        ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(middle), 1),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ("ABC", GetColumnChar(1));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// Binary data-at-execution streams raw bytes as varbinary(max), including NUL
// bytes, matching msodbcsql SQLPutData behavior for SQL_C_BINARY.
// Benefits-from-mock-tds: the hex round trip proves only the reassembled value.
// A mock TDS server could assert the parameter was declared varbinary(max) and
// that both chunks were emitted as separate PLP chunk headers under an
// unknown-length opener, rather than coalesced into one.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionBinaryParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONVERT(varchar(20), ?, 2) AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;

    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY,
                                    SQL_VARBINARY, 0, 0, &streamed_token, 0,
                                    &streamed_ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);

    const SQLCHAR first_chunk[] = {0x01, 0x00};
    const SQLCHAR second_chunk[] = {0xFF, 0x7E};
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(first_chunk),
                             sizeof(first_chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(second_chunk),
                             sizeof(second_chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("0100FF7E", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLCancel is legal in the Need Data state and must release the statement
// from it, so the app is not stuck issuing SQLPutData forever. The abandoned
// RPC is retracted at the protocol level, so the connection survives and the
// statement can simply be executed again -- see `cancel_streamed_write` in
// mssql-tds.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, SQLCancelAbandonsDataAtExecutionSequence,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));

    const char chunk[] = "partial";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 7),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);

    // No data-at-execution sequence is open any more, so further chunks are a
    // function sequence error rather than an append to a discarded message.
    EXPECT_EQ(SQL_ERROR, SQLPutData(stmt_, const_cast<char*>(chunk), 7));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");

    SQLUINTEGER dead = SQL_CD_TRUE;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_CONNECTION_DEAD, &dead,
                                    SQL_IS_UINTEGER, nullptr),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_CD_FALSE, dead);

    // The prepared plan was restored, so the same statement runs again on the
    // same connection -- the point of retracting the request rather than
    // dropping the transport.
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 7),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("partial", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, SQLCancelAbandonsDeferredDataAtExecutionSequence,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_CHAR, 4, 0, &token, 0, &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);

    char partial[] = "ab";
    ASSERT_SQL_OK(SQLPutData(stmt_, partial, 2), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_ERROR, SQLPutData(stmt_, partial, 2));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    char complete[] = "done";
    ASSERT_SQL_OK(SQLPutData(stmt_, complete, 4), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("done", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The same cancel once a chunk has crossed a packet boundary. This is the one
// event that strands *both* drivers, so it is the parity case for the
// retraction: msodbcsql takes BATCHCTX::Cancel's STATE_BATCH_PARTIALCMDSENT arm
// and this driver takes `cancel_streamed_write`. The test above cancels after
// seven bytes, which never leave the local buffer. AB#47687.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, SQLCancelAfterAFlushRetractsTheRequest,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));

    // Larger than the default 8000-byte packet, so a packet is on the wire
    // before the cancel.
    std::vector<char> chunk(20000, 'a');
    ASSERT_SQL_OK(SQLPutData(stmt_, chunk.data(), static_cast<SQLLEN>(chunk.size())),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLUINTEGER dead = SQL_CD_TRUE;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_CONNECTION_DEAD, &dead,
                                    SQL_IS_UINTEGER, nullptr),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_CD_FALSE, dead)
        << "a retracted request must not cost the connection";

    // An unconsumed DONE would be picked up by this execute, so completing a
    // second sequence is what proves the withdrawal finished.
    const char reuse[] = "after-cancel";
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(reuse), sizeof(reuse) - 1),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("after-cancel", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Benefits-from-mock-tds: values and reuse cannot prove superseded handles were
// released. The prepared-stream ownership unit tests check the unprepare RPC.
ODBC_TEST_F(PrepareExecuteLiveTest, RebindAfterCancelledStreamReleasesPriorHandle) {
    SQLTCHAR driver_version[64] = {};
    ASSERT_SQL_OK(SQLGetInfo(dbc_, SQL_DRIVER_VER, driver_version,
                            sizeof(driver_version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", ODBCTestUtils::ToNarrow(driver_version));
    ASSERT_SQL_OK(ExecDirect("CREATE TABLE #stream_rebind (v varchar(max))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(Prepare("INSERT INTO #stream_rebind VALUES (?)"),
                  SQL_HANDLE_STMT, stmt_);
    SQLHSTMT probe = AllocStmt();
    ASSERT_NE(nullptr, probe);

    std::string payload(65537, '\0');
    for (size_t i = 0; i < payload.size(); ++i) {
        payload[i] = static_cast<char>('!' + (i * 31 + i / 97) % 90);
    }
    SQLUINTEGER packet_size = 0;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_PACKET_SIZE, &packet_size,
                                   sizeof(packet_size), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    ASSERT_GT(packet_size, 0u);
    ASSERT_GT(payload.size(), packet_size) << "cancel must follow a packet flush";

    SQLCHAR token = 0;
    SQLLEN indicator = SQL_DATA_AT_EXEC;
    for (int cycle = 0; cycle < 4; ++cycle) {
        SCOPED_TRACE(cycle);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                      SQL_VARCHAR, 0, 0, &token, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        for (bool cancel : {true, false}) {
            SCOPED_TRACE(cancel);
            SQLPOINTER value_ptr = nullptr;
            ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
            ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
            ASSERT_EQ(&token, value_ptr);
            for (size_t offset = 0; offset < payload.size(); offset += 8191) {
                const size_t length = (std::min)(size_t{8191}, payload.size() - offset);
                ASSERT_SQL_OK(SQLPutData(stmt_, payload.data() + offset,
                                        static_cast<SQLLEN>(length)),
                              SQL_HANDLE_STMT, stmt_);
            }
            if (cancel) {
                ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);
            } else {
                ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            }

            SqlTString query = ODBCTestUtils::ToSqlTStr("SELECT v FROM #stream_rebind");
            ASSERT_SQL_OK(SQLExecDirect(probe, const_cast<SQLTCHAR*>(query.c_str()), SQL_NTS),
                          SQL_HANDLE_STMT, probe);
            if (!cancel) {
                ASSERT_SQL_OK(SQLFetch(probe), SQL_HANDLE_STMT, probe);
                std::string actual;
                for (;;) {
                    char chunk[4096] = {};
                    SQLLEN length = 0;
                    SQLRETURN rc = SQLGetData(probe, 1, SQL_C_CHAR, chunk,
                                              sizeof(chunk), &length);
                    if (rc == SQL_NO_DATA) break;
                    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, probe);
                    actual.append(chunk);
                    ASSERT_LE(actual.size(), payload.size());
                    if (rc == SQL_SUCCESS) break;
                    ASSERT_NE('\0', chunk[0]) << "partial read must make progress";
                }
                ASSERT_EQ(payload, actual);
            }
            ASSERT_EQ(SQL_NO_DATA, SQLFetch(probe));
            ASSERT_SQL_OK(SQLFreeStmt(probe, SQL_CLOSE), SQL_HANDLE_STMT, probe);
        }
        SqlTString truncate = ODBCTestUtils::ToSqlTStr("TRUNCATE TABLE #stream_rebind");
        ASSERT_SQL_OK(SQLExecDirect(probe, const_cast<SQLTCHAR*>(truncate.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, probe);
        ASSERT_SQL_OK(SQLFreeStmt(probe, SQL_CLOSE), SQL_HANDLE_STMT, probe);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

// Benefits-from-mock-tds: the shared TDS ownership tests check actual release;
// this pins the deferred SQLParamData caller's plan restoration across rebinds.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, RebindAfterDeferredStreamReleasesPriorHandle,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + ? AS v"), SQL_HANDLE_STMT, stmt_);
    SQLCHAR buffered_token = 0, streamed_token = 0;
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC, streamed_ind = SQL_DATA_AT_EXEC;
    for (int cycle = 0; cycle < 4; ++cycle) {
        SCOPED_TRACE(cycle);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                      SQL_CHAR, 4, 0, &buffered_token, 0, &buffered_ind),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                      SQL_VARCHAR, 0, 0, &streamed_token, 0, &streamed_ind),
                      SQL_HANDLE_STMT, stmt_);
        for (bool cancel : {true, false}) {
            SCOPED_TRACE(cancel);
            SQLPOINTER token = nullptr;
            ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
            ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &token));
            ASSERT_EQ(&buffered_token, token);
            char buffered[] = "head";
            ASSERT_SQL_OK(SQLPutData(stmt_, buffered, 4), SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &token));
            ASSERT_EQ(&streamed_token, token);
            char streamed[] = "tail";
            ASSERT_SQL_OK(SQLPutData(stmt_, streamed, 4), SQL_HANDLE_STMT, stmt_);
            if (cancel) {
                ASSERT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);
            } else {
                ASSERT_SQL_OK(SQLParamData(stmt_, &token), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
                ASSERT_EQ("headtail", GetColumnChar(1));
                ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
            }
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

// A data-at-execution parameter may resolve to NULL: the first SQLPutData
// carries SQL_NULL_DATA and no chunks follow, so the driver emits PLP_NULL.
// Benefits-from-mock-tds: COALESCE only proves the server saw *a* NULL. A mock
// TDS server could assert the parameter was serialized as PLP_NULL rather than
// as an unknown-length opener with an immediate terminator, which is the
// distinction this test cannot draw.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionNullParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT COALESCE(?, 'was-null') AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));

    char dummy = 0;
    ASSERT_SQL_OK(SQLPutData(stmt_, &dummy, SQL_NULL_DATA), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("was-null", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, BufferedNullPrecedesAStreamedValue,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT COALESCE(CONVERT(VARCHAR(16), ?), 'was-null')"
                          " + '/' + ? AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR buffered_token = 0;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_CHAR, 8, 0, &buffered_token, 0,
                                   &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&buffered_token, value_ptr);
    char dummy = 0;
    ASSERT_SQL_OK(SQLPutData(stmt_, &dummy, SQL_NULL_DATA), SQL_HANDLE_STMT,
                  stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    char streamed[] = "tail";
    ASSERT_SQL_OK(SQLPutData(stmt_, streamed, 4), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("was-null/tail", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A parameter marked NULL cannot then receive value bytes: PLP_NULL is already
// committed for it, so the chunk has nowhere to go.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionChunkAfterNullReturnsHY020,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));

    char dummy = 0;
    ASSERT_SQL_OK(SQLPutData(stmt_, &dummy, SQL_NULL_DATA), SQL_HANDLE_STMT,
                  stmt_);

    char chunk[] = "abc";
    ASSERT_EQ(SQL_ERROR, SQLPutData(stmt_, chunk, 3));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY020");

    // Rejecting the chunk unwinds the sequence, which is the same retraction
    // path SQLCancel takes: the application misused the API, so it must not
    // also lose its connection.
    SQLUINTEGER dead = SQL_CD_TRUE;
    ASSERT_SQL_OK(SQLGetConnectAttr(dbc_, SQL_ATTR_CONNECTION_DEAD, &dead,
                                    SQL_IS_UINTEGER, nullptr),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(SQL_CD_FALSE, dead);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_SQL_OK(SQLPutData(stmt_, chunk, 3), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("abc", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLExecDirect stages data-at-execution parameters the same way SQLExecute
// does, so streamed markers keep their ordinal positions among bound values.
// Unlike SQLExecute this runs ad-hoc sp_executesql with no prepared plan, which
// is the case SQLParamData has to complete without one. Two streamed parameters
// so the SQLParamData loop actually iterates on this path as well.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectDataAtExecutionInterleavesWithBoundParams,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> bound_first = {'a', '\0'};
    std::vector<SQLCHAR> bound_second = {'c', '\0'};
    SQLLEN bound_first_ind = SQL_NTS;
    SQLLEN bound_second_ind = SQL_NTS;
    SQLLEN streamed_b_ind = SQL_DATA_AT_EXEC;
    SQLLEN streamed_d_ind = SQL_DATA_AT_EXEC;
    SQLCHAR token_b = 0;
    SQLCHAR token_d = 0;

    ASSERT_SQL_OK(BindChar(1, bound_first, bound_first_ind), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token_b, 0,
                                   &streamed_b_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(3, bound_second, bound_second_ind), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token_d, 0,
                                   &streamed_d_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, ExecDirect("SELECT ? + ? + ? + ? AS v"));

    SQLPOINTER value_ptr = nullptr;
    SQLRETURN rc = SQLParamData(stmt_, &value_ptr);
    int iterations = 0;

    while (rc == SQL_NEED_DATA) {
        ASSERT_LT(++iterations, 10) << "SQLParamData did not terminate";
        // Two chunks per parameter, so chunk reassembly is exercised inside the
        // loop rather than only on a single-parameter statement.
        if (value_ptr == &token_b) {
            const char first[] = "b";
            const char second[] = "B";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first), 1),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second), 1),
                          SQL_HANDLE_STMT, stmt_);
        } else if (value_ptr == &token_d) {
            const char first[] = "d";
            const char second[] = "D";
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first), 1),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second), 1),
                          SQL_HANDLE_STMT, stmt_);
        } else {
            FAIL() << "SQLParamData returned a token matching no streamed "
                      "parameter";
        }
        rc = SQLParamData(stmt_, &value_ptr);
    }
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, iterations);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("abBcdD", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  ExecDirectNumericTruncationBeforeDataAtExecutionIsReported,
                  odbc_concurrency::kAllModes) {
    SQL_NUMERIC_STRUCT numeric = {};
    numeric.precision = 3;
    numeric.scale = 2;
    numeric.sign = 1;
    numeric.val[0] = 155;
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;

    ASSERT_SQL_OK(BindNumeric(1, numeric, 10, 1, 3, 2),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc =
        ExecDirect("SELECT CONVERT(VARCHAR(32), ?) + ':' + ? AS v");
    ASSERT_EQ(SQL_NEED_DATA, rc)
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
#ifdef _WIN32
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01S07");
#else
    // Same unixODBC function_return_ex gap as the SQLExecute case above; see
    // AB#47946 for the decision history and the build 173710 measurement.
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
#endif
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
    ASSERT_EQ(&streamed_token, value_ptr);
    const char chunk[] = "tail";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 4),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1.5:tail", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  ExecDirectNumericTruncationAfterDataAtExecutionIsNotReported,
                  odbc_concurrency::kAllModes) {
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    SQL_NUMERIC_STRUCT numeric = {};
    numeric.precision = 3;
    numeric.scale = 2;
    numeric.sign = 1;
    numeric.val[0] = 155;
    ASSERT_SQL_OK(BindNumeric(2, numeric, 10, 1, 3, 2), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc =
        ExecDirect("SELECT ? + ':' + CONVERT(VARCHAR(32), ?) AS v");
    ASSERT_EQ(SQL_NEED_DATA, rc)
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&streamed_token, value_ptr);
    const char chunk[] = "head";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 4),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS, SQLParamData(stmt_, &value_ptr));
    EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("head:1.5", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Completing a direct-execution streaming sequence must leave the statement
// reusable. SQLParamData restores the prepared plan it parked, which is absent
// here -- a statement wrongly left marked prepared or busy would fail this.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectDataAtExecutionStatementIsReusable,
                  odbc_concurrency::kAllModes) {
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, ExecDirect("SELECT ? AS v"));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    const char chunk[] = "streamed";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 8),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("streamed", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // The statement is no longer streaming, so an ordinary direct execution on
    // the same handle succeeds.
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect("SELECT 'reused' AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("reused", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// In the Need Data state only SQLPutData / SQLParamData / SQLCancel are legal,
// so a second SQLExecDirect is a sequence error rather than the cursor-state
// error a merely-busy statement gets.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectDuringNeedDataReturnsHY010,
                  odbc_concurrency::kAllModes) {
    // Deliberate divergence, not a driver-death workaround: msodbcsql parks the
    // half-written RPC under STMT_ST_EXECSTARTED (sqlccmd.cpp:1701), and
    // SQLExecDirectW tests that bit in the same branch as an open cursor
    // (sqlccmd.cpp:2898), so it answers 24000. Need Data is a sequence error,
    // and unixODBC forwards the call rather than rejecting it, so the driver
    // has to say HY010 itself.
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLCHAR streamed_token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &streamed_token, 0,
                                   &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, ExecDirect("SELECT ? AS v"));

    EXPECT_EQ(SQL_ERROR, ExecDirect("SELECT 1"));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");

    EXPECT_SQL_OK(SQLCancel(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Streaming used to require the C type and SQL type to agree on wideness --
// SQL_C_CHAR only against a narrow SQL type, SQL_C_WCHAR only against a wide
// one -- because SQLPutData writes chunks to the wire untranscoded, and a
// chunk transcoded in isolation could split a multi-byte character across two
// calls. That pairing is now buffered instead of streamed chunk-by-chunk, and
// the whole value is transcoded once the parameter closes, matching what the
// materialized path already does (AB#47590).
//
// msodbcsql has always supported this pairing, so the parity run is no longer
// skipped here.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NarrowCTypeAgainstWideSqlTypeDataAtExecutionTranscodes,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_WVARCHAR, 0, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);

    const char first_chunk[] = "strea";
    const char second_chunk[] = "med";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(first_chunk), 5),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(second_chunk), 3),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("streamed", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The whole reason this pairing buffers rather than transcodes chunk-by-chunk:
// a multi-byte UTF-8 sequence can straddle two SQLPutData calls. Splits "caf"
// + U+00E9 (UTF-8 0xC3 0xA9) so the first chunk ends with the lead byte and
// the second chunk supplies only the trailing byte -- transcoding each chunk
// in isolation would decode two invalid/incomplete code points instead of one
// U+00E9, since neither half is valid UTF-8 on its own.
//
// msodbcsql diverges here: this run measured 5 UTF-16 code units back
// (`wind == 10`) instead of the correct 4, reproducing identically across
// retries. Very likely cause: msodbcsql reads SQL_C_CHAR bytes in the client
// code page rather than UTF-8 (AB#47565, see the AppText doc comment in
// param_convert.rs), and on the parity leg's Windows default code page the
// split bytes (0xC3, 0xA9) each decode as their own Windows-1252 character --
// a mismatch that would reproduce for a single-chunk value too, so it is not
// evidence about residual-carrying across SQLPutData calls one way or the
// other; not confirmed at the code-point level, since the failing assertion
// aborted before the actual units were logged. Either way the parity run
// compares outcomes, not cause, so this divergence has to opt out rather
// than turn the build red.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest,
                  NarrowCTypeAgainstWideSqlTypeDataAtExecutionTranscodesASplitCharacter,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_WVARCHAR, 0, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);

    const SQLCHAR first_chunk[] = {'c', 'a', 'f', 0xC3};
    const SQLCHAR second_chunk[] = {0xA9};
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(first_chunk),
                             sizeof(first_chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(second_chunk),
                             sizeof(second_chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLWCHAR buf[16] = {0};
    SQLLEN wind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, sizeof(buf), &wind),
                  SQL_HANDLE_STMT, stmt_);
    const SQLWCHAR expected[] = {'c', 'a', 'f', 0x00E9};
    ASSERT_EQ(sizeof(expected), static_cast<size_t>(wind));
    for (size_t i = 0; i < sizeof(expected) / sizeof(SQLWCHAR); ++i) {
        EXPECT_EQ(expected[i], buf[i]) << "code unit " << i;
    }
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The pairing this fix actually targets: mssql-python always declares
// SQL_C_WCHAR for a streamed character parameter, including ASCII values it
// also declares as the *narrow* SQL_VARCHAR (a documented convention in its
// own source -- "a long-standing alias in the Python layer"). A non-ASCII
// value here exercises both the wideness-mismatch transcode and the
// collation-correct narrow encoding in one test: the narrow-to-wide
// direction above produces wide UTF-16LE output, which never touches
// collation encoding at all, so it cannot cover that half of the fix.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, WideCTypeAgainstNarrowSqlTypeDataAtExecutionTranscodes,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLWCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                   SQL_VARCHAR, 0, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);

    // "caf" + LATIN SMALL LETTER E WITH ACUTE (U+00E9), as UTF-16LE code units.
    const SQLWCHAR chunk[] = {'c', 'a', 'f', 0x00E9};
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLWCHAR*>(chunk), sizeof(chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    // Read back via SQL_C_WCHAR rather than GetColumnChar: narrow-PLP delivery
    // to SQL_C_CHAR is a verbatim wire-byte copy today regardless of collation
    // (AB#47566, a separate, pre-existing gap on the *fetch* side -- see
    // get_data.rs's `copy_verbatim` arm for `PlpEncoding::SingleByteText`), so
    // under the server's default non-UTF8 collation it returns the raw
    // single-byte codepage byte instead of UTF-8, which this test would
    // wrongly read as a failure of the *write*-side fix under test.
    // SQL_C_WCHAR widening already decodes through the collation correctly.
    SQLWCHAR buf[16] = {0};
    SQLLEN wind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, sizeof(buf), &wind),
                  SQL_HANDLE_STMT, stmt_);
    const SQLWCHAR expected[] = {'c', 'a', 'f', 0x00E9};
    ASSERT_EQ(sizeof(expected), static_cast<size_t>(wind));
    for (size_t i = 0; i < sizeof(expected) / sizeof(SQLWCHAR); ++i) {
        EXPECT_EQ(expected[i], buf[i]) << "code unit " << i;
    }
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Same-wideness narrow pairing. `SQLPutData` used to stream `SQL_C_CHAR` bytes
// to the wire untranscoded, on the assumption they were already the wire
// encoding. They are not -- this driver's `SQL_C_CHAR` is UTF-8 by convention,
// not a wire encoding -- so a non-ASCII value round-tripped as mojibake under a
// non-UTF8 collation. Every streamed chunk now goes through the connection's
// collation on its way out, so this pairing encodes like the materialized path
// (AB#47590's narrow-to-narrow half).
//
// Skipped in the parity run because the two drivers disagree by construction,
// not by defect: msodbcsql reads `SQL_C_CHAR` as the client's ANSI codepage and
// passes those bytes through, so it round-trips these five UTF-8 bytes as five
// characters ("caf" + U+00C3 + U+00A9), while this driver decodes them as one
// character ("caf" + U+00E9). The divergence is the driver-wide `SQL_C_CHAR`
// convention, which the materialized path already follows; it is not specific
// to the streamed path this test covers. Only visible under a non-UTF8
// collation -- under a UTF8 one, transcode and passthrough are byte-identical.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NarrowCTypeAgainstNarrowSqlTypeDataAtExecutionTranscodes,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 0, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);

    // "caf" + LATIN SMALL LETTER E WITH ACUTE (U+00E9), as UTF-8 bytes.
    const SQLCHAR chunk[] = {'c', 'a', 'f', 0xC3, 0xA9};
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(chunk), sizeof(chunk)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    // Read back via SQL_C_WCHAR, which decodes through the connection's
    // collation correctly (see the sibling test above): the same probe that
    // would prove the fix once `needs_transcode` covers this pairing too.
    SQLWCHAR buf[16] = {0};
    SQLLEN wind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, sizeof(buf), &wind),
                  SQL_HANDLE_STMT, stmt_);
    const SQLWCHAR expected[] = {'c', 'a', 'f', 0x00E9};
    ASSERT_EQ(sizeof(expected), static_cast<size_t>(wind));
    for (size_t i = 0; i < sizeof(expected) / sizeof(SQLWCHAR); ++i) {
        EXPECT_EQ(expected[i], buf[i]) << "code unit " << i;
    }
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A cross-*family* pairing -- character supplied at execution against an
// integer SQL type -- is no longer refused. It cannot be PLP-framed, so the
// chunks are collected and the complete value is converted by the same code a
// materialized parameter uses, which already parses text into an integer
// (AB#47590).
//
// SQL_C_CHAR -> SQL_INTEGER is reachable here (rather than failing at bind,
// like SQL_C_CHAR -> a binary type still does) specifically because the
// integer/character cross-conversions feature made it a valid materialized
// binding; supplying it at execution now goes through that same conversion.
//
// msodbcsql agrees: measured against retail 18.6, its SQLPutData accepts the
// chunk and the query returns 42, the same as this driver, so this runs on the
// parity leg. (An earlier comment here claimed msodbcsql rejects the pairing
// with HY019. Its ValidatePutDataLength does raise IDS_HY_019 from an
// IsFixedSqlType arm, but SQL_INTEGER does not reach that arm at runtime --
// probed rather than inferred from the source.)
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, CrossFamilyDataAtExecutionConvertsToInteger,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? + 1"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 0, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER returned = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &returned));

    const SQLCHAR digits[] = {'4', '1'};
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<SQLCHAR*>(digits), sizeof(digits)),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &returned), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("42", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // The statement is reusable straight afterwards: the sequence completed
    // rather than being torn down, so no SQLCancel is needed in between.
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    std::vector<SQLCHAR> value = {'o', 'k', '\0'};
    SQLLEN value_ind = SQL_NTS;
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(1, value, value_ind), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("ok", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The legacy declaration does not change the PLP/MAX framing used for DAE.
//
// ColumnSize must be a real length: 0 is the `max` sentinel for SQL_VARCHAR but
// invalid for the long types on both drivers (HY104), as
// ZeroColumnSizeIsRejectedForFixedLengthCharTypes pins.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, LongVarcharDataAtExecutionStreams,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLCHAR token = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_LONGVARCHAR, 8000, 0, &token, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &value_ptr));
    ASSERT_EQ(&token, value_ptr);
    const char chunk[] = "streamed";
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(chunk), 8),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &value_ptr), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("streamed", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A wide-character parameter binds as nvarchar and round-trips.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, WideCharParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    // UTF-16 "wide" + NUL terminator.
    SQLWCHAR value[] = {'w', 'i', 'd', 'e', 0};
    SQLLEN ind = SQL_NTS;
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                    SQL_WVARCHAR, 4, 0, value, sizeof(value), &ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("wide", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A wide-char parameter bound with an explicit byte-length indicator (not
// SQL_NTS) sends exactly that many bytes. The indicator is a byte count per the
// ODBC spec, so 8 bytes == 4 UTF-16 units.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExplicitLengthWideCharParam,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    // "wider" (no NUL) with an indicated length of 8 bytes → only "wide".
    SQLWCHAR value[] = {'w', 'i', 'd', 'e', 'r', 0};
    SQLLEN ind = 4 * sizeof(SQLWCHAR);  // 8 bytes = 4 code units
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                    SQL_WVARCHAR, 5, 0, value, sizeof(value), &ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("wide", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQL_C_DEFAULT reaches the driver unresolved (the Driver Manager does not
// substitute it), and the driver resolves it from ParameterType. SQL_VARCHAR
// yields SQL_C_CHAR on both drivers.
//
// Benefits-from-mock-tds: a mock TDS server could assert the RPC parameter was
// declared varchar with a single-byte payload; the round-tripped text alone
// cannot show which C type the driver resolved.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DefaultCTypeNarrowCharParam,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value = {'p', 'l', 'a', 'i', 'n', '\0'};
    SQLLEN ind = SQL_NTS;
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_DEFAULT,
                                    SQL_VARCHAR, value.size(), 0, value.data(),
                                    static_cast<SQLLEN>(value.size()), &ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("plain", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Accepted parity deviation (AB#47365): SQL_C_DEFAULT resolves the wide
// character SQL types to SQL_C_WCHAR, per the ODBC 3.x default-C-type table.
// msodbcsql's rgbTRANSTYPE380 resolves them to SQL_C_CHAR and would read this
// UTF-16 buffer as narrow text, so the round trip differs there.
//
// Benefits-from-mock-tds: a mock TDS server could assert the RPC parameter was
// declared nvarchar carrying the full UTF-16 payload, which is the deviation
// itself; the round-tripped ASCII text alone cannot show it.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DefaultCTypeWideCharParam, odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR value[] = {'w', 'i', 'd', 'e', 0};
    SQLLEN ind = SQL_NTS;
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_DEFAULT,
                                    SQL_WVARCHAR, 4, 0, value, sizeof(value), &ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("wide", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// An integer parameter bound with SQL_C_DEFAULT survives the round trip: the
// driver picks a C type for it, sends the value, and the server returns it
// unchanged. Which C type it picks is unit-tested, not observable here.
//
// Benefits-from-mock-tds: a mock TDS server could assert @P1 is declared an
// integer rather than nvarchar(max); SQL Server implicit-converts either way.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DefaultCTypeIntegerParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER value = 42;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_DEFAULT,
                                   SQL_INTEGER, 0, 0, &value, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("42", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// One SQL_C_SLONG buffer binds against every integer ParameterType, and each
// one executes and returns the value intact. Which type reaches the wire is
// unit-tested, not observable here.
//
// Benefits-from-mock-tds: a mock TDS server could assert the declared type
// actually changes across the four binds; the round-tripped text is "7" for all
// of them, and for the pre-P3 nvarchar(max) behaviour too.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, IntegerParamAcceptsEveryIntegerTargetType,
                  odbc_concurrency::kAllModes) {
    const SQLSMALLINT sql_types[] = {SQL_TINYINT, SQL_SMALLINT, SQL_INTEGER, SQL_BIGINT};
    for (SQLSMALLINT sql_type : sql_types) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        SQLINTEGER value = 7;
        SQLLEN ind = 0;
        SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                        sql_type, 0, 0, &value, 0, &ind);
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ("7", GetColumnChar(1)) << "ParameterType " << sql_type;

        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// A value the target type cannot hold is a conversion error at execute, not a
// silently wrapped wire value: 300 does not fit tinyint.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, IntegerParamOutOfRangeForTargetIs22003,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER value = 300;
    SQLLEN ind = 0;
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                    SQL_TINYINT, 0, 0, &value, 0, &ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22003");
}

// SQL Server has no interval type, so a real-but-unsupported ParameterType is
// HYC00 ("optional feature not implemented") rather than a conversion failure.
// msodbcsql's IsValidSqlType returns IDS_S1_C00 for the whole interval range
// before IsValidSQLConversion is reached, so both drivers agree here.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, IntervalSqlTypeIsRejectedWithHyc00,
                  odbc_concurrency::kAllModes) {
    SQL_INTERVAL_STRUCT value = {};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_DEFAULT,
                                    SQL_INTERVAL_YEAR, 0, 0, &value,
                                    sizeof(value), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");
}

// A NULL takes its type from ParameterType, so an explicitly bound integer C
// type must produce a typed NULL rather than being rejected. The value path and
// the NULL path of the same binding have to agree.
//
// Benefits-from-mock-tds: a mock TDS server could assert the typed NULL carries
// the ParameterType's TYPE_INFO; a fetched NULL looks the same whatever it was
// declared as.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExplicitIntegerParamAcceptsNull,
                  odbc_concurrency::kAllModes) {
    const SQLSMALLINT sql_types[] = {SQL_TINYINT, SQL_SMALLINT, SQL_INTEGER, SQL_BIGINT};
    for (SQLSMALLINT sql_type : sql_types) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        SQLINTEGER value = 0;
        SQLLEN ind = SQL_NULL_DATA;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                       sql_type, 0, 0, &value, 0, &ind),
                      SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLLEN ind_out = 0;
        GetColumnChar(1, &ind_out);
        EXPECT_EQ(SQL_NULL_DATA, ind_out) << "ParameterType " << sql_type;

        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// The same NULL against a defaulted binding. An application must get the same
// answer whether it named the C type or let the driver pick it, so this and
// ExplicitIntegerParamAcceptsNull have to stay in step.
//
// Benefits-from-mock-tds: as above - only a mock server can show the two
// spellings produce the same declaration.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DefaultCTypeIntegerParamAcceptsNull,
                  odbc_concurrency::kAllModes) {
    const SQLSMALLINT sql_types[] = {SQL_TINYINT, SQL_SMALLINT, SQL_INTEGER, SQL_BIGINT};
    for (SQLSMALLINT sql_type : sql_types) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        SQLINTEGER value = 0;
        SQLLEN ind = SQL_NULL_DATA;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_DEFAULT,
                                       sql_type, 0, 0, &value, 0, &ind),
                      SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLLEN ind_out = 0;
        GetColumnChar(1, &ind_out);
        EXPECT_EQ(SQL_NULL_DATA, ind_out) << "ParameterType " << sql_type;

        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// ODBC never promises an aligned application buffer, so the driver reads
// parameter values unaligned. Binding from an odd offset is the only test that
// would fault if that ever regressed to an aligned load.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, UnalignedIntegerParamBufferIsRead,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    alignas(8) unsigned char backing[16] = {0};
    unsigned char* misaligned = backing + 1;
    const SQLINTEGER value = 123456789;
    std::memcpy(misaligned, &value, sizeof(value));

    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 0, 0, misaligned, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("123456789", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQL_C_TINYINT is sign-unknown, and reads signed against any SQL type other
// than tinyint - here SQL_SMALLINT - so 0xFF is -1. Only SQL_C_UTINYINT reads it
// as 255. The tinyint-to-tinyint exemption is pinned separately by
// TinyintCTypeIsUnsignedAgainstTinyintParameter; this test is the case that does
// *not* get it.
//
// Benefits-from-mock-tds: a mock TDS server could assert the smallint payload
// on the wire, rather than inferring it from the rendered text.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, TinyintCTypeIsSignedButUtinyintIsNot,
                  odbc_concurrency::kAllModes) {
    struct Case {
        SQLSMALLINT c_type;
        const char* expected;
    };
    const Case cases[] = {{SQL_C_TINYINT, "-1"},
                          {SQL_C_STINYINT, "-1"},
                          {SQL_C_UTINYINT, "255"}};
    for (const Case& c : cases) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        unsigned char raw = 0xFF;
        SQLLEN ind = 0;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, c.c_type,
                                       SQL_SMALLINT, 0, 0, &raw, 0, &ind),
                      SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(c.expected, GetColumnChar(1)) << "C type " << c.c_type;

        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// msodbcsql treats SQL_C_TINYINT as sign-unknown against a same-width tinyint:
// ParamToSQLType rewrites the C type to unsigned when ParameterType is
// SQL_TINYINT, so a raw 0xFF is 255 rather than -1. Any wider SQL type keeps the
// signed reading, which TinyintCTypeIsSignedButUtinyintIsNot pins against
// SQL_SMALLINT.
//
// Benefits-from-mock-tds: a mock TDS server could assert the declared tinyint
// payload on the wire, rather than inferring it from the rendered text.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, TinyintCTypeIsUnsignedAgainstTinyintParameter,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    unsigned char raw = 0xFF;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_TINYINT,
                                   SQL_TINYINT, 0, 0, &raw, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("255", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// The fetch half of the same rule: a tinyint column above 127 is bit-copied into
// SQL_C_TINYINT rather than range-checked as signed. msodbcsql never even
// reaches its converter here - sqlcdata.cpp maps the tinyint column to
// SQL_C_UTINYINT and clears fConvNeeded - so the byte arrives intact.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, TinyintColumnAbove127FetchesIntoTinyintCType,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CAST(200 AS tinyint) AS v"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    signed char out = 0;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_TINYINT, &out, sizeof(out), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(200, static_cast<unsigned char>(out));
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(out)), ind);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// msodbcsql validates ColumnSize in SQLBindParameter (CheckSqlPrecScale, run
// after the type and conversion checks). Its CheckSqlPrec rejects 0 because
// SQL_PREC_UNLIMITED is 0, so a fixed-length declaration cannot use it - but the
// variable-length types read 0 as the `max` spelling and accept it. The error is
// HY104 at bind, not at execute, and it applies whether or not the value is NULL.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ZeroColumnSizeIsRejectedForFixedLengthCharTypes,
                  odbc_concurrency::kAllModes) {
    struct Case {
        SQLSMALLINT c_type;
        SQLSMALLINT sql_type;
        bool ok;
    };
    const Case cases[] = {
        {SQL_C_CHAR, SQL_CHAR, false},      {SQL_C_WCHAR, SQL_WCHAR, false},
        {SQL_C_CHAR, SQL_VARCHAR, true},    {SQL_C_WCHAR, SQL_WVARCHAR, true},
        {SQL_C_CHAR, SQL_LONGVARCHAR, false},
    };
    for (const Case& c : cases) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        SQLCHAR buf[8] = {0};
        SQLLEN ind = SQL_NULL_DATA;
        SQLRETURN rc =
            SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, c.c_type, c.sql_type,
                             /*ColumnSize*/ 0, 0, buf, sizeof(buf), &ind);
        if (c.ok) {
            EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        } else {
            EXPECT_EQ(SQL_ERROR, rc) << "sql type " << c.sql_type;
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY104");
        }
        EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT,
                      stmt_);
    }
}

// SQL_C_UBIGINT is the one C type whose range exceeds every SQL Server integer
// target, so a value above i64::MAX is 22003 rather than a wrapped negative.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, UbigintAboveBigintMaxIs22003,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLUBIGINT value = 9223372036854775808ULL;  // i64::MAX + 1
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_UBIGINT,
                                   SQL_BIGINT, 0, 0, &value, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22003");
}

// For a fixed-width C type StrLen_or_Ind is not a length - the size comes from
// the C type - so a stray value is ignored rather than validated. msodbcsql
// consults the indicator only for non-fixed C types (`!IsFixedCType(...) &&
// cbValue > 0`, sqlccmd.cpp:4128 and :4539) and likewise overrides BufferLength
// for them at bind (sqlcdesc.cpp:2507).
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, StrayIndicatorIsIgnoredForFixedWidthCTypes,
                  odbc_concurrency::kAllModes) {
    // -7 is HY090 on a character binding and ignored here; 999 would overread a
    // 4-byte buffer if it were ever honoured as a length.
    for (SQLLEN stray : {static_cast<SQLLEN>(-7), static_cast<SQLLEN>(0),
                         static_cast<SQLLEN>(999)}) {
        ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

        SQLINTEGER value = 42;
        SQLLEN ind = stray;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                       SQL_INTEGER, 0, 0, &value, 0, &ind),
                      SQL_HANDLE_STMT, stmt_);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ("42", GetColumnChar(1)) << "indicator " << stray;

        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// SQLBindParameter: "If StrLen_or_IndPtr is a null pointer, the driver assumes
// that all input parameter values are non-NULL and that character and binary
// data is null-terminated." So this is SQL_NTS, not a NULL parameter.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NullIndicatorPointerMeansNullTerminated,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value = {'a', 'b', 'c', '\0'};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, value.size(), 0, value.data(),
                                   static_cast<SQLLEN>(value.size()), nullptr),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("abc", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A NULL-indicator parameter produces a SQL NULL result.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, NullParam, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value = {'i', 'g', 'n', 'o', 'r', 'e', 'd', '\0'};
    SQLLEN ind = SQL_NULL_DATA;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLLEN ind_out = 0;
    GetColumnChar(1, &ind_out);
    EXPECT_EQ(SQL_NULL_DATA, ind_out);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Multiple parameters are bound in order and substituted positionally,
// including a NULL-indicator parameter mixed in with non-NULL ones.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, MultipleParams, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CAST(? AS INT) + CAST(? AS INT) AS s, ? AS n"),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> a = {'3', '\0'};
    std::vector<SQLCHAR> b = {'4', '\0'};
    std::vector<SQLCHAR> c = {'i', 'g', 'n', 'o', 'r', 'e', 'd', '\0'};
    SQLLEN ind_a = SQL_NTS, ind_b = SQL_NTS, ind_c = SQL_NULL_DATA;
    ASSERT_SQL_OK(BindChar(1, a, ind_a), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(2, b, ind_b), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(3, c, ind_c), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("7", GetColumnChar(1));

    SQLLEN ind_out = 0;
    GetColumnChar(2, &ind_out);
    EXPECT_EQ(SQL_NULL_DATA, ind_out);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A parameter used in a WHERE clause filters rows correctly.
ODBC_TEST_F(PrepareExecuteLiveTest, ParamInWhereClause) {
    ExecDirect("CREATE TABLE #people (id INT, name VARCHAR(50))");
    ExecDirect("INSERT INTO #people VALUES (1, 'alice'), (2, 'bob'), (3, 'carol')");

    ASSERT_SQL_OK(Prepare("SELECT id FROM #people WHERE name = ?"),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> name = {'b', 'o', 'b', '\0'};
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, name, ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("2", GetColumnChar(1));

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Re-executing a prepared statement with a changed parameter buffer reuses the
// cached server handle (sp_execute) and reflects the new value. The buffer is
// read by reference at each SQLExecute.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ReExecuteWithNewParamValue, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    // Fixed-capacity buffer so its address is stable across re-execute — the
    // driver reads the bound buffer by reference at each SQLExecute, so it must
    // not be reallocated between calls.
    std::vector<SQLCHAR> value(32, 0);
    std::memcpy(value.data(), "first", 6);
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("first", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Overwrite the SAME buffer in place (no reallocation) and re-execute.
    std::memset(value.data(), 0, value.size());
    std::memcpy(value.data(), "second", 7);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("second", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Prepare once, execute many times with different parameter values. The plan is
// prepared on the first execute (sp_prepexec) and reused via sp_execute on every
// subsequent call; the bound buffer is re-read by reference each time.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, PrepareOnceExecuteMany, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CAST(? AS INT) * 2 AS v"), SQL_HANDLE_STMT, stmt_);

    // Fixed-capacity buffer bound once; its address must stay stable across the
    // re-executes since the driver reads it by reference at each SQLExecute.
    std::vector<SQLCHAR> value(16, 0);
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    for (int i = 1; i <= 5; ++i) {
        std::string in = std::to_string(i);
        std::memset(value.data(), 0, value.size());
        std::memcpy(value.data(), in.c_str(), in.size() + 1);

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(std::to_string(i * 2), GetColumnChar(1));
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// Rebinding a parameter after an execute must not corrupt the connection: the
// second execute returning the new value proves the statement remains usable
// after the rebind (which internally orphans the cached handle for release).
// This is a behavioral check only — that sp_unprepare + sp_prepexec actually
// fire is asserted by the unit test rebind_invalidates_cached_prepared_handle;
// both the reused and re-prepared paths return the same value, so this test
// alone cannot distinguish them.
//
// Benefits-from-mock-tds: a mock TDS server could assert sp_unprepare +
// sp_prepexec actually fired, which the returned value alone cannot.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, RebindReleasesPriorHandleAndReprepares,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> first = {'f', 'i', 'r', 's', 't', '\0'};
    SQLLEN ind1 = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, first, ind1), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("first", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Rebind parameter 1 to a different buffer — invalidates the prepared plan.
    std::vector<SQLCHAR> second = {'s', 'e', 'c', 'o', 'n', 'd', '\0'};
    SQLLEN ind2 = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, second, ind2), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("second", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Re-preparing a statement with new text must not corrupt the connection: the
// execute of the new plan returning its value proves the statement remains
// usable after the re-prepare (which internally orphans the prior handle for
// release). This is a behavioral check only — that the prior handle is actually
// released is asserted by the unit test reprepare_orphans_prior_handle_for_unprepare.
//
// Benefits-from-mock-tds: a mock TDS server could assert the prior handle's
// sp_unprepare / piggybacked @handle drop actually fired.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ReprepareReleasesPriorHandle,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT 1 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Re-prepare with different text — orphans the first handle.
    ASSERT_SQL_OK(Prepare("SELECT 2 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("2", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Freeing a prepared statement while its result-set cursor is still open must
// leave the connection healthy: internally the driver drains the cursor
// (capturing the prepared handle) and issues sp_unprepare, but this test only
// verifies the observable outcome — a fresh statement on the same connection
// executes normally afterward. Uses a private statement so the fixture's stmt_
// teardown is unaffected.
//
// Benefits-from-mock-tds: a mock TDS server could assert the drain + sp_unprepare
// RPCs fired, not just the healthy-connection outcome.
//
// Calls on the private statement carry its diagnostic, so in /SharedDbc a busy
// connection is retried rather than failed.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, FreeWithOpenCursorReleasesHandleAndKeepsConnection,
                  odbc_concurrency::kAllModes) {
    SQLHSTMT s = SQL_NULL_HSTMT;
    ASSERT_EQ(SQL_SUCCESS, SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &s));
    std::unique_ptr<void, decltype(&CleanupStatement)> cleanup(s, CleanupStatement);

    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 7 AS v");
    ASSERT_EQ(SQL_SUCCESS,
              SQLPrepare(s, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(s))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);
    // Fetch a row but deliberately leave the cursor open.
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(s))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);

    // Free with the cursor still open — the driver must drain + unprepare.
    const SQLRETURN freed = SQLFreeHandle(SQL_HANDLE_STMT, s);
    if (SQL_SUCCEEDED(freed)) cleanup.release();
    ASSERT_EQ(SQL_SUCCESS, freed);

    // The connection is still healthy: a fresh statement executes normally.
    ASSERT_SQL_OK(Prepare("SELECT 8 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("8", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLFreeHandle is illegal while a statement sits in the Need Data state: the
// Driver Manager rejects it with HY010 and the handle stays valid, so an
// application cannot abandon a statement mid-sequence. SQLCancel is the
// sanctioned way out -- it discards the half-written request and hands the
// connection's TDS client back -- after which the free succeeds and the
// connection is reusable. Uses a private statement so the fixture's stmt_
// teardown is unaffected.
//
// The driver-side teardown this exercises is also wired into SQLFreeHandle
// itself, for the case where the driver is linked directly with no Driver
// Manager in front of it to enforce the rule; that path is covered by the
// free_stmt_mid_dae_drains_the_parked_sequence unit test.
//
// Benefits-from-mock-tds: a mock TDS server could assert the half-written RPC
// was retracted (attention or IGNORE) rather than left dangling, which the
// healthy-connection outcome only implies.
//
// Calls on the private statement carry its diagnostic, so in /SharedDbc a busy
// connection is retried rather than failed.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, FreeStatementMidDataAtExecutionIsRejectedUntilCancelled,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> buffer(16, 0);
    SQLLEN ind = SQL_DATA_AT_EXEC;
    SQLHSTMT s = SQL_NULL_HSTMT;
    ASSERT_EQ(SQL_SUCCESS, SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &s));

    // Destroy the statement before its bound storage, including on a busy retry.
    std::unique_ptr<void, decltype(&CleanupStatement)> cleanup(s, CleanupStatement);
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT ? AS v");
    ASSERT_EQ(SQL_SUCCESS,
              SQLPrepare(s, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);

    ASSERT_EQ(SQL_SUCCESS,
              SQLBindParameter(s, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                               0, 0, buffer.data(),
                               static_cast<SQLLEN>(buffer.size()), &ind));

    // Suspend the statement mid-sequence: the client is parked and the first
    // chunk is already on the wire, so the request is half-written.
    SQLPOINTER value_ptr = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(s))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(s, &value_ptr))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);
    const char chunk[] = "partial";
    ASSERT_EQ(SQL_SUCCESS, SQLPutData(s, const_cast<char*>(chunk), 7))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, s);

    // Free without ever completing the sequence: rejected, handle still valid.
    const SQLRETURN refused = SQLFreeHandle(SQL_HANDLE_STMT, s);
    if (SQL_SUCCEEDED(refused)) cleanup.release();
    ASSERT_EQ(SQL_ERROR, refused);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, s, "HY010");

    // SQLCancel unwinds the parked sequence and returns the client, so the
    // statement is now an ordinary idle handle that frees cleanly.
    ASSERT_SQL_OK(SQLCancel(s), SQL_HANDLE_STMT, s);
    const SQLRETURN freed = SQLFreeHandle(SQL_HANDLE_STMT, s);
    if (SQL_SUCCEEDED(freed)) cleanup.release();
    ASSERT_EQ(SQL_SUCCESS, freed);

    // The connection is still healthy: a fresh statement executes normally.
    ASSERT_SQL_OK(Prepare("SELECT 9 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("9", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A '?' inside a string literal is not a parameter marker.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, LiteralQuestionMarkIsNotAParam,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT '?' AS v"), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("?", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Re-executing while the cursor is still open is a cursor-state error, but the
// same statement re-executes cleanly once the cursor is closed.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ReExecuteWhileCursorOpenReturns24000,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT 1"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    // Fetch a row so the cursor is firmly open in the DM's state machine.
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // After closing the cursor, the prepared statement is reusable.
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1", GetColumnChar(1));

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLExecDirect with a bound parameter executes directly (sp_executesql) and
// substitutes the value, with no persistent prepared handle.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectWithParam, odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> value = {'d', 'i', 'r', 'e', 'c', 't', '\0'};
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT ? AS v");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("direct", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLExecDirect substitutes multiple bound parameters positionally, including a
// NULL-indicator parameter.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectWithMultipleParams,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> a = {'5', '\0'};
    std::vector<SQLCHAR> b = {'6', '\0'};
    std::vector<SQLCHAR> c = {'i', 'g', 'n', 'o', 'r', 'e', 'd', '\0'};
    SQLLEN ind_a = SQL_NTS, ind_b = SQL_NTS, ind_c = SQL_NULL_DATA;
    ASSERT_SQL_OK(BindChar(1, a, ind_a), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(2, b, ind_b), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(BindChar(3, c, ind_c), SQL_HANDLE_STMT, stmt_);

    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT CAST(? AS INT) + CAST(? AS INT) AS s, ? AS n");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("11", GetColumnChar(1));

    SQLLEN ind_out = 0;
    GetColumnChar(2, &ind_out);
    EXPECT_EQ(SQL_NULL_DATA, ind_out);

    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLExecDirect with a marker but no bound parameter fails with 07002.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectUnboundMarkerReturns07002,
                  odbc_concurrency::kAllModes) {
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT ? AS v");
    SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07002");
}

// A prepared statement with an unbound marker fails at execute time.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, UnboundMarkerReturns07002, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07002");
}

// SQL_RESET_PARAMS drops bindings; a subsequent execute sees an unbound marker.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ResetParamsClearsBindings, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value = {'x', '\0'};
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc = SQLExecute(stmt_);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07002");
}

// ParameterNumber 0 is invalid.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, BindParameterNumberZeroReturns07009,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> value = {'x', '\0'};
    SQLLEN ind = SQL_NTS;
    SQLRETURN rc = SQLBindParameter(stmt_, 0, SQL_PARAM_INPUT, SQL_C_CHAR,
                                    SQL_VARCHAR, 1, 0, value.data(),
                                    static_cast<SQLLEN>(value.size()), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
}

// Output parameters bind successfully since AB#48049; the value is delivered
// once the procedure's result sets are consumed (see escape_sequence_test).
// Streamed output stays unimplemented, and that refusal is mssql-odbc-specific.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, OutputParameterBinds, odbc_concurrency::kAllModes) {
    std::vector<SQLCHAR> value = {'x', '\0'};
    SQLLEN ind = SQL_NTS;
    EXPECT_EQ(SQL_SUCCESS,
              SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                               SQL_VARCHAR, 1, 0, value.data(),
                               static_cast<SQLLEN>(value.size()), &ind));
}

ODBC_TEST_F_MODES(PrepareExecuteLiveTest, StreamedOutputParametersAreRejected,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    for (SQLSMALLINT direction :
         {SQL_PARAM_OUTPUT_STREAM, SQL_PARAM_INPUT_OUTPUT_STREAM}) {
        SCOPED_TRACE(direction);
        std::vector<SQLCHAR> value = {'x', '\0'};
        SQLLEN ind = SQL_NTS;
        SQLRETURN rc = SQLBindParameter(stmt_, 1, direction, SQL_C_CHAR,
                                       SQL_VARCHAR, 1, 0, value.data(),
                                       static_cast<SQLLEN>(value.size()), &ind);
        EXPECT_EQ(SQL_ERROR, rc);
#ifdef _WIN32
        // The Windows DM rejects these directions before calling this driver
        // (traced on x64; also observed on ARM in build 174287). The direct
        // driver's HYC00 is pinned by streamed_output_directions_are_refused.
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY105");
#else
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");
#endif
    }
}

// A re-prepare whose new plan fails at sp_prepexec (syntax error) must leave the
// statement reusable. The failing sp_prepexec carries the prior handle as its
// piggybacked `@handle` drop, and the server releases it while processing the
// RPC — so the driver must forget it, not re-arm it. Mirrors msodbcsql, which
// clears `hPrepDropDeferred` before dispatch and never restores it on failure
// (PrepOrPrepExecQuery, sqlccmd.cpp). Had the driver re-armed the handle, the
// next sp_prepexec would re-drop it and fail with HY000/8179 (handle not found).
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, FailedReprepareKeepsStatementUsable,
                  odbc_concurrency::kAllModes) {
    // Prepare + execute a valid plan so a server handle is cached.
    ASSERT_SQL_OK(Prepare("SELECT 1 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Re-prepare with failing text: sp_prepexec drops the cached handle but then
    // fails on the syntax error. The driver must forget the released handle.
    ASSERT_SQL_OK(Prepare("SELECT FROM WHERE"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));

    // A fresh plan still prepares and executes cleanly — a re-armed handle would
    // make this sp_prepexec fail with HY000/8179 (handle not found).
    ASSERT_SQL_OK(Prepare("SELECT 2 AS v"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("2", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A prepared parameterized DML statement runs via sp_prepexec on the first
// execute and reuses the cached handle via sp_execute on the next. Every other
// parameterized prepared test is a SELECT; this is the only one that drives the
// no-result-set finish path (drain + prepared-handle capture at DDL/DML finish)
// with parameters.
ODBC_TEST_F(PrepareExecuteLiveTest, PreparedParamDmlReusesHandle) {
    ExecDirect("CREATE TABLE #nums (v INT)");

    ASSERT_SQL_OK(Prepare("INSERT INTO #nums (v) VALUES (CAST(? AS INT))"),
                  SQL_HANDLE_STMT, stmt_);

    // Fixed-capacity buffer bound once; its address stays stable across executes.
    std::vector<SQLCHAR> value(16, 0);
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    // First execute prepares (sp_prepexec); the second reuses the plan
    // (sp_execute). A DML statement opens no cursor, so no close between executes.
    for (const char* n : {"10", "20"}) {
        std::memset(value.data(), 0, value.size());
        std::memcpy(value.data(), n, std::strlen(n) + 1);
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    }

    // Both rows landed.
    ASSERT_SQL_OK(Prepare("SELECT SUM(v) FROM #nums"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("30", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// SQLExecDirect on a statement that still holds an orphaned prepared handle must
// release it via sp_unprepare before running the batch. Every other ExecDirect
// test runs on a fresh statement where the pending drop is empty, so this is the
// only path that exercises that release actually firing.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ExecDirectReleasesOrphanedPreparedHandle,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT ? AS v"), SQL_HANDLE_STMT, stmt_);
    std::vector<SQLCHAR> first = {'f', 'i', 'r', 's', 't', '\0'};
    SQLLEN ind1 = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, first, ind1), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("first", GetColumnChar(1));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Rebind orphans the cached prepared handle, queuing it for release.
    std::vector<SQLCHAR> second = {'s', 'e', 'c', 'o', 'n', 'd', '\0'};
    SQLLEN ind2 = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, second, ind2), SQL_HANDLE_STMT, stmt_);

    // SQLExecDirect supersedes the prepared plan: it must sp_unprepare the
    // orphaned handle and stay healthy (the bound param is ignored — no marker).
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 42 AS v");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("42", GetColumnChar(1));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// A prepared parameterized SELECT that matches multiple rows exercises the fetch
// loop under a cached plan; a re-execute with a narrower bound value reuses the
// handle (sp_execute) and returns fewer rows.
ODBC_TEST_F(PrepareExecuteLiveTest, PreparedParamSelectMultipleRows) {
    ExecDirect("CREATE TABLE #ids (id INT)");
    ExecDirect("INSERT INTO #ids VALUES (1), (2), (3)");

    ASSERT_SQL_OK(Prepare("SELECT id FROM #ids WHERE id <= CAST(? AS INT) ORDER BY id"),
                  SQL_HANDLE_STMT, stmt_);

    std::vector<SQLCHAR> value(16, 0);
    SQLLEN ind = SQL_NTS;
    ASSERT_SQL_OK(BindChar(1, value, ind), SQL_HANDLE_STMT, stmt_);

    std::memcpy(value.data(), "3", 2);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    for (const char* expected : {"1", "2", "3"}) {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(expected, GetColumnChar(1));
    }
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    // Re-execute reuses the cached plan via sp_execute with a narrower bound.
    std::memset(value.data(), 0, value.size());
    std::memcpy(value.data(), "2", 2);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    for (const char* expected : {"1", "2"}) {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(expected, GetColumnChar(1));
    }
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// AB#47437: once a result set is positioned by a real execute, the IRD
// (SQL_ATTR_IMP_ROW_DESC) must describe it the same way SQLDescribeCol does
// — both are driven by the exact same column_metadata/field-mapping
// functions (api::ird::populate_ird, describe_col.rs, col_attribute.rs).
// Before a prepare has ever executed, the IRD stays empty
// (get_desc_field_test.cpp's ImpRowDescRecordPastCountReturnsNoData) — this
// is the complementary "after execute" case.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, ImpRowDescMatchesDescribeColAfterExecute,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(1 AS INT) AS i, "
                             "CAST('abc' AS VARCHAR(10)) AS v"),
                  SQL_HANDLE_STMT, stmt_);

    SQLHDESC ird = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, SQL_ATTR_IMP_ROW_DESC, &ird, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);

    SQLSMALLINT ird_count = -1;
    ASSERT_SQL_OK(SQLGetDescFieldW(ird, 0, SQL_DESC_COUNT, &ird_count, sizeof(ird_count), nullptr),
                  SQL_HANDLE_DESC, ird);
    ASSERT_EQ(2, ird_count);

    for (SQLUSMALLINT col = 1; col <= 2; ++col) {
        SQLTCHAR name[64] = {};
        SQLSMALLINT name_len = 0;
        SQLSMALLINT data_type = 0;
        SQLULEN col_size = 0;
        SQLSMALLINT dec_digits = 0;
        SQLSMALLINT nullable = 0;
        ASSERT_SQL_OK(SQLDescribeCol(stmt_, col, name, 64, &name_len, &data_type, &col_size,
                                      &dec_digits, &nullable),
                      SQL_HANDLE_STMT, stmt_);

        SQLSMALLINT ird_type = -1;
        ASSERT_SQL_OK(SQLGetDescFieldW(ird, col, SQL_DESC_CONCISE_TYPE, &ird_type,
                                        sizeof(ird_type), nullptr),
                      SQL_HANDLE_DESC, ird);
        EXPECT_EQ(data_type, ird_type) << "column " << col;

        SQLSMALLINT ird_nullable = -1;
        ASSERT_SQL_OK(SQLGetDescFieldW(ird, col, SQL_DESC_NULLABLE, &ird_nullable,
                                        sizeof(ird_nullable), nullptr),
                      SQL_HANDLE_DESC, ird);
        EXPECT_EQ(nullable, ird_nullable) << "column " << col;
    }
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// Every bound value is derived from the run and rewritten between executes of
// one prepared statement, so under the concurrent modes a value from another
// worker's binding, or left from this statement's previous execute, fails here.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, RunUniquePreparedParametersFollowEachExecute,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CAST(? AS INT), CAST(? AS VARCHAR(64)), "
                          "CAST(? AS NVARCHAR(64)), CAST(? AS VARBINARY(64))"),
                  SQL_HANDLE_STMT, stmt_);
    SQLINTEGER id = 0;
    SQLCHAR narrow[64] = {};
    SQLWCHAR wide[64] = {};
    SQLCHAR bytes[64] = {};
    SQLLEN id_ind = 0, narrow_ind = SQL_NTS, wide_ind = SQL_NTS, bytes_ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 0, 0,
                                   &id, 0, &id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 64, 0,
                                   narrow, sizeof(narrow), &narrow_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_WCHAR, SQL_WVARCHAR, 64, 0,
                                   wide, sizeof(wide), &wide_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_BINARY, SQL_VARBINARY, 64, 0,
                                   bytes, sizeof(bytes), &bytes_ind),
                  SQL_HANDLE_STMT, stmt_);

    for (int round = 0; round < 3; ++round) {
        SCOPED_TRACE(round);
        const std::string token = WorkerToken("prepared") + "-r" + std::to_string(round);
        id = (Worker() * 1000 + Iteration() % 1000) * 10 + round;
        std::fill(std::begin(narrow), std::end(narrow), SQLCHAR{0});
        std::memcpy(narrow, token.data(), token.size());
        std::fill(std::begin(wide), std::end(wide), SQLWCHAR{0});
        std::copy(token.begin(), token.end(), wide);
        std::fill(std::begin(bytes), std::end(bytes), SQLCHAR{0});
        std::memcpy(bytes, token.data(), token.size());
        bytes_ind = static_cast<SQLLEN>(token.size());

        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER got_id = -1;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &got_id, 0, nullptr), SQL_HANDLE_STMT,
                      stmt_);
        EXPECT_EQ(id, got_id);
        EXPECT_EQ(token, GetColumnChar(2));
        SQLWCHAR got_wide[128] = {};
        SQLLEN wide_length = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_WCHAR, got_wide, sizeof(got_wide), &wide_length),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(static_cast<SQLLEN>(token.size() * sizeof(SQLWCHAR)), wide_length);
        EXPECT_TRUE(std::equal(token.begin(), token.end(), got_wide)) << "nvarchar";
        SQLCHAR got_bytes[128] = {};
        SQLLEN bytes_length = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 4, SQL_C_BINARY, got_bytes, sizeof(got_bytes),
                                 &bytes_length),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(static_cast<SQLLEN>(token.size()), bytes_length);
        EXPECT_EQ(token, std::string(reinterpret_cast<const char*>(got_bytes), token.size()));
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// Two run-unique values far larger than a network packet stream through
// SQLPutData in chunks, so under the concurrent modes a chunk delivered into
// another worker's statement, lost, or reordered fails here.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, RunUniqueDataAtExecutionStreamsArriveWhole,
                  odbc_concurrency::kAllModes) {
    constexpr size_t kSize = 20000;
    constexpr size_t kChunk = 3000;
    const std::string token = WorkerToken("streamed");
    std::string text;
    while (text.size() < kSize) {
        text += token + ":" + std::to_string(text.size()) + "|";
    }
    text.resize(kSize);
    const std::string bytes(text.rbegin(), text.rend());

    ASSERT_SQL_OK(Prepare("SELECT CAST(? AS VARCHAR(MAX)), CAST(? AS VARBINARY(MAX))"),
                  SQL_HANDLE_STMT, stmt_);
    SQLCHAR text_slot = 0;
    SQLCHAR bytes_slot = 0;
    SQLLEN text_ind = SQL_DATA_AT_EXEC;
    SQLLEN bytes_ind = SQL_DATA_AT_EXEC;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_LONGVARCHAR,
                                   kSize, 0, &text_slot, 0, &text_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_BINARY, SQL_LONGVARBINARY,
                                   kSize, 0, &bytes_slot, 0, &bytes_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_))
        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
    SQLPOINTER slot = nullptr;
    SQLRETURN rc;
    int streamed = 0;
    while ((rc = SQLParamData(stmt_, &slot)) == SQL_NEED_DATA) {
        ASSERT_LT(++streamed, 3) << "SQLParamData did not terminate";
        ASSERT_TRUE(slot == &text_slot || slot == &bytes_slot);
        const std::string& value = slot == &text_slot ? text : bytes;
        for (size_t at = 0; at < value.size(); at += kChunk) {
            const SQLLEN length = static_cast<SQLLEN>((std::min)(kChunk, value.size() - at));
            ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(value.data() + at), length),
                          SQL_HANDLE_STMT, stmt_);
        }
    }
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, streamed);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    auto read_whole = [&](SQLUSMALLINT column, SQLSMALLINT type) {
        std::string value;
        char buffer[4096];
        const size_t chunk = type == SQL_C_CHAR ? sizeof(buffer) - 1 : sizeof(buffer);
        for (int calls = 0;; ++calls) {
            SQLLEN length = 0;
            const SQLRETURN got =
                SQLGetData(stmt_, column, type, buffer, sizeof(buffer), &length);
            if (got == SQL_NO_DATA) {
                break;
            }
            EXPECT_TRUE(SQL_SUCCEEDED(got))
                << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
            if (!SQL_SUCCEEDED(got) || calls > 100) {
                break;
            }
            if (got == SQL_SUCCESS && (length < 0 || length > static_cast<SQLLEN>(chunk))) {
                ADD_FAILURE() << "final chunk has an invalid byte count: " << length;
                break;
            }
            value.append(buffer,
                         got == SQL_SUCCESS_WITH_INFO ? chunk : static_cast<size_t>(length));
        }
        return value;
    };
    auto expect_same = [](const std::string& expected, const std::string& actual,
                          const char* what) {
        const auto diverge = std::mismatch(expected.begin(), expected.end(), actual.begin(),
                                           actual.end());
        EXPECT_TRUE(diverge.first == expected.end() && diverge.second == actual.end())
            << what << ": " << actual.size() << " bytes, first difference at "
            << (diverge.first - expected.begin());
    };
    expect_same(text, read_whole(1, SQL_C_CHAR), "varchar(max)");
    expect_same(bytes, read_whole(2, SQL_C_BINARY), "varbinary(max)");
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// -------------------------------------------------------------------
// AB#50084: every value, a data-at-execution one included, keeps its bound
// position on sp_prepexec and on the sp_execute that reuses its plan.
//
// Benefits-from-mock-tds: would assert the wire order, pinned meanwhile by
// tds_client.rs::value_binding.
// -------------------------------------------------------------------

namespace {

// Drives one data-at-execution sequence and records the token order.
::testing::AssertionResult StreamEach(SQLHSTMT stmt, SQLRETURN first,
                                      const std::vector<std::pair<SQLPOINTER, std::string>>& values,
                                      std::vector<SQLPOINTER>* order) {
    if (first != SQL_NEED_DATA) {
        return ::testing::AssertionFailure()
               << "expected SQL_NEED_DATA, got " << first << ": "
               << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
    }
    SQLPOINTER token = nullptr;
    SQLRETURN rc;
    while ((rc = SQLParamData(stmt, &token)) == SQL_NEED_DATA) {
        if (order->size() >= values.size()) {
            return ::testing::AssertionFailure() << "SQLParamData did not terminate";
        }
        order->push_back(token);
        auto match = std::find_if(values.begin(), values.end(),
                                  [&](const auto& entry) { return entry.first == token; });
        if (match == values.end()) {
            return ::testing::AssertionFailure() << "unrecognised token";
        }
        SQLRETURN put = SQLPutData(stmt, const_cast<char*>(match->second.data()),
                                   static_cast<SQLLEN>(match->second.size()));
        if (!SQL_SUCCEEDED(put)) {
            return ::testing::AssertionFailure()
                   << "SQLPutData: " << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
        }
    }
    if (!SQL_SUCCEEDED(rc)) {
        return ::testing::AssertionFailure()
               << "final SQLParamData: " << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
    }
    return ::testing::AssertionSuccess();
}

} // namespace

// Streamed values first, in the middle and last: streamed twice (sp_prepexec,
// then sp_execute), then inline, binding by ordinal against the streamed plan.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, DataAtExecutionFirstMiddleAndLastKeepBoundPositions,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONCAT(?, '|', ?, '|', ?, '|', ?, '|', ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);
    char text[3][16] = {};
    SQLLEN text_ind[3] = {};
    SQLINTEGER numbers[2] = {2, 4};
    SQLLEN number_ind[2] = {0, 0};
    for (SQLUSMALLINT param = 1; param <= 5; ++param) {
        const int slot = (param - 1) / 2;
        SQLRETURN rc = param % 2 == 1
            ? SQLBindParameter(stmt_, param, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 15, 0,
                               text[slot], sizeof(text[slot]), &text_ind[slot])
            : SQLBindParameter(stmt_, param, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                               &numbers[slot], 0, &number_ind[slot]);
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    }

    for (int pass = 0; pass < 3; ++pass) {
        SCOPED_TRACE(pass);
        const std::string suffix = std::to_string(pass);
        std::vector<std::pair<SQLPOINTER, std::string>> values;
        for (int slot = 0; slot < 3; ++slot) {
            const std::string value = std::string(1, static_cast<char>('a' + 2 * slot)) + suffix;
            values.emplace_back(text[slot], value);
            if (pass < 2) {
                text_ind[slot] = SQL_DATA_AT_EXEC;
            } else {
                std::memcpy(text[slot], value.c_str(), value.size() + 1);
                text_ind[slot] = SQL_NTS;
            }
        }
        if (pass < 2) {
            std::vector<SQLPOINTER> order;
            ASSERT_TRUE(StreamEach(stmt_, SQLExecute(stmt_), values, &order));
            EXPECT_EQ((std::vector<SQLPOINTER>{text[0], text[1], text[2]}), order);
        } else {
            ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        }
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ("a" + suffix + "|2|c" + suffix + "|4|e" + suffix, GetColumnChar(1));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// A buffered data-at-execution value (no PLP form), a bound value and two
// streamed values keep their positions.
ODBC_TEST_F_MODES(PrepareExecuteLiveTest, BufferedAndStreamedDataAtExecutionKeepBoundPositions,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(Prepare("SELECT CONCAT(?, '|', ?, '|', ?, '|', ?) AS v"),
                  SQL_HANDLE_STMT, stmt_);
    SQLCHAR buffered = 0;
    char streamed[2][16] = {};
    SQLLEN buffered_ind = SQL_DATA_AT_EXEC;
    SQLLEN streamed_ind[2] = {SQL_DATA_AT_EXEC, SQL_DATA_AT_EXEC};
    SQLINTEGER number = 3;
    SQLLEN number_ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_INTEGER, 10, 0,
                                   &buffered, 0, &buffered_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 15, 0,
                                   streamed[0], sizeof(streamed[0]), &streamed_ind[0]),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &number, 0, &number_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 15, 0,
                                   streamed[1], sizeof(streamed[1]), &streamed_ind[1]),
                  SQL_HANDLE_STMT, stmt_);

    for (int pass = 0; pass < 2; ++pass) {
        SCOPED_TRACE(pass == 0 ? "sp_prepexec" : "sp_execute (cached plan)");
        buffered_ind = SQL_DATA_AT_EXEC;
        streamed_ind[0] = SQL_DATA_AT_EXEC;
        streamed_ind[1] = SQL_DATA_AT_EXEC;
        const std::string n = std::to_string(11 + pass);
        std::vector<SQLPOINTER> order;
        ASSERT_TRUE(StreamEach(stmt_, SQLExecute(stmt_),
                               {{&buffered, n}, {streamed[0], "b"}, {streamed[1], "d"}}, &order));
        EXPECT_EQ((std::vector<SQLPOINTER>{&buffered, streamed[0], streamed[1]}), order);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(n + "|b|3|d", GetColumnChar(1));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// An OUTPUT after a streamed value returns to its binding, on sp_prepexec and
// sp_execute.
//
// Not /SharedDbc: there msodbcsql 18 sometimes validates the prepared text with
// `SET NOEXEC ON`, substituting `' '` for the output marker (`SET ' ' = @d`),
// which fails with 42000/102 (XE). Unrelated to data-at-execution.
ODBC_TEST_F(PrepareExecuteLiveTest, OutputAfterDataAtExecutionReturnsToItsBinding) {
    ASSERT_SQL_OK(Prepare("DECLARE @d varchar(60) = CONCAT(?, ':', ?); SET ? = @d"),
                  SQL_HANDLE_STMT, stmt_);
    char streamed[16] = {};
    SQLLEN streamed_ind = SQL_DATA_AT_EXEC;
    SQLINTEGER number = 0;
    SQLLEN number_ind = 0;
    SQLCHAR out[61] = {};
    SQLLEN out_ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 15, 0,
                                   streamed, sizeof(streamed), &streamed_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &number, 0, &number_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_OUTPUT, SQL_C_CHAR, SQL_VARCHAR, 60, 0,
                                   out, sizeof(out), &out_ind),
                  SQL_HANDLE_STMT, stmt_);

    for (int pass = 0; pass < 2; ++pass) {
        SCOPED_TRACE(pass == 0 ? "sp_prepexec" : "sp_execute (cached plan)");
        streamed_ind = SQL_DATA_AT_EXEC;
        number = 5 + pass;
        out[0] = '\0';
        const std::string text = pass == 0 ? "dae" : "again";
        std::vector<SQLPOINTER> order;
        ASSERT_TRUE(StreamEach(stmt_, SQLExecute(stmt_), {{streamed, text}}, &order));
        SQLRETURN rc;
        while (SQL_SUCCEEDED(rc = SQLMoreResults(stmt_))) {
        }
        EXPECT_EQ(SQL_NO_DATA, rc) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(text + ":" + std::to_string(5 + pass), reinterpret_cast<const char*>(out));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}
