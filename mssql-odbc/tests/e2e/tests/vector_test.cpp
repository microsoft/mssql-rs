// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_test_fixture.h"
#include "odbc_concurrent_test.h"
#include "odbc_sql_server_types.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdlib>
#include <cstring>
#include <string>
#include <utility>
#include <vector>

namespace {
constexpr SQLSMALLINT kSqlSsTable = -153;
constexpr SQLINTEGER kParamFocus = 1236;
// SetUp negotiates VectorTypeSupport on its own connection, so a lent DBC
// (SharedDbc) lacks it and SharedStmt has no Connect() to observe.
constexpr unsigned kVectorModes = odbc_concurrency::kSingle |
    odbc_concurrency::kCrossThread | odbc_concurrency::kSharedEnv;

// SQLBindParameter has no W form, but the driver always reads a TVP type name as UTF-16.
std::vector<SQLWCHAR> ToSqlW(const std::string& text) {
    std::vector<SQLWCHAR> result(text.begin(), text.end());
    result.push_back(0);
    return result;
}
}  // namespace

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
        if (rc == SQL_ERROR && target && std::string(target) == "msodbcsql" &&
            ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc_).find("VectorTypeSupport") !=
                std::string::npos) {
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

    void RequireVectorType() {
        if (!HasVectorType()) {
            GTEST_SKIP() << "Server does not provide the native vector type";
        }
    }

    // For ODBC_TEST_F bodies, which must GTEST_SKIP themselves: a concurrent
    // worker cannot read IsSkipped() from a helper's skip.
    bool HasVectorType() {
        auto probe = ODBCTestUtils::ToSqlTStr(
            "SELECT COUNT(*) FROM sys.types WHERE name = N'vector' AND is_user_defined = 0");
        SQLINTEGER supported = 0;
        const bool ok =
            SQL_SUCCEEDED(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(probe.c_str()), SQL_NTS)) &&
            SQL_SUCCEEDED(SQLFetch(stmt_)) &&
            SQL_SUCCEEDED(SQLGetData(stmt_, 1, SQL_C_SLONG, &supported, 0, nullptr));
        if (!ok) {
            ADD_FAILURE() << "vector probe: "
                          << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        }
        SQLFreeStmt(stmt_, SQL_CLOSE);
        return ok && supported != 0;
    }

    // FLOAT16 sends fail with 22031 on both drivers when the server acknowledged v1.
    bool Float16Refused(SQLRETURN rc) {
        if (rc == SQL_ERROR && StmtDiagState() == "22031") {
            Log("Server negotiated vector v1; FLOAT16 case not applicable");
            SQLFreeStmt(stmt_, SQL_CLOSE);
            SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
            return true;
        }
        return false;
    }

    SQLRETURN Exec(const std::string& sql) {
        auto text = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(text.c_str()), SQL_NTS);
    }
};

TEST_F(VectorTest, NativeRoundTripBothBaseTypesAndBinaryDelivery) {
    RequireVectorType();
    if (IsSkipped()) return;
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
        if (base == 1 && Float16Refused(rc)) continue;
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

TEST_F(VectorTest, NullValuePointerIgnoresVectorShapeForOrdinaryInput) {
    RequireVectorType();
    if (IsSkipped()) return;
    constexpr SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    const std::array<std::pair<SQLULEN, SQLSMALLINT>, 3> shapes = {{
        {0, 0}, {size, 0}, {size, 7},
    }};
    for (SQLSMALLINT c_type : std::array<SQLSMALLINT, 2>{SQL_C_SS_VECTOR, SQL_C_BINARY}) {
        for (bool prepared : {false, true}) {
            for (const auto& [column_size, scale] : shapes) {
                for (bool cast_vector : {false, true}) {
                    SCOPED_TRACE(::testing::Message() << "C type=" << c_type
                        << " prepared=" << prepared << " ColumnSize=" << column_size
                        << " scale=" << scale << " cast=" << cast_vector);
                    SQLLEN indicator = SQL_NULL_DATA;
                    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, c_type,
                                                   SQL_SS_VECTOR, column_size, scale,
                                                   nullptr, size, &indicator),
                                  SQL_HANDLE_STMT, stmt_);
                    auto sql = ODBCTestUtils::ToSqlTStr(
                        cast_vector ? "SELECT CAST(? AS VECTOR(3))" : "SELECT ?");
                    if (prepared) {
                        ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                                      SQL_HANDLE_STMT, stmt_);
                        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
                    } else {
                        ASSERT_SQL_OK(SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                                      SQL_HANDLE_STMT, stmt_);
                    }
                    SQLSMALLINT type = 0;
                    SQLULEN column_length = 1;
                    ASSERT_SQL_OK(SQLDescribeCol(stmt_, 1, nullptr, 0, nullptr, &type,
                                                 &column_length, nullptr, nullptr),
                                  SQL_HANDLE_STMT, stmt_);
                    EXPECT_EQ(cast_vector ? SQL_SS_VECTOR : SQL_VARCHAR, type);
                    EXPECT_EQ(cast_vector ? static_cast<SQLULEN>(size) : 0, column_length);
                    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
                    std::array<unsigned char, size> output = {};
                    output.fill(0x5a);
                    const auto before = output;
                    indicator = 1;
                    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, output.data(),
                                             output.size(), &indicator),
                                  SQL_HANDLE_STMT, stmt_);
                    EXPECT_EQ(SQL_NULL_DATA, indicator);
                    EXPECT_EQ(before, output);
                    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
                    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
                }
            }
        }
    }
}

