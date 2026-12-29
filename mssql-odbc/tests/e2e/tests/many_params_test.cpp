// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//
// End-to-end coverage at the most parameters a statement can carry, where
// generated names reach four digits, modeled on msodbcsql's BatchODBC "RPC with
// 2100 parameters" and TVPODBC RunRegressionTest_2101Params suites. SQL Server's
// 2,100-parameter limit counts the wrapper procedure's own arguments: three for
// sp_prepexec (@handle, @params, @stmt) and two for sp_executesql.
//
// Results are sums of each value times its position, so a value delivered to
// the wrong ordinal fails the test.
//
// - PreparedReexecuteAtLimit: SQLPrepare with 2,097 parameters, then
//   SQLExecute twice (sp_prepexec, then sp_execute with new values); each
//   returns the weighted sum.
// - ExecDirectAtLimit: SQLExecDirect with 2,098 parameters returns the
//   weighted sum.
// - DataAtExecutionAtLastOrdinal: parameter 2,097 is streamed with SQLPutData;
//   the weighted sum of the other 2,096 and the streamed length are returned.
// - OutputParametersAtTwoDigitOrdinals: outputs @P11 and @P12 are written back
//   after the first and the reused execute.
// - TableValuedParameterAtLastOrdinal: parameter 2,097 is a TVP; the procedure
//   returns the weighted sum of the other 2,096 and the TVP's row count.

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"

#include <array>
#include <cstdint>
#include <cstdio>
#include <numeric>
#include <random>
#include <string>
#include <vector>

#ifndef SQL_SS_TABLE
#define SQL_SS_TABLE (-153)
#endif
#ifndef SQL_SOPT_SS_PARAM_FOCUS
#define SQL_SOPT_SS_PARAM_FOCUS 1236
#endif
#ifndef SQL_CA_SS_SCHEMA_NAME
#define SQL_CA_SS_SCHEMA_NAME 1226
#endif

namespace {

constexpr int kPreparedMax = 2097;
constexpr int kDirectMax = 2098;

std::string Markers(int count) {
    std::string text;
    for (int i = 0; i < count; ++i) text += i == 0 ? "?" : ",?";
    return text;
}

// Each value is weighted by its 1-based position, so a value bound to the
// wrong ordinal changes the result.
std::string WeightedSumOfValues(int count) {
    std::string text = "SELECT SUM(CAST(i AS bigint) * v) FROM (VALUES ";
    for (int i = 1; i <= count; ++i) {
        if (i != 1) text += ",";
        text += "(" + std::to_string(i) + ",?)";
    }
    return text + ") AS t(i, v)";
}

}  // namespace

class ManyParamsTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        ASSERT_TRUE(ODBCTestConfig::Instance().HasConnection());
        Connect();
    }

    SQLRETURN Prepare(const std::string& sql) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLPrepare(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    SQLRETURN Direct(const std::string& sql) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }

    void BindInputs(std::vector<SQLINTEGER>& values) {
        for (size_t i = 0; i < values.size(); ++i) {
            ASSERT_SQL_OK(SQLBindParameter(stmt_, static_cast<SQLUSMALLINT>(i + 1),
                                           SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                           &values[i], 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
        }
    }

    void ExpectSingleRow(std::int64_t sum, SQLLEN second = -1) {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLBIGINT got = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SBIGINT, &got, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(sum, got);
        if (second >= 0) {
            SQLINTEGER value = -1;
            ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(second, value);
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }

    static std::int64_t Sum(const std::vector<SQLINTEGER>& values) {
        return std::accumulate(values.begin(), values.end(), std::int64_t{0});
    }

    static std::int64_t WeightedSum(const std::vector<SQLINTEGER>& values) {
        std::int64_t sum = 0;
        for (size_t i = 0; i < values.size(); ++i) sum += static_cast<std::int64_t>(i + 1) * values[i];
        return sum;
    }
};

ODBC_TEST_F(ManyParamsTest, PreparedReexecuteAtLimit) {
    const SQLINTEGER base = 1 + Worker() * 10'000 + Iteration() * 100;
    std::vector<SQLINTEGER> values(kPreparedMax);
    std::iota(values.begin(), values.end(), base);
    ASSERT_SQL_OK(Prepare(WeightedSumOfValues(kPreparedMax)), SQL_HANDLE_STMT, stmt_);
    BindInputs(values);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectSingleRow(WeightedSum(values));

    for (auto& value : values) value *= 2;
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectSingleRow(WeightedSum(values));
}

ODBC_TEST_F(ManyParamsTest, ExecDirectAtLimit) {
    const SQLINTEGER base = 3 + Worker() * 10'000 + Iteration() * 100;
    std::vector<SQLINTEGER> values(kDirectMax);
    std::iota(values.begin(), values.end(), base);
    BindInputs(values);

    ASSERT_SQL_OK(Direct(WeightedSumOfValues(kDirectMax)), SQL_HANDLE_STMT, stmt_);
    ExpectSingleRow(WeightedSum(values));
}

ODBC_TEST_F(ManyParamsTest, DataAtExecutionAtLastOrdinal) {
    const SQLINTEGER base = 5 + Worker() * 10'000 + Iteration() * 100;
    std::vector<SQLINTEGER> values(kPreparedMax - 1);
    std::iota(values.begin(), values.end(), base);
    const std::string payload(37 + Worker(), 'x');
    ASSERT_SQL_OK(Prepare("SELECT (" + WeightedSumOfValues(kPreparedMax - 1) + "), LEN(?)"),
                  SQL_HANDLE_STMT, stmt_);
    BindInputs(values);
    SQLPOINTER token = reinterpret_cast<SQLPOINTER>(static_cast<std::intptr_t>(kPreparedMax));
    SQLLEN indicator = SQL_LEN_DATA_AT_EXEC(static_cast<SQLLEN>(payload.size()));
    ASSERT_SQL_OK(SQLBindParameter(stmt_, kPreparedMax, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR,
                                   payload.size(), 0, token, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER returned = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &returned));
    EXPECT_EQ(token, returned);
    ASSERT_SQL_OK(SQLPutData(stmt_, const_cast<char*>(payload.data()),
                             static_cast<SQLLEN>(payload.size())),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &returned), SQL_HANDLE_STMT, stmt_);
    ExpectSingleRow(WeightedSum(values), static_cast<SQLLEN>(payload.size()));
}

ODBC_TEST_F(ManyParamsTest, OutputParametersAtTwoDigitOrdinals) {
    constexpr int kInputs = 10;
    std::vector<SQLINTEGER> inputs(kInputs);
    std::iota(inputs.begin(), inputs.end(), 1 + Worker() * 100 + Iteration());
    ASSERT_SQL_OK(Prepare("SET NOCOUNT ON; DECLARE @x int = ?+?+?+?+?+?+?+?+?+?; "
                          "SET ? = @x; SET ? = @x * 2"),
                  SQL_HANDLE_STMT, stmt_);
    BindInputs(inputs);
    std::array<SQLINTEGER, 2> outputs{};
    std::array<SQLLEN, 2> lengths{};
    for (SQLUSMALLINT i = 0; i < 2; ++i) {
        ASSERT_SQL_OK(SQLBindParameter(stmt_, kInputs + 1 + i, SQL_PARAM_OUTPUT, SQL_C_SLONG,
                                       SQL_INTEGER, 10, 0, &outputs[i], 0, &lengths[i]),
                      SQL_HANDLE_STMT, stmt_);
    }

    for (int run = 0; run < 2; ++run) {
        outputs = {-1, -1};
        const SQLRETURN rc = SQLExecute(stmt_);
        ASSERT_TRUE(SQL_SUCCEEDED(rc) || rc == SQL_NO_DATA) << "run " << run;
        SQLRETURN more = SQL_SUCCESS;
        while (more == SQL_SUCCESS || more == SQL_SUCCESS_WITH_INFO) more = SQLMoreResults(stmt_);
        EXPECT_EQ(SQL_NO_DATA, more) << "run " << run;
        const auto sum = static_cast<SQLINTEGER>(Sum(inputs));
        EXPECT_EQ(sum, outputs[0]) << "run " << run;
        EXPECT_EQ(sum * 2, outputs[1]) << "run " << run;
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), lengths[1]) << "run " << run;
        for (auto& input : inputs) input += 1;
    }
}

