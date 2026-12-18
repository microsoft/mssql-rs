// Copyright (c) Microsoft Corporation. All rights reserved.
// get_data_test.cpp  –  E2E tests for column-wise SQLGetData (msodbcsql style).
//
// SQLFetch positions on a row without materializing any column; each SQLGetData
// decodes exactly the requested column, draining the columns in between. PLP
// (VARCHAR(MAX)/NVARCHAR(MAX)/VARBINARY(MAX)) columns are streamed across
// repeated SQLGetData calls.
//
// Tests that require a live SQL Server are gated by ODBCTestConfig::HasConnection().

#include "odbc_concurrent_test.h"
#include "odbc_sql_server_types.h"
#include "odbc_test_fixture.h"
#include "utf16_test_data.h"
#include "cp1252_test_data.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <optional>
#include <stdexcept>
#include <string>
#include <tuple>
#include <vector>
#ifdef __linux__
#include <langinfo.h>
#endif

namespace {

#ifdef _WIN32
constexpr unsigned kStreamingGetDataModes = odbc_concurrency::kAllModes;
#else
// These two SharedStmt cases hit the unixODBC diagnostic-list race fixed by
// https://github.com/lurcher/unixODBC/pull/244. Re-enable SharedStmt once either
// (1) a fixed release reaches all supported OS package channels (long-term), or
// (2) the mssql-odbc pipelines build/use latest unixODBC code containing the fix.
constexpr unsigned kStreamingGetDataModes =
    odbc_concurrency::kAllModes & ~odbc_concurrency::kSharedStmt;
#endif

// Builds `token` repeated `count` times.
std::string RepeatToken(const std::string& token, size_t count) {
    std::string out;
    out.reserve(token.size() * count);
    for (size_t i = 0; i < count; ++i) {
        out += token;
    }
    return out;
}

size_t CharChunkWrittenLength(const SQLCHAR* buf, size_t capacity, SQLRETURN rc, SQLLEN ind) {
    // The final indicator counts payload bytes, including embedded NULs.
    if (rc == SQL_SUCCESS && ind >= 0 && static_cast<size_t>(ind) < capacity) {
        return static_cast<size_t>(ind) + 1;
    }
    size_t written = capacity;
    while (written != 0 && buf[written - 1] == 0xCC) --written;
    return written;
}

// Repeats 'pattern' until 'total' units are produced.
template <typename Unit>
std::vector<Unit> RepeatUnits(std::initializer_list<Unit> pattern, size_t total) {
    std::vector<Unit> out;
    out.reserve(total);
    while (out.size() < total) {
        for (Unit unit : pattern) {
            if (out.size() == total) {
                break;
            }
            out.push_back(unit);
        }
    }
    return out;
}

// Streams 'column' through a buffer of 'buffer_units' target units and checks
// that every truncated chunk is full, as SQLGetData specifies: BufferLength
// minus the terminator for character data, all of BufferLength for binary data
// ('terminated' false). A short chunk loses no data, but it costs callers extra
// round trips and breaks those that advance by a full chunk per call.
// 'expected' is the whole value in target units; the indicator must count down
// the bytes still available before each call, or be SQL_NO_TOTAL. Binary chunk
// lengths come from 'expected', never from scanning, since zero is valid data.
// A byte limit exposes only part of the aligned storage to SQLGetData and
// checks that all bytes after the terminator retain their sentinel value.
template <typename Unit>
void ExpectEveryTruncatedChunkFull(SQLHSTMT stmt, SQLUSMALLINT column, SQLSMALLINT c_type,
                                   const std::vector<Unit>& expected, size_t buffer_units,
                                   bool terminated = true, std::optional<size_t> byte_limit = {}) {
    const size_t storage_bytes = buffer_units * sizeof(Unit);
    const size_t read_bytes = byte_limit.value_or(storage_bytes);
    ASSERT_LE(read_bytes, storage_bytes);
    ASSERT_GT(read_bytes / sizeof(Unit), terminated ? 1u : 0u);
    const size_t payload_units = read_bytes / sizeof(Unit) - (terminated ? 1 : 0);
    std::vector<Unit> buffer(buffer_units);
    size_t consumed = 0;
    for (int call = 0; consumed < expected.size(); ++call) {
        ASSERT_LT(call, 1000) << "stream did not terminate";
        SCOPED_TRACE("call " + std::to_string(call) + " at unit " + std::to_string(consumed));
        std::memset(buffer.data(), 0x5A, storage_bytes);
        SQLLEN indicator = -1;
        const SQLRETURN rc =
            SQLGetData(stmt, column, c_type, buffer.data(),
                       static_cast<SQLLEN>(read_bytes), &indicator);
        const size_t remaining = expected.size() - consumed;
        const size_t expected_payload = (std::min)(remaining, payload_units);
        if (remaining > payload_units) {
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO, rc)
                << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt, "01004");
        } else {
            ASSERT_EQ(SQL_SUCCESS, rc) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt);
        }
        SQLINTEGER diagnostic_count = -1;
        ASSERT_SQL_OK(SQLGetDiagField(SQL_HANDLE_STMT, stmt, 0, SQL_DIAG_NUMBER,
                                      &diagnostic_count, 0, nullptr),
                      SQL_HANDLE_STMT, stmt);
        EXPECT_EQ(remaining > payload_units ? 1 : 0, diagnostic_count);
        // SQLGetData allows SQL_NO_TOTAL when a converting driver cannot
        // cheaply know the converted length; msodbcsql reports it for
        // CP1252 -> SQL_C_WCHAR. Any other value must count down exactly.
        if (indicator != SQL_NO_TOTAL) {
            EXPECT_EQ(static_cast<SQLLEN>(remaining * sizeof(Unit)), indicator);
        }
        if (!terminated) {
            EXPECT_TRUE(std::equal(buffer.begin(), buffer.begin() + expected_payload,
                                   expected.begin() + static_cast<std::ptrdiff_t>(consumed)))
                << "chunk content";
            consumed += expected_payload;
            continue;
        }
        const size_t length = static_cast<size_t>(
            std::find(buffer.begin(), buffer.end(), static_cast<Unit>(0)) - buffer.begin());
        ASSERT_EQ(expected_payload, length) << "units before the terminator";
        EXPECT_TRUE(std::equal(buffer.begin(), buffer.begin() + length,
                               expected.begin() + static_cast<std::ptrdiff_t>(consumed)))
            << "chunk content";
        if (byte_limit) {
            const auto* bytes = reinterpret_cast<const unsigned char*>(buffer.data());
            for (size_t i = (length + 1) * sizeof(Unit); i < storage_bytes; ++i) {
                EXPECT_EQ(0x5A, bytes[i]) << "byte " << i;
            }
        }
        consumed += length;
    }
    SQLLEN indicator = -1;
    EXPECT_EQ(SQL_NO_DATA,
              SQLGetData(stmt, column, c_type, buffer.data(),
                         static_cast<SQLLEN>(read_bytes), &indicator));
}

// Streams one SQL_C_CHAR column across as many SQLGetData calls as it takes,
// using a small buffer. Returns the fully assembled value. Sets `*final_ind`
// to the indicator reported on the final (SQL_SUCCESS) call when provided.
std::string ReadCharDataInChunks(SQLHSTMT stmt, SQLUSMALLINT col, size_t buf_size,
                                 SQLLEN* final_ind = nullptr) {
    std::string value;
    std::vector<SQLCHAR> buf(buf_size, 0);
    size_t calls = 0;
    while (true) {
        std::fill(buf.begin(), buf.end(), 0xCC);
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt, col, SQL_C_CHAR, buf.data(),
                                  static_cast<SQLLEN>(buf.size()), &ind);
        EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "SQLGetData failed rc=" << rc;
        if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
            break;
        }
        const size_t written = CharChunkWrittenLength(buf.data(), buf.size(), rc, ind);
        if (written == 0 || buf[written - 1] != 0) {
            ADD_FAILURE() << "SQLGetData did not write a terminator";
            break;
        }
        value.append(reinterpret_cast<const char*>(buf.data()), written - 1);
        if (rc == SQL_SUCCESS) {
            if (final_ind != nullptr) {
                *final_ind = ind;
            }
            break;
        }
        if (++calls >= 100000) {
            ADD_FAILURE() << "SQLGetData did not finish within the chunk limit";
            break;
        }
    }
    return value;
}

// Encodes UTF-16 code units as UTF-8 without <codecvt> (deprecated), so a
// fetched value can be compared against a plain string literal.
//
// Only a well-formed surrogate pair is combined; a lone surrogate is passed
// through as-is rather than repaired, so a genuinely malformed value is not
// silently cleaned up here.
//
// This says nothing about chunk boundaries: the units arrive already flattened,
// so a pair whose halves came from two SQLGetData calls is indistinguishable
// from one delivered whole -- and correctly so, because splitting a pair across
// calls is legal (SQL_C_WCHAR chunks in code units). Callers that need to see
// boundaries take the per-call counts from ReadWCharDataInChunksAsUtf8.
std::string Utf16ToUtf8(const std::u16string& units) {
    std::string out;
    for (size_t i = 0; i < units.size(); ++i) {
        char32_t cp = units[i];
        if (cp >= 0xD800 && cp <= 0xDBFF && i + 1 < units.size() && units[i + 1] >= 0xDC00 &&
            units[i + 1] <= 0xDFFF) {
            cp = 0x10000 + ((cp - 0xD800) << 10) + (units[i + 1] - 0xDC00);
            ++i;
        }
        if (cp < 0x80) {
            out.push_back(static_cast<char>(cp));
        } else if (cp < 0x800) {
            out.push_back(static_cast<char>(0xC0 | (cp >> 6)));
            out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
        } else if (cp < 0x10000) {
            out.push_back(static_cast<char>(0xE0 | (cp >> 12)));
            out.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
            out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
        } else {
            out.push_back(static_cast<char>(0xF0 | (cp >> 18)));
            out.push_back(static_cast<char>(0x80 | ((cp >> 12) & 0x3F)));
            out.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
            out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
        }
    }
    return out;
}

// Streams one SQL_C_WCHAR column across as many SQLGetData calls as it takes,
// using a small buffer, and returns the assembled value as UTF-8 so it can be
// compared against a plain string literal.
//
// Chunks are appended up to the terminator rather than by the indicator: on a
// transcoding path the indicator is SQL_NO_TOTAL (wire bytes are not delivered
// code units), so the terminator is the only length signal an application has.
//
// When `per_call_units` is given, it receives the code units delivered by each
// SQLGetData call, so a caller can assert on the chunk boundaries the assembled
// value hides.
std::string ReadWCharDataInChunksAsUtf8(SQLHSTMT stmt, SQLUSMALLINT col, size_t buf_bytes,
                                        std::vector<size_t>* per_call_units = nullptr) {
    std::u16string units;
    std::vector<SQLCHAR> buf(buf_bytes, 0);
    int guard = 0;
    while (true) {
        const size_t units_before = units.size();
        std::fill(buf.begin(), buf.end(), 0);
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt, col, SQL_C_WCHAR, buf.data(),
                                  static_cast<SQLLEN>(buf.size()), &ind);
        EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "SQLGetData failed rc=" << rc;
        if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
            break;
        }
        // The byte buffer is deliberately untyped -- that is the shape an ODBC
        // application passes -- so each code unit is copied out rather than read
        // through a SQLWCHAR* alias, which would be an unaligned load.
        for (size_t i = 0; i + sizeof(SQLWCHAR) <= buf_bytes; i += sizeof(SQLWCHAR)) {
            SQLWCHAR unit = 0;
            std::memcpy(&unit, buf.data() + i, sizeof(unit));
            if (unit == 0) {
                break;
            }
            units.push_back(static_cast<char16_t>(unit));
        }
        if (per_call_units != nullptr) {
            per_call_units->push_back(units.size() - units_before);
        }
        if (rc == SQL_SUCCESS) {
            break;
        }
        EXPECT_LT(++guard, 100000) << "PLP stream made no forward progress";
        if (guard >= 100000) {
            break;
        }
    }
    return Utf16ToUtf8(units);
}

// Fetches column `col` the way a driver-agnostic client library does when it
// sizes its buffer from SQLDescribeCol: describe first, compute
// `(ColumnSize + 1) * sizeof(SQLWCHAR)`, read into that, and fall back to
// streaming when the value did not fit.
//
// This is mssql-python's `SQLGetData_wrap` shape (ddbc_bindings.cpp, the
// SQL_WCHAR/SQL_WVARCHAR/SQL_WLONGVARCHAR branch), and it is the shape that
// AB#47506 broke: for any MAX / XML / computed-string column SQLDescribeCol
// reports ColumnSize 0, so the computed buffer is exactly 2 bytes -- room for
// the null terminator and no payload at all.
//
// Returns the assembled value as UTF-8. Sets `*first_rc` / `*first_ind` to the
// return code and indicator of that first sized read, which is where the
// regression showed up.
std::string FetchLikeDescribeColClient(SQLHSTMT stmt, SQLUSMALLINT col,
                                       SQLRETURN* first_rc = nullptr,
                                       SQLLEN* first_ind = nullptr) {
    // SQLTCHAR, not SQLWCHAR: the suite builds in the platform default TCHAR
    // mode, so SQLDescribeCol resolves to the narrow entry point here. Only the
    // column name is affected, and it is not used.
    SQLTCHAR name[256] = {};
    SQLSMALLINT name_len = 0, data_type = 0, dec_digits = 0, nullable = 0;
    SQLULEN column_size = 0;
    SQLRETURN rc =
        SQLDescribeCol(stmt, col, name, static_cast<SQLSMALLINT>(sizeof(name) / sizeof(SQLTCHAR)),
                       &name_len, &data_type, &column_size, &dec_digits, &nullable);
    EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO) << "SQLDescribeCol rc=" << rc;

    // A client cannot size a buffer from an unbounded column, so it asks for the
    // minimum and reads the indicator. buffer_length is in bytes.
    const size_t buf_units = static_cast<size_t>(column_size) + 1;
    std::vector<SQLWCHAR> buf(buf_units, 0);
    SQLLEN ind = 0;
    rc = SQLGetData(stmt, col, SQL_C_WCHAR, buf.data(),
                    static_cast<SQLLEN>(buf_units * sizeof(SQLWCHAR)), &ind);
    if (first_rc != nullptr) {
        *first_rc = rc;
    }
    if (first_ind != nullptr) {
        *first_ind = ind;
    }
    EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
        << "sized read rc=" << rc << " (buffer " << buf_units * sizeof(SQLWCHAR) << " bytes)";
    if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
        return "<error>";
    }
    if (ind == SQL_NULL_DATA) {
        return "<null>";
    }

    std::u16string units;
    if (rc == SQL_SUCCESS) {
        for (size_t i = 0; i < buf_units && buf[i] != 0; ++i) {
            units.push_back(static_cast<char16_t>(buf[i]));
        }
    } else {
        // Truncated: the indicator gave the length (or SQL_NO_TOTAL), so the
        // client re-reads the column through its streaming path. This only works
        // if the sized read left the value intact.
        return ReadWCharDataInChunksAsUtf8(stmt, col, 8192);
    }

    return Utf16ToUtf8(units);
}

}  // namespace

// ===================================================================
// Tests that don't need a server connection
// ===================================================================

TEST(GetDataTest, NullHandle) {
    SQLCHAR buf[16] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(SQL_NULL_HSTMT, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

// ===================================================================
// Tests that require a live SQL Server
// ===================================================================

class GetDataLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }

    SQLRETURN ExecDirect(const std::string& sql) {
        SqlTString s = ODBCTestUtils::ToSqlTStr(sql);
        return SQLExecDirect(stmt_, const_cast<SQLTCHAR*>(s.c_str()), SQL_NTS);
    }

    // Read one column as a narrow string via a single SQLGetData call.
    std::string GetChar(SQLUSMALLINT col, SQLRETURN* rc_out = nullptr,
                        SQLLEN* ind_out = nullptr) {
        SQLCHAR buf[512] = {0};
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, col, SQL_C_CHAR, buf, sizeof(buf), &ind);
        if (rc_out) {
            *rc_out = rc;
        }
        if (ind_out) {
            *ind_out = ind;
        }
        if (ind == SQL_NULL_DATA) {
            return std::string();
        }
        return std::string(reinterpret_cast<const char*>(buf));
    }
};

// Benefits-from-mock-tds: supply exact regular/PLP varchar and nvarchar
// metadata and payloads without relying on SQL Server casts.
ODBC_TEST_F_MODES(GetDataLiveTest, OdbcTemporalLiteralsFromCharacterColumns,
                  odbc_concurrency::kAllModes) {
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    for (const std::string type : {"varchar(64)", "nvarchar(64)", "varchar(max)", "nvarchar(max)"}) {
        for (bool bound : {false, true}) {
            SCOPED_TRACE(type);
            SCOPED_TRACE(bound);
            ASSERT_SQL_OK(ExecDirect(
                "SELECT CAST('2024/05/20' AS " + type + "), "
                "CAST('{d ''2024-05-20''}' AS " + type + "), "
                "CAST('{t ''12:34:56''}' AS " + type + "), "
                "CAST('{ts ''2024-05-20 12:34:56.123456789''}' AS " + type + ")"),
                SQL_HANDLE_STMT, stmt_);
            SQL_DATE_STRUCT slash_date = {}, escape_date = {};
            SQL_TIME_STRUCT time = {};
            SQL_TIMESTAMP_STRUCT timestamp = {};
            SQLLEN lengths[4] = {};
            const SQLSMALLINT targets[] = {
                SQL_C_TYPE_DATE, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP};
            SQLPOINTER buffers[] = {&slash_date, &escape_date, &time, &timestamp};
            const SQLLEN sizes[] = {
                sizeof(slash_date), sizeof(escape_date), sizeof(time), sizeof(timestamp)};
            if (bound) {
                for (SQLUSMALLINT column = 1; column <= 4; ++column) {
                    ASSERT_SQL_OK(SQLBindCol(stmt_, column, targets[column - 1], buffers[column - 1],
                                            sizes[column - 1], &lengths[column - 1]),
                                  SQL_HANDLE_STMT, stmt_);
                }
            }
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            if (!bound) {
                for (SQLUSMALLINT column = 1; column <= 4; ++column) {
                    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, column, targets[column - 1],
                                                     buffers[column - 1], sizes[column - 1],
                                                     &lengths[column - 1]));
                }
            }
            for (const auto& date : {slash_date, escape_date}) {
                EXPECT_EQ(2024, date.year);
                EXPECT_EQ(5, date.month);
                EXPECT_EQ(20, date.day);
            }
            EXPECT_EQ(12, time.hour);
            EXPECT_EQ(34, time.minute);
            EXPECT_EQ(56, time.second);
            EXPECT_EQ(2024, timestamp.year);
            EXPECT_EQ(5, timestamp.month);
            EXPECT_EQ(20, timestamp.day);
            EXPECT_EQ(12, timestamp.hour);
            EXPECT_EQ(34, timestamp.minute);
            EXPECT_EQ(56, timestamp.second);
            EXPECT_EQ(123456789u, timestamp.fraction);
            for (size_t column = 0; column < 4; ++column) {
                EXPECT_EQ(sizes[column], lengths[column]);
            }
            ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
        }
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedConversions, odbc_concurrency::kAllModes) {
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        SCOPED_TRACE(type);
        ASSERT_SQL_OK(ExecDirect(
            "SELECT CAST('42' AS " + std::string(type) + "), CAST('12.5' AS " + type +
            "), CAST('2026-09-22' AS " + type +
            "), CAST('2026-09-22 13:14:15.123' AS " + type + "), 99"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLLEN indicator = -99;
        SQLINTEGER integer = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &integer, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(42, integer);
        EXPECT_EQ(sizeof(integer), indicator);
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_SLONG, &integer, 0, &indicator));
        SQLDOUBLE floating = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_DOUBLE, &floating, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(12.5, floating);
        EXPECT_EQ(sizeof(floating), indicator);
        SQL_DATE_STRUCT date = {};
        ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_TYPE_DATE, &date, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(2026, date.year);
        EXPECT_EQ(9, date.month);
        EXPECT_EQ(22, date.day);
        EXPECT_EQ(sizeof(date), indicator);
        SQL_TIMESTAMP_STRUCT timestamp = {};
        ASSERT_SQL_OK(SQLGetData(stmt_, 4, SQL_C_TYPE_TIMESTAMP, &timestamp, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(2026, timestamp.year);
        EXPECT_EQ(9, timestamp.month);
        EXPECT_EQ(22, timestamp.day);
        EXPECT_EQ(13, timestamp.hour);
        EXPECT_EQ(14, timestamp.minute);
        EXPECT_EQ(15, timestamp.second);
        EXPECT_EQ(123000000u, timestamp.fraction);
        EXPECT_EQ(sizeof(timestamp), indicator);
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 5, SQL_C_SLONG, &integer, 0, &indicator));
        EXPECT_EQ(99, integer);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedDiagnosticsAndFollowingRows,
                  odbc_concurrency::kAllModes) {
    struct Case {
        const char* literal;
        SQLRETURN result;
        const char* state;
        SQLINTEGER value;
    };
    const Case cases[] = {
        {"42.5", SQL_SUCCESS_WITH_INFO, "01S07", 42},
        {"42.000", SQL_SUCCESS, "", 42},
        {"not-a-number", SQL_ERROR, "22018", -99},
        {"2147483648", SQL_ERROR, "22003", -99},
    };
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        for (const auto& test : cases) {
            SCOPED_TRACE(type);
            SCOPED_TRACE(test.literal);
            ASSERT_SQL_OK(ExecDirect(
                "SELECT CAST('" + std::string(test.literal) + "' AS " + type +
                "), 99 UNION ALL SELECT CAST('7' AS " + type + "), 100"),
                SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLINTEGER value = -99;
            SQLLEN indicator = -99;
            EXPECT_EQ(test.result, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ(test.state, StmtDiagState());
            if (test.result != SQL_ERROR) {
                EXPECT_EQ(test.value, value);
                EXPECT_EQ(sizeof(value), indicator);
            }
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ(99, value);
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ(7, value);
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ(100, value);
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

// Not /SharedDbc: every busy error restarts this long, many-statement body, so with
// eight workers on one connection the Debug driver starved at 8 x 20 (the release
// driver and msodbcsql finish it).
ODBC_TEST_F(GetDataLiveTest, EmptyTextTypedConversionsLeaveOutputUntouched) {
    for (const char* type : {"varchar(max)", "nvarchar(max)", "varchar(32)", "nvarchar(32)"}) {
        for (SQLSMALLINT target : {SQL_C_SLONG, SQL_C_SBIGINT, SQL_C_UBIGINT, SQL_C_SSHORT,
                                  SQL_C_USHORT, SQL_C_STINYINT, SQL_C_UTINYINT, SQL_C_BIT,
                                  SQL_C_FLOAT, SQL_C_DOUBLE, SQL_C_GUID, SQL_C_TYPE_DATE,
                                  SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP}) {
            for (bool bound : {false, true}) {
                SCOPED_TRACE(type);
                SCOPED_TRACE(target);
                SCOPED_TRACE(bound);
                ASSERT_SQL_OK(ExecDirect("SELECT CAST('' AS " + std::string(type) + "), 99"),
                              SQL_HANDLE_STMT, stmt_);
                std::vector<SQLCHAR> bytes(32, 0xCC);
                const auto expected = bytes;
                SQLLEN indicator = -99;
                if (bound) {
                    ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, target, bytes.data(), 0, &indicator));
                }
                const bool temporal = target == SQL_C_TYPE_DATE || target == SQL_C_TYPE_TIME ||
                                      target == SQL_C_TYPE_TIMESTAMP;
                SQLRETURN result = SQLFetch(stmt_);
                if (!bound) {
                    ASSERT_EQ(SQL_SUCCESS, result);
                    result = SQLGetData(stmt_, 1, target, bytes.data(), 0, &indicator);
                }
                EXPECT_EQ(temporal ? SQL_ERROR : SQL_SUCCESS, result);
                EXPECT_EQ(temporal ? "22018" : "", StmtDiagState());
                EXPECT_EQ(expected, bytes);
                if (!temporal) {
                    EXPECT_EQ(0, indicator);
                }
                ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
                ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
            }
        }
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedNullsAndChunkBoundaries, odbc_concurrency::kAllModes) {
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        SCOPED_TRACE(type);
        ASSERT_SQL_OK(ExecDirect("SELECT CAST(NULL AS " + std::string(type) + "), 99"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLINTEGER value = -99;
        SQLLEN indicator = -99;
        EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(SQL_NULL_DATA, indicator);
        EXPECT_EQ(-99, value);
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));

        for (int length : {255, 256, 257, 511}) {
            SCOPED_TRACE(length);
            ASSERT_SQL_OK(ExecDirect(
                "SELECT REPLICATE(CAST('0' AS " + std::string(type) + "), " +
                std::to_string(length - 1) + ") + '1', 99"), SQL_HANDLE_STMT, stmt_);
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(1, value);
            EXPECT_EQ(sizeof(value), indicator);
            EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
            EXPECT_EQ(99, value);
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedAfterCharacterProbeOrRead, odbc_concurrency::kAllModes) {
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        for (SQLSMALLINT target : {SQL_C_CHAR, SQL_C_WCHAR}) {
            for (bool probe : {false, true}) {
                SCOPED_TRACE(type);
                SCOPED_TRACE(target);
                SCOPED_TRACE(probe);
                ASSERT_SQL_OK(ExecDirect("SELECT CAST('142' AS " + std::string(type) + "), 99"),
                              SQL_HANDLE_STMT, stmt_);
                ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                SQLCHAR buffer[4] = {};
                SQLLEN indicator = -99;
                const SQLLEN size = target == SQL_C_CHAR ? 1 : sizeof(SQLWCHAR);
                EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(
                    stmt_, 1, target, buffer, probe ? size : 2 * size, &indicator));
                SQLINTEGER value = -99;
                EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
                EXPECT_EQ(probe ? 142 : 42, value);
                EXPECT_EQ(sizeof(value), indicator);
                EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
                EXPECT_EQ(99, value);
                ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            }
        }
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedAfterConsumingOversizedCharacterPrefix,
                  odbc_concurrency::kAllModes) {
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    for (bool unicode : {false, true}) {
        const std::string type = unicode ? "nvarchar(max)" : "varchar(max)";
        SCOPED_TRACE(type);
        constexpr size_t prefixLength = 1048577;
        ASSERT_SQL_OK(ExecDirect(
            "SELECT REPLICATE(CAST('x' AS " + type + "), " +
            std::to_string(prefixLength) + ") + '42', 99"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        const size_t unitSize = unicode ? sizeof(SQLWCHAR) : sizeof(SQLCHAR);
        std::vector<SQLCHAR> prefix((prefixLength + 1) * unitSize, 0xCC);
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, unicode ? SQL_C_WCHAR : SQL_C_CHAR,
                             prefix.data(), static_cast<SQLLEN>(prefix.size()), &indicator));
        EXPECT_EQ("01004", StmtDiagState());
        SQLINTEGER value = -99;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(42, value);
        EXPECT_EQ(sizeof(value), indicator);
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(99, value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedOversizedValueIsRefusedAndDrained,
                  odbc_concurrency::kAllModes) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool reference = target && std::string(target) == "msodbcsql";
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        SCOPED_TRACE(type);
        ASSERT_SQL_OK(ExecDirect(
            "SELECT REPLICATE(CAST('0' AS " + std::string(type) + "), 1048576) + '1', 99"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLINTEGER value = -99;
        SQLLEN indicator = -99;
        EXPECT_EQ(reference ? SQL_SUCCESS_WITH_INFO : SQL_ERROR,
                  SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(reference ? "01004" : "HYC00", StmtDiagState());
        EXPECT_EQ(reference ? 0 : -99, value);
        EXPECT_EQ(reference ? static_cast<SQLLEN>(sizeof(value)) : -99, indicator);
        EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(99, value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

// Benefits-from-mock-tds: typed_plp_drained_errors_release_the_connection also
// checks the internal busy claim, which a Driver Manager test cannot inspect.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpTypedOversizedOnlyColumnReleasesConnection,
                  odbc_concurrency::kAllModes) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool reference = target && std::string(target) == "msodbcsql";
    SQLCHAR version[32] = {};
    ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                  SQL_HANDLE_DBC, dbc_);
    RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    for (const char* type : {"varchar(max)", "nvarchar(max)"}) {
        SCOPED_TRACE(type);
        ASSERT_SQL_OK(ExecDirect(
            "SELECT REPLICATE(CAST('0' AS " + std::string(type) + "), 1048576) + '1'"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLINTEGER value = -99;
        SQLLEN indicator = -99;
        EXPECT_EQ(reference ? SQL_SUCCESS_WITH_INFO : SQL_ERROR,
                  SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(reference ? "01004" : "HYC00", StmtDiagState());
        EXPECT_EQ(reference ? 0 : -99, value);
        EXPECT_EQ(reference ? static_cast<SQLLEN>(sizeof(value)) : -99, indicator);
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_SLONG, &value, 0, &indicator));

        SQLHSTMT next = AllocStmt();
        ASSERT_NE(nullptr, next);
        auto query = ODBCTestUtils::ToSqlTStr("SELECT 7");
        ASSERT_SQL_OK(SQLExecDirect(next, const_cast<SQLTCHAR*>(query.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, next);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(next));
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(next, 1, SQL_C_SLONG, &value, 0, &indicator));
        EXPECT_EQ(7, value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(next));
        FreeStmt(next);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

class GetDataUtf16Test : public GetDataLiveTest {
protected:
    void SetUp() override {
        ASSERT_NO_FATAL_FAILURE(GetDataLiveTest::SetUp());
        // Not IsSkipped(): concurrent modes run SetUp on workers, where it reads
        // the shared TestResult unlocked and misses the worker's captured skip.
        if (!ODBCTestConfig::Instance().HasConnection()) {
            return;
        }
        SQLCHAR version[32] = {};
        ASSERT_SQL_OK(SQLGetInfoA(dbc_, SQL_DRIVER_VER, version, sizeof(version), nullptr),
                      SQL_HANDLE_DBC, dbc_);
        RecordProperty("driver_version", reinterpret_cast<const char*>(version));
    }

    void CheckIssue627Collation(SQLSMALLINT target, bool server_extensions = false) {
        struct Case {
            const char* collation;
            SQLINTEGER codepage;
            SQLINTEGER sort_id;
            const char* hex;
            std::vector<SQLCHAR> utf8;
            SQLWCHAR wide;
        };
        const Case cases[] = {
            {"SQL_Latin1_General_CP437_CI_AS", 437, 32, "0x82", {0xC3, 0xA9}, 0x00E9},
            {"SQL_Latin1_General_CP437_CI_AS", 437, 32, "0x9B", {0xC2, 0xA2}, 0x00A2},
            {"SQL_Latin1_General_CP850_CI_AS", 850, 42, "0x9B", {0xC3, 0xB8}, 0x00F8},
            {"SQL_Latin1_General_CP1250_CS_AS", 1250, 81, "0xA3", {0xC5, 0x81}, 0x0141},
            {"SQL_Latin1_General_CP1251_CS_AS", 1251, 105, "0xC6", {0xD0, 0x96}, 0x0416},
            {"SQL_Latin1_General_CP1253_CS_AS", 1253, 113, "0xC1", {0xCE, 0x91}, 0x0391},
            {"SQL_AltDiction2_CP1253_CS_AS", 1253, 122, "0xC1", {0xCE, 0x91}, 0x0391},
            {"SQL_Latin1_General_CP1254_CI_AS", 1254, 130, "0xD0", {0xC4, 0x9E}, 0x011E},
            {"SQL_Latin1_General_CP1255_CS_AS", 1255, 137, "0xE0", {0xD7, 0x90}, 0x05D0},
            {"SQL_Latin1_General_CP1256_CS_AS", 1256, 145, "0xC7", {0xD8, 0xA7}, 0x0627},
            {"SQL_Latin1_General_CP1257_CS_AS", 1257, 153, "0xC0", {0xC4, 0x84}, 0x0104},
            {"SQL_Danish_Pref_CP1_CI_AS", 1252, 183, "0xE9", {0xC3, 0xA9}, 0x00E9},
            {"SQL_EBCDIC037_CP1_CS_AS", 1252, 210, "0xE9", {0xC3, 0xA9}, 0x00E9},
            {"SQL_EBCDIC297_CP1_CS_AS", 1252, 217, "0xE9", {0xC3, 0xA9}, 0x00E9},
            {"Latin1_General_100_CI_AS", 1252, 0, "0x80", {0xE2, 0x82, 0xAC}, 0x20AC},
            {"Latin1_General_100_BIN2_UTF8", 65001, 0, "0xE282AC",
             {0xE2, 0x82, 0xAC}, 0x20AC},
        };
        struct Shape {
            const char* type;
            const char* projection;
        };
        const Shape shapes[] = {
            {"varchar(3)", "v"},
            {"varchar(max)", "v"},
            {"varchar(3)", "v,1,2,3,4,5,6,7"},
            {"varchar(max)", "v,1,2,3,4,5,6,7"},
            {"varchar(3)", "CAST(v AS sql_variant)"},
        };
        for (const auto& test : cases) {
            const bool extension = test.sort_id == 122 || test.sort_id >= 210;
            if (extension != server_extensions) {
                continue;
            }
            SCOPED_TRACE(test.collation);
            SCOPED_TRACE(test.hex);
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                "SELECT CONVERT(int, COLLATIONPROPERTY('" + std::string(test.collation) +
                "', 'CodePage')), CONVERT(int, SUBSTRING(CONVERT(varbinary(5), "
                "COLLATIONPROPERTY('" + test.collation + "', 'TDSCollation')), 5, 1))"));
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLINTEGER codepage = 0;
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &codepage,
                                              sizeof(codepage), nullptr));
            ASSERT_EQ(test.codepage, codepage);
            SQLINTEGER sort_id = -1;
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &sort_id,
                                              sizeof(sort_id), nullptr));
            ASSERT_EQ(test.sort_id, sort_id);
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));

            for (const auto& shape : shapes) {
                SCOPED_TRACE(shape.type);
                SCOPED_TRACE(shape.projection);
                for (bool bound : {false, true}) {
                    SCOPED_TRACE(bound);
                    // Inserting binary into the declared column avoids a server-side
                    // transcode from the database default collation.
                    ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                        "SET NOCOUNT ON; DECLARE @t TABLE(v " + std::string(shape.type) +
                        " COLLATE " + test.collation + "); INSERT @t VALUES(" + test.hex +
                        "); SELECT " + shape.projection + " FROM @t"));
                    std::vector<SQLCHAR> bytes(65, 0xCC);
                    auto expected = bytes;
                    const auto native = target == SQL_C_CHAR
                        ? ODBCTestUtils::Utf8ToNativeClient(
                              std::string(test.utf8.begin(), test.utf8.end()))
                        : std::string{};
                    const SQLLEN length = target == SQL_C_CHAR
                        ? static_cast<SQLLEN>(native.size()) : sizeof(SQLWCHAR);
                    if (target == SQL_C_CHAR) {
                        std::copy(native.begin(), native.end(), expected.begin());
                        expected[length] = 0;
                    } else {
                        const SQLWCHAR units[] = {test.wide, 0};
                        std::memcpy(expected.data(), units, sizeof(units));
                    }
                    SQLLEN indicator = -99;
                    if (bound) {
                        ASSERT_EQ(SQL_SUCCESS, SQLBindCol(
                            stmt_, 1, target, bytes.data(), 64, &indicator));
                    }
                    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                    if (!bound) {
                        EXPECT_EQ(SQL_SUCCESS, SQLGetData(
                            stmt_, 1, target, bytes.data(), 64, &indicator));
                    }
                    EXPECT_EQ("", StmtDiagState());
                    EXPECT_EQ(length, indicator);
                    const size_t written = length + (target == SQL_C_WCHAR ? sizeof(SQLWCHAR) : 1);
                    EXPECT_TRUE(std::equal(expected.begin(), expected.begin() + written, bytes.begin()));
                    EXPECT_EQ(0xCC, bytes.back());
                    ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
                    ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
                }
            }
        }
    }

    void CheckIssue627EuroIndicator(bool bound) {
        const auto native = ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC");
        const std::vector<SQLCHAR> euro(native.begin(), native.end());
        for (const char* type : {"varchar(1)", "varchar(max)"}) {
            SCOPED_TRACE(type);
            for (const char* projection : {"v", "v,1,2,3,4,5,6,7"}) {
                SCOPED_TRACE(projection);
                for (SQLLEN capacity : {2, 3, 4}) {
                    SCOPED_TRACE(capacity);
                    ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                        "SET NOCOUNT ON; DECLARE @t TABLE(v " + std::string(type) +
                        " COLLATE SQL_Latin1_General_CP1_CI_AS); "
                        "INSERT @t VALUES(0x80); SELECT " + projection + " FROM @t"));
                    std::vector<SQLCHAR> bytes(capacity + 1, 0xCC);
                    SQLLEN indicator = -99;
                    if (bound) {
                        ASSERT_EQ(SQL_SUCCESS, SQLBindCol(
                            stmt_, 1, SQL_C_CHAR, bytes.data(), capacity, &indicator));
                    }
                    SQLRETURN rc = SQLFetch(stmt_);
                    if (!bound) {
                        ASSERT_EQ(SQL_SUCCESS, rc);
                        rc = SQLGetData(stmt_, 1, SQL_C_CHAR, bytes.data(), capacity, &indicator);
                    }
                    const size_t delivered = (std::min)(euro.size(), static_cast<size_t>(capacity - 1));
                    const bool truncated = delivered < euro.size();
                    EXPECT_EQ(truncated ? SQL_SUCCESS_WITH_INFO : SQL_SUCCESS, rc);
                    EXPECT_EQ(truncated ? "01004" : "", StmtDiagState());
                    EXPECT_EQ(static_cast<SQLLEN>(euro.size()), indicator);
                    EXPECT_EQ(0xCC, bytes.back());
                    if (!bound || !truncated) {
                        auto expected = std::vector<SQLCHAR>(capacity + 1, 0xCC);
                        std::copy_n(euro.begin(), delivered, expected.begin());
                        expected[delivered] = 0;
                        EXPECT_EQ(expected, bytes);
                    } else {
                        // Bound truncation intentionally keeps whole characters in
                        // Rust; retail can split a character. Both must terminate.
                        EXPECT_NE(bytes.begin() + capacity,
                                  std::find(bytes.begin(), bytes.begin() + capacity, 0));
                    }
                    if (!bound && truncated) {
                        bytes.assign(5, 0xCC);
                        EXPECT_EQ(SQL_SUCCESS, SQLGetData(
                            stmt_, 1, SQL_C_CHAR, bytes.data(), 4, &indicator));
                        EXPECT_EQ("", StmtDiagState());
                        const SQLLEN remaining = static_cast<SQLLEN>(euro.size() - delivered);
                        EXPECT_EQ(remaining, indicator);
                        auto expected = std::vector<SQLCHAR>(5, 0xCC);
                        std::copy(euro.begin() + capacity - 1, euro.end(), expected.begin());
                        expected[remaining] = 0;
                        EXPECT_EQ(expected, bytes);
                    }
                    ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
                    ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
                }
            }
        }
    }

    void CheckVarcharBomCollation(bool utf8) {
        struct Value {
            const char* hex;
            std::vector<SQLCHAR> bytes;
            std::vector<SQLWCHAR> units;
        };
        const std::vector<Value> values = {
            {"0xEFBBBF41", {0xEF, 0xBB, 0xBF, 0x41},
                utf8 ? std::vector<SQLWCHAR>{0xFEFF, 0x0041}
                     : std::vector<SQLWCHAR>{0x00EF, 0x00BB, 0x00BF, 0x0041}},
            {"0x414243", {0x41, 0x42, 0x43}, {0x0041, 0x0042, 0x0043}},
            utf8 ? Value{"0x41C3A942", {0x41, 0xC3, 0xA9, 0x42}, {0x0041, 0x00E9, 0x0042}}
                 : Value{"0x41E942", {0x41, 0xE9, 0x42}, {0x0041, 0x00E9, 0x0042}},
        };
        const std::string collation = utf8 ? "Latin1_General_100_BIN2_UTF8"
                                          : "Latin1_General_100_CI_AS";
        for (const char* type : {"varchar(32)", "varchar(max)"}) {
            SCOPED_TRACE(type);
            for (const auto& value : values) {
                SCOPED_TRACE(value.hex);
                for (bool bound : {false, true}) {
                    SCOPED_TRACE(bound);
                    const size_t capacity = value.units.size() + 1;
                    std::vector<SQLWCHAR> wide(capacity + 2, 0xCCCC);
                    SQLLEN wide_indicator = -99;
                    const SQLLEN capacity_bytes = static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR));
                    if (bound) {
                        ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, SQL_C_WCHAR, wide.data() + 1,
                                                         capacity_bytes, &wide_indicator));
                    }
                    ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                        "SET NOCOUNT ON; DECLARE @t TABLE(v " + std::string(type) +
                        " COLLATE " + collation + "); INSERT @t VALUES(" + value.hex +
                        "); SELECT v,v FROM @t"));
                    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                    std::vector<SQLCHAR> binary(value.bytes.size() + 2, 0xCC);
                    SQLLEN binary_indicator = -99;
                    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, bound ? 2 : 1, SQL_C_BINARY,
                        binary.data() + 1, static_cast<SQLLEN>(value.bytes.size()), &binary_indicator));
                    EXPECT_EQ(static_cast<SQLLEN>(value.bytes.size()), binary_indicator);
                    EXPECT_TRUE(std::equal(value.bytes.begin(), value.bytes.end(), binary.begin() + 1));
                    EXPECT_EQ(0xCC, binary.front());
                    EXPECT_EQ(0xCC, binary.back());
                    if (!bound) {
                        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_WCHAR, wide.data() + 1,
                                                         capacity_bytes, &wide_indicator));
                    }
                    EXPECT_EQ(static_cast<SQLLEN>(value.units.size() * sizeof(SQLWCHAR)), wide_indicator);
                    EXPECT_TRUE(std::equal(value.units.begin(), value.units.end(), wide.begin() + 1));
                    EXPECT_EQ(0, wide[capacity]);
                    EXPECT_EQ(0xCCCC, wide.front());
                    EXPECT_EQ(0xCCCC, wide.back());
                    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
                    ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
                    ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
                }
            }
        }
    }
};