TEST_F(VectorTest, VariantColumnsDeferVectorConversionUntilFetchValues) {
    RequireVectorType();
    if (IsSkipped()) return;
    const std::array<std::pair<const char*, SQLRETURN>, 3> cases = {{
        {"SELECT CAST(NULL AS sql_variant) WHERE 1=0", SQL_NO_DATA},
        {"SELECT CAST(NULL AS sql_variant)", SQL_SUCCESS},
        {"SELECT CAST(1 AS sql_variant)", SQL_ERROR},
    }};
    for (const auto& [query, expected] : cases) {
        SCOPED_TRACE(query);
        ASSERT_SQL_OK(Exec(query), SQL_HANDLE_STMT, stmt_);
        std::array<unsigned char, sizeof(SQL_SS_VECTOR_STRUCT)> output = {};
        output.fill(0x5a);
        const auto before = output;
        SQLLEN indicator = 7;
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SS_VECTOR, output.data(),
                                 output.size(), &indicator),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(expected, SQLFetchScroll(stmt_, SQL_FETCH_NEXT, 0))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        if (expected == SQL_ERROR) {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07006");
        }
        EXPECT_EQ(expected == SQL_SUCCESS ? SQL_NULL_DATA : 7, indicator);
        EXPECT_EQ(before, output);
        if (expected != SQL_NO_DATA) {
            EXPECT_EQ(SQL_NO_DATA, SQLFetchScroll(stmt_, SQL_FETCH_NEXT, 0));
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
    }
}

// The bound-column checks msodbcsql runs before reading a row (sqlccurs.cpp:1453)
// reject these targets with 07006 and leave the row for the next fetch.
ODBC_TEST_F_MODES(VectorTest, CharacterTargetsOnABoundVectorColumnAreRestrictedBeforeTheRowIsRead,
                  kVectorModes) {
    if (!HasVectorType()) {
        GTEST_SKIP() << "Server does not provide the native vector type";
    }
    for (SQLSMALLINT target : std::array<SQLSMALLINT, 2>{SQL_C_CHAR, SQL_C_WCHAR}) {
        SCOPED_TRACE(target);
        ASSERT_SQL_OK(Exec("SELECT CAST('[1,-2,3.5]' AS VECTOR(3))"), SQL_HANDLE_STMT, stmt_);
        std::array<unsigned char, 64> output;
        output.fill(0xCD);
        SQLLEN indicator = -99;
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, target, output.data(), output.size(), &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_ERROR(SQLFetch(stmt_));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07006");
        EXPECT_EQ(-99, indicator);
        EXPECT_TRUE(std::all_of(output.begin(), output.end(),
                                [](unsigned char byte) { return byte == 0xCD; }));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    }
}