namespace {

std::string UniqueSuffix() {
    std::random_device rd;
    std::mt19937_64 gen(rd());
    char buf[17] = {};
    std::snprintf(buf, sizeof(buf), "%016llx",
                  static_cast<unsigned long long>(std::uniform_int_distribution<uint64_t>{}(gen)));
    return buf;
}

std::vector<SQLWCHAR> ToSqlW(const std::string& text) {
    std::vector<SQLWCHAR> result(text.begin(), text.end());
    result.push_back(0);
    return result;
}

}  // namespace

class ManyParamsTvpTest : public ManyParamsTest {
protected:
    // TEST_F is intentional: the type and procedure are permanent dbo objects.
    void SetUp() override {
        ManyParamsTest::SetUp();
        const std::string suffix = UniqueSuffix();
        type_name_ = "many_params_type_" + suffix;
        proc_name_ = "many_params_proc_" + suffix;
        ASSERT_SQL_OK(Direct("CREATE TYPE dbo.[" + type_name_ + "] AS TABLE (id INT)"),
                      SQL_HANDLE_STMT, stmt_);
        std::string args, values;
        for (int i = 1; i < kPreparedMax; ++i) {
            args += "@a" + std::to_string(i) + " int, ";
            values += (i == 1 ? "(" : ",(") + std::to_string(i) + ",@a" + std::to_string(i) + ")";
        }
        ASSERT_SQL_OK(Direct("CREATE PROCEDURE dbo.[" + proc_name_ + "] " + args + "@t dbo.[" +
                             type_name_ + "] READONLY AS SET NOCOUNT ON; SELECT (SELECT SUM(CAST(i AS "
                             "bigint) * v) FROM (VALUES " + values + ") AS x(i, v)), (SELECT COUNT(*) FROM @t)"),
                      SQL_HANDLE_STMT, stmt_);
    }

    void TearDown() override {
        if (stmt_ != SQL_NULL_HSTMT) {
            SQLSetStmtAttr(stmt_, SQL_SOPT_SS_PARAM_FOCUS, nullptr, SQL_IS_INTEGER);
            SQLFreeStmt(stmt_, SQL_CLOSE);
            SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
            SQLSetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, reinterpret_cast<SQLPOINTER>(1), 0);
            ExecDirectIgnoreError("DROP PROCEDURE IF EXISTS dbo.[" + proc_name_ + "]");
            ExecDirectIgnoreError("DROP TYPE IF EXISTS dbo.[" + type_name_ + "]");
        }
        ManyParamsTest::TearDown();
    }

    void Focus(SQLLEN ordinal) {
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_SOPT_SS_PARAM_FOCUS,
                                     reinterpret_cast<SQLPOINTER>(ordinal), SQL_IS_INTEGER),
                      SQL_HANDLE_STMT, stmt_);
    }

    std::string type_name_;
    std::string proc_name_;
};

TEST_F(ManyParamsTvpTest, TableValuedParameterAtLastOrdinal) {
    std::vector<SQLINTEGER> values(kPreparedMax - 1);
    std::iota(values.begin(), values.end(), 7);
    ASSERT_SQL_OK(Prepare("EXEC dbo.[" + proc_name_ + "] " + Markers(kPreparedMax)),
                  SQL_HANDLE_STMT, stmt_);
    BindInputs(values);

    std::vector<SQLWCHAR> type = ToSqlW(type_name_);
    SQLLEN row_count = 3;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, kPreparedMax, SQL_PARAM_INPUT, SQL_C_BINARY, SQL_SS_TABLE,
                                   static_cast<SQLULEN>(row_count), 0, type.data(),
                                   static_cast<SQLLEN>((type.size() - 1) * sizeof(SQLWCHAR)),
                                   &row_count),
                  SQL_HANDLE_STMT, stmt_);
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttrW(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    std::vector<SQLWCHAR> schema = ToSqlW("dbo");
    ASSERT_SQL_OK(SQLSetDescFieldW(ipd, kPreparedMax, SQL_CA_SS_SCHEMA_NAME, schema.data(),
                                   static_cast<SQLINTEGER>((schema.size() - 1) * sizeof(SQLWCHAR))),
                  SQL_HANDLE_DESC, ipd);

    Focus(kPreparedMax);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, reinterpret_cast<SQLPOINTER>(3), 0),
                  SQL_HANDLE_STMT, stmt_);
    std::array<SQLINTEGER, 3> ids = {11, 12, 13};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 0, 0,
                                   ids.data(), 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    Focus(0);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectSingleRow(WeightedSum(values), 3);
}