ODBC_TEST_F(GetDataUtf16Test, Issue627SqlSortIdControlsCharDecoding) {
    CheckIssue627Collation(SQL_C_CHAR);
}

ODBC_TEST_F(GetDataUtf16Test, Issue627SqlSortIdControlsWcharDecoding) {
    CheckIssue627Collation(SQL_C_WCHAR);
}

// tdssort.h omits IDs 122 and 210..217, which SQL Server 2022 emits. Retail
// 18.6.2.1-1 (SQL_DRIVER_VER 18.06.0002), Linux C.UTF-8, fails the CHAR/WCHAR
// payload assertions for these cases. Rust exceeds that coverage by using the
// server's CodePage; the common sort-ID matrix above still runs on both legs.
ODBC_TEST_F(GetDataUtf16Test, Issue627SqlServerExtendedSortIdsCharDecoding) {
    SKIP_IF_COMPARING_MSODBCSQL();
    CheckIssue627Collation(SQL_C_CHAR, true);
}

ODBC_TEST_F(GetDataUtf16Test, Issue627SqlServerExtendedSortIdsWcharDecoding) {
    SKIP_IF_COMPARING_MSODBCSQL();
    CheckIssue627Collation(SQL_C_WCHAR, true);
}

ODBC_TEST_F(GetDataUtf16Test, Issue627FittingMaxCharReadCompletesImmediately) {
    struct Case {
        const char* type;
        const char* hex;
        std::vector<SQLCHAR> expected;
        SQLLEN length;
    };
    const Case cases[] = {
        {"varchar(max)", "0x6162", {0x61, 0x62, 0, 0xCC, 0xCC}, 2},
        {"nvarchar(max)", "0x610062006300", {0x61, 0x62, 0x63, 0, 0xCC}, 3},
        {"varchar(10)", "0x6162", {0x61, 0x62, 0, 0xCC, 0xCC}, 2},
        {"nvarchar(10)", "0x610062006300", {0x61, 0x62, 0x63, 0, 0xCC}, 3},
    };
    for (const auto& test : cases) {
        SCOPED_TRACE(test.type);
        for (bool bound : {false, true}) {
            SCOPED_TRACE(bound);
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                "SET NOCOUNT ON; DECLARE @t TABLE(v " + std::string(test.type) +
                " COLLATE SQL_Latin1_General_CP1_CI_AS); INSERT @t VALUES(" +
                test.hex + "); SELECT v FROM @t"));
            std::vector<SQLCHAR> bytes(5, 0xCC);
            SQLLEN indicator = -99;
            if (bound) {
                ASSERT_EQ(SQL_SUCCESS, SQLBindCol(
                    stmt_, 1, SQL_C_CHAR, bytes.data(), 4, &indicator));
            }
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            if (!bound) {
                EXPECT_EQ(SQL_SUCCESS, SQLGetData(
                    stmt_, 1, SQL_C_CHAR, bytes.data(), 4, &indicator));
            }
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(test.length, indicator);
            EXPECT_EQ(test.expected, bytes);
            if (!bound) {
                EXPECT_EQ(SQL_NO_DATA, SQLGetData(
                    stmt_, 1, SQL_C_CHAR, bytes.data(), 4, &indicator));
            }
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
        }
    }
}

TEST(NativeClientEncodingTest, ConvertsValidUtf8AndPreservesEmbeddedNul) {
    EXPECT_EQ("", ODBCTestUtils::Utf8ToNativeClient(""));
    const bool utf32 = ODBCTestUtils::Utf8ToNativeClient("A") == std::string("A\0\0\0", 4);
    EXPECT_EQ(utf32 ? std::string("A\0\0\0S\0\0\0C\0\0\0I\0\0\0I\0\0\0", 20) : "ASCII",
              ODBCTestUtils::Utf8ToNativeClient("ASCII"));
    EXPECT_EQ(utf32 ? std::string("A\0\0\0\0\0\0\0B\0\0\0", 12) : std::string("A\0B", 3),
              ODBCTestUtils::Utf8ToNativeClient(std::string("A\0B", 3)));
    EXPECT_THROW(ODBCTestUtils::Utf8ToNativeClient("\xC3"), std::runtime_error);
    EXPECT_THROW(ODBCTestUtils::Utf8ToNativeClient("\xED\xA0\x80"), std::runtime_error);
#ifdef _WIN32
    if (GetACP() == 1252) {
        EXPECT_EQ(std::string("caf\xE9 \x80"),
                  ODBCTestUtils::Utf8ToNativeClient("caf\xC3\xA9 \xE2\x82\xAC"));
    }
#endif
}

TEST(NativeClientEncodingTest, ChunkLengthExcludesInitializedPaddingButPreservesNuls) {
    const std::vector<SQLCHAR> padded = {'A', 0, 'B', 0, 0, 0, 0, 0};
    EXPECT_EQ(4u, CharChunkWrittenLength(padded.data(), padded.size(), SQL_SUCCESS, 3));
    const std::vector<SQLCHAR> utf32 = {'A', 0, 0, 0, 0, 0xCC, 0xCC};
    EXPECT_EQ(5u, CharChunkWrittenLength(utf32.data(), utf32.size(), SQL_SUCCESS, 4));
    EXPECT_EQ(5u, CharChunkWrittenLength(utf32.data(), utf32.size(), SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL));
    EXPECT_EQ(5u, CharChunkWrittenLength(utf32.data(), utf32.size(), SQL_SUCCESS_WITH_INFO, 40));
    const SQLCHAR guarded_zero[] = {0xCC, 0, 0, 0xCC};
    EXPECT_EQ(2u, CharChunkWrittenLength(guarded_zero + 1, 2, SQL_SUCCESS_WITH_INFO, SQL_NO_TOTAL));
    EXPECT_EQ(2u, CharChunkWrittenLength(guarded_zero + 1, 2, SQL_SUCCESS, 1));
}

// AB#47564: the bytes a narrow client (including mssql-python) receives are
// native client bytes, independent of the server/column collation. No opt-in.
ODBC_TEST_F(GetDataUtf16Test, NativeClientCharDefaultsAcrossCollationsAndChunks) {
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("caf\xC3\xA9 \xE2\x82\xAC \xC3\xB1");
    ASSERT_FALSE(expected.empty());
#ifdef _WIN32
    RecordProperty("client_acp", static_cast<int>(GetACP()));
    if (GetACP() == 1252) {
        EXPECT_EQ(std::string("caf\xE9 \x80 \xF1"), expected);
    }
#endif
    for (const char* type : {"varchar(64)", "varchar(max)", "nvarchar(64)", "nvarchar(max)"}) {
        for (const char* collation : {"SQL_Latin1_General_CP1_CI_AS",
                                     "Latin1_General_100_CI_AS_SC_UTF8"}) {
            for (const size_t capacity : {size_t{2}, size_t{3}, size_t{7}, expected.size() + 1}) {
                SCOPED_TRACE(::testing::Message() << type << " " << collation << " capacity=" << capacity);
                ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                    "SELECT CAST((N'caf' + NCHAR(0xE9) + N' ' + NCHAR(0x20AC) + N' ' + NCHAR(0xF1)) "
                    "COLLATE " + std::string(collation) + " AS " + type + "), 42"));
                ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));

                // Terminator-only probes must not consume the value.
                SQLCHAR probe[] = {0xCC, 0xCC, 0xCC};
                SQLLEN indicator = -99;
                for (int attempt = 0; attempt < 2; ++attempt) {
                    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                              SQLGetData(stmt_, 1, SQL_C_CHAR, probe + 1, 1, &indicator));
                    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
                    EXPECT_TRUE(indicator > 0 || indicator == SQL_NO_TOTAL);
                    EXPECT_EQ(0, probe[1]);
                    EXPECT_EQ(0xCC, probe[0]);
                    EXPECT_EQ(0xCC, probe[2]);
                }

                std::string actual;
                bool complete = false;
                for (size_t call = 0; call <= expected.size(); ++call) {
                    std::vector<SQLCHAR> bytes(capacity + 2, 0xCC);
                    const SQLRETURN rc = SQLGetData(
                        stmt_, 1, SQL_C_CHAR, bytes.data() + 1,
                        static_cast<SQLLEN>(capacity), &indicator);
                    ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
                        << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
                    const size_t written = CharChunkWrittenLength(
                        bytes.data() + 1, capacity, rc, indicator);
                    ASSERT_GT(written, 0u) << "missing terminator";
                    ASSERT_EQ(0, bytes[written]) << "missing terminator";
                    const size_t delivered = written - 1;
                    EXPECT_EQ(0xCC, bytes.front());
                    EXPECT_EQ(0xCC, bytes.back());
                    actual.append(reinterpret_cast<const char*>(bytes.data() + 1), delivered);
                    if (rc == SQL_SUCCESS) {
                        EXPECT_EQ(static_cast<SQLLEN>(delivered), indicator);
                        EXPECT_EQ("", StmtDiagState());
                        complete = true;
                        break;
                    }
                    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
                    EXPECT_TRUE(indicator == SQL_NO_TOTAL || indicator >= static_cast<SQLLEN>(delivered));
                    ASSERT_GT(delivered, 0u) << "tiny buffer made no forward progress";
                    ASSERT_LE(actual.size(), expected.size());
                }
                ASSERT_TRUE(complete) << "bounded chunk loop did not finish";
                EXPECT_EQ(expected, actual);
                SQLCHAR exhausted[2] = {0xCC, 0xCC};
                EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_CHAR,
                                                 exhausted, sizeof(exhausted), &indicator));
                EXPECT_EQ(0xCC, exhausted[0]);
                SQLINTEGER following = -1;
                ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG,
                                                  &following, sizeof(following), &indicator));
                EXPECT_EQ(42, following);
                EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
                ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            }
        }
    }
}

// Measured with native Windows DLL 18.6.1.1 (FileVersion 2018.0186.0001.01):
// fitting lossy reads stay SQL_SUCCESS even with WARN_ON_CP_ERROR enabled.
// sqlcdata.h:1210-1217 bypasses the wError block that posts loss at 1311-1312.
ODBC_TEST_F(GetDataUtf16Test, NativeClientCharLossFitsWithoutWarning) {
#ifdef _WIN32
    RecordProperty("client_acp", static_cast<int>(GetACP()));
#endif
    bool substituted = false;
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("\xF0\x9F\x98\x80", &substituted);
    if (!substituted) {
        GTEST_SKIP() << "native client encoding represents the test character without loss";
    }
    SQLUINTEGER setting = 99;
    ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttr(dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                                             &setting, sizeof(setting), nullptr));
    ASSERT_EQ(0u, setting);
    for (const bool warn : {false, true, false}) {
        // First iteration deliberately uses the untouched connection default.
        if (setting != static_cast<SQLUINTEGER>(warn)) {
            ASSERT_EQ(SQL_SUCCESS, SQLSetConnectAttr(
                dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                reinterpret_cast<SQLPOINTER>(static_cast<uintptr_t>(warn)), 0));
        }
        ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttr(dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                                                 &setting, sizeof(setting), nullptr));
        ASSERT_EQ(static_cast<SQLUINTEGER>(warn), setting);
        for (const char* type : {"nvarchar(32)", "nvarchar(max)", "varchar(32)", "varchar(max)"}) {
            SCOPED_TRACE(::testing::Message() << type << " warn=" << warn);
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                "SELECT CAST((NCHAR(0xD83D) + NCHAR(0xDE00)) COLLATE "
                "Latin1_General_100_CI_AS_SC_UTF8 AS " + std::string(type) + "), N'ok'"));
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLCHAR output[32] = {};
            SQLLEN indicator = -99;
            EXPECT_EQ(SQL_SUCCESS,
                      SQLGetData(stmt_, 1, SQL_C_CHAR, output, sizeof(output), &indicator));
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(expected, std::string(reinterpret_cast<const char*>(output), expected.size()));
            EXPECT_EQ(static_cast<SQLLEN>(expected.size()), indicator);
            SQLWCHAR following[3] = {};
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_WCHAR,
                                              following, sizeof(following), &indicator));
            EXPECT_EQ('o', following[0]);
            EXPECT_EQ('k', following[1]);
            EXPECT_EQ(0, following[2]);
            EXPECT_EQ("", StmtDiagState());
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

// With native Windows ACP substitution the emoji is "??". A two-byte buffer
// delivers one byte plus NUL, entering InternalGetColData's wError branch.
ODBC_TEST_F(GetDataUtf16Test, NativeClientCharLossTruncationHonorsWarningFlag) {
#ifdef _WIN32
    RecordProperty("client_acp", static_cast<int>(GetACP()));
#endif
    bool substituted = false;
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("\xF0\x9F\x98\x80", &substituted);
    if (!substituted || expected.size() < 2) {
        GTEST_SKIP() << "requires lossy native output spanning at least two bytes";
    }
    for (const bool warn : {false, true}) {
        ASSERT_EQ(SQL_SUCCESS, SQLSetConnectAttr(
            dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
            reinterpret_cast<SQLPOINTER>(static_cast<uintptr_t>(warn)), 0));
        SQLUINTEGER setting = 99;
        ASSERT_EQ(SQL_SUCCESS, SQLGetConnectAttr(dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                                                 &setting, sizeof(setting), nullptr));
        ASSERT_EQ(static_cast<SQLUINTEGER>(warn), setting);
        for (const char* type : {"nvarchar(32)", "nvarchar(max)", "varchar(32)", "varchar(max)"}) {
            SCOPED_TRACE(::testing::Message() << type << " warn=" << warn);
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                "SELECT CAST((NCHAR(0xD83D) + NCHAR(0xDE00)) COLLATE "
                "Latin1_General_100_CI_AS_SC_UTF8 AS " + std::string(type) + "), 42"));
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLCHAR output[] = {0xCC, 0xCC, 0xCC, 0xCC};
            SQLLEN indicator = -99;
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                      SQLGetData(stmt_, 1, SQL_C_CHAR, output + 1, 2, &indicator));
            EXPECT_TRUE(ODBCTestUtils::HasDiagState(SQL_HANDLE_STMT, stmt_, "01004"));
            EXPECT_EQ(warn, ODBCTestUtils::HasDiagState(SQL_HANDLE_STMT, stmt_, "01000"));
            EXPECT_EQ(static_cast<SQLCHAR>(expected[0]), output[1]);
            EXPECT_EQ(0, output[2]);
            EXPECT_EQ(0xCC, output[0]);
            EXPECT_EQ(0xCC, output[3]);
            EXPECT_TRUE(indicator == SQL_NO_TOTAL || indicator >= 2);

            SQLCHAR rest[32] = {};
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_CHAR, rest, sizeof(rest), &indicator));
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(expected.substr(1), std::string(reinterpret_cast<const char*>(rest), expected.size() - 1));
            EXPECT_EQ(static_cast<SQLLEN>(expected.size() - 1), indicator);
            EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_CHAR, rest, sizeof(rest), &indicator));
            SQLINTEGER following = -1;
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG,
                                              &following, sizeof(following), &indicator));
            EXPECT_EQ(42, following);
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

ODBC_TEST_F(GetDataUtf16Test, Issue627CharGetDataIndicatorIncludesExpansion) {
    CheckIssue627EuroIndicator(false);
}

ODBC_TEST_F(GetDataUtf16Test, Issue627BoundCharIndicatorIncludesExpansion) {
    CheckIssue627EuroIndicator(true);
}

ODBC_TEST_F(GetDataUtf16Test, Issue627BoundCharIndicatorRetainsUnreadWire) {
    const auto euro = ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC");
    ASSERT_EQ(SQL_SUCCESS, ExecDirect(
        "SET NOCOUNT ON; DECLARE @t TABLE(v varchar(max) "
        "COLLATE SQL_Latin1_General_CP1_CI_AS); INSERT @t VALUES(0x80); "
        "SELECT REPLICATE(v,20000),42 FROM @t"));
    SQLCHAR bytes[3] = {0xCC, 0xCC, 0xCC};
    SQLLEN indicator = -99;
    ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, SQL_C_CHAR, bytes, 2, &indicator));
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO, SQLFetch(stmt_));
    EXPECT_EQ("01004", StmtDiagState());
    // Conversion read sizes differ, but both must account for expansion and
    // retain the unread source contribution while discarding the truncated tail.
    if (euro.size() > 1) {
        EXPECT_GT(indicator, 20000);
        EXPECT_LT(indicator, 20064) << "the discarded tail must not be fully converted";
    } else {
        EXPECT_EQ(20000, indicator);
        EXPECT_EQ(static_cast<SQLCHAR>(euro[0]), bytes[0]);
        EXPECT_EQ(0, bytes[1]);
    }
    EXPECT_EQ(0xCC, bytes[2]);
    SQLINTEGER following = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(
        stmt_, 2, SQL_C_SLONG, &following, sizeof(following), nullptr));
    EXPECT_EQ(42, following);
    ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
}