// The result has no vector column, so only the binding can reveal this 07006.
ODBC_TEST_F_MODES(VectorTest, VectorTargetOnABoundNonVectorColumnIsRestrictedBeforeTheRowIsRead,
                  kVectorModes) {
    ASSERT_SQL_OK(Exec("SELECT CAST(7 AS INT)"), SQL_HANDLE_STMT, stmt_);
    std::array<float, 3> elements;
    elements.fill(99.0f);
    SQL_SS_VECTOR_STRUCT header = {};
    header.dimension = 77;
    header.data.f32 = elements.data();
    SQLLEN indicator = -99;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SS_VECTOR, &header,
                             sizeof(header) + sizeof(elements), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_SQL_ERROR(SQLFetch(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07006");
    EXPECT_EQ(-99, indicator);
    EXPECT_EQ(77, header.dimension);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
    SQLINTEGER value = 0;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(7, value);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(VectorTest, NumericAndDateTargetsOnABoundVectorColumnFailTheFetch,
                  kVectorModes) {
    if (!HasVectorType()) {
        GTEST_SKIP() << "Server does not provide the native vector type";
    }
    for (SQLSMALLINT target : std::array<SQLSMALLINT, 3>{SQL_C_SLONG, SQL_C_FLOAT,
                                                         SQL_C_TYPE_TIMESTAMP}) {
        SCOPED_TRACE(target);
        ASSERT_SQL_OK(Exec("SELECT CAST('[1]' AS VECTOR(1))"), SQL_HANDLE_STMT, stmt_);
        std::array<unsigned char, 64> output = {};
        SQLLEN indicator = 0;
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, target, output.data(), output.size(), &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_SQL_ERROR(SQLFetch(stmt_));
        // TIMESTAMP is refused before the row is read (sqlcresl.cpp:497-508);
        // SLONG and FLOAT reach the vector converter's CVT_ILLEGAL (07006).
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07006");
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F_MODES(VectorTest, BoundVectorBufferOneElementShortFailsWith22027AndAFittingOneDelivers,
                  kVectorModes) {
    if (!HasVectorType()) {
        GTEST_SKIP() << "Server does not provide the native vector type";
    }
    const std::array<float, 3> expected = {1.0f, -2.0f, 3.5f};
    constexpr SQLLEN fits = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    constexpr SQLLEN short_by_one = fits - sizeof(float);
    for (SQLSMALLINT target : std::array<SQLSMALLINT, 2>{SQL_C_SS_VECTOR, SQL_C_BINARY}) {
        for (SQLLEN length : {short_by_one, fits}) {
            SCOPED_TRACE(::testing::Message() << "C type=" << target << " length=" << length);
            ASSERT_SQL_OK(Exec("SELECT CAST('[1,-2,3.5]' AS VECTOR(3))"), SQL_HANDLE_STMT, stmt_);
            std::array<float, 3> elements = {};
            SQL_SS_VECTOR_STRUCT header = {};
            header.data.f32 = elements.data();
            std::array<unsigned char, fits> bytes = {};
            SQLPOINTER buffer = target == SQL_C_SS_VECTOR ? static_cast<SQLPOINTER>(&header)
                                                          : static_cast<SQLPOINTER>(bytes.data());
            SQLLEN indicator = -99;
            ASSERT_SQL_OK(SQLBindCol(stmt_, 1, target, buffer, length, &indicator),
                          SQL_HANDLE_STMT, stmt_);
            if (length == short_by_one) {
                EXPECT_SQL_ERROR(SQLFetch(stmt_));
                EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22027");
            } else {
                ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
                EXPECT_EQ(fits, indicator);
                if (target == SQL_C_BINARY) {
                    std::memcpy(&header, bytes.data(), sizeof(header));
                    std::memcpy(elements.data(), bytes.data() + sizeof(header), sizeof(elements));
                }
                EXPECT_EQ(3, header.dimension);
                EXPECT_EQ(expected, elements);
            }
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
        }
    }
}

// One binding across results: the vector buffer check applies to the vector
// result only, and leaves no error behind for the result after it.
ODBC_TEST_F_MODES(VectorTest, BindingSpanningPlainAndVectorResultsChecksOnlyTheVectorResult,
                  kVectorModes) {
    if (!HasVectorType()) {
        GTEST_SKIP() << "Server does not provide the native vector type";
    }
    ASSERT_SQL_OK(Exec("SELECT CAST(0x01020304 AS VARBINARY(8)); "
                       "SELECT CAST('[1,-2,3.5]' AS VECTOR(3)); "
                       "SELECT CAST(0x05060708 AS VARBINARY(8))"),
                  SQL_HANDLE_STMT, stmt_);
    // Room for two elements: enough for the binary values, one short of the vector.
    std::array<unsigned char, sizeof(SQL_SS_VECTOR_STRUCT) + 2 * sizeof(float)> bytes = {};
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_BINARY, bytes.data(), bytes.size(), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    const auto expectBinary = [&](std::array<unsigned char, 4> expected) {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(static_cast<SQLLEN>(expected.size()), indicator);
        EXPECT_TRUE(std::equal(expected.begin(), expected.end(), bytes.begin()));
    };
    expectBinary({1, 2, 3, 4});
    ASSERT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_SQL_ERROR(SQLFetch(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22027");
    ASSERT_SQL_OK(SQLMoreResults(stmt_), SQL_HANDLE_STMT, stmt_);
    expectBinary({5, 6, 7, 8});
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

// Ports msodbcsql's API_FetchScroll_Contiguous / _UnContiguous: one fetch of a
// four-row rowset into SQL_C_BINARY slots, and into SQL_C_SS_VECTOR structs
// whose elements live in separate arrays.
ODBC_TEST_F_MODES(VectorTest, BoundVectorRowsetDeliversEveryRow, kVectorModes) {
    if (!HasVectorType()) {
        GTEST_SKIP() << "Server does not provide the native vector type";
    }
    constexpr SQLULEN kRows = 4;
    constexpr SQLLEN kSize = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    const std::array<std::array<float, 3>, kRows> expected = {{
        {1.0f, 2.0f, 3.0f}, {4.0f, 5.0f, 6.0f}, {-1.0f, 0.5f, 8.0f}, {2.5f, -3.0f, 7.0f}}};
    SQLULEN fetched = 0;
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, &fetched, 0),
                  SQL_HANDLE_STMT, stmt_);
    for (SQLSMALLINT target : std::array<SQLSMALLINT, 2>{SQL_C_BINARY, SQL_C_SS_VECTOR}) {
        SCOPED_TRACE(target);
        ASSERT_SQL_OK(Exec("SELECT v FROM (VALUES (1, CAST('[1,2,3]' AS VECTOR(3))), "
                           "(2, CAST('[4,5,6]' AS VECTOR(3))), "
                           "(3, CAST('[-1,0.5,8]' AS VECTOR(3))), "
                           "(4, CAST('[2.5,-3,7]' AS VECTOR(3)))) AS t(id, v) ORDER BY id"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                     reinterpret_cast<SQLPOINTER>(kRows), 0),
                      SQL_HANDLE_STMT, stmt_);
        std::array<std::array<float, 3>, kRows> elements = {};
        std::array<SQL_SS_VECTOR_STRUCT, kRows> headers = {};
        for (SQLULEN i = 0; i < kRows; ++i) {
            headers[i].data.f32 = elements[i].data();
        }
        std::vector<unsigned char> bytes(kRows * kSize);
        std::array<SQLLEN, kRows> lengths = {};
        SQLPOINTER buffer = target == SQL_C_SS_VECTOR ? static_cast<SQLPOINTER>(headers.data())
                                                      : static_cast<SQLPOINTER>(bytes.data());
        ASSERT_SQL_OK(SQLBindCol(stmt_, 1, target, buffer, kSize, lengths.data()),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetchScroll(stmt_, SQL_FETCH_NEXT, 0), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(kRows, fetched);
        for (SQLULEN i = 0; i < kRows; ++i) {
            SCOPED_TRACE(i);
            EXPECT_EQ(kSize, lengths[i]);
            if (target == SQL_C_BINARY) {
                const unsigned char* slot = bytes.data() + i * kSize;
                std::memcpy(&headers[i], slot, sizeof(headers[i]));
                std::memcpy(elements[i].data(), slot + sizeof(headers[i]), sizeof(elements[i]));
            }
            EXPECT_EQ(3, headers[i].dimension);
            EXPECT_EQ(expected[i], elements[i]);
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetchScroll(stmt_, SQL_FETCH_NEXT, 0));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
    }
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                 reinterpret_cast<SQLPOINTER>(1), 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, nullptr, 0),
                  SQL_HANDLE_STMT, stmt_);
}

TEST_F(VectorTest, AllFailedVectorArraysKeepTheDeclarationDimension) {
    RequireVectorType();
    if (IsSkipped()) return;
    constexpr SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool reference = target && std::string(target) == "msodbcsql";
    for (SQLSMALLINT c_type : std::array<SQLSMALLINT, 2>{SQL_C_SS_VECTOR, SQL_C_BINARY}) {
        for (bool wrong_buffer_length : {false, true}) {
            SCOPED_TRACE(::testing::Message() << "C type=" << c_type
                         << " wrong BufferLength=" << wrong_buffer_length);
            std::array<SQL_SS_VECTOR_STRUCT, 2> headers = {};
            for (auto& header : headers) {
                header.dimension = 3;
                header.type = 0;
            }
            SQLLEN length = wrong_buffer_length ? size : sizeof(headers[0]);
            std::array<SQLLEN, 2> indicators = {length, length};
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, c_type, SQL_SS_VECTOR,
                                           size, 0, headers.data(), length, indicators.data()),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE,
                                         reinterpret_cast<SQLPOINTER>(2), 0),
                          SQL_HANDLE_STMT, stmt_);
            SQLHDESC ipd = SQL_NULL_HDESC;
            ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, sizeof(ipd), nullptr),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetDescField(ipd, 1, static_cast<SQLSMALLINT>(SQL_CA_SS_VECTOR_DIMENSION),
                                          reinterpret_cast<SQLPOINTER>(9), SQL_IS_SMALLINT),
                          SQL_HANDLE_DESC, ipd);
            auto sql = ODBCTestUtils::ToSqlTStr("SELECT ?");
            ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_ERROR, SQLExecute(stmt_));
            // Retail reports HY090 for the header-only binary value; keep the
            // Rust driver's specific vector-buffer diagnostic instead.
            EXPECT_EQ(reference && c_type == SQL_C_BINARY && !wrong_buffer_length
                          ? "HY090" : "22027", StmtDiagState());
            SQLSMALLINT dimension = 0;
            ASSERT_SQL_OK(SQLGetDescField(ipd, 1, static_cast<SQLSMALLINT>(SQL_CA_SS_VECTOR_DIMENSION),
                                          &dimension, 0, nullptr),
                          SQL_HANDLE_DESC, ipd);
            EXPECT_EQ(wrong_buffer_length ? 9 : 3, dimension);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE,
                                         reinterpret_cast<SQLPOINTER>(1), 0),
                          SQL_HANDLE_STMT, stmt_);
        }
    }
}

