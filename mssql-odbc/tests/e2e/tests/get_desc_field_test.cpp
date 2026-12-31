// Copyright (c) Microsoft Corporation. All rights reserved.
// get_desc_field_test.cpp - Tests for SQLGetDescFieldW.
//
// Verifies:
//   1. NullHandle                  - null descriptor handle -> SQL_INVALID_HANDLE
//   2. AppParamDescIsImplicitApd   - SQLGetStmtAttr(APP_PARAM_DESC) returns a usable HDESC
//   3. FreshDescriptorHasZeroCount - SQL_DESC_COUNT is 0 before any binding
//   4. AllocTypeIsAuto             - SQL_DESC_ALLOC_TYPE is SQL_DESC_ALLOC_AUTO (implicit)
//   5. InvalidFieldReturnsError    - unrecognized FieldIdentifier -> SQL_ERROR / HY091
//   6. InvalidRecordNumberErrors   - RecNumber 0/negative -> SQL_ERROR / 07009
//   7. RecordPastCountReturnsNoData - RecNumber > SQL_DESC_COUNT -> SQL_NO_DATA
//   8. ReadsBackValueSetBySetDescField - GET after SET round-trips SQL_C_NUMERIC
//   9. ImpRowDescRecordPastCountReturnsNoData - IRD RecNumber > SQL_DESC_COUNT
//      -> SQL_NO_DATA, on a prepared statement (see the test for why prepare
//      is required)
//  10. ImpRowDescCaseSensitiveMatchesColAttribute - IRD SQL_DESC_CASE_SENSITIVE
//      is a four-byte SQLINTEGER agreeing with SQLColAttribute per column

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <cstring>

TEST(GetDescFieldTest, NullHandle) {
    SQLSMALLINT value = 0;
    EXPECT_EQ(SQL_INVALID_HANDLE,
              SQLGetDescFieldW(SQL_NULL_HANDLE, 1, SQL_DESC_TYPE, &value,
                                sizeof(value), nullptr));
}

class GetDescFieldLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured - set ODBC_TEST_SERVER or "
                      "ODBC_TEST_CONNSTR";
        }
        Connect();
    }

    SQLHDESC AppParamDesc() {
        SQLHDESC hdesc = SQL_NULL_HDESC;
        EXPECT_SQL_OK(SQLGetStmtAttrW(stmt_, SQL_ATTR_APP_PARAM_DESC, &hdesc, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        return hdesc;
    }

    SQLHDESC ImpRowDesc() {
        SQLHDESC hdesc = SQL_NULL_HDESC;
        EXPECT_SQL_OK(SQLGetStmtAttrW(stmt_, SQL_ATTR_IMP_ROW_DESC, &hdesc, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        return hdesc;
    }
};

TEST_F(GetDescFieldLiveTest, AppParamDescIsImplicitApd) {
    SQLHDESC hdesc = AppParamDesc();
    EXPECT_NE(hdesc, static_cast<SQLHDESC>(SQL_NULL_HDESC));
}

TEST_F(GetDescFieldLiveTest, FreshDescriptorHasZeroCount) {
    SQLHDESC hdesc = AppParamDesc();
    SQLSMALLINT count = -1;
    SQLRETURN rc = SQLGetDescFieldW(hdesc, 0, SQL_DESC_COUNT, &count, sizeof(count), nullptr);
    EXPECT_SQL_OK(rc, SQL_HANDLE_DESC, hdesc);
    EXPECT_EQ(0, count);
}

TEST_F(GetDescFieldLiveTest, AllocTypeIsAuto) {
    SQLHDESC hdesc = AppParamDesc();
    SQLSMALLINT alloc_type = -1;
    SQLRETURN rc =
        SQLGetDescFieldW(hdesc, 0, SQL_DESC_ALLOC_TYPE, &alloc_type, sizeof(alloc_type), nullptr);
    EXPECT_SQL_OK(rc, SQL_HANDLE_DESC, hdesc);
    EXPECT_EQ(SQL_DESC_ALLOC_AUTO, alloc_type);
}

TEST_F(GetDescFieldLiveTest, InvalidFieldReturnsError) {
    // msodbcsql checks whether RecNumber refers to an existing record before
    // it decides whether a record-field identifier is recognized, so an
    // unrecognized field on a record that doesn't exist yet reports "no such
    // record" (SQL_NO_DATA on RecNumber 1 of an empty descriptor, 07009 on
    // RecNumber 0) instead of "unrecognized field". Grow record 1 first so
    // the record-existence check passes and the field-recognition check is
    // what actually runs.
    SQLHDESC hdesc = AppParamDesc();
    ASSERT_SQL_OK(SQLSetDescFieldW(hdesc, 1, SQL_DESC_TYPE,
                                   reinterpret_cast<SQLPOINTER>(static_cast<SQLLEN>(SQL_C_LONG)),
                                   0),
                  SQL_HANDLE_DESC, hdesc);
    ASSERT_SQL_ERROR(SQLGetDescFieldW(hdesc, 1, 0x7FFF, nullptr, 0, nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DESC, hdesc, "HY091");
}

TEST_F(GetDescFieldLiveTest, InvalidRecordNumberErrors) {
    SQLHDESC hdesc = AppParamDesc();
    ASSERT_SQL_ERROR(SQLGetDescFieldW(hdesc, 0, SQL_DESC_TYPE, nullptr, 0, nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DESC, hdesc, "07009");

    ASSERT_SQL_ERROR(SQLGetDescFieldW(hdesc, -1, SQL_DESC_TYPE, nullptr, 0, nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DESC, hdesc, "07009");
}

TEST_F(GetDescFieldLiveTest, RecordPastCountReturnsNoData) {
    SQLHDESC hdesc = AppParamDesc();
    EXPECT_EQ(SQL_NO_DATA, SQLGetDescFieldW(hdesc, 1, SQL_DESC_TYPE, nullptr, 0, nullptr));
}

TEST_F(GetDescFieldLiveTest, ReadsBackValueSetBySetDescField) {
    SQLHDESC hdesc = AppParamDesc();
    ASSERT_SQL_OK(
        SQLSetDescFieldW(hdesc, 1, SQL_DESC_TYPE,
                         reinterpret_cast<SQLPOINTER>(static_cast<SQLLEN>(SQL_C_NUMERIC)), 0),
        SQL_HANDLE_DESC, hdesc);

    SQLSMALLINT concise_type = -1;
    SQLRETURN rc = SQLGetDescFieldW(hdesc, 1, SQL_DESC_CONCISE_TYPE, &concise_type,
                                     sizeof(concise_type), nullptr);
    EXPECT_SQL_OK(rc, SQL_HANDLE_DESC, hdesc);
    EXPECT_EQ(SQL_C_NUMERIC, concise_type);
}

// IRD supports GET on the common record fields (via the same field-access
// model as ARD/APD/IPD) even though every SET on it is rejected — see
// set_desc_field_test.cpp's IrdRejectsFieldWrite. Since AB#47437, the IRD is
// populated from the live result set after a real execute (api::ird's
// populate_ird, wired into finish_execute/SQLMoreResults) — see
// PrepareExecuteLiveTest.ImpRowDescMatchesDescribeColAfterExecute in
// execute_test.cpp — but SQLPrepare alone never touches the server
// (prepare.rs: "No network I/O happens"), so a merely-prepared statement's
// IRD stays empty exactly as it did before AB#47437. This test's
// SQL_NO_DATA assertion did not change; only this explanation of why did.
//
// The statement must be prepared first: unixODBC's Driver Manager gates
// SQLGetDescField on an IRD to statements past STATE_S1 ("allocated, not
// yet prepared") and returns HY007 itself — never even reaching the
// driver — for an unprepared statement's IRD. That is a Driver-Manager
// -level, spec-mandated check (ODBC state transition tables), not
// something the driver controls, so querying the IRD immediately after
// SQLAllocHandle(STMT) does not reach this driver at all on Linux.
TEST_F(GetDescFieldLiveTest, ImpRowDescRecordPastCountReturnsNoData) {
    SKIP_IF_COMPARING_MSODBCSQL();
    SqlTString sql = ODBCTestUtils::ToSqlTStr("SELECT 1");
    ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    SQLHDESC hdesc = ImpRowDesc();
    EXPECT_EQ(SQL_NO_DATA, SQLGetDescFieldW(hdesc, 1, SQL_DESC_TYPE, nullptr, 0, nullptr));
}

// The varchar column is case-sensitive by its own collation, but msodbcsql
// reports char and varchar columns from the connection's case-sensitivity flag
// (AB#49812), so only its agreement with SQLColAttribute is asserted: the IRD
// must carry that override, not the column's bit.
ODBC_TEST_F(GetDescFieldLiveTest, ImpRowDescCaseSensitiveMatchesColAttribute) {
    SqlTString sql = ODBCTestUtils::ToSqlTStr(
        "SELECT CAST(N'a' AS nvarchar(10)) COLLATE Latin1_General_CS_AS AS cs, "
        "CAST(N'a' AS nvarchar(10)) COLLATE Latin1_General_CI_AS AS ci, 1 AS n, "
        "CAST('a' AS varchar(10)) COLLATE Latin1_General_CS_AS AS v");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt_);
    SQLHDESC hdesc = ImpRowDesc();
    const SQLLEN expected[] = {SQL_TRUE, SQL_FALSE, SQL_FALSE, -1};
    for (SQLSMALLINT column = 1; column <= 4; ++column) {
        SQLLEN fromColAttribute = -99;
        ASSERT_SQL_OK(SQLColAttributeW(stmt_, column, SQL_DESC_CASE_SENSITIVE, nullptr, 0,
                                       nullptr, &fromColAttribute),
                      SQL_HANDLE_STMT, stmt_);
        SQLINTEGER fromIrd = -99;
        SQLINTEGER length = -99;
        ASSERT_SQL_OK(SQLGetDescFieldW(hdesc, column, SQL_DESC_CASE_SENSITIVE, &fromIrd, 0,
                                       &length),
                      SQL_HANDLE_DESC, hdesc);
        if (expected[column - 1] != -1) {
            EXPECT_EQ(expected[column - 1], fromColAttribute) << "column " << column;
        }
        EXPECT_EQ(fromColAttribute, fromIrd) << "column " << column;
        EXPECT_EQ(static_cast<SQLINTEGER>(sizeof(fromIrd)), length) << "column " << column;
    }
}