ODBC_TEST_F(GetDataUtf16Test, Cp1252VarcharPreservesBomShapedBytes) {
    CheckVarcharBomCollation(false);
}

ODBC_TEST_F(GetDataUtf16Test, Utf8VarcharPreservesBomAndHighBytes) {
    CheckVarcharBomCollation(true);
}

ODBC_TEST_F(GetDataUtf16Test, Cp1252MaterializedRoutesFitExactCapacity) {
    const auto& values = Cp1252TestData::Values();
    ASSERT_FALSE(values.empty());
    const auto& exhaustive = values.front().bytes;
    ASSERT_EQ(256u, exhaustive.size());
    auto distinct = exhaustive;
    std::sort(distinct.begin(), distinct.end());
    distinct.erase(std::unique(distinct.begin(), distinct.end()), distinct.end());
    ASSERT_EQ(251u, distinct.size());
    for (const auto &value : values) {
        SCOPED_TRACE(value.name);
        for (int undefined : {0x81, 0x8D, 0x8F, 0x90, 0x9D}) {
            ASSERT_EQ(value.bytes.end(), std::find(value.bytes.begin(), value.bytes.end(), undefined))
                << "Live parity requires defined CP1252 bytes";
        }
        const bool is_null = value.hex == "NULL";
        for (int route = 0; route < 3; ++route) {
            SCOPED_TRACE(route);
            const std::string expression = route == 2 ? "CAST(v AS sql_variant)" : "v";
            // The MAX column keeps route 0 on captured delivery; eight
            // bounded columns exercise complete-buffered delivery instead.
            const std::string columns =
                route == 0 ? ", CAST('tail' AS varchar(max))" : ", 1, 2, 3, 4, 5";
            ASSERT_EQ(SQL_SUCCESS,
                      ExecDirect("SET NOCOUNT ON; DECLARE @t TABLE(v varchar(256) "
                                 "COLLATE Latin1_General_100_CI_AS); INSERT @t VALUES(" +
                                 value.hex + "); SELECT " + expression +
                                 ", CONVERT(varbinary(256), v), " +
                                 Cp1252TestData::CodePageExpression + columns + " FROM @t"));
            SQLSMALLINT column_count = 0;
            ASSERT_EQ(SQL_SUCCESS, SQLNumResultCols(stmt_, &column_count));
            ASSERT_EQ(route == 0 ? 4 : 8, column_count);
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            SQLLEN indicator = -99;
            const size_t capacity = (value.units.size() + 1) * 2;
            std::vector<unsigned char> buffer(capacity + 2, 0xCC);
            ASSERT_EQ(1u, reinterpret_cast<uintptr_t>(buffer.data() + 1) % alignof(SQLWCHAR));
            ASSERT_EQ(SQL_SUCCESS,
                      SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer.data() + 1, capacity, &indicator));
            EXPECT_EQ(is_null ? SQL_NULL_DATA : static_cast<SQLLEN>(value.units.size() * 2),
                      indicator);
            EXPECT_EQ("", StmtDiagState());
            EXPECT_EQ(0xCC, buffer.front());
            EXPECT_EQ(0xCC, buffer.back());
            if (!is_null) {
                Cp1252TestData::CheckBytes(buffer, 1, capacity, value.units);
            }
            for (int repeat = 0; repeat < 2; ++repeat) {
                std::vector<unsigned char> buffer(10, 0xCC);
                EXPECT_EQ(SQL_NO_DATA,
                          SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer.data() + 1, 8, &indicator));
                EXPECT_EQ(std::vector<unsigned char>(10, 0xCC), buffer);
            }
            std::vector<unsigned char> binary(value.bytes.size() + 2, 0xCC);
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_BINARY, binary.data() + 1,
                                              value.bytes.size(), &indicator));
            EXPECT_EQ(is_null ? SQL_NULL_DATA : static_cast<SQLLEN>(value.bytes.size()), indicator);
            EXPECT_EQ(0xCC, binary.front());
            EXPECT_EQ(0xCC, binary.back());
            if (!is_null) {
                EXPECT_TRUE(std::equal(value.bytes.begin(), value.bytes.end(), binary.begin() + 1));
            }
            SQLINTEGER codepage = 0;
            ASSERT_EQ(SQL_SUCCESS,
                      SQLGetData(stmt_, 3, SQL_C_SLONG, &codepage, sizeof(codepage), nullptr));
            ASSERT_EQ(1252, codepage);
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

ODBC_TEST_F(GetDataUtf16Test, NonCp1252MaterializedHealthyControls) {
    struct Control {
        const char* collation;
        SQLINTEGER codepage;
        const char* hex;
        std::vector<unsigned char> bytes;
        std::vector<SQLWCHAR> units;
    };
    const Control controls[] = {
        {"Cyrillic_General_CI_AS", 1251, "0xC0E0", {0xC0, 0xE0}, {0x0410, 0x0430}},
        {"Japanese_XJIS_100_CI_AS", 932, "0x82A082A2",
            {0x82, 0xA0, 0x82, 0xA2}, {0x3042, 0x3044}},
    };
    for (const auto& control : controls) {
        SCOPED_TRACE(control.collation);
        for (bool bound : {false, true}) {
            SCOPED_TRACE(bound);
            std::vector<unsigned char> buffer(8, 0xCC);
            SQLLEN indicator = -99;
            if (bound) {
                ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, SQL_C_WCHAR,
                    buffer.data() + 1, 6, &indicator));
            }
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(
                "SET NOCOUNT ON; DECLARE @t TABLE(v varchar(32) COLLATE " +
                std::string(control.collation) + "); INSERT @t VALUES(" + control.hex +
                "); SELECT v, CONVERT(varbinary(32), v), " +
                Cp1252TestData::CodePageExpression + ", 1, 2, 3, 4, 5 FROM @t"));
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            if (!bound) {
                ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR,
                    buffer.data() + 1, 6, &indicator));
            }
            EXPECT_EQ(4, indicator);
            Cp1252TestData::CheckBytes(buffer, 1, 6, control.units);
            std::vector<unsigned char> binary(control.bytes.size());
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_BINARY,
                binary.data(), binary.size(), &indicator));
            EXPECT_EQ(control.bytes, binary);
            EXPECT_EQ(static_cast<SQLLEN>(control.bytes.size()), indicator);
            SQLINTEGER codepage = 0;
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 3, SQL_C_SLONG,
                &codepage, sizeof(codepage), nullptr));
            EXPECT_EQ(control.codepage, codepage);
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
        }
    }
}

ODBC_TEST_F(GetDataUtf16Test, Cp1252WideOutputParameterFitsExactCapacity) {
    for (const auto& value : Cp1252TestData::Values()) {
        SCOPED_TRACE(value.name);
        ASSERT_EQ(SQL_SUCCESS,
                  ExecDirect("CREATE PROCEDURE #cp1252_output @v varchar(256) OUTPUT AS "
                             "SET NOCOUNT ON; SELECT 1; SET @v=CONVERT(varchar(256), " +
                             value.hex + ") COLLATE Latin1_General_100_CI_AS"));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
        const size_t capacity = (value.units.size() + 1) * 2;
        const bool is_null = value.hex == "NULL";
        std::vector<unsigned char> buffer(capacity + 2, 0xCC);
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS,
                  SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_WCHAR, SQL_VARCHAR, 256, 0,
                                   buffer.data() + 1, capacity, &indicator));
        ASSERT_EQ(SQL_SUCCESS, SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                              reinterpret_cast<SQLPOINTER>(1), 0));
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("{call #cp1252_output(?)}"))
            << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                              reinterpret_cast<SQLPOINTER>(2), 0));
        auto observe = [&](SQLRETURN rc) {
            EXPECT_TRUE(rc == SQL_SUCCESS || rc == SQL_NO_DATA);
            EXPECT_EQ("", StmtDiagState());
        };
        observe(SQLFetch(stmt_));
        observe(SQLFetch(stmt_));
        observe(SQLMoreResults(stmt_));
        EXPECT_EQ(is_null ? SQL_NULL_DATA : static_cast<SQLLEN>(value.units.size() * 2), indicator);
        EXPECT_EQ(0xCC, buffer.front());
        EXPECT_EQ(0xCC, buffer.back());
        if (!is_null) {
            Cp1252TestData::CheckBytes(buffer, 1, capacity, value.units);
        }
        std::fill(buffer.begin(), buffer.end(), 0xCC);
        indicator = -99;
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(-99, indicator);
        EXPECT_EQ(std::vector<unsigned char>(buffer.size(), 0xCC), buffer);
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_RESET_PARAMS));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("DROP PROCEDURE #cp1252_output"));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
    }
}

ODBC_TEST_F(GetDataUtf16Test, Cp1252NullEmptyThenValueReusesDestination) {
    const std::vector<SQLWCHAR> expected = {0x20AC, 0, 0x2019, 0};
    for (bool bound : {false, true}) {
        SCOPED_TRACE(bound);
        std::vector<unsigned char> buffer(12, 0xCC);
        SQLLEN indicator = -99;
        if (bound) {
            ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, SQL_C_WCHAR,
                buffer.data() + 1, 10, &indicator));
        }
        ASSERT_EQ(SQL_SUCCESS, ExecDirect(
            "SET NOCOUNT ON; DECLARE @t TABLE(ord int, v varchar(8) "
            "COLLATE Latin1_General_100_CI_AS); INSERT @t VALUES"
            "(1,NULL),(2,0x),(3,0x80009200); SELECT v,1,2,3,4,5,6,7 FROM @t ORDER BY ord"));
        for (int row = 0; row < 3; ++row) {
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            if (!bound) {
                ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR,
                    buffer.data() + 1, row == 0 ? 0 : row == 1 ? 2 : 10, &indicator));
            }
            EXPECT_EQ(row == 0 ? SQL_NULL_DATA : row == 1 ? 0 : 8, indicator);
            EXPECT_EQ("", StmtDiagState());
            if (row == 2) {
                Cp1252TestData::CheckBytes(buffer, 1, 10, expected);
            } else if (row == 1) {
                Cp1252TestData::CheckBytes(buffer, 1, 10, {});
            } else {
                EXPECT_EQ(std::vector<unsigned char>(buffer.size(), 0xCC), buffer);
            }
            if (!bound) {
                EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_WCHAR,
                    buffer.data() + 1, 10, &indicator));
            }
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
    }
}

// #604: compare code units, not decoded strings or NUL-terminated lengths.
ODBC_TEST_F_MODES(GetDataUtf16Test, RawUnitsBesideNvarcharMax, odbc_concurrency::kAllModes) {
    static_assert(sizeof(SQLWCHAR) == 2);
    constexpr SQLWCHAR sentinel = 0xCCCC;
    for (const auto& value : Utf16TestData::Values()) {
        SCOPED_TRACE(value.name);
        const std::string expression = "CONVERT(nvarchar(32), " + std::string(value.hex) + ")";
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("SELECT " + expression + ", CAST(" + expression +
            " AS nchar(8)), CAST(" + expression + " AS nvarchar(max)), 42"));
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        for (SQLUSMALLINT column = 1; column <= 3; ++column) {
            SCOPED_TRACE(column);
            const auto expected = Utf16TestData::Expected(value, column == 2);
            const bool is_null = std::string(value.hex) == "NULL";
            const size_t capacity = expected.size() + 1;
            std::vector<SQLWCHAR> buffer(capacity + 2, sentinel);
            SQLLEN indicator = -99;
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, column, SQL_C_WCHAR, buffer.data() + 1,
                static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR)), &indicator));
            EXPECT_EQ(is_null ? SQL_NULL_DATA :
                      static_cast<SQLLEN>(expected.size() * sizeof(SQLWCHAR)), indicator);
            EXPECT_EQ(sentinel, buffer.front());
            EXPECT_EQ(sentinel, buffer.back());
            if (!is_null) {
                EXPECT_TRUE(std::equal(expected.begin(), expected.end(), buffer.begin() + 1));
                EXPECT_EQ(0, buffer[capacity]);
            }
            for (int repeat = 0; repeat < 2; ++repeat) {
                EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, column, SQL_C_WCHAR, buffer.data() + 1,
                    static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR)), &indicator));
            }
        }
        SQLINTEGER following = 0;
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 4, SQL_C_SLONG, &following,
                                         sizeof(following), &indicator));
        EXPECT_EQ(42, following);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(following)), indicator);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

// Eight bounded columns select the complete-buffered SQLGetData entry route.
ODBC_TEST_F_MODES(GetDataUtf16Test, RawUnitsThroughCompleteBufferedRows,
                  odbc_concurrency::kAllModes) {
    for (const auto& value : Utf16TestData::Values()) {
        SCOPED_TRACE(value.name);
        for (const char* type : {"nvarchar(32)", "nchar(8)"}) {
            SCOPED_TRACE(type);
            const auto expected = Utf16TestData::Expected(value, std::string(type) == "nchar(8)");
            const bool is_null = std::string(value.hex) == "NULL";
            const std::string expression =
                "CONVERT(" + std::string(type) + ", " + value.hex + ")";
            std::string sql = "SELECT " + expression;
            for (int column = 2; column <= 8; ++column) {
                sql += ", " + expression;
            }
            ASSERT_EQ(SQL_SUCCESS, ExecDirect(sql));
            SQLSMALLINT column_count = 0;
            ASSERT_EQ(SQL_SUCCESS, SQLNumResultCols(stmt_, &column_count));
            ASSERT_EQ(8, column_count);
            ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
            for (SQLUSMALLINT column = 1; column <= 8; ++column) {
                SCOPED_TRACE(column);
                const size_t capacity = expected.size() + 1;
                std::vector<SQLWCHAR> buffer(capacity + 2, 0xCCCC);
                SQLLEN indicator = -99;
                ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, column, SQL_C_WCHAR, buffer.data() + 1,
                    static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR)), &indicator));
                EXPECT_EQ(is_null ? SQL_NULL_DATA :
                          static_cast<SQLLEN>(expected.size() * sizeof(SQLWCHAR)), indicator);
                EXPECT_EQ(0xCCCC, buffer.front());
                EXPECT_EQ(0xCCCC, buffer.back());
                if (!is_null) {
                    EXPECT_TRUE(std::equal(expected.begin(), expected.end(), buffer.begin() + 1));
                    EXPECT_EQ(0, buffer[capacity]);
                }
                EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, column, SQL_C_WCHAR, buffer.data() + 1,
                    static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR)), &indicator));
            }
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
        }
    }
}

// Benefits-from-mock-tds: inspect RETURNVALUE token bytes independently of the
// server's binary-to-nvarchar conversion; this checks their public delivery.
ODBC_TEST_F(GetDataUtf16Test, RawUnitsInWideOutputParameter) {
    for (const auto& value : Utf16TestData::Values()) {
        SCOPED_TRACE(value.name);
        ASSERT_EQ(SQL_SUCCESS, ExecDirect(
            "CREATE PROCEDURE #utf16_output @v nvarchar(32) OUTPUT AS "
            "SET NOCOUNT ON; SELECT 1; SET @v=CONVERT(nvarchar(32), " +
            std::string(value.hex) + ")"));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
        const bool is_null = std::string(value.hex) == "NULL";
        const size_t capacity = value.units.size() + 1;
        std::vector<SQLWCHAR> buffer(capacity + 2, 0xCCCC);
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS, SQLBindParameter(stmt_, 1, SQL_PARAM_OUTPUT, SQL_C_WCHAR,
            SQL_WVARCHAR, 32, 0, buffer.data() + 1,
            static_cast<SQLLEN>(capacity * sizeof(SQLWCHAR)), &indicator));
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("{call #utf16_output(?)}"));
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLINTEGER row = 0;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_SLONG, &row, sizeof(row), nullptr));
        EXPECT_EQ(1, row);
        ASSERT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(is_null ? SQL_NULL_DATA :
                  static_cast<SQLLEN>(value.units.size() * sizeof(SQLWCHAR)), indicator);
        EXPECT_EQ(0xCCCC, buffer.front());
        EXPECT_EQ(0xCCCC, buffer.back());
        if (!is_null) {
            EXPECT_TRUE(std::equal(value.units.begin(), value.units.end(), buffer.begin() + 1));
            EXPECT_EQ(0, buffer[capacity]);
        }
        std::fill(buffer.begin(), buffer.end(), 0xAAAA);
        indicator = -99;
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(-99, indicator);
        EXPECT_TRUE(std::all_of(buffer.begin(), buffer.end(),
                               [](SQLWCHAR unit) { return unit == 0xAAAA; }));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_RESET_PARAMS));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("DROP PROCEDURE #utf16_output"));
        ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_CLOSE));
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, NullThenRawUnitsReuseDestination, odbc_concurrency::kAllModes) {
    for (bool bound : {false, true}) {
        SCOPED_TRACE(bound);
        for (const char* type : {"nvarchar(32)", "nchar(4)", "nvarchar(max)"}) {
            SCOPED_TRACE(type);
            SQLWCHAR buffer[] = {0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC};
            SQLLEN indicator = -99;
            constexpr SQLLEN capacity_bytes = 5 * sizeof(SQLWCHAR);
            if (bound) {
                ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, SQL_C_WCHAR, buffer + 1,
                                                 capacity_bytes, &indicator));
            }
            ASSERT_EQ(SQL_SUCCESS, ExecDirect("SELECT CONVERT(" + std::string(type) +
                ", v), 1, 2, 3, 4, 5, 6, 7 FROM "
                "(VALUES (1, CONVERT(varbinary(8), NULL)), (2, 0x410000D800004200)) "
                "AS t(ord, v) ORDER BY ord"));
            for (int row = 0; row < 2; ++row) {
                ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                if (!bound) {
                    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer + 1,
                                                     capacity_bytes, &indicator));
                }
                EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
                EXPECT_EQ(row == 0 ? SQL_NULL_DATA : 8, indicator);
                EXPECT_EQ(0xCCCC, buffer[0]);
                EXPECT_EQ(0xCCCC, buffer[6]);
                if (row == 0) {
                    EXPECT_TRUE(std::all_of(std::begin(buffer), std::end(buffer),
                                           [](SQLWCHAR unit) { return unit == 0xCCCC; }));
                } else {
                    const SQLWCHAR expected[] = {0x0041, 0xD800, 0, 0x0042, 0};
                    EXPECT_TRUE(std::equal(std::begin(expected), std::end(expected), buffer + 1));
                }
            }
            EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
        }
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, BoundedRawUnitsAcrossRepeatedReads,
                  odbc_concurrency::kAllModes) {
    const std::vector<SQLWCHAR> expected = {
        0xD800, 0x0041, 0xDC00, 0x0042, 0xFEFF, 0xFFFE,
        0, 0x0043, 0xD83D, 0xDE00, 0, 0};
    for (const char* type : {"nvarchar(32)", "nchar(12)"}) {
        SCOPED_TRACE(type);
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("SELECT CONVERT(" + std::string(type) +
            ", 0x00D8410000DC4200FFFEFEFF000043003DD800DE00000000), 42"));
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        SQLLEN indicator = -99;
        // Neither a length probe nor a terminator-only buffer consumes payload.
        for (SQLLEN capacity : {0, 2, 0, 2}) {
            SQLWCHAR buffer[] = {0xCCCC, 0xCCCC, 0xCCCC};
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                      SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer + 1, capacity, &indicator));
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            EXPECT_EQ(24, indicator);
            EXPECT_EQ(0xCCCC, buffer[0]);
            EXPECT_EQ(capacity == 0 ? 0xCCCC : 0, buffer[1]);
            EXPECT_EQ(0xCCCC, buffer[2]);
        }
        for (size_t offset = 0; offset < expected.size(); offset += 2) {
            SCOPED_TRACE(offset);
            SQLWCHAR buffer[] = {0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC};
            const bool last = offset + 2 == expected.size();
            ASSERT_EQ(last ? SQL_SUCCESS : SQL_SUCCESS_WITH_INFO,
                      SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer + 1, 6, &indicator));
            if (!last) {
                EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            }
            EXPECT_EQ(static_cast<SQLLEN>((expected.size() - offset) * sizeof(SQLWCHAR)), indicator);
            EXPECT_EQ(expected[offset], buffer[1]);
            EXPECT_EQ(expected[offset + 1], buffer[2]);
            EXPECT_EQ(0, buffer[3]);
            EXPECT_EQ(0xCCCC, buffer[0]);
            EXPECT_EQ(0xCCCC, buffer[4]);
        }
        SQLWCHAR buffer[3] = {};
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer, sizeof(buffer), &indicator));
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer, sizeof(buffer), &indicator));
        SQLINTEGER following = 0;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &following,
                                         sizeof(following), &indicator));
        EXPECT_EQ(42, following);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

// The application read boundary is fixed here; SQL Server chooses the wire's
// PLP chunk layout, which needs a mock TDS server to control independently.
ODBC_TEST_F_MODES(GetDataUtf16Test, RawNvarcharMaxCrossesEightKiBReadBoundary,
                  odbc_concurrency::kAllModes) {
    std::vector<SQLWCHAR> expected(4095, 0x0041);
    const std::vector<SQLWCHAR> tail = {
        0xD83D, 0xDE00, 0xD800, 0x0042, 0xDC00, 0xFEFF, 0xFFFE, 0, 0x0043, 0};
    expected.insert(expected.end(), tail.begin(), tail.end());
    ASSERT_GT(expected.size() * sizeof(SQLWCHAR), 8192u);
    ASSERT_EQ(0xD83D, expected[4095]);
    ASSERT_EQ(0xDE00, expected[4096]);
    ASSERT_EQ(SQL_SUCCESS, ExecDirect(
        "SELECT REPLICATE(CAST(N'A' AS nvarchar(max)), 4095) + "
        "CONVERT(nvarchar(max), 0x3DD800DE00D8420000DCFFFEFEFF000043000000), 42"));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    constexpr size_t payload_units = 4096;
    std::vector<SQLWCHAR> buffer(payload_units + 3, 0xCCCC);
    SQLLEN indicator = -99;
    for (size_t offset = 0; offset < expected.size(); offset += payload_units) {
        const size_t count = (std::min)(payload_units, expected.size() - offset);
        const bool last = offset + count == expected.size();
        std::fill(buffer.begin(), buffer.end(), 0xCCCC);
        ASSERT_EQ(last ? SQL_SUCCESS : SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer.data() + 1,
                      static_cast<SQLLEN>((payload_units + 1) * sizeof(SQLWCHAR)), &indicator));
        if (!last) {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        }
        EXPECT_EQ(static_cast<SQLLEN>((expected.size() - offset) * sizeof(SQLWCHAR)), indicator);
        EXPECT_TRUE(std::equal(expected.begin() + offset, expected.begin() + offset + count,
                               buffer.begin() + 1));
        EXPECT_EQ(0, buffer[count + 1]);
        EXPECT_EQ(0xCCCC, buffer.front());
        EXPECT_EQ(0xCCCC, buffer.back());
    }
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_WCHAR, buffer.data() + 1,
        static_cast<SQLLEN>((payload_units + 1) * sizeof(SQLWCHAR)), &indicator));
    SQLINTEGER following = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &following,
                                     sizeof(following), &indicator));
    EXPECT_EQ(42, following);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
}

// SQLGetData without a positioned row (no SQLFetch yet) fails with 24000.
ODBC_TEST_F_MODES(GetDataLiveTest, NoCurrentRow, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT 1 AS c1"), SQL_HANDLE_STMT, stmt_);
    {
        // unixODBC posts this 24000 itself; see FreshStatementIsASequenceError.
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        SQLCHAR buf[16] = {0};
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
        EXPECT_EQ(SQL_ERROR, rc);
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }

    SQLCloseCursor(stmt_);
}