TEST_F(VectorTest, PreConnectAttributeSelectsTheMode) {
    // On unixODBC the Driver Manager replays a pre-connect string attribute
    // through the ANSI setter, so this also covers that path.
    SQLHDBC dbc = SQL_NULL_HDBC;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DBC, env_, &dbc), SQL_HANDLE_ENV, env_);
    auto mode = ODBCTestUtils::ToSqlTStr("v1");
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT,
                                    const_cast<SQLTCHAR*>(mode.c_str()), SQL_NTS),
                  SQL_HANDLE_DBC, dbc);
    auto connstr = ODBCTestUtils::BuildConnectionString();
    SQLRETURN rc = SQLDriverConnect(dbc, nullptr, const_cast<SQLTCHAR*>(connstr.c_str()),
                                    SQL_NTS, nullptr, 0, nullptr, SQL_DRIVER_NOPROMPT);
    EXPECT_TRUE(SQL_SUCCEEDED(rc)) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_DBC, dbc);
    if (SQL_SUCCEEDED(rc)) {
        SQLUINTEGER value = 0;
        EXPECT_SQL_OK(SQLGetConnectAttrW(dbc, SQL_COPT_SS_VECTOR_TYPE_SUPPORT, &value,
                                         sizeof(value), nullptr),
                      SQL_HANDLE_DBC, dbc);
        EXPECT_EQ(1u, value);
        SQLDisconnect(dbc);
    }
    SQLFreeHandle(SQL_HANDLE_DBC, dbc);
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

TEST_F(VectorTest, NegotiatedTypeInfoReportsTheVectorRow) {
    RequireVectorType();
    if (IsSkipped()) return;
    ASSERT_SQL_OK(SQLGetTypeInfo(stmt_, SQL_SS_VECTOR), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR name[32] = {};
    SQLSMALLINT data_type = 0;
    SQLINTEGER column_size = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, name, sizeof(name), nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SSHORT, &data_type, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_SLONG, &column_size, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_STREQ("vector", reinterpret_cast<const char*>(name));
    EXPECT_EQ(SQL_SS_VECTOR, data_type);
    EXPECT_EQ(8000, column_size);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

TEST_F(VectorTest, MaximumDimensionsRoundTripAndOneMoreIsRejected) {
    RequireVectorType();
    if (IsSkipped()) return;
    for (SQLINTEGER base : {0, 1}) {
        SCOPED_TRACE(base);
        const SQLSMALLINT dims = base == 0 ? 1998 : 3996;
        std::vector<float> input(dims);
        for (SQLSMALLINT i = 0; i < dims; ++i) input[i] = static_cast<float>(i % 200 - 100) / 4;
        SQL_SS_VECTOR_STRUCT source = {};
        source.dimension = dims;
        source.type = base;
        source.data.f32 = input.data();
        SQLLEN size = sizeof(source) + sizeof(float) * dims;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR,
                                       SQL_SS_VECTOR, size, static_cast<SQLSMALLINT>(base),
                                       &source, size, &size),
                      SQL_HANDLE_STMT, stmt_);
        SQLRETURN rc = Exec(base == 0 ? "SELECT CAST(? AS VECTOR(1998))"
                                      : "SELECT CAST(? AS VECTOR(3996, FLOAT16))");
        if (base == 1 && Float16Refused(rc)) continue;
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        std::vector<float> output(dims);
        SQL_SS_VECTOR_STRUCT target = {};
        target.data.f32 = output.data();
        SQLLEN indicator = -1;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SS_VECTOR, &target, size, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(dims, target.dimension);
        EXPECT_EQ(size, indicator);
        EXPECT_EQ(input, output);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);

        input.push_back(0.0f);
        source.dimension = dims + 1;
        source.data.f32 = input.data();
        SQLLEN over = size + static_cast<SQLLEN>(sizeof(float));
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR,
                                       SQL_SS_VECTOR, over, static_cast<SQLSMALLINT>(base),
                                       &source, over, &over),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_ERROR, Exec("SELECT ?"));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22028");
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}

