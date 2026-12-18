// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

class DmlOutputTest : public ODBCTest {
protected:
    explicit DmlOutputTest(bool prepared) : prepared_(prepared) {}

    void SetUp() override {
        ODBCTest::SetUp();
        ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection());
        Connect();
        SQLCHAR version[32] = {};
        ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                      SQL_HANDLE_DBC, dbc_);
        RecordProperty("driver_version", reinterpret_cast<const char*>(version));
        ExecDirect("SET NOCOUNT ON; CREATE TABLE #dml_output (id int, v int); "
                   "INSERT INTO #dml_output VALUES (1, 0), (2, 0)");
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }

    void Procedure(const std::string& body) {
        ExecDirect("CREATE PROCEDURE #dml_outputs " + body);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }

    SQLRETURN Call(const std::string& sql = "{call #dml_outputs(?)}") {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        if (prepared_) {
            SQLRETURN rc = SQLPrepare(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
            if (!SQL_SUCCEEDED(rc)) return rc;
            return SQLExecute(stmt_);
        }
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    void BindInt(SQLUSMALLINT ordinal, SQLINTEGER& value, SQLLEN& length) {
        ASSERT_SQL_OK(SQLBindParameter(stmt_, ordinal, SQL_PARAM_OUTPUT,
                                      SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                      &value, 0, &length),
                      SQL_HANDLE_STMT, stmt_);
    }

    void Count(SQLLEN expected) {
        SQLLEN count = -1;
        ASSERT_SQL_OK(SQLRowCount(stmt_, &count), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(expected, count);
    }

    void NoDiagnostics() {
        SQLTCHAR state[6] = {};
        EXPECT_EQ(SQL_NO_DATA, SQLGetDiagRec(SQL_HANDLE_STMT, stmt_, 1, state,
                                             nullptr, nullptr, 0, nullptr));
    }

    // Test bodies, each registered below for both execution routes.
    void CountsDeferOutputAndReturnStatusUntilFinalMoreResults();
    void ZeroAffectedRowsStillDefersOutput();
    void NoCountKeepsImmediateDelivery();
    void ConversionErrorIsReportedOnceAfterTheCount();
    void TruncationWarningIsReportedOnceAfterTheCount();
    void TruncationAfterTheLastCountEndsWithNoData();
    void ResetBindingsDiscardsPendingOutput();
    void RebindingRedirectsPendingOutput();

private:
    const bool prepared_;
};

// The two routes are separate fixtures, so each body runs both ways in every mode.
class DmlOutputDirectTest : public DmlOutputTest {
protected:
    DmlOutputDirectTest() : DmlOutputTest(false) {}
};

class DmlOutputPreparedTest : public DmlOutputTest {
protected:
    DmlOutputPreparedTest() : DmlOutputTest(true) {}
};

void DmlOutputTest::CountsDeferOutputAndReturnStatusUntilFinalMoreResults() {
    Procedure("@v int OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; "
              "UPDATE #dml_output SET v=2 WHERE id=1; SET @v=73; RETURN 19");
    SQLINTEGER status = -1, output = -1;
    SQLLEN status_length = -1, output_length = -1;
    BindInt(1, status, status_length);
    BindInt(2, output, output_length);
    ASSERT_SQL_OK(Call("{?=call #dml_outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    Count(2);
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, status);
    EXPECT_EQ(-1, output_length);
    EXPECT_EQ(-1, status_length);
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    Count(1);
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, status);
    EXPECT_EQ(-1, output_length);
    EXPECT_EQ(-1, status_length);
    ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(73, output);
    EXPECT_EQ(19, status);
    EXPECT_EQ(sizeof(SQLINTEGER), output_length);
    EXPECT_EQ(sizeof(SQLINTEGER), status_length);
    output = -2;
    status = -2;
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(-2, output);
    EXPECT_EQ(-2, status);
}

void DmlOutputTest::ZeroAffectedRowsStillDefersOutput() {
    Procedure("@v int OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1 WHERE id=99; SET @v=73");
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    BindInt(1, output, length);
    ASSERT_EQ(SQL_NO_DATA, Call());
    Count(0);
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, length);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(73, output);
}

void DmlOutputTest::NoCountKeepsImmediateDelivery() {
    Procedure("@v int OUTPUT AS SET NOCOUNT ON; "
              "UPDATE #dml_output SET v=1; SET @v=73; RETURN 19");
    SQLINTEGER status = -1, output = -1;
    SQLLEN status_length = -1, output_length = -1;
    BindInt(1, status, status_length);
    BindInt(2, output, output_length);
    ASSERT_SQL_OK(Call("{?=call #dml_outputs(?)}"), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(73, output);
    EXPECT_EQ(19, status);
    EXPECT_EQ(sizeof(SQLINTEGER), output_length);
    EXPECT_EQ(sizeof(SQLINTEGER), status_length);
}

void DmlOutputTest::ConversionErrorIsReportedOnceAfterTheCount() {
    Procedure("@v varchar(8) OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; SET @v='invalid'");
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_SLONG,
                                  SQL_VARCHAR, 8, 0, &output, 0, &length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, Call());
    NoDiagnostics();
    Count(2);
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, length);
    ASSERT_EQ(SQL_ERROR, SQLMoreResults(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22018");
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    NoDiagnostics();
}

void DmlOutputTest::TruncationWarningIsReportedOnceAfterTheCount() {
    Procedure("@v varchar(8) OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; "
              "SET NOCOUNT ON; SELECT 1; SET @v='abcdefgh'");
    SQLCHAR output[4] = "old";
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                  SQL_VARCHAR, 8, 0, output, sizeof(output), &length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, Call());
    NoDiagnostics();
    Count(2);
    EXPECT_STREQ("old", reinterpret_cast<const char*>(output));
    EXPECT_EQ(-1, length);
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    EXPECT_STREQ("old", reinterpret_cast<const char*>(output));
    EXPECT_EQ(-1, length);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                               reinterpret_cast<SQLPOINTER>(2), 0),
                  SQL_HANDLE_STMT, stmt_);
    int warnings = 0;
    auto observe = [&](SQLRETURN rc, bool terminal) {
        if (StmtDiagState().empty()) {
            EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA);
        } else {
            EXPECT_EQ(terminal ? SQL_NO_DATA : SQL_SUCCESS_WITH_INFO, rc);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            ++warnings;
        }
    };
    // Drain the tail with a nonempty final rowset so unixODBC also exposes
    // the reference driver's conversion warning instead of hiding it at EOF.
    SQLRETURN rc;
    do {
        rc = SQLFetch(stmt_);
        observe(rc, false);
    } while (SQL_SUCCEEDED(rc));
    rc = SQLMoreResults(stmt_);
    observe(rc, true);
    EXPECT_EQ(SQL_NO_DATA, rc);