// Column-wise retrieval: request columns in ascending order; intervening
// columns are drained transparently.
ODBC_TEST_F_MODES(GetDataLiveTest, ColumnWiseAscending, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT CAST(1 AS INT) AS c1, "
                      "CAST('two' AS VARCHAR(10)) AS c2, "
                      "CAST(3 AS INT) AS c3, "
                      "CAST('four' AS VARCHAR(10)) AS c4, "
                      "CAST(5 AS INT) AS c5"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc;
    EXPECT_EQ("two", GetChar(2, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("four", GetChar(4, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("5", GetChar(5, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// AB#49810: SQL_GETDATA_EXTENSIONS. Each test below pins one SQL_GD_* extension
// this driver does not implement, which is why it reports an empty mask
// (get_info_test.cpp, GetDataExtensionsDescribeThisDriver). msodbcsql
// implements SQL_GD_ANY_COLUMN, SQL_GD_ANY_ORDER and SQL_GD_BOUND only behind
// SQL_COPT_SS_GETDATA_EXTENSIONS, which defaults off (sqlcinfo.cpp:784-800,
// sqlcconn.cpp:5780-5781), so by default it refuses the same calls. Where the
// two drivers refuse with different results, the test skips the msodbcsql run
// until AB#51614 aligns them (capability ledger in docs/sql-get-info-plan.md).
namespace {
constexpr const char* kGetDataExtensionsQuery =
    "SELECT CAST(10 AS INT) AS c1, CAST(20 AS INT) AS c2, CAST(30 AS INT) AS c3 "
    "UNION ALL SELECT 11, 21, 31";

struct SlongRead {
    SQLRETURN rc;
    SQLINTEGER value;
    SQLLEN indicator;
};

// SQLGetData of one column as SQL_C_SLONG into sentinel-filled outputs.
SlongRead ReadSlong(SQLHSTMT stmt, SQLUSMALLINT column) {
    SlongRead read{SQL_SUCCESS, -1, -99};
    read.rc = SQLGetData(stmt, column, SQL_C_SLONG, &read.value, 0, &read.indicator);
    return read;
}
}  // namespace

// No SQL_GD_ANY_ORDER: unbound columns are read in increasing order.
ODBC_TEST_F_MODES(GetDataLiveTest, GetDataExtensionsAnEarlierColumnIsRejected,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect(kGetDataExtensionsQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SlongRead read = ReadSlong(stmt_, 2);
    EXPECT_SQL_OK(read.rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(20, read.value);

    read = ReadSlong(stmt_, 1);
    EXPECT_EQ(SQL_ERROR, read.rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
    EXPECT_EQ(-1, read.value);
    EXPECT_EQ(-99, read.indicator);

    SQLCloseCursor(stmt_);
}

// No SQL_GD_ANY_COLUMN: an unbound column before the last bound one is refused;
// one after it is still read.
ODBC_TEST_F_MODES(GetDataLiveTest, GetDataExtensionsAColumnBeforeABoundOneIsRejected,
                  odbc_concurrency::kAllModes) {
    SQLINTEGER bound = -1;
    SQLLEN boundIndicator = -99;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 2, SQL_C_SLONG, &bound, 0, &boundIndicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect(kGetDataExtensionsQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(20, bound);

    SlongRead read = ReadSlong(stmt_, 1);
    EXPECT_EQ(SQL_ERROR, read.rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
    EXPECT_EQ(-1, read.value);
    EXPECT_EQ(-99, read.indicator);

    read = ReadSlong(stmt_, 3);
    EXPECT_SQL_OK(read.rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(30, read.value);

    SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

// No SQL_GD_BOUND: SQLGetData does not return a bound column before the last
// bound one; both drivers refuse it with 07009. The next unbound column is still
// read.
ODBC_TEST_F_MODES(GetDataLiveTest, GetDataExtensionsAnEarlierBoundColumnIsRejected,
                  odbc_concurrency::kAllModes) {
    SQLINTEGER first = -1;
    SQLINTEGER second = -1;
    SQLLEN firstIndicator = -99;
    SQLLEN secondIndicator = -99;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, &first, 0, &firstIndicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindCol(stmt_, 2, SQL_C_SLONG, &second, 0, &secondIndicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect(kGetDataExtensionsQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(10, first);
    EXPECT_EQ(20, second);

    SlongRead read = ReadSlong(stmt_, 1);
    EXPECT_EQ(SQL_ERROR, read.rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
    EXPECT_EQ(-1, read.value);
    EXPECT_EQ(-99, read.indicator);

    read = ReadSlong(stmt_, 3);
    EXPECT_SQL_OK(read.rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(30, read.value);

    SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

// The last bound column is not returned either. This driver reports
// SQL_NO_DATA, as for a column SQLGetData already finished; msodbcsql reports
// 07009, so the msodbcsql run is skipped until AB#51614 aligns them. The next
// unbound column is still read.
ODBC_TEST_F_MODES(GetDataLiveTest, GetDataExtensionsTheLastBoundColumnIsNotReturned,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLINTEGER bound = -1;
    SQLLEN boundIndicator = -99;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, &bound, 0, &boundIndicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect(kGetDataExtensionsQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(10, bound);

    SlongRead read = ReadSlong(stmt_, 1);
    EXPECT_EQ(SQL_NO_DATA, read.rc);
    EXPECT_EQ(-1, read.value);
    EXPECT_EQ(-99, read.indicator);

    read = ReadSlong(stmt_, 2);
    EXPECT_SQL_OK(read.rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(20, read.value);

    SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

// No SQL_GD_BLOCK: SQLGetData needs a one-row rowset on a forward-only cursor.
// This driver reports 24000; msodbcsql reports HY109 (sqlcdata.cpp:275-281),
// so the msodbcsql run is skipped until AB#51614 aligns them.
ODBC_TEST_F_MODES(GetDataLiveTest, GetDataExtensionsAMultiRowRowsetIsRejected,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    SQLINTEGER bound[2] = {-1, -1};
    SQLLEN boundIndicators[2] = {-99, -99};
    SQLULEN fetched = 0;
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                 reinterpret_cast<SQLPOINTER>(2), 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, &fetched, 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, bound, 0, boundIndicators),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect(kGetDataExtensionsQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2u, fetched);
    EXPECT_EQ(10, bound[0]);
    EXPECT_EQ(11, bound[1]);

    const SlongRead read = ReadSlong(stmt_, 2);
    EXPECT_EQ(SQL_ERROR, read.rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");
    EXPECT_EQ(-1, read.value);
    EXPECT_EQ(-99, read.indicator);

    SQLCloseCursor(stmt_);
    EXPECT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
    EXPECT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROWS_FETCHED_PTR, nullptr, 0),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE,
                                 reinterpret_cast<SQLPOINTER>(1), 0),
                  SQL_HANDLE_STMT, stmt_);
}

// Re-requesting a column strictly earlier than the last one retrieved is
// backward retrieval, which this forward-only driver rejects (SQLSTATE 07009).
// Re-requesting the column just retrieved is not backward movement, but its data
// has already been consumed, so the driver reports end-of-data (SQL_NO_DATA)
// rather than replaying the value. This is the spec-compliant result: the ODBC
// SQLGetData contract permits a re-request of the same column (the ordering rule
// requires Col_or_Param_Num to be non-decreasing) and mandates SQL_NO_DATA once
// the column has no more data to return.
//
// The reference msodbcsql driver returns SQL_ERROR for the re-request instead of
// SQL_NO_DATA. That deviation is incidental, not a deliberate contract, and it
// only appears in this specific three-step sequence. In isolation the two
// drivers agree: a bare "drain col 1, then re-request col 1" returns SQL_NO_DATA
// on msodbcsql too. The difference here is the intervening rejected backward
// GetData(col 1): on msodbcsql that failed call resets the "just finished a
// column" state, so the col 2 re-request is no longer treated as an already-read
// column (which would return SQL_NO_DATA) and is instead reported as a
// backward-access error. Because that value is msodbcsql-specific (and
// non-conformant), skip this assertion on the msodbcsql comparison leg.
//
// Scope: this covers only the *fully consumed* re-read (returns SQL_NO_DATA). A
// *partially* consumed column must instead resume from where it stopped -- that
// truncation-recovery path is covered by NonPlpChunkedReadAccumulatesFullValue,
// not here.
ODBC_TEST_F_MODES(GetDataLiveTest, BackwardColumnRejectedRereadIsNoData,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT CAST(10 AS INT) AS c1, "
                      "CAST(20 AS INT) AS c2, "
                      "CAST(30 AS INT) AS c3"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc;
    EXPECT_EQ("20", GetChar(2, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    // Column 1 was drained while reaching column 2; requesting it now is a
    // backward access and returns SQL_ERROR with SQLSTATE 07009.
    SQLCHAR buf[16] = {0};
    SQLLEN ind = 0;
    rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");

    // Re-requesting the just-retrieved column 2 returns SQL_NO_DATA.
    rc = SQLGetData(stmt_, 2, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_EQ(SQL_NO_DATA, rc);

    SQLCloseCursor(stmt_);
}

// PLP streaming: a large VARCHAR(MAX) column is delivered across repeated
// SQLGetData calls. Each partial call returns SQL_SUCCESS_WITH_INFO (01004);
// the final call returns SQL_SUCCESS.
// AB#48046. msodbcsql 18.6.2.1 copies converted carry verbatim into either
// text target, but bypasses it for binary (sqlcdata.h, InternalGetColData).
// Windows 18.06.0002 instead emits CP1252 0x80, leaving no converted carry;
// Linux 18.06.0002 emits 0xE2 and holds 0x82,0xAC for the next text target.
ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchFromConvertedChar, odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC") != "\xE2\x82\xAC") {
        GTEST_SKIP() << "requires a UTF-8 client encoding to create converted carry";
    }
    for (const bool narrow : {false, true}) {
        for (const bool with_tail : {false, true}) {
            for (const SQLSMALLINT target : {SQL_C_WCHAR, SQL_C_BINARY}) {
                SCOPED_TRACE(::testing::Message() << "narrow=" << narrow
                             << " tail=" << with_tail << " target=" << target);
                const std::string expression = std::string("CAST(NCHAR(0x20AC)") +
                    (with_tail ? " + N'ABCD'" : "") +
                    " COLLATE Latin1_General_100_CI_AS AS " +
                    (narrow ? "varchar(max)" : "nvarchar(max)") + ")";
                ASSERT_SQL_OK(ExecDirect("SELECT " + expression + ", 42"),
                              SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
                SQLCHAR first[2] = {};
                SQLLEN ind = 0;
                ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                          SQLGetData(stmt_, 1, SQL_C_CHAR, first, sizeof(first), &ind));
                EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
                EXPECT_EQ(0xE2, first[0]);
                EXPECT_EQ(0, first[1]);

                SQLCHAR output[32];
                std::fill(std::begin(output), std::end(output), 0xCC);
                ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, target, output, sizeof(output), &ind));
                std::vector<SQLCHAR> expected;
                if (target == SQL_C_WCHAR) {
                    expected = {0x82, 0xAC};
                }
                if (with_tail) {
                    for (const SQLCHAR ch : {'A', 'B', 'C', 'D'}) {
                        expected.push_back(ch);
                        if (!narrow || target == SQL_C_WCHAR) {
                            expected.push_back(0);
                        }
                    }
                }
                EXPECT_EQ(static_cast<SQLLEN>(expected.size()), ind);
                if (target == SQL_C_WCHAR) {
                    expected.insert(expected.end(), {0, 0});
                }
                EXPECT_TRUE(std::equal(expected.begin(), expected.end(), output));
                if (expected.empty()) {
                    EXPECT_TRUE(std::all_of(std::begin(output), std::end(output),
                                           [](SQLCHAR ch) { return ch == 0xCC; }));
                }
                EXPECT_EQ(SQL_NO_DATA,
                          SQLGetData(stmt_, 1, target, output, sizeof(output), &ind));
                SQLINTEGER following = 0;
                ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &following, 0, &ind),
                              SQL_HANDLE_STMT, stmt_);
                EXPECT_EQ(42, following);
                EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
                ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
            }
        }
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchFromOddNarrowCarry,
                  odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC\xC3\xA9") != "\xE2\x82\xAC\xC3\xA9") {
        GTEST_SKIP() << "requires a UTF-8 client encoding to create odd converted carry";
    }
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool reference = target != nullptr && std::strcmp(target, "msodbcsql") == 0;
    for (const size_t offset : {2, 3}) {
        SCOPED_TRACE(offset);
        ASSERT_SQL_OK(
            ExecDirect("SELECT CAST((NCHAR(0x20AC) + NCHAR(0x00E9) + N'A') "
                       "COLLATE SQL_Latin1_General_CP1_CI_AS AS varchar(max)), 42"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLCHAR first[3] = {};
        SQLLEN ind = -99;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_CHAR, first, sizeof(first), &ind));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        const SQLCHAR first_expected[] = {0xE2, 0x82, 0};
        EXPECT_EQ(0, std::memcmp(first, first_expected, sizeof(first)));

        // An odd carry precedes the newly widened units, so an aligned
        // application buffer becomes unaligned inside the driver (and vice versa).
        alignas(SQLWCHAR) SQLCHAR output[16];
        std::fill(std::begin(output), std::end(output), 0xCC);
        SQLCHAR expected[] = {0xAC, 0xE9, 0, 0x41, 0, 0, 0};
        if (reference) {
            // Retail 18.6.2.1 converts both source bytes on the first read:
            // its carry includes UTF-8 e-acute; ours widens that character here.
            expected[1] = 0xC3;
            expected[2] = 0xA9;
        }
        constexpr SQLLEN capacity = 5 * sizeof(SQLWCHAR);
        ASSERT_EQ(SQL_SUCCESS,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, output + offset, capacity, &ind));
        EXPECT_EQ(5, ind);
        EXPECT_EQ(0, std::memcmp(output + offset, expected, sizeof(expected)));
        EXPECT_TRUE(std::all_of(output, output + offset,
                                [](SQLCHAR ch) { return ch == 0xCC; }));
        EXPECT_TRUE(std::all_of(output + offset + sizeof(expected), std::end(output),
                                [](SQLCHAR ch) { return ch == 0xCC; }));
        EXPECT_EQ(SQL_NO_DATA,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, output + offset, capacity, &ind));
        SQLINTEGER following = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &following, 0, &ind),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(42, following);
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchFromWcharDoesNotOverread,
                  odbc_concurrency::kAllModes) {
    for (const SQLSMALLINT target : {SQL_C_CHAR, SQL_C_BINARY}) {
        ASSERT_SQL_OK(ExecDirect("SELECT CAST('ABCDE' AS varchar(max)), 42"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLWCHAR first[2] = {};
        SQLLEN ind = 0;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, first, sizeof(first), &ind));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        EXPECT_EQ('A', first[0]);
        EXPECT_EQ(0, first[1]);
        SQLCHAR rest[16] = {};
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, target, rest, sizeof(rest), &ind));
        EXPECT_EQ(4, ind);
        EXPECT_EQ(0, std::memcmp(rest, "BCDE", 4));
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, target, rest, sizeof(rest), &ind));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchBinaryBypassesButRetainsTextCarry,
                  odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC") != "\xE2\x82\xAC") {
        GTEST_SKIP() << "requires a UTF-8 client encoding to create converted carry";
    }
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(NCHAR(0x20AC) + N'ABCD' AS nvarchar(max)), 42"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR first[2] = {};
    SQLLEN ind = 0;
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_CHAR, first, sizeof(first), &ind));
    EXPECT_EQ(0xE2, first[0]);
    SQLCHAR binary[2] = {0xCC, 0xCC};
    for (int i = 0; i < 2; ++i) {
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_BINARY, binary, 0, &ind));
        EXPECT_EQ(8, ind);
        EXPECT_EQ(0xCC, binary[0]);
    }
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_BINARY, binary, sizeof(binary), &ind));
    EXPECT_EQ(8, ind);
    EXPECT_EQ('A', binary[0]);
    EXPECT_EQ(0, binary[1]);
    SQLCHAR rest[16] = {};
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR, rest, sizeof(rest), &ind));
    EXPECT_EQ(8, ind);
    const SQLCHAR expected[] = {0x82, 0xAC, 'B', 0, 'C', 0, 'D', 0, 0, 0};
    EXPECT_EQ(0, std::memcmp(rest, expected, sizeof(expected)));
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_CHAR, rest, sizeof(rest), &ind));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchWcharProbeReportsWireLength,
                  odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC") != "\xE2\x82\xAC") {
        GTEST_SKIP() << "requires a UTF-8 client encoding to create converted carry";
    }
    for (const SQLLEN capacity : {4, 8}) {
        ASSERT_SQL_OK(ExecDirect("SELECT CAST(NCHAR(0x20AC) AS nvarchar(max)), 42"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLCHAR first[2] = {};
        SQLLEN ind = 0;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_CHAR, first, sizeof(first), &ind));
        EXPECT_EQ(SQL_NO_TOTAL, ind);
        EXPECT_EQ(0xE2, first[0]);

        SQLWCHAR output[4] = {};
        for (const SQLLEN probe_size : {0, 2, 0, 2}) {
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                      SQLGetData(stmt_, 1, SQL_C_WCHAR, output, probe_size, &ind));
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            EXPECT_EQ(0, ind);
        }

        const SQLRETURN rc =
            SQLGetData(stmt_, 1, SQL_C_WCHAR, output, capacity, &ind);
        EXPECT_EQ(0xAC82, output[0]);
        EXPECT_EQ(0, output[1]);
        if (capacity == 4) {
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO, rc);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            EXPECT_EQ(0, ind);
            ASSERT_EQ(SQL_SUCCESS,
                      SQLGetData(stmt_, 1, SQL_C_WCHAR, output, sizeof(output), &ind));
            EXPECT_EQ(0, ind);
        } else {
            ASSERT_EQ(SQL_SUCCESS, rc);
            EXPECT_EQ(2, ind);
        }
        EXPECT_EQ(SQL_NO_DATA,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, output, sizeof(output), &ind));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// A probe leaves the UTF-8 sequence intact. A consuming binary read does not:
// retail 18.6.2.1 resumes at the next byte and replaces both orphaned continuations.
ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchAfterBinaryProbeOrPartialCharacter,
                  odbc_concurrency::kAllModes) {
    for (const SQLLEN binary_size : {0, 1}) {
        ASSERT_SQL_OK(
            ExecDirect("SELECT CAST(NCHAR(0x20AC) + N'ABCD' "
                       "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS varchar(max)), 42"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLCHAR first = 0xCC;
        SQLLEN ind = 0;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_BINARY, &first, binary_size, &ind));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        EXPECT_EQ(7, ind);
        EXPECT_EQ(binary_size == 0 ? 0xCC : 0xE2, first);
        SQLWCHAR rest[16] = {};
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_WCHAR, rest, sizeof(rest), &ind));
        std::vector<SQLWCHAR> expected =
            binary_size == 0 ? std::vector<SQLWCHAR>{0x20AC}
                             : std::vector<SQLWCHAR>{0xFFFD, 0xFFFD};
        expected.insert(expected.end(), {'A', 'B', 'C', 'D'});
        EXPECT_EQ(static_cast<SQLLEN>(expected.size() * sizeof(SQLWCHAR)), ind);
        expected.push_back(0);
        EXPECT_TRUE(std::equal(expected.begin(), expected.end(), rest));
        EXPECT_EQ(SQL_NO_DATA,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, rest, sizeof(rest), &ind));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchCompletesSurrogateAfterPriorOutput,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(N'A' + NCHAR(0xD83D) + NCHAR(0xDE00) AS nvarchar(max)), 42"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("A\xF0\x9F\x98\x80");
    std::vector<SQLCHAR> output(expected.size() + 1, 0xCC);
    SQLLEN ind = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_CHAR, output.data(),
                                      static_cast<SQLLEN>(output.size()), &ind));
    EXPECT_EQ(static_cast<SQLLEN>(expected.size()), ind);
    EXPECT_EQ(0, std::memcmp(output.data(), expected.c_str(), expected.size() + 1));
    EXPECT_EQ(SQL_NO_DATA,
              SQLGetData(stmt_, 1, SQL_C_BINARY, output.data(),
                         static_cast<SQLLEN>(output.size()), &ind));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchCompletesDbcsAfterPriorOutput,
                  odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("A") != "A") {
        GTEST_SKIP() << "requires an ASCII-compatible client encoding to combine converted text and wire bytes";
    }
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("A\xCE\xB1" "BBBBBBBB");
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST((N'A' + NCHAR(0x03B1) + REPLICATE(N'B', 8)) "
                   "COLLATE Chinese_PRC_CI_AS AS varchar(max)), 42"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR first[7];
    std::fill(std::begin(first), std::end(first), 0xCC);
    SQLLEN ind = 0;
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_CHAR, first, sizeof(first), &ind));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(static_cast<SQLLEN>(expected.size()), ind);
    size_t written = sizeof(first);
    while (written != 0 && first[written - 1] == 0xCC) --written;
    ASSERT_GT(written, 0u);
    ASSERT_EQ(0, first[written - 1]);
    std::string delivered(reinterpret_cast<const char*>(first), written - 1);
    SQLCHAR rest[64] = {};
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
    ASSERT_GE(ind, 0);
    ASSERT_LE(ind, static_cast<SQLLEN>(sizeof(rest)));
    delivered.append(reinterpret_cast<const char*>(rest), static_cast<size_t>(ind));
    EXPECT_EQ(expected, delivered);
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpTargetSwitchCompletesWideningAfterPriorOutput,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST((N'A' + NCHAR(0xD83D) + NCHAR(0xDE00) + N'BC') "
                   "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS varchar(max)), 42"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLWCHAR first[4] = {};
    SQLLEN ind = 0;
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_WCHAR, first, sizeof(first), &ind));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(SQL_NO_TOTAL, ind);
    EXPECT_EQ('A', first[0]);
    EXPECT_EQ(0xD83D, first[1]);
    EXPECT_EQ(0xDE00, first[2]);
    EXPECT_EQ(0, first[3]);
    SQLCHAR rest[8] = {};
    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
    EXPECT_EQ(2, ind);
    EXPECT_EQ(0, std::memcmp(rest, "BC", 2));
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(GetDataUtf16Test, PlpWideningFillsRemainingCapacityWithoutOverreading,
                  odbc_concurrency::kAllModes) {
    for (const std::string tail : {"", "BC"}) {
        SCOPED_TRACE(tail);
        ASSERT_SQL_OK(
            ExecDirect("SELECT CAST((NCHAR(0x20AC) + N'A" + tail + "') "
                       "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS varchar(max)), 42"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLWCHAR first[5] = {0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC, 0xCCCC};
        SQLLEN ind = -99;
        ASSERT_EQ(tail.empty() ? SQL_SUCCESS : SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_WCHAR, first + 1, 3 * sizeof(SQLWCHAR), &ind));
        EXPECT_EQ(tail.empty() ? 4 : SQL_NO_TOTAL, ind);
        if (!tail.empty()) {
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        }
        EXPECT_EQ(0xCCCC, first[0]);
        EXPECT_EQ(0x20AC, first[1]);
        EXPECT_EQ('A', first[2]);
        EXPECT_EQ(0, first[3]);
        EXPECT_EQ(0xCCCC, first[4]);
        SQLCHAR rest[8] = {};
        if (!tail.empty()) {
            ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
            ASSERT_EQ(static_cast<SQLLEN>(tail.size()), ind);
            EXPECT_EQ(0, std::memcmp(rest, tail.data(), tail.size()));
        }
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, rest, sizeof(rest), &ind));
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

// msodbcsql's GetChunkBytes (Parse.cpp) copies only the remaining payload;
// InternalGetColData (sqlcdata.h) appends a terminator only for text.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpShortFinalReadPreservesBufferTail,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'ABC' AS nvarchar(max)), "
                             "CAST(0x414243 AS varbinary(max)), CAST('ABC' AS varchar(max))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLUSMALLINT column = 0;
    for (SQLSMALLINT target : {SQL_C_WCHAR, SQL_C_BINARY, SQL_C_CHAR}) {
        SCOPED_TRACE(target);
        ++column;
        const size_t width = target == SQL_C_WCHAR ? sizeof(SQLWCHAR) : 1;
        const size_t terminator = target == SQL_C_BINARY ? 0 : width;
        SQLLEN indicator = -1;
        SQLCHAR output[16];
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, column, target, output,
                                                    2 * width + terminator, &indicator));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        std::memset(output, 0xCC, sizeof(output));
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, column, target, output, sizeof(output), &indicator));
        EXPECT_EQ(static_cast<SQLLEN>(width), indicator);
        SQLCHAR expected[sizeof(output)];
        std::memset(expected, 0xCC, sizeof(expected));
        std::memset(expected, 0, width + terminator);
        expected[0] = 'C';
        EXPECT_EQ(0, std::memcmp(expected, output, sizeof(output)));
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, column, target, output, sizeof(output), &indicator));
    }
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpVarcharMaxStreamed, odbc_concurrency::kAllModes) {
    const int kTotal = 9000;
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT REPLICATE(CAST('A' AS VARCHAR(MAX)), 9000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::string assembled;
    SQLCHAR buf[1024];
    SQLLEN ind = 0;
    SQLRETURN rc;
    int guard = 0;
    do {
        rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "unexpected rc=" << rc;
        assembled += std::string(reinterpret_cast<const char*>(buf));
        ASSERT_LT(++guard, 1000) << "PLP stream did not terminate";
    } while (rc == SQL_SUCCESS_WITH_INFO);

    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(static_cast<size_t>(kTotal), assembled.size());
    EXPECT_EQ(std::string(kTotal, 'A'), assembled);

    // Stream exhausted: a further call for the same column yields SQL_NO_DATA.
    rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_EQ(SQL_NO_DATA, rc);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(GetDataUtf16Test, NullSourcesPreserveCharacterBuffers,
                  odbc_concurrency::kAllModes) {
    for (const char* type : {"INT", "VARCHAR(8)", "NVARCHAR(8)",
                             "VARCHAR(MAX)", "NVARCHAR(MAX)"}) {
        SCOPED_TRACE(type);
        for (SQLSMALLINT target : {SQL_C_CHAR, SQL_C_WCHAR}) {
            SCOPED_TRACE(target);
            for (bool bound : {false, true}) {
                SCOPED_TRACE(bound);
                std::vector<unsigned char> buffer(32, 0x7E);
                SQLLEN indicator = -99;
                if (bound) {
                    ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, target, buffer.data(),
                                                     buffer.size(), &indicator));
                }
                ASSERT_EQ(SQL_SUCCESS, ExecDirect("SELECT CAST(NULL AS " +
                    std::string(type) + "), 1, 2, 3, 4, 5, 6, 7"));
                ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                if (!bound) {
                    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, target, buffer.data(),
                                                     buffer.size(), &indicator));
                }
                EXPECT_EQ(SQL_NULL_DATA, indicator);
                EXPECT_EQ(std::vector<unsigned char>(buffer.size(), 0x7E), buffer);
                EXPECT_EQ("", StmtDiagState());
                ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
                ASSERT_EQ(SQL_SUCCESS, SQLFreeStmt(stmt_, SQL_UNBIND));
            }
        }
    }
}

ODBC_TEST_F_MODES(GetDataUtf16Test, NullAfterBufferedPrefixPreservesWideBuffer,
                  odbc_concurrency::kAllModes) {
    for (SQLLEN capacity : {0, 1, 2, 3, 32}) {
        SCOPED_TRACE(capacity);
        ASSERT_EQ(SQL_SUCCESS, ExecDirect("SELECT 1, CAST(NULL AS NVARCHAR(MAX)), 42"));
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        std::vector<unsigned char> buffer(32, 0x7E);
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_WCHAR, buffer.data(),
                                         capacity, &indicator));
        EXPECT_EQ(SQL_NULL_DATA, indicator);
        EXPECT_EQ(std::vector<unsigned char>(buffer.size(), 0x7E), buffer);
        EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 2, SQL_C_WCHAR, buffer.data(),
                                         capacity, &indicator));
        EXPECT_EQ(std::vector<unsigned char>(buffer.size(), 0x7E), buffer);
        SQLINTEGER next = 0;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 3, SQL_C_SLONG, &next,
                                         sizeof(next), &indicator));
        EXPECT_EQ(42, next);
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

// A NULL value reports SQL_NULL_DATA in the indicator with SQL_SUCCESS.
ODBC_TEST_F_MODES(GetDataLiveTest, NullColumn, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(NULL AS VARCHAR(10)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR buf[16] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NULL_DATA, ind);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// AB#47507: a bare SELECT NULL is a nullable INT column with no CAST. When the
// caller supplies no indicator, SQLGetData must fail with SQLSTATE 22002
// rather than silently succeed and leave the target buffer untouched. This is
// the exact regression reported: mssql-python fetches SQL_INTEGER columns via
// SQL_C_SLONG with a null indicator and relies on the ODBC-mandated error to
// detect NULL, falling back to None only when SQLGetData fails.
ODBC_TEST_F_MODES(GetDataLiveTest, NullColumnWithoutIndicatorReturns22002,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT NULL"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER value = 7;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), nullptr);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22002");
    EXPECT_EQ(7, value) << "a NULL must not disturb the data slot";

    SQLCloseCursor(stmt_);
}

// The same rule holds on the PLP arrival path: VARCHAR(MAX) NULL decodes via
// the distinct SQL_PLP_NULL wire marker and RowWriter::write_null, not the
// fixed/var-length NULL length prefix NullColumn above exercises. Both paths
// must converge on the identical SQLGetData guard.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpNullColumnWithoutIndicatorReturns22002,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(NULL AS VARCHAR(MAX)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR buf[16];
    std::memset(buf, 'Z', sizeof(buf));
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), nullptr);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22002");
    EXPECT_TRUE(std::all_of(buf, buf + sizeof(buf),
                            [](SQLCHAR b) { return b == 'Z'; }))
        << "a NULL must not disturb the data slot";

    SQLCloseCursor(stmt_);
}

// A scalar column followed by a PLP column: the scalar is delivered in one shot,
// then the PLP value streams to completion. Exercises the scalar→PLP transition
// within a single row.
ODBC_TEST_F_MODES(GetDataLiveTest, MixedPlpAndNonPlpColumns, odbc_concurrency::kAllModes) {
    const std::string expected_plp = RepeatToken("x", 128);
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT CAST(42 AS INT) AS c1, "
                      "CAST(REPLICATE(CAST('x' AS VARCHAR(MAX)), 128) AS VARCHAR(MAX)) AS c2"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR num_buf[16] = {0};
    SQLLEN num_ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, num_buf, sizeof(num_buf), &num_ind);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, num_ind);
    EXPECT_STREQ("42", reinterpret_cast<const char*>(num_buf));

    EXPECT_EQ(expected_plp, ReadCharDataInChunks(stmt_, 2, 16));

    SQLCloseCursor(stmt_);
}

// Requesting a later column skips an intervening PLP column: the driver drains
// the unread VARCHAR(MAX) in the middle while advancing to column 3.
ODBC_TEST_F_MODES(GetDataLiveTest, SkipsPlpMiddleColumn, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT CAST('first' AS VARCHAR(10)) AS c1, "
                      "CAST(REPLICATE(CAST('y' AS VARCHAR(MAX)), 64) AS VARCHAR(MAX)) AS c2, "
                      "CAST('third' AS VARCHAR(10)) AS c3"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN rc;
    SQLLEN ind = 0;
    EXPECT_EQ("first", GetChar(1, &rc, &ind));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(5, ind);

    // Column 2 (VARCHAR(MAX)) is never read; requesting column 3 drains it.
    EXPECT_EQ("third", GetChar(3, &rc, &ind));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(5, ind);

    SQLCloseCursor(stmt_);
}

// Two PLP columns in the same row, both streamed: read column 2 (VARCHAR(MAX))
// to completion, skip the PLP column 3, then stream column 4 (VARCHAR(MAX)).
ODBC_TEST_F_MODES(GetDataLiveTest, TwoPlpColumnsStreamedWithSkippedPlpBetween,
                  odbc_concurrency::kAllModes) {
    const std::string expected_c2 = RepeatToken("ab", 500);   // 1000 bytes
    const std::string expected_c4 = RepeatToken("wxyz", 300);  // 1200 bytes
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT CAST(1 AS INT) AS c1, "
                      "REPLICATE(CAST('ab' AS VARCHAR(MAX)), 500) AS c2, "
                      "REPLICATE(CAST('q' AS VARCHAR(MAX)), 128) AS c3, "
                      "REPLICATE(CAST('wxyz' AS VARCHAR(MAX)), 300) AS c4"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected_c2, ReadCharDataInChunks(stmt_, 2, 16));

    // Column 3 (also PLP) is never read; requesting column 4 must drain it.
    EXPECT_EQ(expected_c4, ReadCharDataInChunks(stmt_, 4, 16));

    SQLCloseCursor(stmt_);
}