TEST_F(VectorTest, TableValuedParameterVectorColumnWithNullRow) {
    RequireVectorType();
    if (IsSkipped()) return;
    const std::string suffix = std::to_string(
        std::chrono::steady_clock::now().time_since_epoch().count() % 1000000000);
    const std::string type_name = "VecTT_" + suffix;
    const std::string proc_name = "VecTvp_" + suffix;
    for (SQLINTEGER base : {0, 1}) {
        SCOPED_TRACE(base);
        if (base == 1) {
            std::array<float, 1> probe_value = {1};
            SQL_SS_VECTOR_STRUCT probe = {};
            probe.dimension = 1;
            probe.type = 1;
            probe.data.f32 = probe_value.data();
            SQLLEN probe_size = sizeof(probe) + sizeof(probe_value);
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR,
                                           SQL_SS_VECTOR, probe_size, 1, &probe, probe_size,
                                           &probe_size),
                          SQL_HANDLE_STMT, stmt_);
            if (Float16Refused(Exec("SELECT ?"))) continue;
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
        }
        Exec("IF OBJECT_ID('dbo." + proc_name + "') IS NOT NULL DROP PROCEDURE dbo." + proc_name);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        Exec("IF TYPE_ID('dbo." + type_name + "') IS NOT NULL DROP TYPE dbo." + type_name);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        ExecDirect("CREATE TYPE dbo." + type_name + " AS TABLE (id int NOT NULL, v " +
                   (base == 0 ? "VECTOR(3)" : "VECTOR(3, FLOAT16)") + " NULL)");
        ASSERT_FALSE(::testing::Test::HasFatalFailure());
        SQLFreeStmt(stmt_, SQL_CLOSE);
        ExecDirect("CREATE PROCEDURE dbo." + proc_name + " @t dbo." + type_name +
                   " READONLY AS SELECT id, v FROM @t ORDER BY id");
        ASSERT_FALSE(::testing::Test::HasFatalFailure());
        SQLFreeStmt(stmt_, SQL_CLOSE);

        constexpr SQLLEN kRows = 3;
        auto tname = ToSqlW(type_name);
        SQLLEN rows = kRows;
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY, kSqlSsTable,
                                       kRows, 0, tname.data(),
                                       static_cast<SQLLEN>((tname.size() - 1) * sizeof(SQLWCHAR)),
                                       &rows),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, kParamFocus, reinterpret_cast<SQLPOINTER>(1),
                                     SQL_IS_INTEGER),
                      SQL_HANDLE_STMT, stmt_);
        std::array<SQLINTEGER, kRows> ids = {1, 2, 3};
        std::array<SQLLEN, kRows> id_ind = {4, 4, 4};
        std::array<std::array<float, 3>, kRows> data = {{{1, -2, 3.5f}, {0, 0, 0}, {7, 8.5f, -9}}};
        std::array<SQL_SS_VECTOR_STRUCT, kRows> vecs = {};
        for (size_t i = 0; i < vecs.size(); ++i) {
            vecs[i].dimension = 3;
            vecs[i].type = base;
            vecs[i].data.f32 = data[i].data();
        }
        const SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
        std::array<SQLLEN, kRows> vec_ind = {size, SQL_NULL_DATA, size};
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 0, 0,
                                       ids.data(), sizeof(SQLINTEGER), id_ind.data()),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                       size, static_cast<SQLSMALLINT>(base), vecs.data(), size,
                                       vec_ind.data()),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, kParamFocus, nullptr, SQL_IS_INTEGER),
                      SQL_HANDLE_STMT, stmt_);
        SQLRETURN rc = Exec("{call dbo." + proc_name + "(?)}");
        if (base == 1 && Float16Refused(rc)) continue;
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        for (SQLLEN row = 0; row < kRows; ++row) {
            SCOPED_TRACE(row);
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            SQLINTEGER id = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &id, 0, nullptr),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(ids[row], id);
            std::array<float, 3> output = {99, 99, 99};
            SQL_SS_VECTOR_STRUCT target = {};
            target.data.f32 = output.data();
            SQLLEN indicator = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SS_VECTOR, &target, size, &indicator),
                          SQL_HANDLE_STMT, stmt_);
            if (row == 1) {
                EXPECT_EQ(SQL_NULL_DATA, indicator);
            } else {
                EXPECT_EQ(size, indicator);
                EXPECT_EQ(base, target.type);
                EXPECT_EQ(data[row], output);
            }
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
    Exec("IF OBJECT_ID('dbo." + proc_name + "') IS NOT NULL DROP PROCEDURE dbo." + proc_name);
    SQLFreeStmt(stmt_, SQL_CLOSE);
    Exec("IF TYPE_ID('dbo." + type_name + "') IS NOT NULL DROP TYPE dbo." + type_name);
}