#ifdef _WIN32
    EXPECT_EQ(1, warnings);
#else
    // unixODBC hides a warning posted with SQL_NO_DATA.
    EXPECT_GE(1, warnings);
#endif
    EXPECT_STREQ("abc", reinterpret_cast<const char*>(output));
    EXPECT_EQ(8, length);
    output[0] = 'x';
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    NoDiagnostics();
    EXPECT_EQ('x', output[0]);
}

void DmlOutputTest::TruncationAfterTheLastCountEndsWithNoData() {
    Procedure("@v varchar(8) OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; SET @v='abcdefgh'");
    SQLCHAR output[4] = "old";
    SQLLEN length = -1;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_CHAR,
                                  SQL_VARCHAR, 8, 0, output, sizeof(output), &length),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, Call());
    Count(2);
    EXPECT_EQ(-1, length);
    // msodbcsql reports the warning but no further result.
    ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
#ifdef _WIN32
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
#endif
    EXPECT_STREQ("abc", reinterpret_cast<const char*>(output));
    EXPECT_EQ(8, length);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    NoDiagnostics();
}

void DmlOutputTest::ResetBindingsDiscardsPendingOutput() {
    Procedure("@v int OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; SET @v=73");
    SQLINTEGER output = -1;
    SQLLEN length = -1;
    BindInt(1, output, length);
    ASSERT_SQL_OK(Call(), SQL_HANDLE_STMT, stmt_);
    Count(2);
    EXPECT_EQ(-1, output);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(-1, output);
    EXPECT_EQ(-1, length);
}