// Multiple rows: loop SQLFetch and read scalar columns on each row.
ODBC_TEST_F_MODES(GetDataLiveTest, MultiRowScalarColumns, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT n, CAST(n * 10 AS INT) AS m FROM (VALUES (1), (2), (3)) AS v(n) "
                      "ORDER BY n"),
                  SQL_HANDLE_STMT, stmt_);

    for (int row = 1; row <= 3; ++row) {
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLRETURN rc;
        EXPECT_EQ(std::to_string(row), GetChar(1, &rc)) << "row " << row << " col 1";
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

        EXPECT_EQ(std::to_string(row * 10), GetChar(2, &rc)) << "row " << row << " col 2";
        EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    }

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// Multiple rows each carrying a PLP column, streamed to completion on every row.
ODBC_TEST_F_MODES(GetDataLiveTest, MultiRowPlpStreamedPerRow, odbc_concurrency::kAllModes) {
    const std::string expected_r1 = RepeatToken("row1", 250);  // 1000 bytes
    const std::string expected_r2 = RepeatToken("row2", 300);  // 1200 bytes
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT 1 AS n, REPLICATE(CAST('row1' AS VARCHAR(MAX)), 250) AS c "
                      "UNION ALL "
                      "SELECT 2 AS n, REPLICATE(CAST('row2' AS VARCHAR(MAX)), 300) AS c "
                      "ORDER BY n"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLRETURN rc;
    EXPECT_EQ("1", GetChar(1, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(expected_r1, ReadCharDataInChunks(stmt_, 2, 16));

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("2", GetChar(1, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(expected_r2, ReadCharDataInChunks(stmt_, 2, 16));

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// Advancing to the next row while the current row still has an in-progress PLP
// stream: SQLFetch must drain the unfinished PLP value and position on row 2.
ODBC_TEST_F_MODES(GetDataLiveTest, FetchDrainsPartiallyReadPlpFromPriorRow,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT 1 AS n, REPLICATE(CAST('aaaa' AS VARCHAR(MAX)), 500) AS c "
                      "UNION ALL "
                      "SELECT 2 AS n, CAST('second' AS VARCHAR(MAX)) AS c "
                      "ORDER BY n"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR buf[8] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 2, SQL_C_CHAR, buf, sizeof(buf), &ind);
    ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO) << "rc=" << rc;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc) << "partial read of a 2000-byte value";

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("2", GetChar(1, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("second", GetChar(2, &rc));
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: assert the separate SET batch occurs only when the
// effective setting changes. The live test measures the bytes SQL Server returns.
ODBC_TEST_F(GetDataLiveTest, MaxLengthCapsPlpBeforeBufferConversion) {
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLSetStmtAttr(stmt_, SQL_ATTR_MAX_LENGTH, reinterpret_cast<SQLPOINTER>(100), 0));
    EXPECT_EQ("01S02", StmtDiagState());
    struct Case {
        const char* expression;
        SQLSMALLINT target;
        SQLLEN terminator;
        SQLLEN bytes;
    };
    const Case cases[] = {
        {"REPLICATE(CAST('a' AS varchar(max)),9000)", SQL_C_CHAR, 1, 8000},
        {"REPLICATE(CAST(N'a' AS nvarchar(max)),9000)", SQL_C_WCHAR, sizeof(SQLWCHAR), 8000},
        {"CONVERT(varbinary(max),REPLICATE(CAST('a' AS varchar(max)),9000))", SQL_C_BINARY, 0, 8000},
        // The next UTF-8 character needs three bytes; only one is left under TEXTSIZE.
        {"CAST((REPLICATE(CAST(N'a' AS nvarchar(max)),7999)+NCHAR(8364)) "
         "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS varchar(max))", SQL_C_BINARY, 0, 7999},
    };
    for (const auto& c : cases) {
        std::vector<SQLCHAR> expected(c.bytes, 'a');
        if (c.target == SQL_C_WCHAR) {
            const SQLWCHAR unit = 'a';
            for (size_t i = 0; i < expected.size(); i += sizeof(unit)) {
                std::memcpy(expected.data() + i, &unit, sizeof(unit));
            }
        }
        for (const bool bound : {false, true}) {
            for (const SQLLEN size : {c.bytes + c.terminator, SQLLEN{4096}}) {
                SCOPED_TRACE(::testing::Message() << c.expression << " bound=" << bound
                                                  << " buffer bytes=" << size);
                ASSERT_SQL_OK(ExecDirect(std::string("SELECT ") + c.expression), SQL_HANDLE_STMT, stmt_);
                std::vector<SQLCHAR> buffer(size, 0xCC);
                SQLLEN length = -1;
                if (bound) {
                    ASSERT_EQ(SQL_SUCCESS, SQLBindCol(stmt_, 1, c.target, buffer.data(), size, &length));
                } else {
                    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
                }
                const auto rc = bound ? SQLFetch(stmt_)
                                      : SQLGetData(stmt_, 1, c.target, buffer.data(), size, &length);
                const SQLLEN copied = (std::min)(c.bytes, size - c.terminator);
                ASSERT_EQ(copied == c.bytes ? SQL_SUCCESS : SQL_SUCCESS_WITH_INFO, rc);
                EXPECT_EQ(copied == c.bytes ? "" : "01004", StmtDiagState());
                EXPECT_EQ(c.bytes, length);
                EXPECT_TRUE(std::equal(expected.begin(), expected.begin() + copied, buffer.begin()));
                if (!bound && copied < c.bytes) {
                    ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, c.target, buffer.data(), size, &length));
                    EXPECT_EQ(c.bytes - copied, length);
                    EXPECT_TRUE(std::equal(expected.begin() + copied, expected.end(), buffer.begin()));
                    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, c.target, buffer.data(), size, &length));
                }
                ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
                ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
            }
        }
    }
}

ODBC_TEST_F(GetDataLiveTest, MaxLengthFollowsExecutingStatement) {
    auto expect_textsize = [](SQLHSTMT stmt, SQLINTEGER expected) {
        auto sql = ODBCTestUtils::ToSqlTStr("SELECT @@TEXTSIZE");
        ASSERT_SQL_OK(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(sql.c_str()), SQL_NTS), SQL_HANDLE_STMT, stmt);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt));
        SQLINTEGER size = 0;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt, 1, SQL_C_SLONG, &size, sizeof(size), nullptr));
        EXPECT_EQ(expected, size);
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt));
    };
    ASSERT_EQ(SQL_SUCCESS, SQLSetConnectAttr(dbc_, SQL_ATTR_MAX_LENGTH, reinterpret_cast<SQLPOINTER>(9001), 0));
    SQLHSTMT other = AllocStmt();
    ASSERT_NE(nullptr, other);
    expect_textsize(stmt_, 9001);
    expect_textsize(other, 9001);
    ASSERT_EQ(SQL_SUCCESS, SQLSetStmtAttr(stmt_, SQL_ATTR_MAX_LENGTH, nullptr, 0));
    expect_textsize(stmt_, -1);
    expect_textsize(other, 9001);
    ASSERT_EQ(SQL_SUCCESS, SQLSetConnectAttr(dbc_, SQL_ATTR_MAX_LENGTH, reinterpret_cast<SQLPOINTER>(8001), 0));
    expect_textsize(stmt_, 8001);
    ASSERT_EQ(SQL_SUCCESS, SQLSetConnectAttr(dbc_, SQL_ATTR_MAX_LENGTH, nullptr, 0));
    expect_textsize(other, -1);
    FreeStmt(other);
}

// Closing the cursor mid-PLP discards the rest of the value, so the connection
// takes the next query and the statement re-executes.
// Benefits-from-mock-tds: show whether the close drained the remaining PLP
// chunks or sent an attention, which the results cannot reveal.
ODBC_TEST_F_MODES(GetDataLiveTest, PartialPlpReadThenCloseReleasesConnection,
                  odbc_concurrency::kAllModes) {
    constexpr SQLLEN kTotal = 20000;
    const std::string sql = "SELECT REPLICATE(CAST('a' AS varchar(max)), 20000), 7";
    for (const bool close_cursor : {true, false}) {
        SCOPED_TRACE(close_cursor ? "SQLCloseCursor" : "SQLFreeStmt(SQL_CLOSE)");
        ASSERT_SQL_OK(ExecDirect(sql), SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        std::vector<SQLCHAR> buffer(kTotal + 1);
        SQLLEN indicator = -99;
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
                  SQLGetData(stmt_, 1, SQL_C_CHAR, buffer.data(), 101, &indicator));
        EXPECT_EQ("01004", StmtDiagState());
        EXPECT_EQ(kTotal, indicator);
        ASSERT_EQ(SQL_SUCCESS, close_cursor ? SQLCloseCursor(stmt_) : SQLFreeStmt(stmt_, SQL_CLOSE));

        SQLHSTMT next = AllocStmt();
        ASSERT_NE(nullptr, next);
        auto query = ODBCTestUtils::ToSqlTStr("SELECT 8");
        ASSERT_SQL_OK(SQLExecDirect(next, const_cast<SQLTCHAR*>(query.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, next);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(next));
        SQLINTEGER value = -1;
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(next, 1, SQL_C_SLONG, &value, 0, nullptr));
        EXPECT_EQ(8, value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(next));
        FreeStmt(next);

        ASSERT_SQL_OK(ExecDirect(sql), SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_CHAR, buffer.data(),
                                          static_cast<SQLLEN>(buffer.size()), &indicator));
        EXPECT_EQ(kTotal, indicator);
        EXPECT_EQ(std::string(kTotal, 'a'), reinterpret_cast<const char*>(buffer.data()));
        ASSERT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 2, SQL_C_SLONG, &value, 0, nullptr));
        EXPECT_EQ(7, value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
    }
}

// SQLMoreResults mid-PLP discards the rest of the value and the unread row, then
// moves to the batch's next result set.
// Benefits-from-mock-tds: show that the skipped PLP chunks and row were read off
// the wire rather than cancelled, which the results cannot reveal.
ODBC_TEST_F_MODES(GetDataLiveTest, PartialPlpReadThenMoreResultsReachesNextResult,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST('a' AS varchar(max)), 20000) "
                             "UNION ALL SELECT 'unread'; SELECT 'next'"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    SQLCHAR prefix[101] = {};
    SQLLEN indicator = -99;
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_CHAR, prefix, sizeof(prefix), &indicator));
    EXPECT_EQ("01004", StmtDiagState());
    EXPECT_EQ(20000, indicator);

    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    EXPECT_EQ("", StmtDiagState());
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    SQLRETURN rc = SQL_ERROR;
    EXPECT_EQ("next", GetChar(1, &rc));
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
}

// Requesting a column past the end of the row returns SQLSTATE 07009.
ODBC_TEST_F_MODES(GetDataLiveTest, ColumnBeyondEndReturns07009, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(123 AS INT) AS c1"), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR buf[16] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 2, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");

    SQLCloseCursor(stmt_);
}

// An empty VARCHAR(MAX) reports a 0-length indicator with SQL_SUCCESS.
ODBC_TEST_F_MODES(GetDataLiveTest, EmptyVarcharMaxChar, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('' AS VARCHAR(MAX)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR buf[16] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, ind);

    SQLCloseCursor(stmt_);
}

// An empty NVARCHAR(MAX) read as SQL_C_WCHAR reports a 0-length indicator.
ODBC_TEST_F_MODES(GetDataLiveTest, EmptyNvarcharMaxWchar, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'' AS NVARCHAR(MAX)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR buf[16] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, sizeof(buf), &ind);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, ind);

    SQLCloseCursor(stmt_);
}

// A zero-length value is not NULL: SQLGetData succeeds with indicator 0 and
// writes only the terminator. Covers the types with no dedicated empty-value
// test; VARBINARY(n), VARBINARY(MAX), VARCHAR(MAX), and NVARCHAR(MAX) have their
// own tests above, and IMAGE is in binary_fetch_test.cpp.
// Benefits-from-mock-tds: send each type's zero-length encoding (PLP length 0
// with its terminator, non-PLP length 0) directly, not via SQL Server casts.
ODBC_TEST_F_MODES(GetDataLiveTest, EmptyValuesAreZeroLengthNotNull, odbc_concurrency::kAllModes) {
    struct Column {
        const char* expression;
        SQLSMALLINT c_type;
    };
    const Column columns[] = {
        {"CAST('' AS VARCHAR(10))", SQL_C_CHAR},
        {"CAST(N'' AS NVARCHAR(10))", SQL_C_WCHAR},
        {"CAST('' AS TEXT)", SQL_C_CHAR},
        {"CAST(N'' AS NTEXT)", SQL_C_WCHAR},
        {"CAST(N'' AS XML)", SQL_C_WCHAR},
    };
    std::string sql = "SELECT ";
    for (size_t i = 0; i < sizeof(columns) / sizeof(columns[0]); ++i) {
        sql += (i == 0 ? "" : ", ") + std::string(columns[i].expression);
    }
    ASSERT_SQL_OK(ExecDirect(sql), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLUSMALLINT ordinal = 1;
    for (const Column& column : columns) {
        SCOPED_TRACE(column.expression);
        alignas(8) SQLCHAR buffer[32];
        std::memset(buffer, 0x5A, sizeof(buffer));
        SQLLEN indicator = -99;
        const SQLRETURN rc =
            SQLGetData(stmt_, ordinal++, column.c_type, buffer, sizeof(buffer), &indicator);
        EXPECT_EQ(SQL_SUCCESS, rc) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(0, indicator);
        if (column.c_type == SQL_C_CHAR) {
            EXPECT_EQ(0, buffer[0]) << "terminator";
        } else if (column.c_type == SQL_C_WCHAR) {
            SQLWCHAR first = 1;
            std::memcpy(&first, buffer, sizeof(first));
            EXPECT_EQ(0, first) << "terminator";
        }
    }
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// A NULL reads as SQL_SUCCESS with SQL_NULL_DATA through its natural C target.
// Covers the types with no dedicated NULL test; INT, DATETIME2, SQL_VARIANT,
// VARCHAR(n), VARCHAR(MAX), NVARCHAR(MAX), VARBINARY(n), VARBINARY(MAX), and
// IMAGE are tested elsewhere. The spec requires only the indicator; the target
// buffer is also checked to be untouched except for SQL_C_NUMERIC, which
// msodbcsql 18 writes on NULL (measured).
// Benefits-from-mock-tds: send each type's NULL encoding (PLP NULL, 0xFFFF
// short-length NULL, legacy LOB without a text pointer) directly.
ODBC_TEST_F_MODES(GetDataLiveTest, NullReportsNullDataAcrossTypedTargets,
                  odbc_concurrency::kAllModes) {
    struct Column {
        const char* sql_type;
        SQLSMALLINT c_type;
    };
    const Column columns[] = {
        {"BIT", SQL_C_BIT},
        {"TINYINT", SQL_C_UTINYINT},
        {"SMALLINT", SQL_C_SSHORT},
        {"BIGINT", SQL_C_SBIGINT},
        {"REAL", SQL_C_FLOAT},
        {"FLOAT", SQL_C_DOUBLE},
        {"DECIMAL(18,4)", SQL_C_NUMERIC},
        {"NUMERIC(10,2)", SQL_C_CHAR},
        {"MONEY", SQL_C_CHAR},
        {"SMALLMONEY", SQL_C_DOUBLE},
        {"DATE", SQL_C_TYPE_DATE},
        {"TIME(7)", SQL_C_SS_TIME2},
        {"DATETIME", SQL_C_TYPE_TIMESTAMP},
        {"SMALLDATETIME", SQL_C_TYPE_TIMESTAMP},
        {"DATETIMEOFFSET(7)", SQL_C_SS_TIMESTAMPOFFSET},
        {"UNIQUEIDENTIFIER", SQL_C_GUID},
        {"CHAR(10)", SQL_C_CHAR},
        {"NCHAR(10)", SQL_C_WCHAR},
        {"NVARCHAR(10)", SQL_C_WCHAR},
        {"BINARY(10)", SQL_C_BINARY},
        {"TEXT", SQL_C_CHAR},
        {"NTEXT", SQL_C_WCHAR},
        {"XML", SQL_C_WCHAR},
    };
    std::string sql = "SELECT ";
    for (size_t i = 0; i < sizeof(columns) / sizeof(columns[0]); ++i) {
        sql += (i == 0 ? "CAST(NULL AS " : ", CAST(NULL AS ") + std::string(columns[i].sql_type) +
               ")";
    }
    ASSERT_SQL_OK(ExecDirect(sql), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLUSMALLINT ordinal = 1;
    for (const Column& column : columns) {
        SCOPED_TRACE(column.sql_type);
        alignas(8) SQLCHAR buffer[64];
        std::memset(buffer, 0x5A, sizeof(buffer));
        SQLLEN indicator = -99;
        const SQLRETURN rc =
            SQLGetData(stmt_, ordinal++, column.c_type, buffer, sizeof(buffer), &indicator);
        EXPECT_EQ(SQL_SUCCESS, rc) << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(SQL_NULL_DATA, indicator);
        if (column.c_type != SQL_C_NUMERIC) {
            EXPECT_TRUE(std::all_of(std::begin(buffer), std::end(buffer),
                                    [](SQLCHAR b) { return b == 0x5A; }))
                << "target buffer was written";
        }
    }
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// A tiny caller buffer forces many continuation calls; the reassembled value
// must equal the full payload and at least one call reports truncation.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpTinyBufferManyCalls, odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("abc", 200);  // 600 bytes
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::string observed;
    bool saw_success_with_info = false;
    int guard = 0;
    while (true) {
        SQLCHAR buf[4] = {0};  // 3 usable bytes per call after NUL
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "unexpected rc=" << rc;
        observed.append(reinterpret_cast<const char*>(buf));
        if (rc == SQL_SUCCESS_WITH_INFO) {
            saw_success_with_info = true;
        } else {
            break;
        }
        ASSERT_LT(++guard, 1000) << "PLP stream did not terminate";
    }

    EXPECT_TRUE(saw_success_with_info);
    EXPECT_EQ(expected, observed);

    SQLCloseCursor(stmt_);
}

// A known-length PLP value (server sends the total up front) reports the
// concrete bytes-still-available indicator on every SQLGetData call, counting
// down as the value drains — never SQL_NO_TOTAL. On each call StrLen_or_Ind is
// the bytes available *before* that call's copy, so it equals
// `kTotal - bytes_consumed_by_prior_calls` for both the truncated
// (SQL_SUCCESS_WITH_INFO) chunks and the final (SQL_SUCCESS) chunk. This matches
// the reference msodbcsql driver, so the assertion runs on both legs.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpKnownLengthIndicatorCountsDown, odbc_concurrency::kAllModes) {
    const int kTotal = 20000;
    ASSERT_SQL_OK(ExecDirect(
                      "SELECT REPLICATE(CAST('A' AS VARCHAR(MAX)), 20000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    bool saw_success_with_info = false;
    std::string assembled;
    int guard = 0;
    while (true) {
        const size_t consumed_before = assembled.size();
        SQLCHAR buf[4096] = {0};
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "unexpected rc=" << rc;
        EXPECT_NE(ind, SQL_NO_TOTAL)
            << "a known-length value must report a concrete remaining count";
        EXPECT_EQ(static_cast<SQLLEN>(kTotal - consumed_before), ind)
            << "indicator must be bytes-available-before-this-call";
        assembled.append(reinterpret_cast<const char*>(buf));
        if (rc == SQL_SUCCESS_WITH_INFO) {
            saw_success_with_info = true;
        } else {
            break;
        }
        ASSERT_LT(++guard, 1000) << "PLP stream did not terminate";
    }

    EXPECT_TRUE(saw_success_with_info)
        << "a 20 KB value must truncate at least once before draining";
    EXPECT_EQ(static_cast<size_t>(kTotal), assembled.size());

    SQLCloseCursor(stmt_);
}

// Every truncated SQL_C_CHAR chunk of an ASCII VARCHAR(MAX) fills the buffer:
// 2038 bytes plus the terminator in a 2039-byte buffer, matching msodbcsql. The
// PLP refill once reserved room / 3, returning 679 bytes per chunk.
// Benefits-from-mock-tds: place the PLP chunk boundaries at and around the
// buffer boundary; SQL Server picks them, so this cannot steer them.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxAsciiFillsEveryTruncatedCharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST('A' AS VARCHAR(MAX)), 24000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(stmt_, 1, SQL_C_CHAR,
                                           std::vector<SQLCHAR>(24000, 'A'), 2039);
    SQLCloseCursor(stmt_);
}

// A truncated SQL_C_CHAR chunk fills the buffer even when that splits a UTF-8
// character: SQLGetData truncates "to BufferLength less the length of a
// null-termination character", with no exception for character boundaries, and
// the rest of the character opens the next chunk. Measured, not assumed:
// msodbcsql 18 in a process whose ANSI code page is UTF-8 returns these exact
// bytes for all three sources below. Both drivers deliver SQL_C_CHAR in the
// client encoding, so this needs a UTF-8 client; in single-byte code pages such
// as CP1252 nothing can split.
// Benefits-from-mock-tds: supply the exact collation bytes and end a PLP chunk
// inside the euro sign; SQL Server decides both here.
ODBC_TEST_F_MODES(GetDataLiveTest, CharChunksSplitAUtf8CharacterToFillBuffer,
                  odbc_concurrency::kAllModes) {
    if (ODBCTestUtils::Utf8ToNativeClient("\xE2\x82\xAC") != "\xE2\x82\xAC") {
        GTEST_SKIP() << "requires a UTF-8 client encoding to split a character";
    }
    const char* const sources[] = {
        "SELECT REPLICATE(CAST(N'aaaaa' + NCHAR(0x20AC) "
        "COLLATE Latin1_General_100_CI_AS AS VARCHAR(MAX)), 1000)",
        "SELECT CAST(REPLICATE(N'aaaaa' + NCHAR(0x20AC), 10) "
        "COLLATE Latin1_General_100_CI_AS AS VARCHAR(100))",
        "SELECT REPLICATE(CAST(N'aaaaa' + NCHAR(0x20AC) AS NVARCHAR(MAX)), 1000)",
    };
    const std::string expected[] = {"aaaaa\xE2\x82", "\xAC" "aaaaa\xE2", "\x82\xAC" "aaaaa"};
    for (const char* source : sources) {
        SCOPED_TRACE(source);
        ASSERT_SQL_OK(ExecDirect(source), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        for (const std::string& chunk : expected) {
            SCOPED_TRACE(chunk);
            SQLCHAR buffer[8] = {};
            SQLLEN indicator = -1;
            const SQLRETURN rc =
                SQLGetData(stmt_, 1, SQL_C_CHAR, buffer, sizeof(buffer), &indicator);
            ASSERT_EQ(SQL_SUCCESS_WITH_INFO, rc);
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
            EXPECT_EQ(chunk, reinterpret_cast<const char*>(buffer));
        }
        SQLCloseCursor(stmt_);
    }
}

// The non-PLP narrow paths. VARCHAR(n) arrives materialized rather than
// streamed, and TEXT is the legacy LOB stream. ASCII, for the reason given on
// NvarcharMaxAsciiFillsEveryTruncatedCharBuffer below.
// Benefits-from-mock-tds: split the value across TDS packets at the buffer
// boundary; the negotiated packet size decides the split here.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharFillsEveryTruncatedCharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(REPLICATE('A', 8000) AS VARCHAR(8000)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(stmt_, 1, SQL_C_CHAR,
                                           std::vector<SQLCHAR>(8000, 'A'), 2039);
    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: split the legacy LOB value across TDS packets at the
// buffer boundary; the negotiated packet size decides the split here.
ODBC_TEST_F_MODES(GetDataLiveTest, TextFillsEveryTruncatedCharBuffer, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(REPLICATE(CAST('A' AS VARCHAR(MAX)), 24000) AS TEXT) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(stmt_, 1, SQL_C_CHAR,
                                           std::vector<SQLCHAR>(24000, 'A'), 2039);
    SQLCloseCursor(stmt_);
}

// Binary data has no terminator, so every truncated chunk must fill all of
// BufferLength. The pattern includes 0x00 and the helper's 0x5A sentinel, so
// neither a zero scan nor an untouched buffer could pass by accident.
// REPLICATE converts a binary argument to varchar, so the outer cast is what
// makes the column varbinary(max) rather than a character value read as bytes.
// Benefits-from-mock-tds: place the PLP chunk boundaries at and around the
// buffer boundary; SQL Server picks them, so this cannot steer them.
ODBC_TEST_F_MODES(GetDataLiveTest, VarbinaryMaxFillsEveryTruncatedBinaryBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(REPLICATE(CAST(0x00FF5A01 AS VARBINARY(MAX)), 6000) "
                   "AS VARBINARY(MAX)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(
        stmt_, 1, SQL_C_BINARY, RepeatUnits<SQLCHAR>({0x00, 0xFF, 0x5A, 0x01}, 24000), 2039,
        /*terminated=*/false);
    SQLCloseCursor(stmt_);
}

// Exact fit: the value divides evenly into full chunks, so the last chunk is
// exactly payload-sized. That is where truncation flips to SQL_SUCCESS and a
// terminator off-by-one would surface; every case above ends on a short chunk.
// 24000 = 12 x 2000: 2000 characters plus the terminator in a 2001-byte buffer,
// or 2000 bytes in a 2000-byte binary buffer.
// Benefits-from-mock-tds: end the final PLP chunk exactly at the last buffer
// boundary, so the terminator chunk arrives as a separate read.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxExactFitFinalCharChunkSucceeds,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST('A' AS VARCHAR(MAX)), 24000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(stmt_, 1, SQL_C_CHAR,
                                           std::vector<SQLCHAR>(24000, 'A'), 2001);
    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: end the final PLP chunk exactly at the last buffer
// boundary, so the terminator chunk arrives as a separate read.
ODBC_TEST_F_MODES(GetDataLiveTest, VarbinaryMaxExactFitFinalBinaryChunkSucceeds,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(REPLICATE(CAST(0x00FF5A01 AS VARBINARY(MAX)), 6000) "
                   "AS VARBINARY(MAX)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(
        stmt_, 1, SQL_C_BINARY, RepeatUnits<SQLCHAR>({0x00, 0xFF, 0x5A, 0x01}, 24000), 2000,
        /*terminated=*/false);
    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: split the value across TDS packets at the buffer
// boundary; the negotiated packet size decides the split here.
ODBC_TEST_F_MODES(GetDataLiveTest, BinaryFillsEveryTruncatedBinaryBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(REPLICATE(CAST(0x00FF5A01 AS VARBINARY(MAX)), 2000) "
                             "AS BINARY(8000)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(
        stmt_, 1, SQL_C_BINARY, RepeatUnits<SQLCHAR>({0x00, 0xFF, 0x5A, 0x01}, 8000), 1021,
        /*terminated=*/false);
    SQLCloseCursor(stmt_);
}

// The wide paths of the same contract. Each source and target pair has its own
// conversion, so each could reserve worst-case room per unit the way the narrow
// PLP path once did. Values mix ASCII, Latin-1 (U+00E9), and CJK (U+4E2D) units.

// UTF-16 to UTF-16, streamed as PLP.
// Benefits-from-mock-tds: end a PLP chunk on an odd byte, inside a UTF-16 code
// unit; SQL Server sends whole units, so this cannot.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxFillsEveryTruncatedWcharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT LEFT(REPLICATE(CAST(N'a' + NCHAR(233) + NCHAR(20013) "
                             "AS NVARCHAR(MAX)), 8000), 24000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLWCHAR>(
        stmt_, 1, SQL_C_WCHAR, RepeatUnits<SQLWCHAR>({'a', 0x00E9, 0x4E2D}, 24000), 2039);
    SQLCloseCursor(stmt_);
}

// A CP1252 VARCHAR(MAX) widened to UTF-16.
// Benefits-from-mock-tds: place the PLP chunk boundaries at and around the
// buffer boundary; SQL Server picks them, so this cannot steer them.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxCp1252FillsEveryTruncatedWcharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST(N'a' + NCHAR(233) "
                             "COLLATE Latin1_General_100_CI_AS AS VARCHAR(MAX)), 12000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLWCHAR>(stmt_, 1, SQL_C_WCHAR,
                                            RepeatUnits<SQLWCHAR>({'a', 0x00E9}, 24000), 2039);
    SQLCloseCursor(stmt_);
}

// An NVARCHAR(MAX) narrowed to SQL_C_CHAR. ASCII only: SQL_C_CHAR uses the
// client encoding (AB#47564), and ASCII is identical in every encoding this
// suite runs under, while still exposing worst-case reservation per unit.
// Benefits-from-mock-tds: end a PLP chunk on an odd byte, inside a UTF-16 code
// unit; SQL Server sends whole units, so this cannot.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxAsciiFillsEveryTruncatedCharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST(N'A' AS NVARCHAR(MAX)), 24000) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLCHAR>(stmt_, 1, SQL_C_CHAR,
                                           std::vector<SQLCHAR>(24000, 'A'), 2039);
    SQLCloseCursor(stmt_);
}

// A non-PLP NVARCHAR(4000), which arrives materialized rather than streamed.
// Benefits-from-mock-tds: split the value across TDS packets inside a UTF-16
// code unit; the negotiated packet size decides the split here.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharFillsEveryTruncatedWcharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(REPLICATE(N'a' + NCHAR(233) + NCHAR(20013), 1333) "
                             "+ N'a' AS NVARCHAR(4000)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLWCHAR>(
        stmt_, 1, SQL_C_WCHAR, RepeatUnits<SQLWCHAR>({'a', 0x00E9, 0x4E2D}, 4000), 1021);
    SQLCloseCursor(stmt_);
}