TEST_F(VectorTest, DataAtExecutionBothCTypesAndDeclaredLengthExcess) {
    RequireVectorType();
    if (IsSkipped()) return;
    const SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    for (SQLSMALLINT c_type : std::array<SQLSMALLINT, 2>{SQL_C_SS_VECTOR, SQL_C_BINARY}) {
        for (SQLINTEGER base : {0, 1}) {
            SCOPED_TRACE(c_type);
            SCOPED_TRACE(base);
            std::array<float, 3> input = {1.0f, -2.0f, 3.5f};
            SQL_SS_VECTOR_STRUCT source = {};
            source.dimension = 3;
            source.type = base;
            source.data.f32 = input.data();
            SQLLEN indicator = SQL_LEN_DATA_AT_EXEC(size);
            ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, c_type, SQL_SS_VECTOR,
                                           size, static_cast<SQLSMALLINT>(base),
                                           reinterpret_cast<SQLPOINTER>(1), 0, &indicator),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_NEED_DATA, Exec(base == 0 ? "SELECT CAST(? AS VECTOR(3))"
                                                    : "SELECT CAST(? AS VECTOR(3, FLOAT16))"));
            SQLPOINTER token = nullptr;
            ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &token));
            ASSERT_SQL_OK(SQLPutData(stmt_, &source, size), SQL_HANDLE_STMT, stmt_);
            // Data-at-execution defers the FLOAT16 check to the final SQLParamData.
            SQLRETURN rc = SQLParamData(stmt_, &token);
            if (base == 1 && Float16Refused(rc)) continue;
            ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            std::array<float, 3> output = {};
            SQL_SS_VECTOR_STRUCT target = {};
            target.data.f32 = output.data();
            SQLLEN out_ind = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SS_VECTOR, &target, size, &out_ind),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_EQ(input, output);
            EXPECT_EQ(base, target.type);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

            // A second put is 22026 past a declared total and HY019 without
            // one. The Driver Manager then ends the sequence, and both drivers
            // leave the statement and the connection usable (parity entry 54).
            for (const auto& [declared, sqlstate] :
                 {std::pair<SQLLEN, const char*>{SQL_LEN_DATA_AT_EXEC(size), "22026"},
                  std::pair<SQLLEN, const char*>{SQL_DATA_AT_EXEC, "HY019"}}) {
                SCOPED_TRACE(sqlstate);
                indicator = declared;
                ASSERT_EQ(SQL_NEED_DATA, Exec(base == 0 ? "SELECT CAST(? AS VECTOR(3))"
                                                        : "SELECT CAST(? AS VECTOR(3, FLOAT16))"));
                ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &token));
                ASSERT_SQL_OK(SQLPutData(stmt_, &source, size), SQL_HANDLE_STMT, stmt_);
                EXPECT_EQ(SQL_ERROR, SQLPutData(stmt_, &source, size));
                EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, sqlstate);
                EXPECT_EQ(SQL_ERROR, SQLParamData(stmt_, &token));
                ASSERT_SQL_OK(Exec("SELECT 1"), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
                SQLHSTMT other = nullptr;
                ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_STMT, dbc_, &other), SQL_HANDLE_DBC, dbc_);
                auto one = ODBCTestUtils::ToSqlTStr("SELECT 1");
                EXPECT_SQL_OK(SQLExecDirect(other, const_cast<SQLTCHAR*>(one.c_str()), SQL_NTS),
                              SQL_HANDLE_STMT, other);
                SQLFreeHandle(SQL_HANDLE_STMT, other);
            }
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
        }
    }
}

TEST_F(VectorTest, OutputParametersRoundSizesDownAndFloat16InputOutput) {
    RequireVectorType();
    if (IsSkipped()) return;
    const std::string suffix = std::to_string(
        std::chrono::steady_clock::now().time_since_epoch().count() % 1000000000);
    const std::string out_proc = "VecOut_" + suffix;
    const std::string null_proc = "VecNullOut_" + suffix;
    const std::string inout_proc = "VecInOut16_" + suffix;
    const std::array<std::string, 3> procs = {out_proc, null_proc, inout_proc};
    auto drop = [&](const std::string& name) {
        Exec("IF OBJECT_ID('dbo." + name + "') IS NOT NULL DROP PROCEDURE dbo." + name);
        SQLFreeStmt(stmt_, SQL_CLOSE);
    };
    for (const auto& name : procs) drop(name);
    ExecDirect("CREATE PROCEDURE dbo." + out_proc +
               " @v VECTOR(3) OUTPUT AS SET @v = CAST('[1,2,3]' AS VECTOR(3))");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ExecDirect("CREATE PROCEDURE dbo." + null_proc + " @v VECTOR(3) OUTPUT AS SET @v = NULL");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    SQLFreeStmt(stmt_, SQL_CLOSE);

    // ColumnSize 30 is the struct, three elements and part of a fourth; both
    // drivers round it down to VECTOR(3).
    const SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    std::array<float, 4> output = {9, 9, 9, 9};
    SQL_SS_VECTOR_STRUCT target = {};
    target.data.f32 = output.data();
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                   size + 2, 0, &target, size + sizeof(float), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    ExecDirect("{call dbo." + out_proc + "(?)}");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    while (SQL_SUCCEEDED(SQLMoreResults(stmt_))) {
    }
    EXPECT_EQ(3, target.dimension);
    EXPECT_EQ(size, indicator);
    EXPECT_EQ((std::array<float, 4>{1, 2, 3, 9}), output);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    indicator = 0;
    ExecDirect("{call dbo." + null_proc + "(?)}");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    while (SQL_SUCCEEDED(SQLMoreResults(stmt_))) {
    }
    EXPECT_EQ(SQL_NULL_DATA, indicator);
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);

    std::array<float, 3> inout = {7, 8, 9};
    SQL_SS_VECTOR_STRUCT value = {};
    value.dimension = 3;
    value.type = 1;
    value.data.f32 = inout.data();
    SQLLEN inout_ind = size;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                   size, 1, &value, size, &inout_ind),
                  SQL_HANDLE_STMT, stmt_);
    if (!Float16Refused(Exec("SELECT ?"))) {
        SQLFreeStmt(stmt_, SQL_CLOSE);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
        ExecDirect("CREATE PROCEDURE dbo." + inout_proc +
                   " @v VECTOR(3, FLOAT16) OUTPUT AS SET @v = CAST('[1,2,3]' AS VECTOR(3, FLOAT16))");
        ASSERT_FALSE(::testing::Test::HasFatalFailure());
        SQLFreeStmt(stmt_, SQL_CLOSE);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT_OUTPUT, SQL_C_SS_VECTOR,
                                       SQL_SS_VECTOR, size, 1, &value, size, &inout_ind),
                      SQL_HANDLE_STMT, stmt_);
        ExecDirect("{call dbo." + inout_proc + "(?)}");
        ASSERT_FALSE(::testing::Test::HasFatalFailure());
        while (SQL_SUCCEEDED(SQLMoreResults(stmt_))) {
        }
        EXPECT_EQ(3, value.dimension);
        EXPECT_EQ(1, value.type);
        EXPECT_EQ((std::array<float, 3>{1, 2, 3}), inout);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        SQLFreeStmt(stmt_, SQL_RESET_PARAMS);
    }
    for (const auto& name : procs) drop(name);
}