void DmlOutputTest::RebindingRedirectsPendingOutput() {
    Procedure("@v int OUTPUT AS SET NOCOUNT OFF; "
              "UPDATE #dml_output SET v=1; SET @v=73");
    SQLINTEGER old_output = -1, new_output = -2;
    SQLLEN old_length = -1, new_length = -2;
    BindInt(1, old_output, old_length);
    ASSERT_SQL_OK(Call(), SQL_HANDLE_STMT, stmt_);
    Count(2);
    EXPECT_EQ(-1, old_output);
    BindInt(1, new_output, new_length);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(-1, old_output);
    EXPECT_EQ(-1, old_length);
    EXPECT_EQ(73, new_output);
    EXPECT_EQ(sizeof(SQLINTEGER), new_length);
}

ODBC_TEST_F(DmlOutputDirectTest, CountsDeferOutputAndReturnStatusUntilFinalMoreResults) {
    CountsDeferOutputAndReturnStatusUntilFinalMoreResults();
}

ODBC_TEST_F(DmlOutputPreparedTest, CountsDeferOutputAndReturnStatusUntilFinalMoreResults) {
    CountsDeferOutputAndReturnStatusUntilFinalMoreResults();
}

ODBC_TEST_F(DmlOutputDirectTest, ZeroAffectedRowsStillDefersOutput) {
    ZeroAffectedRowsStillDefersOutput();
}

ODBC_TEST_F(DmlOutputPreparedTest, ZeroAffectedRowsStillDefersOutput) {
    ZeroAffectedRowsStillDefersOutput();
}

ODBC_TEST_F(DmlOutputDirectTest, NoCountKeepsImmediateDelivery) {
    NoCountKeepsImmediateDelivery();
}

ODBC_TEST_F(DmlOutputPreparedTest, NoCountKeepsImmediateDelivery) {
    NoCountKeepsImmediateDelivery();
}

ODBC_TEST_F(DmlOutputDirectTest, ConversionErrorIsReportedOnceAfterTheCount) {
    ConversionErrorIsReportedOnceAfterTheCount();
}

ODBC_TEST_F(DmlOutputPreparedTest, ConversionErrorIsReportedOnceAfterTheCount) {
    ConversionErrorIsReportedOnceAfterTheCount();
}

ODBC_TEST_F(DmlOutputDirectTest, TruncationWarningIsReportedOnceAfterTheCount) {
    TruncationWarningIsReportedOnceAfterTheCount();
}

ODBC_TEST_F(DmlOutputPreparedTest, TruncationWarningIsReportedOnceAfterTheCount) {
    TruncationWarningIsReportedOnceAfterTheCount();
}

ODBC_TEST_F(DmlOutputDirectTest, TruncationAfterTheLastCountEndsWithNoData) {
    TruncationAfterTheLastCountEndsWithNoData();
}

ODBC_TEST_F(DmlOutputPreparedTest, TruncationAfterTheLastCountEndsWithNoData) {
    TruncationAfterTheLastCountEndsWithNoData();
}

ODBC_TEST_F(DmlOutputDirectTest, ResetBindingsDiscardsPendingOutput) {
    ResetBindingsDiscardsPendingOutput();
}

ODBC_TEST_F(DmlOutputPreparedTest, ResetBindingsDiscardsPendingOutput) {
    ResetBindingsDiscardsPendingOutput();
}

ODBC_TEST_F(DmlOutputDirectTest, RebindingRedirectsPendingOutput) {
    RebindingRedirectsPendingOutput();
}

ODBC_TEST_F(DmlOutputPreparedTest, RebindingRedirectsPendingOutput) {
    RebindingRedirectsPendingOutput();
}