// NTEXT, the legacy LOB stream.
// Benefits-from-mock-tds: split the legacy LOB value across TDS packets inside
// a UTF-16 code unit; the negotiated packet size decides the split here.
ODBC_TEST_F_MODES(GetDataLiveTest, NtextFillsEveryTruncatedWcharBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(LEFT(REPLICATE(CAST(N'a' + NCHAR(233) + NCHAR(20013) "
                             "AS NVARCHAR(MAX)), 8000), 24000) AS NTEXT) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ExpectEveryTruncatedChunkFull<SQLWCHAR>(
        stmt_, 1, SQL_C_WCHAR, RepeatUnits<SQLWCHAR>({'a', 0x00E9, 0x4E2D}, 24000), 2039);
    SQLCloseCursor(stmt_);
}

// XML, which the server sends as a UTF-16 PLP stream.
// Benefits-from-mock-tds: end a PLP chunk on an odd byte, inside a UTF-16 code
// unit; SQL Server sends whole units, so this cannot.
ODBC_TEST_F_MODES(GetDataLiveTest, XmlFillsEveryTruncatedWcharBuffer, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'<r>' + LEFT(REPLICATE(CAST(N'a' + NCHAR(233) + "
                             "NCHAR(20013) AS NVARCHAR(MAX)), 8000), 23993) + N'</r>' AS XML) "
                             "AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    std::vector<SQLWCHAR> expected = {'<', 'r', '>'};
    const std::vector<SQLWCHAR> body = RepeatUnits<SQLWCHAR>({'a', 0x00E9, 0x4E2D}, 23993);
    expected.insert(expected.end(), body.begin(), body.end());
    for (SQLWCHAR unit : {'<', '/', 'r', '>'}) {
        expected.push_back(unit);
    }
    ExpectEveryTruncatedChunkFull<SQLWCHAR>(stmt_, 1, SQL_C_WCHAR, expected, 2039);
    SQLCloseCursor(stmt_);
}

// NVARCHAR(MAX) delivered as SQL_C_WCHAR round-trips the UTF-16 content.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxWideRoundTrip, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'wide chars' AS NVARCHAR(MAX)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR buf[64] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, sizeof(buf), &ind);
    EXPECT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    // 10 UTF-16 code units × 2 bytes.
    EXPECT_EQ(20, ind);

    const SQLWCHAR expected[] = {'w', 'i', 'd', 'e', ' ', 'c', 'h', 'a', 'r', 's', 0};
    EXPECT_EQ(0, std::memcmp(buf, expected, sizeof(expected)));

    SQLCloseCursor(stmt_);
}

// Character text that is not a valid literal for a numeric C target is rejected
// with 22018 and does not consume the column, so a follow-up call with a
// supported type still returns the value. Before the P1a source-type
// conversions this pairing was simply unimplemented and reported HYC00.
//
// msodbcsql consumes the column after the failed conversion and returns
// SQL_NO_DATA from the follow-up call.
ODBC_TEST_F_MODES(GetDataLiveTest, InvalidCharacterForNumericTargetIs22018ThenValueReadable,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('hello' AS VARCHAR(20)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLSMALLINT sbuf = 0;
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_SSHORT, &sbuf, 0, &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22018");

    SQLRETURN rc2;
    EXPECT_EQ("hello", GetChar(1, &rc2, &ind));
    EXPECT_SQL_OK(rc2, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(5, ind);

    SQLCloseCursor(stmt_);
}

// An unsupported C target type is rejected with HYC00 and does not consume the
// column. SQL_C_NUMERIC is the durable anchor for this: emitting the
// SQL_NUMERIC_STRUCT is not implemented, recorded as a tracked gap (AB#47816)
// in the "Known divergences from msodbcsql" table in
// docs/typed-columnar-fetch-plan.md. Retarget this test at another unimplemented
// C type when that gap closes, rather than deleting the coverage.
ODBC_TEST_F_MODES(GetDataLiveTest, UnsupportedCTypeReturnsHyc00ThenValueReadable,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('hello' AS VARCHAR(20)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQL_NUMERIC_STRUCT nbuf{};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_NUMERIC, &nbuf, sizeof(nbuf), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");

    SQLRETURN rc2;
    EXPECT_EQ("hello", GetChar(1, &rc2, &ind));
    EXPECT_SQL_OK(rc2, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(5, ind);

    SQLCloseCursor(stmt_);
}

// Jumping to a later column while a PLP stream is still open is incorrect usage
// per the ODBC spec. The driver must clear the stale stream, drain the partially
// read column, and return the later column's value rather than corrupt the row.
ODBC_TEST_F_MODES(GetDataLiveTest, PartialPlpReadThenJumpToLaterColumnClearsStaleStream,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1, "
                   "CAST(42 AS INT) AS c2"),
        SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // One tiny read of c1 opens the PLP stream but leaves it mid-value.
    SQLCHAR buf[4] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind);
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO, rc);

    // Jumping to c2 must discard the stale c1 stream, drain the remaining c1
    // bytes off the wire, and yield c2's value.
    SQLRETURN rc2;
    SQLLEN c2_ind = 0;
    EXPECT_EQ("42", GetChar(2, &rc2, &c2_ind));
    EXPECT_SQL_OK(rc2, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, c2_ind);

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(GetDataLiveTest, PlpColumnToShortTarget, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('123' AS VARCHAR(MAX)) AS c1"),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLSMALLINT sbuf = 0;
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_SSHORT, &sbuf, 0, &ind);
    EXPECT_EQ(SQL_SUCCESS, rc);
    EXPECT_EQ(123, sbuf);
    EXPECT_EQ(sizeof(sbuf), ind);
    EXPECT_EQ("", StmtDiagState());

    SQLCloseCursor(stmt_);
}

// ===================================================================
// Non-PLP resumable SQLGetData (regression coverage for column-wise
// truncated reads). A fixed-size varchar(n)/nvarchar(n) column larger than
// the caller buffer must be deliverable across repeated calls, and a length
// probe must not consume the column — exactly as a PLP column behaves.
// ===================================================================

// A length probe must report the total length with 01004 and leave the column
// readable, so the app can re-call with a right-sized buffer. BufferLength 1
// (room for the terminator only) is the portable probe form: the Windows Driver
// Manager rejects a NULL pointer and a 0 length for character C types.
ODBC_TEST_F_MODES(GetDataLiveTest, NonPlpProbeThenFetchReturnsValue, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(REPLICATE('0123456789', 10) AS VARCHAR(100)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // Probe: 1-byte buffer holds only the terminator, so this truncates and
    // reports the full length without consuming the column.
    SQLCHAR probe[1] = {0};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_CHAR, probe, sizeof(probe), &ind);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_EQ(100, ind) << "probe must report the full length";
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    // A second call with a real buffer must still return the whole value.
    SQLCHAR buf[256] = {0};
    SQLLEN ind2 = 0;
    SQLRETURN rc2 = SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind2);
    ASSERT_SQL_OK(rc2, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(RepeatToken("0123456789", 10),
              std::string(reinterpret_cast<const char*>(buf)));

    SQLCloseCursor(stmt_);
}

// A non-PLP character column larger than the caller's buffer must be delivered
// across repeated calls, exactly as a PLP column is.
ODBC_TEST_F_MODES(GetDataLiveTest, NonPlpChunkedReadAccumulatesFullValue,
                  odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("0123456789", 100);  // 1000 bytes
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(REPLICATE('0123456789', 100) AS VARCHAR(1000)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // 100-byte buffer over a 1000-byte value: 11 calls, ten SUCCESS_WITH_INFO
    // then one SUCCESS. Before the fix this delivered one chunk then SQL_NO_DATA.
    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 100));

    SQLCloseCursor(stmt_);
}

// ===================================================================
// Chunked PLP transcoding into SQL_C_CHAR / SQL_C_WCHAR (regression coverage
// for the UTF-16->UTF-8 framing defect). The SQL_C_WCHAR path is the control;
// the SQL_C_CHAR path is where the byte-shift/overflow bug lived.
// ===================================================================

// Control: nvarchar(max) delivered as SQL_C_WCHAR in small chunks round-trips.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxToWcharChunkedRoundTrip,
                  odbc_concurrency::kAllModes) {
    const std::string ascii = RepeatToken("0123456789", 300);  // 3000 chars
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'0123456789' AS NVARCHAR(MAX)), 300) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::u16string observed;
    int guard = 0;
    while (true) {
        SQLWCHAR wbuf[17] = {0};  // 16 code units + terminator
        SQLLEN ind = 0;
        SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_WCHAR, wbuf, sizeof(wbuf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "unexpected rc=" << rc;
        for (size_t i = 0; wbuf[i] != 0; ++i) {
            observed.push_back(static_cast<char16_t>(wbuf[i]));
        }
        if (rc == SQL_SUCCESS) {
            break;
        }
        ASSERT_LT(++guard, 10000);
    }
    ASSERT_EQ(ascii.size(), observed.size());
    for (size_t i = 0; i < ascii.size(); ++i) {
        ASSERT_EQ(static_cast<char16_t>(ascii[i]), observed[i])
            << "first mismatch at code unit " << i;
    }

    SQLCloseCursor(stmt_);
}

// nvarchar(max) delivered as SQL_C_CHAR in small chunks must reassemble
// byte-for-byte. ASCII content keeps the output one byte per unit so a framing error
// surfaces as a shifted or dropped byte. Buffer size 1024 is the one the
// reviewer used to pin the original defect (first mismatch at byte 511).
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxToCharChunkedAsciiRoundTrip,
                  odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("0123456789", 300);  // 3000 bytes
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'0123456789' AS NVARCHAR(MAX)), 300) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 1024));

    SQLCloseCursor(stmt_);
}

// Astral (non-BMP) content forces surrogate pairs, and a small buffer makes a
// pair straddle a chunk boundary. U+1F600 is NCHAR(0xD83D) + NCHAR(0xDE00) on
// the wire (two UTF-16 code units) and F0 9F 98 80 in UTF-8 (four bytes). With a
// 16-byte SQL_C_CHAR buffer the transcode reads an odd number of code units per
// chunk, so a high surrogate is left without its low half at the boundary; the
// driver must carry it to the next chunk rather than emit U+FFFD.
//
// Native output may substitute an astral character; splitting the surrogate
// must not change the result compared with converting the complete value.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxToCharChunkedAstralRoundTrip,
                  odbc_concurrency::kAllModes) {
    const std::string emoji = "\xF0\x9F\x98\x80";       // U+1F600, 4 UTF-8 bytes
    const auto expected = ODBCTestUtils::Utf8ToNativeClient(RepeatToken(emoji, 500));
    ASSERT_SQL_OK(
        ExecDirect(
            "SELECT REPLICATE(NCHAR(0xD83D) + NCHAR(0xDE00), 500) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 16));

    SQLCloseCursor(stmt_);
}

// A carried high surrogate can make the next UTF-16LE read emit more UTF-8
// bytes than its input-only expansion budget. A 7-byte buffer leaves 6 payload
// bytes: the second read transcodes U+10437 plus U+4F60 to 7 bytes.
//
// Native output uses the platform's substitution when it cannot represent the
// characters; a UTF-8 client still exercises the seven-byte expansion.
//
// Benefits-from-mock-tds: force the exact PLP wire chunks and assert that the
// final UTF-8 tail remains pending after the wire is exhausted.
ODBC_TEST_F_MODES(GetDataLiveTest, NvarcharMaxToCharSurrogateStraddleRetainsUtf8Tail,
                  odbc_concurrency::kAllModes) {
    const auto expected = ODBCTestUtils::Utf8ToNativeClient("A\xF0\x90\x90\xB7\xE4\xBD\xA0");
    ASSERT_SQL_OK(
        ExecDirect(
            "SELECT CAST(N'A' + NCHAR(0xD801) + NCHAR(0xDC37) + NCHAR(0x4F60) AS NVARCHAR(MAX)) "
            "AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 7));

    SQLCloseCursor(stmt_);
}


// A buffer with room for the terminator but no payload is a length probe, not a
// caller error. It must report the available length with 01004 and leave the
// value re-readable, so the application can size a real buffer and fetch again.
//
// AB#47506: this is not a hypothetical shape. `SQLDescribeCol` reports
// ColumnSize 0 for a MAX column, so a caller sizing its buffer as
// `(ColumnSize + 1) * sizeof(SQLWCHAR)` gets exactly 2 bytes. mssql-python does
// that for every NVARCHAR(MAX) column, which is why rejecting the probe with
// HY090 failed every such fetch -- including short values nowhere near a chunk
// boundary.
//
// Runs on both legs: msodbcsql answers the probe the same way.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpLengthProbeBufferReportsLengthAndKeepsValue,
                  odbc_concurrency::kAllModes) {
    // Spelled as NCHAR() rather than a UTF-8 literal: ExecDirect widens the
    // narrow SQL text byte by byte, so a multi-byte literal would reach the
    // server as one character per UTF-8 byte.
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(N'Hello ' + NCHAR(0xD83D) + NCHAR(0xDE04) AS NVARCHAR(MAX)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // 2 bytes: room for the terminator only. 7 chars -> 8 UTF-16 code units
    // (the emoji is a surrogate pair) -> 16 wire bytes.
    SQLWCHAR probe[1] = {0xFFFF};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_WCHAR, probe, sizeof(probe), &ind);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(16, ind) << "probe must report the bytes available";
    EXPECT_EQ(0, probe[0]) << "a zero-payload probe writes only the terminator";

    // The probe consumed nothing: the value is still fully readable.
    const std::string expected = "Hello \xF0\x9F\x98\x84";
    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 8192));

    SQLCloseCursor(stmt_);
}

// AB#47506: a varchar(max)/json column requested as SQL_C_WCHAR used to be
// rejected with HYC00 on the first streamed chunk, because the PLP delivery
// gate had no narrow-wire -> wide-target arm. mssql-python fetches every
// character column with its default charCtype of SQL_C_WCHAR, so this rejected
// every varchar(max) column it read.
//
// ASCII content keeps the wire bytes 1:1 with code units, so a framing error
// shows up as a shifted or dropped character rather than a decode artifact.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxToWcharChunkedRoundTrip, odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("0123456789", 3000);  // 30000 chars
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST('0123456789' AS VARCHAR(MAX)), 3000) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 1024));

    SQLCloseCursor(stmt_);
}

// The regression this conversion exists for: AB#47875, where mssql-python's
// test_varchar_cp1252_lob_with_collation received raw CP1252 bytes and its
// strict UTF-8 decode fell back to returning `bytes`.
//
// Decode the column's CP1252 collation, then encode to the native client.
// A C/UTF-8 Unix client sees UTF-8; Windows sees its ACP, not the server's
// code page. No connection option is needed for either default (AB#47564).
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxCp1252ToCharChunkedRoundTrip,
                  odbc_concurrency::kAllModes) {
    // UTF-8 spelling of the source text; the expected buffer is native-encoded.
    const std::string token = "caf\xC3\xA9 Ren\xC3\xA9 se\xC3\xB1or M\xC3\xBCller "
                              "Gr\xC3\xB6\xC3\x9F"
                              "e na\xC3\xAF"
                              "ve ";
    const auto expected = ODBCTestUtils::Utf8ToNativeClient(RepeatToken(token, 250));
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'caf' + NCHAR(0xE9) + N' Ren' + NCHAR(0xE9) "
                   "+ N' se' + NCHAR(0xF1) + N'or M' + NCHAR(0xFC) + N'ller "
                   "Gr' + NCHAR(0xF6) + NCHAR(0xDF) + N'e na' + NCHAR(0xEF) + N've ' "
                   "COLLATE SQL_Latin1_General_CP1_CI_AS AS VARCHAR(MAX)), 250) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    const std::string got = ReadCharDataInChunks(stmt_, 1, 61);
    EXPECT_EQ(expected, got);

    SQLCloseCursor(stmt_);
}

// The pinning case for the chunk-boundary carry on the SQL_C_CHAR path. Under a
// Chinese_PRC collation the wire is GBK, two bytes per CJK character, and a
// buffer sized to make the driver read an odd number of wire bytes splits one
// across most calls. Each half must be rejoined rather than become U+FFFD.
//
// Skip is backed by a measurement, per
// .github/instructions/mssql-odbc.instructions.md. Run unskipped on build
// 173873 against the pinned retail msodbcsql leg: this driver passed and
// msodbcsql failed, returning
//   "...你好世界abc你好世界abc?愫檬澜鏰bc你好世界abc..."
// where the expected value is an unbroken repetition of "你好世界abc". The
// corruption is a dropped GBK lead byte at a chunk boundary, after which the
// following bytes decode shifted by one ('?' then a run of unrelated CJK, then
// "bc" where "abc" belongs). So the divergence is chunk-boundary handling in
// msodbcsql, not the '?' best-fit its SQL_C_WCHAR twin documents -- a different
// mechanism, and this driver is on the correct side of it.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxDbcsToCharSplitsCharacterAcrossChunks,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD\xE4\xB8\x96\xE7\x95\x8C"
                              "abc";  // 你好世界abc
    const auto expected = ODBCTestUtils::Utf8ToNativeClient(RepeatToken(token, 400));
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + NCHAR(0x4E16) "
                   "+ NCHAR(0x754C) + N'abc' "
                   "COLLATE Chinese_PRC_CI_AS AS VARCHAR(MAX)), 400) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 29));

    SQLCloseCursor(stmt_);
}

// Chunking must be invisible on the SQL_C_CHAR path too: the same column read
// in one call and in many must produce the same value. A buffer of 7 is the
// tightest interesting size -- decoding expands, so the driver's read has to be
// sized down from the caller's capacity or output overruns every call.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxCp1252ToCharChunkSizeDoesNotChangeValue,
                  odbc_concurrency::kAllModes) {
    const char* kQuery =
        "SELECT REPLICATE(CAST(N'caf' + NCHAR(0xE9) + N' Gr' + NCHAR(0xF6) + NCHAR(0xDF) "
        "+ N'e na' + NCHAR(0xEF) + N've ' "
        "COLLATE SQL_Latin1_General_CP1_CI_AS AS VARCHAR(MAX)), 400) AS c1";

    ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string one_shot = ReadCharDataInChunks(stmt_, 1, 65536);
    SQLCloseCursor(stmt_);

    for (size_t buf_size : {7u, 16u, 33u, 1024u}) {
        ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(one_shot, ReadCharDataInChunks(stmt_, 1, buf_size))
            << "buffer size " << buf_size;
        SQLCloseCursor(stmt_);
    }

    EXPECT_FALSE(one_shot.empty());
}

// A UTF-8 collation is already native only on UTF-8 clients. Other clients
// transcode once; interpreting the wire as a legacy code page produces mojibake.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxUtf8CollationToCharIsNotDoubleConverted,
                  odbc_concurrency::kAllModes) {
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD"
                              "caf\xC3\xA9\xF0\x9F\x98\x80";  // 你好café😀
    const auto expected = ODBCTestUtils::Utf8ToNativeClient(RepeatToken(token, 300));
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + N'caf' "
                   "+ NCHAR(0xE9) + NCHAR(0xD83D) + NCHAR(0xDE00) "
                   "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS VARCHAR(MAX)), 300) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadCharDataInChunks(stmt_, 1, 30));

    SQLCloseCursor(stmt_);
}

// A stream opened by a SQL_C_BINARY read must still convert when a later call
// asks for SQL_C_CHAR. Keying the decoder on the first call's target type left
// `narrow_decoder` unset here, and the SQL_C_CHAR continuation then fell through
// to a verbatim copy even when the client and source encodings differ.
// Conversion readiness must not depend on call history.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxBinaryFirstStillConvertsOnLaterCharRead,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'caf' + NCHAR(0xE9) + N' ' "
                   "COLLATE SQL_Latin1_General_CP1_CI_AS AS VARCHAR(MAX)), 400) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // Zero-length SQL_C_BINARY length probe: opens the stream without asking for
    // any conversion, exactly as mssql-python does per column.
    SQLLEN ind = 0;
    SQLGetData(stmt_, 1, SQL_C_BINARY, nullptr, 0, &ind);

    // The same column, now as native text.
    const std::string got = ReadCharDataInChunks(stmt_, 1, 64);
    EXPECT_EQ(ODBCTestUtils::Utf8ToNativeClient(RepeatToken("caf\xC3\xA9 ", 400)), got);

    SQLCloseCursor(stmt_);
}

// The widening decodes through the column's own collation, so a non-ASCII
// CP1252 value must come back as the original characters and not as raw bytes
// zero-extended into code units. A 26-byte buffer delivers 12 characters per
// call, so the value is reassembled over hundreds of continuations.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxCp1252ToWcharChunkedRoundTrip,
                  odbc_concurrency::kAllModes) {
    // UTF-8 spelling of "café René Größe naïve " — the expected decoded value.
    const std::string token = "caf\xC3\xA9 Ren\xC3\xA9 Gr\xC3\xB6\xC3\x9F"
                              "e na\xC3\xAF"
                              "ve ";
    const std::string expected = RepeatToken(token, 400);
    // NCHAR() rather than a UTF-8 literal: the fixture widens narrow SQL text
    // byte by byte, so a multi-byte literal would reach the server as one
    // character per UTF-8 byte.
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'caf' + NCHAR(0xE9) + N' Ren' + NCHAR(0xE9) "
                   "+ N' Gr' + NCHAR(0xF6) + NCHAR(0xDF) + N'e na' + NCHAR(0xEF) + N've ' "
                   "COLLATE SQL_Latin1_General_CP1_CI_AS AS VARCHAR(MAX)), 400) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 26));

    SQLCloseCursor(stmt_);
}

// The pinning case for the chunk-boundary carry. Under a Chinese_PRC collation
// the wire encoding is GBK, where each CJK character is two bytes. A 30-byte
// buffer makes the driver read an odd number of wire bytes per call, so a
// character is split across the boundary on most calls; its two halves must be
// rejoined rather than each becoming U+FFFD.
//
// Skipped on the msodbcsql leg because the two drivers disagree about the
// conversion itself, not the chunking. mssql-odbc decodes the wire bytes through
// the column's own collation (GBK here), so the value round-trips. msodbcsql on
// Linux converts through the client locale instead: with a UTF-8 locale and no
// GBK support it best-fits every CJK character to '?', so the measured result is
// "????????abc..." -- silent data loss. Asserting the round-trip on that leg
// would only re-report a divergence this driver is deliberately on the right
// side of.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxDbcsToWcharSplitsCharacterAcrossChunks,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD\xE4\xB8\x96\xE7\x95\x8C"
                              "abc";  // 你好世界abc
    const std::string expected = RepeatToken(token, 400);
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + NCHAR(0x4E16) "
                   "+ NCHAR(0x754C) + N'abc' "
                   "COLLATE Chinese_PRC_CI_AS AS VARCHAR(MAX)), 400) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 30));

    SQLCloseCursor(stmt_);
}

// A UTF-8 collation puts 1-4 byte sequences on the wire for the same column
// type, and an astral character has to survive both the UTF-8 chunk boundary
// and the surrogate-pair encode on the way out.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxUtf8CollationToWcharChunkedRoundTrip,
                  odbc_concurrency::kAllModes) {
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD"
                              "caf\xC3\xA9\xF0\x9F\x98\x80";  // 你好café😀
    const std::string expected = RepeatToken(token, 300);
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + N'caf' "
                   "+ NCHAR(0xE9) + NCHAR(0xD83D) + NCHAR(0xDE00) "
                   "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS VARCHAR(MAX)), 300) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 30));

    SQLCloseCursor(stmt_);
}

// Chunking must be invisible to the caller: the same column read in one call
// and in many must produce the same value.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxToWcharChunkSizeDoesNotChangeValue,
                  odbc_concurrency::kAllModes) {
    const char* kQuery =
        "SELECT REPLICATE(CAST(N'caf' + NCHAR(0xE9) + N' Ren' + NCHAR(0xE9) "
        "+ N' Gr' + NCHAR(0xF6) + NCHAR(0xDF) + N'e na' + NCHAR(0xEF) + N've ' "
        "COLLATE SQL_Latin1_General_CP1_CI_AS AS VARCHAR(MAX)), 400) AS c1";

    ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string one_shot = ReadWCharDataInChunksAsUtf8(stmt_, 1, 65536);
    SQLCloseCursor(stmt_);

    ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string chunked = ReadWCharDataInChunksAsUtf8(stmt_, 1, 34);
    SQLCloseCursor(stmt_);

    EXPECT_FALSE(one_shot.empty());
    EXPECT_EQ(one_shot, chunked);
}

// The smallest buffer the widening path must serve: 4 bytes is one SQLWCHAR of
// payload plus the terminator, so the driver delivers exactly one character per
// call. Verified against msodbcsql, which drains the same value the same way.
//
// This is the boundary where sizing the decode by the caller's capacity breaks
// down. Some decoders refuse to emit anything with a single code unit of room —
// `encoding_rs::GBK` returns OutputFull having consumed nothing — so the DBCS
// case below is the one that actually pins the behaviour; the ASCII case is here
// to separate "one character per call" from "multi-byte character handling".
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxToWcharSingleCharacterBuffer,
                  odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("0123456789", 20);  // 200 chars
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST('0123456789' AS VARCHAR(MAX)), 20) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 4));

    SQLCloseCursor(stmt_);
}

// A DBCS column into a one-character buffer. Each character is two wire bytes
// and one code unit, so it fits, but only if the decode is not confined to the
// caller's buffer.
//
// Skipped on the msodbcsql leg for the same reason as
// VarcharMaxDbcsToWcharSplitsCharacterAcrossChunks: msodbcsql on Linux best-fits
// the CJK characters to '?' rather than decoding the column's GBK collation.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxDbcsToWcharSingleCharacterBuffer,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD\xE4\xB8\x96\xE7\x95\x8C"
                              "abc";  // 你好世界abc
    const std::string expected = RepeatToken(token, 40);
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + NCHAR(0x4E16) "
                   "+ NCHAR(0x754C) + N'abc' "
                   "COLLATE Chinese_PRC_CI_AS AS VARCHAR(MAX)), 40) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 4));

    SQLCloseCursor(stmt_);
}

// `json` is the other narrow PLP type that widens to SQL_C_WCHAR, and it takes a
// different route to the decoder than `varchar(max)` does: it is UTF-8 on the
// wire and carries no collation, so the encoding is chosen from PlpEncoding
// rather than from the column collation. Deriving it through `get_encoding_type`
// would unwrap the absent collation and panic across the FFI boundary, which is
// UB -- so this covers the branch that avoids that.
//
// Non-ASCII and a small buffer are both deliberate: they force multi-byte
// sequences to straddle chunk boundaries on the no-collation path.
ODBC_TEST_F_MODES(GetDataLiveTest, JsonToWcharChunkedRoundTrip, odbc_concurrency::kAllModes) {
    if (!ServerSupportsNativeJson()) {
        GTEST_SKIP() << "server has no native json type";
    }
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD"
                              "caf\xC3\xA9\xF0\x9F\x98\x80";  // 你好café😀
    const std::string expected = "{\"k\":\"" + RepeatToken(token, 200) + "\"}";
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'{\"k\":\"' + REPLICATE(CAST(NCHAR(0x4F60) "
                             "+ NCHAR(0x597D) + N'caf' + NCHAR(0xE9) + NCHAR(0xD83D) "
                             "+ NCHAR(0xDE00) AS NVARCHAR(MAX)), 200) + N'\"}' AS JSON) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 30));

    SQLCloseCursor(stmt_);
}

// The same json value through a length probe: ColumnSize is 0 for json exactly
// as it is for a MAX column, so mssql-python sends the same 2-byte buffer here.
ODBC_TEST_F_MODES(GetDataLiveTest, JsonLengthProbeReportsTruncationAndKeepsValue,
                  odbc_concurrency::kAllModes) {
    if (!ServerSupportsNativeJson()) {
        GTEST_SKIP() << "server has no native json type";
    }
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(N'{\"k\":\"' + NCHAR(0xE9) + N'\"}' AS JSON) AS c1"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR probe[1] = {0xFFFF};
    SQLLEN ind = 0;
    const SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_WCHAR, probe, sizeof(probe), &ind);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_EQ(0, probe[0]) << "a zero-payload buffer still gets its terminator";

    // Nothing was consumed: the value reads back whole.
    EXPECT_EQ("{\"k\":\"\xC3\xA9\"}", ReadWCharDataInChunksAsUtf8(stmt_, 1, 64));

    SQLCloseCursor(stmt_);
}

// A two-code-unit buffer is the tightest one an astral character fits in, so it
// is where the widening read is most likely to consume wire bytes without being
// able to emit anything.
//
// What that has to guarantee is forward progress, not surrogate atomicity: every
// truncated call must carry a non-empty payload, because an application reading
// to the terminator cannot tell an empty chunk apart from a stream that has
// stopped advancing. A surrogate pair may still span two calls -- SQL_C_WCHAR
// chunking is in code units, and the UTF-16 passthrough path splits on the same
// rule -- so it is the assembled value, not the chunk boundaries, that has to
// round-trip.
ODBC_TEST_F_MODES(GetDataLiveTest, VarcharMaxAstralToWcharSurrogatePairBuffer,
                  odbc_concurrency::kAllModes) {
    const std::string token = "\xE4\xBD\xA0\xE5\xA5\xBD"
                              "caf\xC3\xA9\xF0\x9F\x98\x80";  // 你好café😀
    const std::string expected = RepeatToken(token, 60);
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(NCHAR(0x4F60) + NCHAR(0x597D) + N'caf' "
                   "+ NCHAR(0xE9) + NCHAR(0xD83D) + NCHAR(0xDE00) "
                   "COLLATE Latin1_General_100_CI_AS_SC_UTF8 AS VARCHAR(MAX)), 60) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::vector<size_t> per_call;
    EXPECT_EQ(expected, ReadWCharDataInChunksAsUtf8(stmt_, 1, 6, &per_call));

    // Only the final call, which reports SQL_SUCCESS, may deliver nothing.
    ASSERT_FALSE(per_call.empty());
    for (size_t i = 0; i + 1 < per_call.size(); ++i) {
        EXPECT_GT(per_call[i], 0u) << "truncated call " << i << " delivered an empty payload";
    }

    SQLCloseCursor(stmt_);
}

// The two shapes either side of the probe boundary, which differ by one byte of
// payload room.
//
// A UTF-8 tail buffer lets SQL_C_CHAR make progress one byte at a time without
// dropping output. A buffer with no payload room remains a probe. The ASCII case
// deliberately keeps SKIP_IF_COMPARING_MSODBCSQL off so the comparison leg
// (retail msodbcsql 18.6.2.1, SQL_DRIVER_VER 18.06.0002) measures the parity
// rather than assuming it: both drivers drain a 2-byte SQL_C_CHAR buffer over
// nvarchar(max) one byte per call, delivering the whole value without loss.
//
// Benefits-from-mock-tds: assert that alternate calls drain the UTF-8 tail
// without consuming more wire data, and that the final call reports the
// delivered byte count rather than SQL_NO_TOTAL.
ODBC_TEST_F_MODES(GetDataLiveTest, PlpSubMinimalBufferDrainsWithoutLossAndProbeIsAnswered,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'abcd' AS NVARCHAR(MAX)), 50) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLLEN final_ind = -999;
    EXPECT_EQ(RepeatToken("abcd", 50),
              ReadCharDataInChunks(stmt_, 1, 2, &final_ind));
    // Truncated calls report SQL_NO_TOTAL; the final SQL_SUCCESS call keeps the
    // delivered byte count instead (finish_get_data leaves the indicator
    // alone). With a 2-byte buffer that final byte count is one.
    EXPECT_NE(SQL_NO_TOTAL, final_ind);
    EXPECT_EQ(1, final_ind);

    SQLCloseCursor(stmt_);

    // buffer_length 1 (room for the NUL only) is the portable length-probe
    // shape, and it exercises the non-transcode PLP branch (varchar(max) ->
    // SQL_C_CHAR) where the payload capacity collapses to 0 directly.
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR one[1] = {0xFF};
    SQLLEN ind1 = 0;
    SQLRETURN rc1 = SQLGetData(stmt_, 1, SQL_C_CHAR, one, sizeof(one), &ind1);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc1);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    EXPECT_EQ(RepeatToken("abc", 200), ReadCharDataInChunks(stmt_, 1, 8192));

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(GetDataLiveTest, WcharOddByteBuffersPreserveWholeUnits,
                  odbc_concurrency::kAllModes) {
    std::string expected = WorkerToken("odd");
    // Leave a short final chunk for the 2- and 3-unit payload capacities.
    while (expected.size() % 6 != 5) expected.push_back('x');
    const std::vector<SQLWCHAR> expected_units(expected.begin(), expected.end());
    for (const std::string type : {"varchar(64)", "nvarchar(64)", "varchar(max)", "nvarchar(max)"}) {
        SCOPED_TRACE(type);
        for (size_t buffer_bytes : {5u, 7u, 9u}) {
            SCOPED_TRACE(buffer_bytes);
            ASSERT_SQL_OK(ExecDirect("SELECT CAST('" + expected + "' AS " + type + ")"),
                          SQL_HANDLE_STMT, stmt_);
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

            ExpectEveryTruncatedChunkFull(stmt_, 1, SQL_C_WCHAR, expected_units,
                                          /*buffer_units=*/5, /*terminated=*/true, buffer_bytes);
            SQLCloseCursor(stmt_);
        }
    }
}