TEST_F(VectorTest, DescriptorDimensionIsExplicitAndRecordsTheSentShape) {
    RequireVectorType();
    if (IsSkipped()) return;
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    std::array<float, 3> input = {1, 2, 3};
    SQL_SS_VECTOR_STRUCT source = {};
    source.dimension = 3;
    source.data.f32 = input.data();
    SQLLEN size = sizeof(source) + sizeof(input);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                   size, 0, &source, size, &size),
                  SQL_HANDLE_STMT, stmt_);
    SQLSMALLINT dimension = -1;
    ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_EQ(0, dimension);
    ASSERT_SQL_OK(SQLSetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION,
                                  reinterpret_cast<SQLPOINTER>(5), SQL_IS_SMALLINT),
                  SQL_HANDLE_DESC, ipd);
    ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_EQ(5, dimension);
    ASSERT_SQL_OK(Exec("SELECT CAST(? AS VECTOR(3))"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_EQ(3, dimension);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(Exec("SELECT CAST('[1,2,3,4]' AS VECTOR(4)), 1"), SQL_HANDLE_STMT, stmt_);
    SQLHDESC ird = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_ROW_DESC, &ird, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    // The IRD answers with an SQLINTEGER, unlike the WORD-sized IPD/AD fields.
    SQLINTEGER column_dimension = -1;
    ASSERT_SQL_OK(SQLGetDescField(ird, 1, SQL_CA_SS_VECTOR_DIMENSION, &column_dimension, 0,
                                  nullptr),
                  SQL_HANDLE_DESC, ird);
    EXPECT_EQ(4, column_dimension);
    EXPECT_EQ(SQL_ERROR, SQLGetDescField(ird, 2, SQL_CA_SS_VECTOR_DIMENSION, &column_dimension,
                                         0, nullptr));
    EXPECT_SQLSTATE(SQL_HANDLE_DESC, ird, "HY091");
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                   size, 0, &source, size, &size),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 1, SQL_CA_SS_VECTOR_DIMENSION,
                                  reinterpret_cast<SQLPOINTER>(6), SQL_IS_SMALLINT),
                  SQL_HANDLE_DESC, apd);
    dimension = -1;
    ASSERT_SQL_OK(SQLGetDescField(apd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(6, dimension);
    SQLPOINTER data = &source;
    ASSERT_SQL_OK(SQLGetDescField(apd, 1, SQL_DESC_DATA_PTR, &data, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(nullptr, data) << "a dimension write unbinds the application record";

    ASSERT_SQL_OK(SQLSetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION,
                                  reinterpret_cast<SQLPOINTER>(5), SQL_IS_SMALLINT),
                  SQL_HANDLE_DESC, ipd);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR,
                                   size, 0, &source, size, &size),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetDescField(apd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(0, dimension) << "a rebind resets the application dimension";
    ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_EQ(5, dimension) << "a rebind keeps the implementation dimension";
}

TEST_F(VectorTest, FocusedTableValuedParameterApdDimensionWrite) {
    RequireVectorType();
    if (IsSkipped()) return;
    const std::string suffix = std::to_string(
        std::chrono::steady_clock::now().time_since_epoch().count() % 1000000000);
    const std::string type_name = "VecDimTT_" + suffix;
    const std::string proc_name = "VecDimTvp_" + suffix;
    ExecDirect("CREATE TYPE dbo." + type_name + " AS TABLE (id int NOT NULL, v VECTOR(3) NULL)");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    SQLFreeStmt(stmt_, SQL_CLOSE);
    ExecDirect("CREATE PROCEDURE dbo." + proc_name + " @t dbo." + type_name +
               " READONLY AS SELECT id, v FROM @t ORDER BY id");
    ASSERT_FALSE(::testing::Test::HasFatalFailure());
    SQLFreeStmt(stmt_, SQL_CLOSE);

    constexpr SQLLEN kRows = 2;
    auto tname = ToSqlW(type_name);
    SQLLEN rows = kRows;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_BINARY, kSqlSsTable, kRows,
                                   0, tname.data(),
                                   static_cast<SQLLEN>((tname.size() - 1) * sizeof(SQLWCHAR)), &rows),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, kParamFocus, reinterpret_cast<SQLPOINTER>(1),
                                 SQL_IS_INTEGER),
                  SQL_HANDLE_STMT, stmt_);
    std::array<SQLINTEGER, kRows> ids = {1, 2};
    std::array<SQLLEN, kRows> id_ind = {4, 4};
    std::array<std::array<float, 3>, kRows> data = {{{1, -2, 3.5f}, {7, 8.5f, -9}}};
    std::array<SQL_SS_VECTOR_STRUCT, kRows> vecs = {};
    for (size_t i = 0; i < vecs.size(); ++i) {
        vecs[i].dimension = 3;
        vecs[i].data.f32 = data[i].data();
    }
    const SQLLEN size = sizeof(SQL_SS_VECTOR_STRUCT) + 3 * sizeof(float);
    std::array<SQLLEN, kRows> vec_ind = {size, size};
    auto bind_vector = [&] {
        return SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SS_VECTOR, SQL_SS_VECTOR, size,
                                0, vecs.data(), size, vec_ind.data());
    };
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 0, 0,
                                   ids.data(), sizeof(SQLINTEGER), id_ind.data()),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(bind_vector(), SQL_HANDLE_STMT, stmt_);

    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 2, SQL_CA_SS_VECTOR_DIMENSION,
                                  reinterpret_cast<SQLPOINTER>(6), SQL_IS_SMALLINT),
                  SQL_HANDLE_DESC, apd);
    SQLSMALLINT dimension = -1;
    ASSERT_SQL_OK(SQLGetDescField(apd, 2, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(6, dimension);
    SQLPOINTER bound = vecs.data();
    ASSERT_SQL_OK(SQLGetDescField(apd, 2, SQL_DESC_DATA_PTR, &bound, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(nullptr, bound) << "a dimension write unbinds the TVP column";

    ASSERT_SQL_OK(bind_vector(), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetDescField(apd, 2, SQL_CA_SS_VECTOR_DIMENSION, &dimension, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(0, dimension) << "a rebind resets the application dimension";
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, kParamFocus, nullptr, SQL_IS_INTEGER),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(Exec("{call dbo." + proc_name + "(?)}"), SQL_HANDLE_STMT, stmt_);
    for (SQLLEN row = 0; row < kRows; ++row) {
        SCOPED_TRACE(row);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        std::array<float, 3> output = {99, 99, 99};
        SQL_SS_VECTOR_STRUCT target = {};
        target.data.f32 = output.data();
        SQLLEN indicator = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SS_VECTOR, &target, size, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(size, indicator);
        EXPECT_EQ(data[row], output);
    }
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    Exec("DROP PROCEDURE dbo." + proc_name);
    SQLFreeStmt(stmt_, SQL_CLOSE);
    Exec("DROP TYPE dbo." + type_name);
}

// The three size fields of an IPD vector record are one value. Reads right
// after the bind are skipped: msodbcsql reports that size in wire units there
// (parity-deviations.md, entry 48).
TEST_F(VectorTest, IpdVectorSizeFieldsAliasAndAreValidated) {
    RequireVectorType();
    if (IsSkipped()) return;
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    auto expect_sizes = [&](SQLLEN expected, SQLSMALLINT expected_precision) {
        SQLLEN length = -1;
        SQLLEN octet_length = -1;
        SQLSMALLINT precision = -1;
        ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_DESC_LENGTH, &length, 0, nullptr),
                      SQL_HANDLE_DESC, ipd);
        ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_DESC_OCTET_LENGTH, &octet_length, 0, nullptr),
                      SQL_HANDLE_DESC, ipd);
        ASSERT_SQL_OK(SQLGetDescField(ipd, 1, SQL_DESC_PRECISION, &precision, 0, nullptr),
                      SQL_HANDLE_DESC, ipd);
        EXPECT_EQ(expected, length);
        EXPECT_EQ(expected, octet_length);
        EXPECT_EQ(expected_precision, precision);
    };
    auto set = [&](SQLSMALLINT field, SQLLEN value) {
        return SQLSetDescField(ipd, 1, field, reinterpret_cast<SQLPOINTER>(value),
                               SQL_IS_INTEGER);
    };
    // Only descriptor fields are set, so FLOAT16 needs no v2 session here.
    for (SQLSMALLINT base : {0, 1}) {
        SCOPED_TRACE(base);
        std::array<float, 3> input = {1, 2, 3};
        SQL_SS_VECTOR_STRUCT source = {};
        source.dimension = 3;
        source.type = base;
        source.data.f32 = input.data();
        SQLLEN size = sizeof(source) + sizeof(input);
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SS_VECTOR,
                                       SQL_SS_VECTOR, size, base, &source, size, &size),
                      SQL_HANDLE_STMT, stmt_);
        // The limit is on the wire size: FLOAT16 sends two bytes per element.
        const SQLLEN float32_largest = 16 + 4 * 1998;
        const SQLLEN largest = 16 + 4 * (base == 1 ? 3996 : 1998);
        for (SQLSMALLINT field : {SQL_DESC_LENGTH, SQL_DESC_PRECISION, SQL_DESC_OCTET_LENGTH}) {
            SCOPED_TRACE(field);
            ASSERT_SQL_OK(set(field, 40), SQL_HANDLE_DESC, ipd);
            expect_sizes(40, 40);
            EXPECT_EQ(SQL_ERROR, set(field, 15));
            EXPECT_SQLSTATE(SQL_HANDLE_DESC, ipd, "22027");
            expect_sizes(40, 40);
            if (base == 1) {
                ASSERT_SQL_OK(set(field, float32_largest), SQL_HANDLE_DESC, ipd);
                expect_sizes(float32_largest, static_cast<SQLSMALLINT>(float32_largest));
            }
            EXPECT_EQ(SQL_ERROR, set(field, largest));
            EXPECT_SQLSTATE(SQL_HANDLE_DESC, ipd, "22027");
            expect_sizes(largest, static_cast<SQLSMALLINT>(largest));
        }
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    }
}
