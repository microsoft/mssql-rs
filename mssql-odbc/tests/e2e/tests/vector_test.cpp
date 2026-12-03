// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_test_fixture.h"
#include "odbc_sql_server_types.h"

#include <array>
#include <cstddef>
#include <cstdlib>
#include <cstring>
#include <string>

class VectorTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "Configure a FLOAT16-capable SQL Server endpoint";
        }
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc_), SQL_HANDLE_ENV, env_);
        auto connstr = ODBCTestUtils::BuildConnectionString();
        connstr += ODBCTestUtils::ToSqlTStr(";VectorTypeSupport=v2;");
        SQLRETURN rc = SQLDriverConnect(dbc_, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                                        SQL_NTS, nullptr, 0, nullptr, SQL_DRIVER_NOPROMPT);
        const char* target = std::getenv("ODBC_TEST_TARGET");
        if (rc == SQL_ERROR && target && std::string(target) == "msodbcsql") {
            // msodbcsql added VectorTypeSupport in 18.7.1.1; an older pinned
            // reference rejects the keyword, so it has no vector leg to compare.
            GTEST_SKIP() << "Reference msodbcsql predates VectorTypeSupport: "
                         << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc_);
        }
        ASSERT_SQL_OK(rc, SQL_HANDLE_DBC, dbc_);
        ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &stmt_), SQL_HANDLE_DBC, dbc_);
        SQLCHAR version[32] = {};
        ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                      SQL_HANDLE_DBC, dbc_);
        RecordProperty("SQL_DRIVER_VER", reinterpret_cast<const char*>(version));
    }
};

TEST_F(VectorTest, NativeRoundTripBothBaseTypesAndBinaryDelivery) {
    {
        auto probe = ODBCTestUtils::ToSqlTStr(
            "SELECT COUNT(*) FROM sys.types WHERE name = N'vector' AND is_user_defined = 0");
        ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(probe.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
        SQLINTEGER supported = 0;
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &supported, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        if (supported == 0) {
            GTEST_SKIP() << "Server does not provide the native vector type";
        }
    }
    for (SQLINTEGER base : {0, 1}) {
        SCOPED_TRACE(base);
        std::array<float, 3> input = {1.0f, -2.0f, 3.5f};
        SQL_SS_VECTOR_STRUCT source = {};
        source.dimension = 3;
        source.type = base;
        source.data.f32 = input.data();
        SQLLEN size = sizeof(source) + sizeof(input);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR,
                                       SQL_SS_VECTOR, size, static_cast<SQLSMALLINT>(base),
                                       &source, size, &size),
                      SQL_HANDLE_STMT, stmt_);
        const char* query = base == 0 ? "SELECT CAST(? AS VECTOR(3))"
                                      : "SELECT CAST(? AS VECTOR(3, FLOAT16))";
        auto sql = ODBCTestUtils::ToSqlTStr(query);
        SQLRETURN rc = SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS);
        if (base == 1 && rc == SQL_ERROR && StmtDiagState() == "22031") {
            // The server acknowledged vector v1 only; both drivers refuse FLOAT16
            // before sending it.
            Log("Server negotiated vector v1; FLOAT16 round trip not applicable");
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
            continue;
        }
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        SQLSMALLINT type = 0, scale = -1;
        SQLULEN column_size = 0;
        ASSERT_SQL_OK(SQLDescribeCol(stmt_, 1, nullptr, 0, nullptr, &type,
                                     &column_size, &scale, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_SS_VECTOR, type);
        EXPECT_EQ(static_cast<SQLULEN>(size), column_size);
        EXPECT_EQ(base, scale);
        SQLLEN dimensions = 0;
        ASSERT_SQL_OK(SQLColAttribute(stmt_, 1, SQL_CA_SS_VECTOR_DIMENSION,
                                      nullptr, 0, nullptr, &dimensions),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(3, dimensions);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        std::array<float, 3> output = {};
        SQL_SS_VECTOR_STRUCT target = {};
        target.data.f32 = output.data();
        SQLLEN indicator = -1;
        ASSERT_EQ(SQL_ERROR, SQLGetData(stmt_, 1, SQL_C_SS_VECTOR, &target,
                                        sizeof(target), &indicator));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22027");
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SS_VECTOR, &target, size, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(input, output);
        EXPECT_EQ(base, target.type);
        EXPECT_EQ(3, target.dimension);
        EXPECT_EQ(size, indicator);
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_SS_VECTOR, &target, size, &indicator));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

        ExecDirect(base == 0 ? "SELECT CAST(? AS VECTOR(3))"
                             : "SELECT CAST(? AS VECTOR(3, FLOAT16))");
        ASSERT_FALSE(::testing::Test::HasFatalFailure());
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        std::array<unsigned char, sizeof(SQL_SS_VECTOR_STRUCT) + sizeof(input)> bytes = {};
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, bytes.data(), bytes.size(), &indicator),
                      SQL_HANDLE_STMT, stmt_);
        SQL_SS_VECTOR_STRUCT binary = {};
        std::memcpy(&binary, bytes.data(), sizeof(binary));
        EXPECT_EQ(bytes.data() + sizeof(binary), reinterpret_cast<unsigned char*>(binary.data.f32));
        std::array<float, 3> binary_values = {};
        std::memcpy(binary_values.data(), bytes.data() + sizeof(binary), sizeof(binary_values));
        EXPECT_EQ(input, binary_values);
        EXPECT_EQ(base, binary.type);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

TEST_F(VectorTest, ConnectedModeGetterAndSetterDiagnostics) {
    SQLUINTEGER mode = 0;
    SQLINTEGER length = 0;
    ASSERT_SQL_OK(SQLGetConnectAttrW(dbc_, SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                                     &mode, sizeof(mode), &length),
                  SQL_HANDLE_DBC, dbc_);
    EXPECT_EQ(2u, mode);
    EXPECT_EQ(4, length);
    SQLWCHAR off[] = {'o', 'f', 'f', 0};
    ASSERT_EQ(SQL_ERROR, SQLSetConnectAttrW(dbc_, SQL_COPT_SS_VECTOR_TYPE_SUPPORT, off, SQL_NTS));
    EXPECT_SQLSTATE(SQL_HANDLE_DBC, dbc_, "HY011");
}