// The same boundary on the widening path (varchar(max) -> SQL_C_WCHAR), where
// the read is sized from output code units rather than byte capacity.
//
// 2 bytes is the probe: room for the terminator, no code unit. 1 byte cannot
// hold even the terminator, and 3 bytes has a spare byte that no whole code
// unit fits in -- neither can make progress, so both are HY090 rather than a
// truncation an application would retry forever.
ODBC_TEST_F_MODES(GetDataLiveTest, WidenedPlpRejectsBuffersThatCannotHoldACodeUnit,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    for (SQLLEN len : {SQLLEN{1}, SQLLEN{3}}) {
        ASSERT_SQL_OK(
            ExecDirect("SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1"),
            SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        unsigned char buf[4];
        std::memset(buf, 0xFF, sizeof(buf));
        SQLLEN ind = 0;
        EXPECT_EQ(SQL_ERROR, SQLGetData(stmt_, 1, SQL_C_WCHAR, buf, len, &ind))
            << "buffer_length=" << len;
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY090");

        // The rejection consumed nothing: the value still reads back whole.
        EXPECT_EQ(RepeatToken("abc", 200), ReadWCharDataInChunksAsUtf8(stmt_, 1, 8192));
        SQLCloseCursor(stmt_);
    }

    // 2 bytes is the probe shape and must still be answered.
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR probe[1] = {0xFFFF};
    SQLLEN probe_ind = 0;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 1, SQL_C_WCHAR, probe, sizeof(probe), &probe_ind));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(0, probe[0]) << "a zero-payload buffer still gets its terminator";
    EXPECT_EQ(RepeatToken("abc", 200), ReadWCharDataInChunksAsUtf8(stmt_, 1, 8192));

    SQLCloseCursor(stmt_);
}

// An invalid TargetType is a property of the request, so it must report HY003
// whether the column is delivered from the captured value or from an open PLP
// stream. Before this was hoisted ahead of the dispatch, the PLP path reached
// its own compatibility gate first and reported HYC00 instead.
ODBC_TEST_F_MODES(GetDataLiveTest, InvalidTargetTypeOnPlpStreamReportsHy003,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST('abc' AS VARCHAR(MAX)), 200) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // Open the stream with a legitimate partial read first, so the next call
    // takes the PLP continuation path rather than the captured-value path.
    SQLCHAR buf[8] = {0};
    SQLLEN ind = 0;
    ASSERT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, 1, SQL_C_CHAR, buf, sizeof(buf), &ind));

    SQLCHAR out[16] = {0};
    SQLLEN ind2 = 0;
    {
        // unixODBC posts this HY003 itself; see FreshStatementIsASequenceError.
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        EXPECT_EQ(SQL_ERROR, SQLGetData(stmt_, 1, 9999, out, sizeof(out), &ind2));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY003");
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }

    SQLCloseCursor(stmt_);
}

// ===================================================================
// AB#47506 regression: columns whose SQLDescribeCol ColumnSize is 0.
//
// A client that sizes its fetch buffer as `(ColumnSize + 1) * sizeof(SQLWCHAR)`
// -- which is what mssql-python does -- computes a 2-byte buffer for any such
// column: room for the null terminator and no payload. Rejecting that request
// broke every fetch of a MAX, XML, or computed-string column, including values
// only a few characters long.
//
// Each case below mirrors a specific mssql-python test that failed. They run on
// both legs: msodbcsql answers these the same way.
// ===================================================================

// tests/test_004_cursor.py::test_emoji_round_trip -- NVARCHAR(MAX) holding
// short strings with astral characters, ZWJ sequences and combining marks.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnNvarcharMaxEmoji,
                  odbc_concurrency::kAllModes) {
    struct Case {
        const char* sql_literal;
        const char* expected_utf8;
    };
    // Spelled as NCHAR() so the payload does not depend on the source file
    // encoding surviving the compiler and the ODBC driver manager.
    const Case cases[] = {
        // "Hello " + U+1F604
        {"N'Hello ' + NCHAR(0xD83D) + NCHAR(0xDE04)", "Hello \xF0\x9F\x98\x84"},
        // "Accented " + e-acute u-diaeresis n-tilde c-cedilla
        {"N'Accented ' + NCHAR(0xE9) + NCHAR(0xFC) + NCHAR(0xF1) + NCHAR(0xE7)",
         "Accented \xC3\xA9\xC3\xBC\xC3\xB1\xC3\xA7"},
        // "Chinese: " + U+4E2D U+6587
        {"N'Chinese: ' + NCHAR(0x4E2D) + NCHAR(0x6587)", "Chinese: \xE4\xB8\xAD\xE6\x96\x87"},
        // U+1F468 ZWJ U+1F469 -- a ZWJ sequence, two surrogate pairs plus U+200D
        {"NCHAR(0xD83D) + NCHAR(0xDC68) + NCHAR(0x200D) + NCHAR(0xD83D) + NCHAR(0xDC69)",
         "\xF0\x9F\x91\xA8\xE2\x80\x8D\xF0\x9F\x91\xA9"},
    };

    for (const auto& c : cases) {
        const std::string query =
            std::string("SELECT CAST(") + c.sql_literal + " AS NVARCHAR(MAX)) AS content";
        ASSERT_SQL_OK(ExecDirect(query), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLRETURN first_rc = SQL_SUCCESS;
        SQLLEN first_ind = 0;
        const std::string got = FetchLikeDescribeColClient(stmt_, 1, &first_rc, &first_ind);

        // The sized read must report truncation with a usable length, never fail.
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, first_rc) << "literal: " << c.sql_literal;
        EXPECT_GT(first_ind, 0) << "indicator must give the byte count to re-fetch with";
        EXPECT_EQ(std::string(c.expected_utf8), got) << "literal: " << c.sql_literal;

        SQLCloseCursor(stmt_);
    }
}

// tests/test_015_pyformat_parameters.py::test_unicode_single_param -- a bound
// parameter echoed straight back, so the result column has no declared width.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnBoundParameterEcho,
                  odbc_concurrency::kAllModes) {
    // "Hello " + U+4E16 U+754C + " " + U+1F30D
    const std::string expected = "Hello \xE4\xB8\x96\xE7\x95\x8C \xF0\x9F\x8C\x8D";
    const std::vector<SQLWCHAR> param = {'H',    'e',    'l',    'l',    'o',   ' ',
                                         0x4E16, 0x754C, ' ',    0xD83C, 0xDF0D};
    SQLLEN param_len = static_cast<SQLLEN>(param.size() * sizeof(SQLWCHAR));
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_WCHAR, SQL_WVARCHAR,
                                   param.size(), 0,
                                   const_cast<SQLWCHAR*>(param.data()), param_len, &param_len),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(ExecDirect("SELECT ?"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(expected, FetchLikeDescribeColClient(stmt_, 1));

    SQLCloseCursor(stmt_);
}

// tests/test_017_spatial_types.py::test_geography_as_text and
// ::test_geometry_as_text -- STAsText() converts the UDT server-side, so the
// column is nvarchar with no declared width. The UDT itself never crosses the
// wire, which is why these are in scope even though UDT fetch is not.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnSpatialAsText,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT geography::STGeomFromText('POINT(-122.34900 47.65100)', 4326)"
                   ".STAsText() AS wkt"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string geography = FetchLikeDescribeColClient(stmt_, 1);
    EXPECT_EQ(0u, geography.rfind("POINT", 0)) << "got: " << geography;
    EXPECT_NE(std::string::npos, geography.find("-122.349"));
    EXPECT_NE(std::string::npos, geography.find("47.651"));
    SQLCloseCursor(stmt_);

    ASSERT_SQL_OK(
        ExecDirect("SELECT geometry::STGeomFromText('POINT(100 200)', 0).STAsText() AS wkt"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string geometry = FetchLikeDescribeColClient(stmt_, 1);
    EXPECT_EQ(0u, geometry.rfind("POINT", 0)) << "got: " << geometry;
    EXPECT_NE(std::string::npos, geometry.find("100"));
    EXPECT_NE(std::string::npos, geometry.find("200"));
    SQLCloseCursor(stmt_);
}

// tests/test_018_polars_pandas_integration.py::test_all_types_are_isclass and
// tests/test_024_bulkcopy_arrow.py::test_xml -- an XML column, both directly and
// through CAST(... AS NVARCHAR(MAX)). The isclass test reads cursor.description
// for many columns but still has to fetchall() at the end, which is where it
// died.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnXmlColumn, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('<r/>' AS XML) AS x"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("<r/>", FetchLikeDescribeColClient(stmt_, 1));
    SQLCloseCursor(stmt_);

    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(CAST('<r a=\"1\">hi</r>' AS XML) AS NVARCHAR(MAX)) AS x"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    const std::string xml = FetchLikeDescribeColClient(stmt_, 1);
    EXPECT_NE(std::string::npos, xml.find("hi")) << "got: " << xml;
    SQLCloseCursor(stmt_);
}

// The same client shape over a value far larger than one chunk, so the probe is
// followed by a real multi-call stream rather than a single follow-up read.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnLargeNvarcharMax,
                  odbc_concurrency::kAllModes) {
    const std::string expected = RepeatToken("0123456789", 3000);  // 30000 chars
    ASSERT_SQL_OK(
        ExecDirect("SELECT REPLICATE(CAST(N'0123456789' AS NVARCHAR(MAX)), 3000) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN first_rc = SQL_SUCCESS;
    SQLLEN first_ind = 0;
    const std::string got = FetchLikeDescribeColClient(stmt_, 1, &first_rc, &first_ind);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, first_rc);
    EXPECT_EQ(60000, first_ind) << "indicator must report the whole value, not the chunk";
    EXPECT_EQ(expected, got);

    SQLCloseCursor(stmt_);
}

// A sized column takes the other branch: the computed buffer has real room, so
// the value arrives in one call with SQL_SUCCESS. This is why the bug never
// showed up on ordinary columns.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnSizedColumnIsSingleCall,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(N'Hello ' + NCHAR(0xD83D) + NCHAR(0xDE04) AS NVARCHAR(50)) AS c"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN first_rc = SQL_ERROR;
    SQLLEN first_ind = 0;
    const std::string got = FetchLikeDescribeColClient(stmt_, 1, &first_rc, &first_ind);
    EXPECT_EQ(SQL_SUCCESS, first_rc) << "a sized column must not need a second call";
    EXPECT_EQ(16, first_ind);
    EXPECT_EQ("Hello \xF0\x9F\x98\x84", got);

    SQLCloseCursor(stmt_);
}

// tests/test_004_cursor.py::test_varbinarymax_insert_fetch_null -- the NULL leg
// of the varbinary(max) test. A NULL MAX column must report SQL_NULL_DATA on the
// probe rather than failing. The non-NULL delivery leg is covered by the binary
// delivery tests below.
ODBC_TEST_F_MODES(GetDataLiveTest, DescribeColSizedFetchOnNullMaxColumn,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(NULL AS NVARCHAR(MAX)) AS c1"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLRETURN first_rc = SQL_ERROR;
    SQLLEN first_ind = 0;
    EXPECT_EQ("<null>", FetchLikeDescribeColClient(stmt_, 1, &first_rc, &first_ind));
    EXPECT_EQ(SQL_SUCCESS, first_rc);
    EXPECT_EQ(SQL_NULL_DATA, first_ind);

    SQLCloseCursor(stmt_);
}

// tests/test_004_cursor.py::test_varbinarymax_insert_fetch_null -- the read that
// actually failed. mssql-python fetches a nullable varbinary(max) with a real
// SQL_C_BINARY buffer, not the zero-length probe, so the request reaches the
// target-type check. A NULL carries no data, so it must be answered rather than
// rejected; the non-NULL delivery leg is covered separately.
//
// The nonzero buffer is the point of this test: with a zero-length buffer the
// read is admitted as a length probe and the NULL gate is never consulted.
ODBC_TEST_F_MODES(GetDataLiveTest, NullVarbinaryMaxToBinaryTargetReportsNull,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(NULL AS VARBINARY(MAX)) AS c1"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    unsigned char buf[8];
    std::memset(buf, 0xAA, sizeof(buf));
    SQLLEN ind = 0;
    EXPECT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, buf, sizeof(buf), &ind), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(SQL_NULL_DATA, ind);

    SQLCloseCursor(stmt_);
}

// tests/test_004_cursor_arrow.py::test_arrow_lob_wide (AB#47537) -- the shape
// that crashed the interpreter. mssql-python's Arrow fetch takes the SQLGetData
// branch whenever the result set holds a MAX column, and reads every column of
// the row that way, including a fixed `binary(9)`. Its GetDataVar helper starts
// each SQL_C_BINARY read with an empty buffer, so the first call arrives with
// BufferLength 0, and it grows and retries only while the driver reports there
// is more to come.
//
// Reporting SQL_SUCCESS there says the value fits in a zero-length buffer, so
// the caller stops retrying and copies `indicator` bytes out of a buffer it
// never grew. A truncation warning is what tells it to retry. Measured on
// msodbcsql 18.6.2.1 (SQL_DRIVER_VER 18.06.0002): SQL_SUCCESS_WITH_INFO with
// 01004 and indicator 9.
//
// This only asserts the probe contract; delivering the bytes on the retry is
// AB#47239.
ODBC_TEST_F_MODES(GetDataLiveTest, ZeroLengthBinaryProbeReportsTruncationWhenBytesRemain,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('asdfghjkl' AS BINARY(9)) AS c1"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // The probe is keyed on a zero buffer length, not on a null pointer:
    // mssql-python passes NULL because it dlopen's the driver directly, while
    // these tests go through the Driver Manager, which rejects a null
    // TargetValuePtr with HY009 before the driver ever sees the call.
    SQLCHAR probe = 0;
    SQLLEN ind = 0;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(9, ind);

    SQLCloseCursor(stmt_);
}

// The other half of the contract: an empty value has nothing left to deliver, so
// the same probe is a plain success, and because that call delivered the whole
// value the column is consumed -- a repeat reports SQL_NO_DATA. Measured
// identically on msodbcsql 18.6.2.1 (SQL_SUCCESS with indicator 0 and no
// diagnostic, then SQL_NO_DATA).
ODBC_TEST_F_MODES(GetDataLiveTest, ZeroLengthBinaryProbeOnEmptyValueSucceedsAndConsumesColumn,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('' AS VARBINARY(8)) AS c1"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN ind = -1;
    EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));
    EXPECT_EQ(0, ind);
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));

    SQLCloseCursor(stmt_);
}

// AB#47537, second site. The two tests above run on a single-column result set,
// which does not produce a buffered row, so they only ever exercise the
// `write_captured_column` probe. #446 later added a second probe on the buffered
// fast path in `sql_get_data_safe`, which returns before that one is reached --
// and it is the path mssql-python's `arrow_batch` actually takes, because its
// unbound single-row fetch is precisely what makes a row buffered.
//
// The two blocks sit ~750 lines apart in different functions, so the merge that
// brought them together was textually clean and every existing test stayed
// green while the reachable path silently regressed to the original SIGSEGV.
// This test reproduces `test_arrow_lob_wide`'s actual shape -- a fixed
// `binary(9)` alongside an `nvarchar(max)`, fetched unbound -- so the buffered
// probe is covered on its own terms rather than by inference from the captured
// one.
//
// The MAX column is what forces the whole result set onto SQLGetData and makes
// the driver buffer the inline prefix; the `binary(9)` is the column that
// crashed. It is read without ever binding a column, exactly as mssql-python
// does.
ODBC_TEST_F_MODES(GetDataLiveTest, ZeroLengthBinaryProbeReportsTruncationOnBufferedRow,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('asdfghjkl' AS BINARY(9)) AS c1,"
                             " CAST(N'hey' AS NVARCHAR(MAX)) AS c2"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN ind = 0;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind))
        << "a buffered-row probe must report truncation just like a captured one";
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(9, ind);

    // Bytes remain, so the column stays readable rather than being retired.
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));
    EXPECT_EQ(9, ind);

    SQLCloseCursor(stmt_);
}

// The empty-value half of the buffered path: nothing remains, so the probe is a
// plain success and the column is consumed.
ODBC_TEST_F_MODES(GetDataLiveTest, ZeroLengthBinaryProbeOnEmptyBufferedValueConsumesColumn,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('' AS VARBINARY(8)) AS c1,"
                             " CAST(N'hey' AS NVARCHAR(MAX)) AS c2"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN ind = -1;
    EXPECT_EQ(SQL_SUCCESS, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));
    EXPECT_EQ(0, ind);
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind));

    // The MAX column that follows must still be readable -- retiring column 1
    // must not disturb the rest of the row.
    std::vector<SQLCHAR> buf(64, 0);
    SQLLEN text_ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 2, SQL_C_CHAR, buf.data(),
                              static_cast<SQLLEN>(buf.size()), &text_ind);
    EXPECT_TRUE(SQL_SUCCEEDED(rc)) << "rc=" << rc;
    EXPECT_STREQ("hey", reinterpret_cast<const char*>(buf.data()));

    SQLCloseCursor(stmt_);
}

// AB#47537 parity table, the *divergence* row -- deliberately guarded on the
// reference leg.
//
// The probe tests above all cover the agreement row (`binary`/`varbinary`/
// `nvarchar`), where this driver and msodbcsql answer identically. A
// fixed-source-type column is where the two intentionally part company:
// msodbcsql treats a short buffer for a fixed SQL type as a data overflow
// (`22003` / `SQL_ERROR`, indicator untouched), while this driver reports the
// truncation (`01004` / `SQL_SUCCESS_WITH_INFO`) so a caller is told to grow its
// buffer instead of believing an undelivered value landed.
//
// That divergence was only covered by unit tests built from synthetic
// `ColumnValues` until now, which cannot catch a change in how a real column
// reaches the probe. It is the row most worth a live guard precisely because it
// is the deliberate disagreement, and the parity note in
// `.github/instructions/mssql-odbc.instructions.md` is otherwise its only record.
//
// Both indicator sub-classes are covered: a type `binary_length` has an explicit
// arm for (`int` -> 4) and one that falls through to `SQL_NO_TOTAL`
// (`decimal`, `datetime2`).
//
// SKIP_IF_COMPARING_MSODBCSQL is justified by measurement, not assumption:
// against msodbcsql 18.6.2.1 (`SQL_DRIVER_VER` `18.06.0002`) each query below
// answers `SQL_ERROR` with `22003`, so the comparison leg genuinely fails rather
// than the macro papering over an untested guess.
ODBC_TEST_F_MODES(GetDataLiveTest, ZeroLengthBinaryProbeOnFixedSourceTypesReportsTruncation,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();

    struct Case {
        const char* query;
        SQLLEN expected_indicator;
    };
    const Case cases[] = {
        {"SELECT CAST(7 AS INT) AS c1", 4},
        {"SELECT CAST(1.23 AS DECIMAL(10,2)) AS c1", SQL_NO_TOTAL},
        {"SELECT CAST('2025-01-01 12:00:05.123' AS DATETIME2(3)) AS c1", SQL_NO_TOTAL},
    };

    for (const auto& c : cases) {
        SCOPED_TRACE(c.query);
        ASSERT_SQL_OK(ExecDirect(c.query), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLCHAR probe = 0;
        SQLLEN ind = 12345;
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &ind))
            << "a fixed-source type must report truncation, not claim delivery";
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
        EXPECT_EQ(c.expected_indicator, ind);

        SQLCloseCursor(stmt_);
    }
}

// AB#47482 / AB#47537 -- pins the crash *shape*, stated as the invariant the
// consumer actually relies on rather than as this driver's return codes.
//
// `FetchArrowBatch_wrap` (mssql-python `ddbc_bindings.cpp`) does:
//
//     while (target_vec->size() < start + dataLen) target_vec->resize(...);
//     std::memcpy(&(*target_vec)[start], &buffers.charBuffers[idxCol][...], dataLen);
//
// It grows the *destination* to the indicator and then memcpy's that many bytes
// out of the *source* buffer it handed us -- without ever checking the source
// actually received them. So the indicator is a promise about bytes delivered
// into the caller's buffer, and a call that delivered none must not report a
// nonzero indicator alongside plain success. That is precisely what this driver
// used to do, and the memcpy read off the end of an empty vector:
//
//     #0  __memcpy_avx_unaligned_erms ()
//     #1  FetchArrowBatch_wrap(...)
//
// Shape matters and is the cheap part to get wrong: neither column crashes
// alone. The `nvarchar(max)` must be present and must come *after* the
// `binary(9)`, because a LOB anywhere in the result set makes mssql-python drop
// to fetchSize 1 and pull every column row-by-row through `SQLGetData`, which is
// what routes the fixed-length binary column through `GetDataVar`.
//
// Deliberately mirrors `GetDataVar`'s zero-length-probe-then-grow-and-retry loop
// rather than doing one clean sized read, because the crash lived in that loop.
ODBC_TEST_F_MODES(GetDataLiveTest, BinaryColumnBesideALobStaysWithinItsBuffer,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(0x010203040506070809 AS BINARY(9)) AS b,"
                             " CAST(N'hey' AS NVARCHAR(MAX)) AS lob"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // 1. The probe, exactly as GetDataVar opens: an empty buffer.
    SQLCHAR empty = 0xCC;
    SQLLEN probe_ind = -999;
    const SQLRETURN probe_rc = SQLGetData(stmt_, 1, SQL_C_BINARY, &empty, 0, &probe_ind);

    // The invariant. Zero bytes reached the caller, so reporting plain success
    // would tell it those `probe_ind` bytes are sitting in its buffer. Whatever
    // else changes here, this must not.
    EXPECT_NE(SQL_SUCCESS, probe_rc)
        << "delivered 0 bytes but claimed success -- this is the AB#47537 crash: the caller "
           "memcpy's the indicator out of the empty buffer it passed";
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, probe_rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    EXPECT_EQ(9, probe_ind) << "the probe should still report the full length";
    EXPECT_EQ(0xCC, empty) << "a zero-length buffer must not be written to";

    // 2. Grow to the reported length and read for real, as GetDataVar then does.
    std::vector<SQLCHAR> buf(static_cast<size_t>(probe_ind), 0xCC);
    SQLLEN read_ind = -999;
    const SQLRETURN read_rc =
        SQLGetData(stmt_, 1, SQL_C_BINARY, buf.data(), static_cast<SQLLEN>(buf.size()), &read_ind);

    ASSERT_TRUE(SQL_SUCCEEDED(read_rc)) << "rc=" << read_rc;
    EXPECT_EQ(9, read_ind);
    EXPECT_EQ(0, std::memcmp(buf.data(), "\x01\x02\x03\x04\x05\x06\x07\x08\x09", 9));

    // 3. The LOB after it must still decode. A desync left behind by the binary
    //    column would otherwise surface as silent corruption rather than a
    //    failure, which is how this stayed hidden as a crash for so long.
    std::vector<SQLWCHAR> wbuf(64, 0);
    SQLLEN lob_ind = 0;
    const SQLRETURN lob_rc = SQLGetData(stmt_, 2, SQL_C_WCHAR, wbuf.data(),
                                        static_cast<SQLLEN>(wbuf.size() * sizeof(SQLWCHAR)),
                                        &lob_ind);
    EXPECT_TRUE(SQL_SUCCEEDED(lob_rc)) << "rc=" << lob_rc;
    std::u16string units;
    for (size_t i = 0; i < wbuf.size() && wbuf[i] != 0; ++i) {
        units.push_back(static_cast<char16_t>(wbuf[i]));
    }
    EXPECT_EQ("hey", Utf16ToUtf8(units));

    SQLCloseCursor(stmt_);
}

// An integer column delivered to its natural fixed-width C target, rather than
// being rendered as text.
ODBC_TEST_F_MODES(GetDataLiveTest, IntColumnToSlongTarget, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(-2000000 AS INT) AS c1"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER value = 0;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-2000000, value);
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), ind);

    SQLCloseCursor(stmt_);
}

// DATETIME2(7) into SQL_C_TYPE_TIMESTAMP. The fractional field is the guard
// against a units mismatch in the wire value (it is carried in 100 ns ticks, not
// nanoseconds), which no unit test that builds SqlTime by hand can catch.
ODBC_TEST_F_MODES(GetDataLiveTest, Datetime2ToTimestampTargetKeepsFraction,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST('2023-06-15 12:34:56.1234567' AS DATETIME2(7)) AS c1"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQL_TIMESTAMP_STRUCT ts{};
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_TYPE_TIMESTAMP, &ts, sizeof(ts), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2023, ts.year);
    EXPECT_EQ(6, ts.month);
    EXPECT_EQ(15, ts.day);
    EXPECT_EQ(12, ts.hour);
    EXPECT_EQ(34, ts.minute);
    EXPECT_EQ(56, ts.second);
    EXPECT_EQ(123456700u, ts.fraction);

    SQLCloseCursor(stmt_);
}

// A soft HYC00 must leave the column readable, so a retry with a compatible C
// type still works.
//
// Anchored on an unsupported *target* rather than an unsupported column type.
// This was originally a DATETIME, then a VARBINARY once DATETIME became
// convertible; AB#47240 made binary convertible too, and no non-PLP column type
// is unconvertible any more. SQL_C_NUMERIC is the durable stand-in: the refusal
// comes from the target side, which cannot be closed by adding a source
// conversion. msodbcsql supports this target, so the assertion is
// mssql-odbc-specific.
ODBC_TEST_F_MODES(GetDataLiveTest, UnsupportedTargetHyc00PreservesValue,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(1 AS INT) AS c1"), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // First attempt with an unsupported target for this column type fails soft.
    SQL_NUMERIC_STRUCT numeric {};
    SQLLEN ind = 0;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_NUMERIC, &numeric, sizeof(numeric), &ind);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");

    // The column is still addressable: a retry (again HYC00, not 24000) proves
    // the value was not consumed by the failed attempt.
    SQL_NUMERIC_STRUCT numeric2 {};
    SQLLEN ind2 = 0;
    SQLRETURN rc2 = SQLGetData(stmt_, 1, SQL_C_NUMERIC, &numeric2, sizeof(numeric2), &ind2);
    EXPECT_EQ(SQL_ERROR, rc2);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");

    SQLCloseCursor(stmt_);
}

// An embedded NUL ends the number on this side too. The column value is real
// data whose length is authoritative, but the parser is the one msodbcsql uses
// in both directions - CharToBigint's loop stops at the NUL whichever way the
// data moves (sqlccnvt.cpp:7800) - so "1\0 2" reads as 1 rather than 22018.
ODBC_TEST_F_MODES(GetDataLiveTest, EmbeddedNulEndsANumericColumn, odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(CHAR(49) + CHAR(0) + CHAR(50) AS VARCHAR(8))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER out = 0;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &out, sizeof(out), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, out);

    SQLCloseCursor(stmt_);
}

// A character column holding more digits than an exact i128 mantissa still
// reaches a float target at full precision. The parser is shared with the
// parameter direction, which reduces such a literal to an integer part plus a
// dropped-fraction flag (param_conversions_test.cpp,
// WideDecimalLiteralReportsTruncation); routing that reduction to a double would
// yield about 1.1 here.
ODBC_TEST_F_MODES(GetDataLiveTest, WideDecimalColumnKeepsPrecisionForADoubleTarget,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST('1.234567890123456789012345678901234567890'"
                             " AS VARCHAR(64))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    double out = 0.0;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DOUBLE, &out, sizeof(out), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_NEAR(out, 1.2345678901234567, 1e-15);
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(double)), ind);

    SQLCloseCursor(stmt_);
}

