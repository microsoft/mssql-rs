// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//
// prepared_metadata_refresh_test.cpp - A prepared statement re-executed with
// sp_execute receives COLMETADATA every time. Identical metadata may be reused,
// so these tests pin that any change between executes is still reported.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <iostream>
#include <string>

namespace {

struct ColumnShape {
    std::string name;
    SQLSMALLINT type = 0;
    SQLULEN size = 0;
    SQLSMALLINT digits = 0;
    SQLSMALLINT nullable = 0;

    bool operator==(const ColumnShape& other) const {
        return name == other.name && type == other.type && size == other.size &&
               digits == other.digits && nullable == other.nullable;
    }
};

std::ostream& operator<<(std::ostream& out, const ColumnShape& shape) {
    return out << shape.name << " type=" << shape.type << " size=" << shape.size
               << " digits=" << shape.digits << " nullable=" << shape.nullable;
}

class PreparedMetadataRefreshTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }

    SQLRETURN ExecDirect(SQLHSTMT stmt, const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    // DDL runs on its own statement so the prepared handle on stmt_ survives.
    void RunDdl(const std::string& sql) {
        SQLHSTMT ddl = SQL_NULL_HSTMT;
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &ddl), SQL_HANDLE_DBC, dbc_);
        EXPECT_SQL_OK(ExecDirect(ddl, sql), SQL_HANDLE_STMT, ddl);
        EXPECT_SQL_OK(SQLFreeHandle(SQL_HANDLE_STMT, ddl), SQL_HANDLE_STMT, ddl);
    }

    void CreateTable(const std::string& columns, const std::string& values) {
        RunDdl("DROP TABLE IF EXISTS " + table_);
        RunDdl("CREATE TABLE " + table_ + " (" + columns + ")");
        RunDdl("INSERT INTO " + table_ + " VALUES (" + values + ")");
    }

    void PrepareWithFlag(const std::string& select_list) {
        SqlTString s =
            ODBCTestUtils::ToSqlTStr("SELECT " + select_list + " FROM " + table_ + " WHERE ? = 1");
        ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 0,
                                       0, &flag_, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }

    ColumnShape Describe(SQLUSMALLINT column) {
        SQLTCHAR name[128] = {};
        SQLSMALLINT name_length = 0;
        ColumnShape shape;
        EXPECT_SQL_OK(SQLDescribeCol(stmt_, column, name, 128, &name_length, &shape.type,
                                     &shape.size, &shape.digits, &shape.nullable),
                      SQL_HANDLE_STMT, stmt_);
        shape.name = ODBCTestUtils::ToNarrow(SqlTString(name, name + name_length));
        return shape;
    }

    // Executes the prepared statement and returns column 1's description, as
    // both SQLDescribeCol and the IRD report it, and column 2's in |second|.
    ColumnShape ExecuteAndDescribe(ColumnShape* second = nullptr) {
        EXPECT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        ColumnShape shape = Describe(1);
        if (second != nullptr) {
            *second = Describe(2);
        }
        SQLHDESC ird = SQL_NULL_HDESC;
        EXPECT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_ROW_DESC, &ird, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        SQLSMALLINT ird_type = 0;
        EXPECT_SQL_OK(SQLGetDescField(ird, 1, SQL_DESC_CONCISE_TYPE, &ird_type, 0, nullptr),
                      SQL_HANDLE_DESC, ird);
        EXPECT_EQ(shape.type, ird_type);
        SQLSMALLINT ird_nullable = 0;
        EXPECT_SQL_OK(SQLGetDescField(ird, 1, SQL_DESC_NULLABLE, &ird_nullable, 0, nullptr),
                      SQL_HANDLE_DESC, ird);
        EXPECT_EQ(shape.nullable, ird_nullable);
        EXPECT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
        return shape;
    }

    const std::string table_ = "#prepared_metadata";
    SQLINTEGER flag_ = 1;
};

}  // namespace

// Benefits-from-mock-tds: the descriptions only prove what the driver reports,
// which is the same whether the repeat executes reused the cached COLMETADATA
// or parsed it again. A mock TDS server could send byte-identical COLMETADATA
// on each sp_execute and assert the metadata was reused.
ODBC_TEST_F(PreparedMetadataRefreshTest, RepeatedExecuteReportsTheSameMetadata) {
    CreateTable("c INT NULL, v NVARCHAR(7) NOT NULL", "1, N'x'");
    PrepareWithFlag("c, v");

    ColumnShape first_v;
    const ColumnShape first = ExecuteAndDescribe(&first_v);
    for (int execute = 0; execute < 3; ++execute) {
        ColumnShape v;
        EXPECT_EQ(first, ExecuteAndDescribe(&v));
        EXPECT_EQ(first_v, v);
    }
    EXPECT_EQ("c", first.name);
    EXPECT_EQ("v", first_v.name);
    EXPECT_EQ(SQL_WVARCHAR, first_v.type);
    EXPECT_EQ(7u, first_v.size);
    EXPECT_EQ(SQL_NO_NULLS, first_v.nullable);
    EXPECT_EQ(SQL_INTEGER, first.type);
    EXPECT_EQ(SQL_NULLABLE, first.nullable);
}

// Benefits-from-mock-tds: a mock TDS server could send byte-identical and then
// changed COLMETADATA on sp_execute and assert the change was parsed again,
// independent of when SQL Server recompiles the prepared statement.
ODBC_TEST_F(PreparedMetadataRefreshTest, AlteredColumnTypeAndNullabilityAreReported) {
    CreateTable("c INT NULL", "1");
    PrepareWithFlag("c");
    ExecuteAndDescribe();
    const ColumnShape before = ExecuteAndDescribe();

    RunDdl("ALTER TABLE " + table_ + " ALTER COLUMN c BIGINT NOT NULL");
    const ColumnShape after = ExecuteAndDescribe();

    EXPECT_EQ(SQL_INTEGER, before.type);
    EXPECT_EQ(SQL_NULLABLE, before.nullable);
    EXPECT_EQ(SQL_BIGINT, after.type);
    EXPECT_EQ(SQL_NO_NULLS, after.nullable);
    EXPECT_EQ(after, ExecuteAndDescribe());
}

// Benefits-from-mock-tds: as above, a mock TDS server could assert that
// COLMETADATA differing only in a column length was parsed again rather than
// reused, independent of when SQL Server recompiles the prepared statement.
ODBC_TEST_F(PreparedMetadataRefreshTest, AlteredColumnLengthIsReported) {
    CreateTable("v VARCHAR(10) NULL", "'x'");
    PrepareWithFlag("v");
    ExecuteAndDescribe();
    const ColumnShape before = ExecuteAndDescribe();

    RunDdl("ALTER TABLE " + table_ + " ALTER COLUMN v VARCHAR(20) NULL");
    const ColumnShape after = ExecuteAndDescribe();

    EXPECT_EQ(10u, before.size);
    EXPECT_EQ(20u, after.size);
    EXPECT_EQ(before.type, after.type);
}