// AB#47815: SQLGetData resolves SQL_C_DEFAULT from the column's SQL type
// instead of rejecting it with HYC00, so the same placeholder means the same
// thing whether an application reads a column bound or unbound. msodbcsql keeps
// that invariant by consulting Sql2CDefault on the GetColData path that serves
// both.
//
// Deliberately uses the two types both drivers resolve identically — int to
// SQL_C_SLONG and narrow varchar to SQL_C_CHAR — so this runs on the msodbcsql
// leg too and compares. The deviating types are covered separately below.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetResolvesFromTheColumnType,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(4242 AS INT), CAST('hello' AS VARCHAR(16))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER n = 0;
    SQLLEN nInd = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DEFAULT, &n, sizeof(n), &nInd),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(4242, n);
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLINTEGER)), nInd);

    SQLCHAR text[16] = {};
    SQLLEN textInd = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_DEFAULT, text, sizeof(text), &textInd),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_STREQ("hello", reinterpret_cast<const char*>(text));
    EXPECT_EQ(5, textInd);

    SQLCloseCursor(stmt_);
}

// The resolver's two registered deviations from msodbcsql's Sql2CDefault reach
// SQLGetData as well, because it is the one the bound path already uses: an
// NVARCHAR column resolves to SQL_C_WCHAR and a uniqueidentifier to SQL_C_GUID,
// where msodbcsql resolves both to its ANSI SQL_C_CHAR. See
// mssql-odbc/docs/typed-columnar-fetch-plan.md for the measured msodbcsql
// values these assertions diverge from.
//
// Skipped on the reference leg by construction: asserting a deviation is the
// point, so comparing it would always report a divergence.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetResolvesWideAndGuidToTypedTargets,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(N'one' AS NVARCHAR(8)), "
                   "CAST('01020304-0506-0708-090A-0B0C0D0E0F10' AS UNIQUEIDENTIFIER)"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLWCHAR wide[8] = {};
    SQLLEN wideInd = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DEFAULT, wide, sizeof(wide), &wideInd),
                  SQL_HANDLE_STMT, stmt_);
    const SQLWCHAR one[] = {'o', 'n', 'e', 0};
    for (int i = 0; i < 4; ++i) {
        EXPECT_EQ(one[i], wide[i]) << "unit " << i;
    }
    // Bytes of UTF-16, which is what makes the wide resolution observable: the
    // narrow default would report 3.
    EXPECT_EQ(static_cast<SQLLEN>(3 * sizeof(SQLWCHAR)), wideInd);

    SQLGUID guid{};
    SQLLEN guidInd = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_DEFAULT, &guid, sizeof(guid), &guidInd),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0x01020304u, guid.Data1);
    EXPECT_EQ(0x0506u, guid.Data2);
    EXPECT_EQ(0x0708u, guid.Data3);
    const unsigned char tail[8] = {0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10};
    EXPECT_EQ(0, std::memcmp(guid.Data4, tail, sizeof(tail)));
    // sizeof(SQLGUID), not the 36 characters msodbcsql's SQL_C_CHAR would give.
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQLGUID)), guidInd);

    SQLCloseCursor(stmt_);
}

// A SQL_C_DEFAULT retrieval names no C type, so it carries no width contract:
// resolving a uniqueidentifier column to SQL_C_GUID must not write
// sizeof(SQLGUID) into a buffer the application declared as 4 bytes. The
// placeholder is kept instead and the existing target gate reports HYC00, which
// is what SQLFetchScroll does with the same shape. The backing array is
// deliberately larger than the declared length so a regression shows up as
// bytes written past it rather than as a crash.
//
// msodbcsql resolves to SQL_C_CHAR and truncates inside BufferLength, so this
// asserts a deviation and does not run on the reference leg.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetTooNarrowForItsFixedTargetIsRefused,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST('01020304-0506-0708-090A-0B0C0D0E0F10' AS UNIQUEIDENTIFIER)"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    unsigned char backing[64];
    std::memset(backing, 0xEE, sizeof(backing));
    SQLLEN ind = -99;
    EXPECT_EQ(SQL_ERROR, SQLGetData(stmt_, 1, SQL_C_DEFAULT, backing, 4, &ind));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");
    for (size_t i = 0; i < sizeof(backing); ++i) {
        EXPECT_EQ(0xEE, backing[i]) << "byte " << i << " was written";
    }

    // The value stays resident, so a retry naming a wide enough target still
    // reads it.
    SQLGUID guid{};
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DEFAULT, &guid, sizeof(guid), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0x01020304u, guid.Data1);

    SQLCloseCursor(stmt_);
}

// A varbinary column resolves to SQL_C_BINARY, and the resolved target now
// delivers the bytes (AB#47239) -- both through the zero-length probe and a
// real read. msodbcsql answers identically, so this runs on both legs.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetOnABinaryColumnDeliversTheBytes,
                  odbc_concurrency::kAllModes) {
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(0x4142434445464748 AS VARBINARY(8))"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    // The zero-length probe reports the length without consuming the value. The
    // buffer is real because the Driver Manager rejects a null TargetValuePtr
    // with HY009 before the call reaches a driver.
    SQLCHAR probeBuf[1] = {};
    SQLLEN probe = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DEFAULT, probeBuf, 0, &probe),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(8, probe);

    SQLCHAR buf[64] = {};
    SQLLEN ind = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_DEFAULT, buf, sizeof(buf), &ind), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(8, ind);
    EXPECT_EQ(0, std::memcmp(buf, "ABCDEFGH", 8));

    SQLCloseCursor(stmt_);
}

// The PLP half of the same story. A VARBINARY(MAX) streams rather than
// materializing, so it exercises the separate gates in stream_active_plp_chunk;
// the defaulted spelling must agree with the explicit one, which is what the
// SQL_C_DEFAULT resolution is responsible for.
//
// Each spelling gets its own result set: a PLP column whose stream was begun
// cannot be re-read on the same row (the second call reports 07009 from the
// cursor's forward-only guard), so reusing one row would measure that instead.
//
// NULL is deliberately not covered here: it never enters the streaming path
// (see NullVarbinaryMaxToBinaryTargetReportsNull).
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetOnABinaryMaxColumnDeliversTheBytes,
                  odbc_concurrency::kAllModes) {
    const char* kQuery = "SELECT CAST(0x4142434445464748 AS VARBINARY(MAX))";

    // Resolved from SQL_C_DEFAULT.
    ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR defaultedBuf[64] = {};
    SQLLEN defaulted = -99;
    ASSERT_SQL_OK(
        SQLGetData(stmt_, 1, SQL_C_DEFAULT, defaultedBuf, sizeof(defaultedBuf), &defaulted),
        SQL_HANDLE_STMT, stmt_);
    SQLCloseCursor(stmt_);

    // The same read with the C type named explicitly.
    ASSERT_SQL_OK(ExecDirect(kQuery), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR namedBuf[64] = {};
    SQLLEN named = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, namedBuf, sizeof(namedBuf), &named),
                  SQL_HANDLE_STMT, stmt_);
    SQLCloseCursor(stmt_);

    EXPECT_EQ(8, defaulted);
    EXPECT_EQ(0, std::memcmp(defaultedBuf, "ABCDEFGH", 8));
    EXPECT_EQ(named, defaulted)
        << "resolving SQL_C_DEFAULT must give the same answer as naming SQL_C_BINARY";
    EXPECT_EQ(0, std::memcmp(namedBuf, defaultedBuf, 8));
}

// The placeholder is resolved ahead of the captured/PLP dispatch, so it reaches
// the streaming path too and stays stable across the continuation calls that
// re-enter with the same column. A VARCHAR(MAX) resolves to SQL_C_CHAR in both
// drivers, so this runs on the reference leg and compares.
//
// The size is for chunk count, not to force streaming: unlike a bound fetch —
// where try_read_buffered_column materializes whatever the transport already
// holds, so a small max column never streams — a paused row read pauses on
// ColumnMetadata::is_plp() alone (token_stream.rs, `stop_here && meta.is_plp()`),
// which is a property of the declared type. The buffered fast path this cursor
// does consult bails out first and unconditionally on the same predicate
// (decoder.rs `try_decode_buffered`: `if metadata.is_plp() ... return Ok(None)`),
// so no amount of buffering — and no connection-string packet size — can divert
// a max column away from the streaming path. Every VARCHAR(MAX) therefore takes
// it at any size, which PlpColumnUnsupportedCTypeReturnsHyc00 above demonstrates
// on a three-byte value: it answers HYC00 from the stream's target gate rather
// than converting the text the way a captured value would.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetStreamsAVarcharMaxAcrossChunks,
                  kStreamingGetDataModes) {
    const size_t kTotal = 9000;
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST('A' AS VARCHAR(MAX)), 9000)"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::string assembled;
    SQLCHAR buf[1024];
    SQLLEN ind = 0;
    SQLRETURN rc;
    int guard = 0;
    do {
        rc = SQLGetData(stmt_, 1, SQL_C_DEFAULT, buf, sizeof(buf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO) << "unexpected rc=" << rc;
        assembled += std::string(reinterpret_cast<const char*>(buf));
        ASSERT_LT(++guard, 1000) << "PLP stream did not terminate";
    } while (rc == SQL_SUCCESS_WITH_INFO);

    EXPECT_GT(guard, 1) << "the value must span more than one call to exercise the continuation";
    EXPECT_EQ(std::string(kTotal, 'A'), assembled);
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_DEFAULT, buf, sizeof(buf), &ind));

    SQLCloseCursor(stmt_);
}

// Every value is derived from the run, so under the concurrent modes a result
// delivered to another worker's connection or statement fails here instead of
// matching an identical constant. Covers a fixed-width, narrow, wide, binary,
// and multi-chunk PLP read on one row.
// Benefits-from-mock-tds: delay one connection's response so concurrent reads
// interleave by construction rather than by scheduling.
ODBC_TEST_F_MODES(GetDataLiveTest, RunUniqueValuesSurviveEveryRetrievalPath,
                  kStreamingGetDataModes) {
    const SQLINTEGER id = Worker() * 100000 + Iteration();
    const std::string token = WorkerToken("getdata");
    const size_t kMaxChars = 9000;
    std::string expected_max;
    while (expected_max.size() < kMaxChars) {
        expected_max += token + "|";
    }
    expected_max.resize(kMaxChars);

    ASSERT_SQL_OK(ExecDirect("SELECT CAST(" + std::to_string(id) + " AS INT), "
                             "CAST('" + token + "' AS VARCHAR(64)), "
                             "CAST(N'" + token + "' AS NVARCHAR(64)), "
                             "CAST('" + token + "' AS VARBINARY(64)), "
                             "LEFT(REPLICATE(CAST('" + token + "|' AS VARCHAR(MAX)), " +
                             std::to_string(kMaxChars / (token.size() + 1) + 1) + "), " +
                             std::to_string(kMaxChars) + ")"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLINTEGER actual_id = -1;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &actual_id, 0, nullptr), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(id, actual_id);

    EXPECT_EQ(token, GetChar(2));

    SQLWCHAR wide[64] = {};
    SQLLEN wide_ind = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 3, SQL_C_WCHAR, wide, sizeof(wide), &wide_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(static_cast<SQLLEN>(token.size() * sizeof(SQLWCHAR)), wide_ind);
    for (size_t i = 0; i < token.size(); ++i) {
        EXPECT_EQ(static_cast<SQLWCHAR>(token[i]), wide[i]) << "unit " << i;
    }

    SQLCHAR bytes[64] = {};
    SQLLEN bytes_ind = -99;
    ASSERT_SQL_OK(SQLGetData(stmt_, 4, SQL_C_BINARY, bytes, sizeof(bytes), &bytes_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(static_cast<SQLLEN>(token.size()), bytes_ind);
    EXPECT_EQ(0, std::memcmp(bytes, token.data(), token.size()));

    std::string assembled;
    SQLCHAR chunk[1024];
    SQLLEN chunk_ind = 0;
    SQLRETURN rc;
    int calls = 0;
    do {
        rc = SQLGetData(stmt_, 5, SQL_C_CHAR, chunk, sizeof(chunk), &chunk_ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO)
            << "rc=" << rc << " " << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        assembled += reinterpret_cast<const char*>(chunk);
        ASSERT_LT(++calls, 1000) << "PLP stream did not terminate";
    } while (rc == SQL_SUCCESS_WITH_INFO);
    EXPECT_GT(calls, 1) << "the value must span more than one call";
    EXPECT_EQ(expected_max, assembled);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
}

// One row with a column of every scalar SQL Server type, each derived from the
// run and read through SQLGetData into its natural C type, so under the
// concurrent modes a value delivered to another worker's statement fails on
// whichever type carries it. CLR UDTs (geography, geometry, hierarchyid), json,
// and vector are left out: they have no run-derived literal that every
// supported server and both drivers decode the same way.
ODBC_TEST_F_MODES(GetDataLiveTest, RunUniqueTypedRowCoversEveryFetchableType,
                  odbc_concurrency::kAllModes) {
    // Unique per worker for 1000 iterations. The narrow types get k reduced into
    // range, so any MSSQL_ODBC_MT_THREADS stays valid; 2^31 - 1 is prime, so the
    // INT value stays distinct for distinct k.
    const int k = 1 + Worker() * 1000 + Iteration() % 1000;
    const std::string ks = std::to_string(k);
    const int small_int = k % 32768;
    const SQLINTEGER scaled = static_cast<SQLINTEGER>(k * 100003LL % 2147483647);
    const int small_money = k % 200000;
    const std::string token = WorkerToken("typed");
    // smalldatetime ends in 2079.
    const int year = 2000 + k % 70, month = 1 + k % 12, day = 1 + k % 28;
    const int hour = k % 24, minute = k % 60, second = (k / 60) % 60;
    char guid[40];
    std::snprintf(guid, sizeof(guid), "%08X-1234-5678-9ABC-DEF012345678",
                  static_cast<unsigned>(k));
    const std::string ymd =
        std::to_string(year) + ", " + std::to_string(month) + ", " + std::to_string(day);
    const std::string hm = std::to_string(hour) + ", " + std::to_string(minute);
    const std::string hms = hm + ", " + std::to_string(second);
    const std::string q = "'" + token + "'";
    const std::string nq = "N'" + token + "'";
    ASSERT_SQL_OK(
        ExecDirect("SELECT CAST(" + ks + " % 2 AS BIT), CAST(" + ks + " % 256 AS TINYINT), "
                   "CAST(" + std::to_string(small_int) + " AS SMALLINT), CAST(" +
                   std::to_string(scaled) + " AS INT), "
                   "CAST(" + ks + " AS BIGINT) * CAST(10000000019 AS BIGINT), "
                   "CAST(" + ks + ".25 AS DECIMAL(19,4)), CAST(" + ks + ".25 AS NUMERIC(38,10)), "
                   "CAST(" + ks + ".5 AS MONEY), CAST(" + std::to_string(small_money) +
                   ".75 AS SMALLMONEY), "
                   "CAST(" + ks + ".5 AS REAL), CAST(" + ks + " * 1.5 AS FLOAT), "
                   "DATEFROMPARTS(" + ymd + "), TIMEFROMPARTS(" + hms + ", 0, 0), "
                   "DATETIMEFROMPARTS(" + ymd + ", " + hms + ", 0), "
                   "DATETIME2FROMPARTS(" + ymd + ", " + hms + ", " + ks + ", 7), "
                   "SMALLDATETIMEFROMPARTS(" + ymd + ", " + hm + "), "
                   "DATETIMEOFFSETFROMPARTS(" + ymd + ", " + hms + ", " + ks + ", " +
                   std::to_string(k % 14) + ", 30, 7), "
                   "CAST('" + guid + "' AS UNIQUEIDENTIFIER), "
                   "CAST(" + q + " AS CHAR(32)), CAST(" + q + " AS VARCHAR(64)), "
                   "CAST(" + nq + " AS NCHAR(32)), CAST(" + nq + " AS NVARCHAR(64)), "
                   "CAST(" + q + " AS VARCHAR(MAX)), CAST(" + nq + " AS NVARCHAR(MAX)), "
                   "CAST(" + q + " AS BINARY(32)), CAST(" + q + " AS VARBINARY(64)), "
                   "CAST(" + q + " AS VARBINARY(MAX)), CAST(" + q + " AS TEXT), "
                   "CAST(" + nq + " AS NTEXT), CAST(CAST(" + q + " AS VARBINARY(MAX)) AS IMAGE), "
                   "CAST('<t>" + token + "</t>' AS XML), "
                   "CAST(CAST(" + q + " AS VARCHAR(64)) AS SQL_VARIANT)"),
        SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLUSMALLINT col = 0;
    SQLLEN ind = 0;
    auto get = [&](SQLSMALLINT type, void* out, SQLLEN size) {
        ++col;
        ind = -99;
        const SQLRETURN rc = SQLGetData(stmt_, col, type, out, size, &ind);
        EXPECT_EQ(SQL_SUCCESS, rc) << "column " << col << ": "
                                   << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
    };
    auto text = [&]() {
        SQLCHAR buf[128] = {};
        get(SQL_C_CHAR, buf, sizeof(buf));
        return std::string(reinterpret_cast<const char*>(buf));
    };
    auto wide = [&]() {
        SQLWCHAR buf[128] = {};
        get(SQL_C_WCHAR, buf, sizeof(buf));
        std::string ascii;
        for (SQLLEN i = 0; i < ind / static_cast<SQLLEN>(sizeof(SQLWCHAR)); ++i) {
            ascii += static_cast<char>(buf[i]);
        }
        return ascii;
    };
    auto bytes = [&]() {
        SQLCHAR buf[128] = {};
        get(SQL_C_BINARY, buf, sizeof(buf));
        return std::string(reinterpret_cast<const char*>(buf), ind > 0 ? ind : 0);
    };
    const std::string padded = token + std::string(32 - token.size(), ' ');

    SQLCHAR bit = 9, tiny = 0;
    get(SQL_C_BIT, &bit, 0);
    EXPECT_EQ(k % 2, bit);
    get(SQL_C_UTINYINT, &tiny, 0);
    EXPECT_EQ(k % 256, tiny);
    SQLSMALLINT smallint_value = 0;
    get(SQL_C_SSHORT, &smallint_value, 0);
    EXPECT_EQ(small_int, smallint_value);
    SQLINTEGER integer = 0;
    get(SQL_C_SLONG, &integer, 0);
    EXPECT_EQ(scaled, integer);
    SQLBIGINT big = 0;
    get(SQL_C_SBIGINT, &big, 0);
    EXPECT_EQ(k * 10000000019LL, big);
    double number = 0;
    get(SQL_C_DOUBLE, &number, 0);
    EXPECT_EQ(k + 0.25, number) << "decimal";
    EXPECT_EQ(ks + ".2500000000", text()) << "numeric";
    get(SQL_C_DOUBLE, &number, 0);
    EXPECT_EQ(k + 0.5, number) << "money";
    get(SQL_C_DOUBLE, &number, 0);
    EXPECT_EQ(small_money + 0.75, number) << "smallmoney";
    float single = 0;
    get(SQL_C_FLOAT, &single, 0);
    EXPECT_EQ(k + 0.5f, single) << "real";
    get(SQL_C_DOUBLE, &number, 0);
    EXPECT_EQ(k * 1.5, number) << "float";

    SQL_DATE_STRUCT date = {};
    get(SQL_C_TYPE_DATE, &date, 0);
    EXPECT_EQ(year, date.year);
    EXPECT_EQ(month, date.month);
    EXPECT_EQ(day, date.day);
    SQL_TIME_STRUCT time = {};
    get(SQL_C_TYPE_TIME, &time, 0);
    EXPECT_EQ(hour, time.hour);
    EXPECT_EQ(minute, time.minute);
    EXPECT_EQ(second, time.second);
    auto expect_stamp = [&](SQLUSMALLINT expected_second, SQLUINTEGER fraction,
                            const char* type) {
        SQL_TIMESTAMP_STRUCT stamp = {};
        get(SQL_C_TYPE_TIMESTAMP, &stamp, 0);
        EXPECT_EQ(year, stamp.year) << type;
        EXPECT_EQ(month, stamp.month) << type;
        EXPECT_EQ(day, stamp.day) << type;
        EXPECT_EQ(hour, stamp.hour) << type;
        EXPECT_EQ(minute, stamp.minute) << type;
        EXPECT_EQ(expected_second, stamp.second) << type;
        EXPECT_EQ(fraction, stamp.fraction) << type;
    };
    expect_stamp(second, 0, "datetime");
    expect_stamp(second, static_cast<SQLUINTEGER>(k) * 100, "datetime2");
    expect_stamp(0, 0, "smalldatetime");
    SQL_SS_TIMESTAMPOFFSET_STRUCT offset = {};
    get(SQL_C_SS_TIMESTAMPOFFSET, &offset, sizeof(offset));
    EXPECT_EQ(year, offset.year);
    EXPECT_EQ(day, offset.day);
    EXPECT_EQ(second, offset.second);
    EXPECT_EQ(static_cast<SQLUINTEGER>(k) * 100, offset.fraction);
    EXPECT_EQ(k % 14, offset.timezone_hour);
    EXPECT_EQ(30, offset.timezone_minute);
    SQLGUID uuid = {};
    get(SQL_C_GUID, &uuid, 0);
    EXPECT_EQ(static_cast<unsigned>(k), uuid.Data1);
    EXPECT_EQ(0x1234, uuid.Data2);
    EXPECT_EQ(0x5678, uuid.Data3);
    const unsigned char data4[8] = {0x9A, 0xBC, 0xDE, 0xF0, 0x12, 0x34, 0x56, 0x78};
    EXPECT_EQ(0, std::memcmp(data4, uuid.Data4, sizeof(data4)));

    EXPECT_EQ(padded, text()) << "char";
    EXPECT_EQ(token, text()) << "varchar";
    EXPECT_EQ(padded, wide()) << "nchar";
    EXPECT_EQ(token, wide()) << "nvarchar";
    EXPECT_EQ(token, text()) << "varchar(max)";
    EXPECT_EQ(token, wide()) << "nvarchar(max)";
    EXPECT_EQ(token + std::string(32 - token.size(), '\0'), bytes()) << "binary";
    EXPECT_EQ(token, bytes()) << "varbinary";
    EXPECT_EQ(token, bytes()) << "varbinary(max)";
    EXPECT_EQ(token, text()) << "text";
    EXPECT_EQ(token, wide()) << "ntext";
    EXPECT_EQ(token, bytes()) << "image";
    EXPECT_EQ("<t>" + token + "</t>", wide()) << "xml";
    EXPECT_EQ(token, text()) << "sql_variant";
    EXPECT_EQ(32, col);

    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    SQLCloseCursor(stmt_);
}

// The wide half of the same streaming path: an NVARCHAR(MAX) resolves to
// SQL_C_WCHAR and is delivered as UTF-16 across chunks, which also exercises
// the per-stream decoder that widening builds once at stream start. That
// resolution is the registered deviation — msodbcsql resolves the wide types to
// its ANSI SQL_C_CHAR — so this does not run on the reference leg. See the
// preceding test for why any max column reaches the streaming path here.
ODBC_TEST_F_MODES(GetDataLiveTest, DefaultTargetStreamsAnNvarcharMaxAsWideChunks,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    const size_t kTotal = 9000;
    ASSERT_SQL_OK(ExecDirect("SELECT REPLICATE(CAST(N'A' AS NVARCHAR(MAX)), 9000)"),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    std::u16string assembled;
    SQLWCHAR buf[512];
    SQLLEN ind = 0;
    SQLRETURN rc;
    int guard = 0;
    do {
        rc = SQLGetData(stmt_, 1, SQL_C_DEFAULT, buf, sizeof(buf), &ind);
        ASSERT_TRUE(rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO) << "unexpected rc=" << rc;
        for (size_t i = 0; i < sizeof(buf) / sizeof(buf[0]) && buf[i] != 0; ++i) {
            assembled.push_back(static_cast<char16_t>(buf[i]));
        }
        ASSERT_LT(++guard, 1000) << "PLP stream did not terminate";
    } while (rc == SQL_SUCCESS_WITH_INFO);

    EXPECT_GT(guard, 1) << "the value must span more than one call to exercise the continuation";
    EXPECT_EQ(kTotal, assembled.size()) << "code units, not the narrow bytes msodbcsql would give";
    EXPECT_EQ(std::u16string(kTotal, u'A'), assembled);

    SQLCloseCursor(stmt_);
}

// The underflow half of the `real` range check, on the fetch direction. Runs
// unskipped on the msodbcsql parity leg, so retail is what pins the answer: a
// `float` column at 1e-40 read into a `SQL_C_FLOAT` buffer is 22003 there too,
// not a silent subnormal write.
ODBC_TEST_F_MODES(GetDataLiveTest, FloatTargetRejectsUnderflowAsWellAsOverflow,
                  odbc_concurrency::kAllModes) {
    struct Case {
        const char* literal;
        const char* what;
    };
    for (const Case& c : {Case{"1e-40", "positive underflow"},
                          Case{"-1e-40", "negative underflow"},
                          Case{"1e40", "positive overflow"},
                          Case{"-1e40", "negative overflow"}}) {
        ASSERT_SQL_OK(ExecDirect(std::string("SELECT CAST(") + c.literal + " AS FLOAT)"),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        float out = 9.0f;
        SQLLEN ind = 0;
        EXPECT_EQ(SQL_ERROR, SQLGetData(stmt_, 1, SQL_C_FLOAT, &out, sizeof(out), &ind))
            << c.what;
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22003");
        EXPECT_EQ(9.0f, out) << c.what << ": a rejected conversion must not write the buffer";

        SQLCloseCursor(stmt_);
    }

    // Zero is not underflow, and the same value reaches SQL_C_DOUBLE intact -
    // only the 32-bit target narrows.
    ASSERT_SQL_OK(ExecDirect("SELECT CAST(0 AS FLOAT), CAST(1e-40 AS FLOAT)"), SQL_HANDLE_STMT,
                  stmt_);
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    float zero = 9.0f;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_FLOAT, &zero, sizeof(zero), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0.0f, zero);

    double wide = 0.0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_DOUBLE, &wide, sizeof(wide), &ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_DOUBLE_EQ(1e-40, wide);

    SQLCloseCursor(stmt_);
}

class NumericExponentLiveTest
    : public ODBCTest,
      public ::testing::WithParamInterface<std::tuple<SQLULEN, bool, bool>> {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "No connection configured";
        }
        ASSERT_SQL_OK(SQLSetEnvAttr(env_, SQL_ATTR_ODBC_VERSION,
                                    reinterpret_cast<SQLPOINTER>(std::get<0>(GetParam())), 0),
                      SQL_HANDLE_ENV, env_);
        Connect();
    }
};

TEST_P(NumericExponentLiveTest, UnderflowFollowsPlatformAndNextRowRecovers) {
    const auto [version, wide, bound] = GetParam();
    SCOPED_TRACE(::testing::Message() << "ODBC " << version << " wide=" << wide
                                     << " bound=" << bound);
    struct Case {
        const char* literal;
        const char* state;
        double value;
    };
    // CharToDouble uses Windows OLE Automation, which accepts underflow as zero.
#ifdef _WIN32
    const char* underflow_state = "";
#else
    const char* underflow_state = "22003";
#endif
    for (const Case& c : {Case{"1e-999", underflow_state, 0},
                          Case{"-1e-999", underflow_state, -0.0},
                          Case{"1e-400", underflow_state, 0},
                          Case{"1e400", "22003", 0},
                          Case{"1e-", "22018", 0},
                          Case{"0e-999", "", 0},
                          Case{"-0E-999", "", -0.0},
                          Case{"0e2", "", 0},
                          Case{"2.2250738585072014e-308", "", 2.2250738585072014e-308}}) {
        SCOPED_TRACE(c.literal);
        const std::string sql = std::string("SELECT CAST(v AS ") +
            (wide ? "nvarchar" : "varchar") + "(128)) FROM (VALUES (1, '" +
            c.literal + "'), (2, '1')) AS src(ord, v) ORDER BY ord";
        ASSERT_NO_FATAL_FAILURE(ExecDirect(sql));
        double value = 9;
        SQLLEN indicator = -999;
        if (bound) {
            ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_DOUBLE, &value, sizeof(value), &indicator),
                          SQL_HANDLE_STMT, stmt_);
        }
        for (int row = 0; row < 2; ++row) {
            SQLRETURN rc = SQLFetch(stmt_);
            if (!bound) {
                ASSERT_EQ(SQL_SUCCESS, rc);
                rc = SQLGetData(stmt_, 1, SQL_C_DOUBLE, &value, sizeof(value), &indicator);
            }
            if (row == 0 && c.state[0]) {
                EXPECT_EQ(SQL_ERROR, rc);
                EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, c.state);
                EXPECT_EQ(9, value);
            } else {
                EXPECT_EQ(SQL_SUCCESS, rc);
                EXPECT_EQ("", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
                EXPECT_DOUBLE_EQ(row == 0 ? c.value : 1, value);
                if (row == 0 && c.value == 0.0) {
                    EXPECT_EQ(std::signbit(c.value), std::signbit(value));
                }
                EXPECT_EQ(static_cast<SQLLEN>(sizeof(value)), indicator);
            }
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
        ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    }
}

INSTANTIATE_TEST_SUITE_P(
    AllPaths, NumericExponentLiveTest,
    ::testing::Combine(::testing::Values(SQLULEN{SQL_OV_ODBC3}, SQLULEN{SQL_OV_ODBC3_80}),
                       ::testing::Bool(), ::testing::Bool()));
