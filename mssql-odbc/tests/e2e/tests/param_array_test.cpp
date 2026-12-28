// Copyright (c) Microsoft Corporation. All rights reserved.
// param_array_test.cpp  -  E2E tests for column-wise and row-wise parameter
//                          arrays (SQL_ATTR_PARAMSET_SIZE), the path
//                          mssql-python's cursor.executemany() drives.
//
// Every assertion here is written to hold on BOTH drivers so the suite doubles
// as the parity contract: run it with ODBC_TEST_DRIVER="ODBC Driver 18 for SQL
// Server" to measure msodbcsql, and with the "(Rust)" registration to measure
// mssql-odbc. Cases that assert a deliberate mssql-odbc divergence are marked
// with SKIP_IF_COMPARING_MSODBCSQL() and say why.
//
// Behaviour that was measured out of the msodbcsql sources rather than guessed
// (file/line citations are given on each case below):
//   - a failing parameter set does NOT stop the ones after it
//   - SQL_ATTR_PARAM_STATUS_PTR downgrades the overall return code to
//     SQL_SUCCESS_WITH_INFO; without it the same batch is SQL_ERROR
//   - SQL_ATTR_PARAMS_PROCESSED_PTR ends at the number of sets attempted
//   - SQL_PARAM_IGNORE sets are skipped and reported SQL_PARAM_UNUSED
//   - SQLRowCount reports the SUM of the sets' affected rows
//
//   1.  ArrayInsertWritesEveryParameterSet        - N sets, N rows
//   1b. DescriptorArraySizeExecutesEveryParameterSet - descriptor alias
//   1c. ParamsetSizeAndDescriptorArraySizeAgree   - both getters, one value
//   1d. ExplicitAppParamDescCarriesItsOwnArraySize - per-descriptor storage
//   1e. ArraySizeZeroIsRejected                   - divergence: registry 25
//   1f. OverlargeParamsetSizeIsStoredVerbatim     - parity: no upper clamp
//   1g. DescriptorSpellingsDriveARowWiseBatch     - AB#49060: APD/IPD aliases
//   1h. DescriptorOperationArraySkipsIgnoredSets  - AB#49060: APD status ptr
//   1i. ParameterAttributesAndDescriptorFieldsAgree - AB#49060: both getters
//   1j. ASharedExplicitApdCarriesItsSizeToTheOtherStatement - one header
//   1k. RepointingTheApdBindOffsetMovesTheNextExecute - read per execute
//   1l. ScalarExecutePublishesProcessedThroughTheIpdSpelling
//   1m. ParameterControlsCanChangeWhileACursorIsOpen - no mid-execute gate
//   2.  ArrayInsertAggregatesRowCount             - SQLRowCount is the sum
//   3.  ArrayHandlesMixedNullAndNonNull           - per-row indicators
//   4.  ArrayHandlesVariableWidthBuffers          - char/binary use BufferLength
//   5.  ArrayHandlesMultipleTypesTogether         - int/float/char/date/guid
//   6.  ScalarExecuteAfterArrayUsesOneRow         - no stale array size
//   7.  ArraySizeOneMatchesScalarExecute          - degenerate array
//   7b. ScalarExecuteWritesParamsProcessed        - pointer is live at size 1
//   8.  MiddleRowFailureStillRunsLaterRows        - measured msodbcsql rule
//   9.  StatusArrayDowngradesReturnCode           - measured msodbcsql rule
//   9b. EverySetFailingServerSideStillDowngradesWithAStatusArray
//  10.  ParamsProcessedCountsEverySet             - including skipped sets
//  11.  IgnoredParameterSetsAreSkipped            - SQL_PARAM_IGNORE
//  11b. IgnoredSetStatusesAreReportedPerSet       - divergence: msodbcsql shifts
//  11c. UnknownOperationValueProceedsLikeProceed  - only IGNORE skips
//  12.  BindOffsetShiftsTheWholeArray             - offset + stride together
//  13.  RowWiseBindingWalksStructures             - SQL_ATTR_PARAM_BIND_TYPE
//  14.  ExecDirectParameterArrayIsRefused         - divergence: AB#47939
//  14b. ExecDirectArrayWithNoMarkersIsRefused     - same refusal, no markers
//  15.  ArrayRollsBackWithTheTransaction          - manual-commit semantics
//  16.  ArrayCommitsEveryRowUnderAutocommit       - partial-failure durability
//  17.  SelectArrayPreservesEmptyAndNullResults   - one result per set
//  18.  ArrayWithZeroBufferLengthAliasesOneValue  - inherited msodbcsql quirk
//  19.  DataAtExecutionWithArrayIsRefused         - documented divergence
//  20.  QueryTimeoutBoundsTheWholeArray           - one budget for all sets
//  21.  ColumnWiseArrayWithNullIndicatorPointers  - msodbcsql BindColumns shape
//  22.  RowWiseArrayWalksMixedTypeStructures      - msodbcsql RowStruct shape
//  23.  ParamsProcessedCountsTheFailingSet        - msodbcsql Variation_76
//  24.  RowWiseArrayHonorsIgnoreForSkippedSets    - row-wise x SQL_PARAM_IGNORE
//  25.  RowReturningArrayOnThePreparedPath        - OUTPUT rows: AB#47944
//  26.  ConversionFailureIsReportedPerSetWhereverItSits - divergence: AB#47945
//  26b. EverySetFailingToConvertIsError          - total client-side failure
//  27.  AnInfoMessageDegradesTheBatchOnBothDrivers - info-token parity
//  28.  ArrayOfAThousandSetsWritesEveryRowInOrder  - depth: packing, drain, order
//  29.  ThousandSetArrayCorrelatesFailuresToTheirOwnSets - boundary sets 0/499/999
//  30.  CursorApiAfterARowReturningArrayExecute    - AB#47944 as the app sees it
//  30b. PendingArrayResultKeepsConnectionBusy     - unread sets retain the wire
//  30c. ClosingArrayCursorReleasesConnection      - close drains unread sets
//  31.  PreparedStatementReExecutesAtDifferentArraySizes - 4 -> 7 -> 2
//  32.  TimestampoffsetArrayStridesByItsStructSize - fixed struct, not BufferLength
//  32b. Time2ArrayStridesByItsStructSize          - the sibling C type
//  33.  ProcedureArrayDeliversEveryResultSet      - two rowsets per set
//  34.  RowReturningArraySkipsIgnoredSets         - no phantom results
//  35.  RowReturningArrayContinuesAfterASetError  - errors remain per set; a last-set
//       error ends the batch with SQL_NO_DATA
//  36.  RowReturningArrayWithoutStatusReportsErrors - no lost next rowset
//  37.  RowReturningArrayDrainsPartialLobOnAdvance - streaming cleanup
//  38.  RowReturningArrayTimeoutDuringNavigation - cancel and reuse
//  39.  ArrayAfterDataAtExecutionKeepsParameterOrder - AB#50084: plan reuse

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"
#include "odbc_sql_server_types.h"

// From msodbcsql.h, which this suite does not include: `SQL_COPT_SS_BASE_EX + 3`,
// taking SQL_WARN_NO / SQL_WARN_YES. Opts in to the `01000` warning for a
// character the target collation's code page could not represent (AB#47598).
#ifndef SQL_COPT_SS_WARN_ON_CP_ERROR
#define SQL_COPT_SS_WARN_ON_CP_ERROR 1243
#endif
#ifndef SQL_WARN_NO
#define SQL_WARN_NO 0L
#endif
#ifndef SQL_WARN_YES
#define SQL_WARN_YES 1L
#endif

#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <string>
#include <vector>

namespace {

// SQL Server-specific: a CHECK constraint gives us a per-row server error that
// is fatal to its own statement but leaves the connection usable, which is what
// the continue-after-error rule needs to be observable.
constexpr const char* kGuardTable =
    "CREATE TABLE #pa (id int NOT NULL, v int NULL CHECK (v IS NULL OR v < 100))";

// Lets a case keep its portable assertions on the msodbcsql leg while dropping
// only the ones that depend on a fix retail has not shipped.
bool ComparingMsodbcsql() {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    return target && std::string(target) == "msodbcsql";
}

} // namespace

// Not /SharedStmt (nor /SharedDbc): with an explicit descriptor associated with
// the statement, the Windows Driver Manager deadlocks between SQLSetStmtAttr on
// it and a concurrent SQLGetDiagField on the same connection (odbc32!LockDescStmt
// waits for the statement lock while SQLGetDiagField waits in EnterDbcCS), as in
// fetch_scroll_test.cpp. Measured on msodbcsql at 2 x 1, neither driver on the
// blocked stacks.
constexpr unsigned kExplicitDescriptorModes =
    odbc_concurrency::kSingle | odbc_concurrency::kCrossThread | odbc_concurrency::kSharedEnv;

class ParamArrayTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            GTEST_SKIP() << "No connection configured";
        }
        Connect();
    }

    SQLRETURN SetStmtULen(SQLINTEGER attribute, SQLULEN value) {
        return SQLSetStmtAttr(stmt_, attribute,
                              reinterpret_cast<SQLPOINTER>(value), 0);
    }

    SQLRETURN SetStmtPtr(SQLINTEGER attribute, void* value) {
        return SQLSetStmtAttr(stmt_, attribute,
                              reinterpret_cast<SQLPOINTER>(value), 0);
    }

    SQLINTEGER ScalarInt(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        SQLHSTMT probe = AllocStmt();
        EXPECT_SQL_OK(
            SQLExecDirect(probe, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, probe);
        EXPECT_SQL_OK(SQLFetch(probe), SQL_HANDLE_STMT, probe);
        SQLINTEGER value = -1;
        SQLLEN ind = 0;
        EXPECT_SQL_OK(SQLGetData(probe, 1, SQL_C_SLONG, &value, sizeof(value), &ind),
                      SQL_HANDLE_STMT, probe);
        FreeStmt(probe);
        return value;
    }

    std::string ScalarString(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        SQLHSTMT probe = AllocStmt();
        EXPECT_SQL_OK(
            SQLExecDirect(probe, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS),
            SQL_HANDLE_STMT, probe);
        EXPECT_SQL_OK(SQLFetch(probe), SQL_HANDLE_STMT, probe);
        SQLTCHAR buf[512] = {};
        SQLLEN ind = 0;
        EXPECT_SQL_OK(SQLGetData(probe, 1, SQL_C_TCHAR, buf, sizeof(buf), &ind),
                      SQL_HANDLE_STMT, probe);
        FreeStmt(probe);
        return ODBCTestUtils::ToNarrow(SqlTString(buf));
    }

    void Prepare(const std::string& sql) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        ASSERT_SQL_OK(SQLPrepare(stmt_, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS),
                      SQL_HANDLE_STMT, stmt_);
    }

    /// Runs `sql` on a throwaway statement so the statement under test keeps its
    /// bindings, array attributes, and prepared plan untouched.
    void ExecOnProbe(const std::string& sql, SQLRETURN expected = SQL_SUCCESS) {
        SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
        SQLHSTMT probe = AllocStmt();
        EXPECT_EQ(expected,
                  SQLExecDirect(probe, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS));
        FreeStmt(probe);
    }

    void BindIntArray(SQLINTEGER* values, SQLLEN* indicators, SQLULEN count,
                      SQLUSMALLINT* status = nullptr, SQLULEN* processed = nullptr) {
        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                       SQL_INTEGER, 10, 0, values, 0, indicators),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, count));
        ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
        ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, processed));
    }

    void FetchIntResult(SQLINTEGER expected) {
        SQLSMALLINT columns = -1;
        ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(1, columns);
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER value = -1;
        SQLLEN length = -1;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), &length),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(expected, value);
        EXPECT_EQ(static_cast<SQLLEN>(sizeof(value)), length);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    }
};

// -------------------------------------------------------------------
// 1. The whole point: N parameter sets must produce N rows, in order.
// A driver that executed only the first set would pass a COUNT check
// against 1 but fail this one.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayInsertWritesEveryParameterSet) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {10, 20, 30, 40};
    SQLLEN ind[4] = {0, 0, 0, 0};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 4));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(4, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(100, ScalarInt("SELECT SUM(v) FROM #pa"));
    EXPECT_EQ("1,2,3,4",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 1b. SQL_DESC_ARRAY_SIZE on the APD is the same setting as
// SQL_ATTR_PARAMSET_SIZE. This spelling must drive execution, not merely
// round-trip through SQLGetDescField.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, DescriptorArraySizeExecutesEveryParameterSet) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {10, 20, 30, 40};
    SQLLEN ind[4] = {0, 0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_ARRAY_SIZE,
                                  reinterpret_cast<SQLPOINTER>(4), 0),
                  SQL_HANDLE_DESC, apd);

    SQLULEN statement_size = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, &statement_size,
                                 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(4u, statement_size);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(4, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(100, ScalarInt("SELECT SUM(v) FROM #pa"));
}

// -------------------------------------------------------------------
// 1c. The reverse direction of 1b. Separate storage let these two
// getters report different values for what the spec says is one value,
// so both directions are pinned, as is the row side staying put: it is
// a different descriptor and must not move with the parameter side.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, ParamsetSizeAndDescriptorArraySizeAgree,
                  odbc_concurrency::kAllModes) {
    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);

    SQLULEN descriptor_size = 0;
    ASSERT_SQL_OK(
        SQLGetDescField(apd, 0, SQL_DESC_ARRAY_SIZE, &descriptor_size, 0, nullptr),
        SQL_HANDLE_DESC, apd);
    EXPECT_EQ(1u, descriptor_size) << "both spellings default to a single set";

    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 5));
    descriptor_size = 0;
    ASSERT_SQL_OK(
        SQLGetDescField(apd, 0, SQL_DESC_ARRAY_SIZE, &descriptor_size, 0, nullptr),
        SQL_HANDLE_DESC, apd);
    EXPECT_EQ(5u, descriptor_size) << "the attribute wrote the descriptor header";

    SQLULEN row_size = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE, &row_size, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1u, row_size) << "the row side is a different descriptor";
}

// -------------------------------------------------------------------
// 1d. An explicit APD carries its own SQL_DESC_ARRAY_SIZE, and once
// associated it is the one execution uses. This is the case a
// statement-side copy of the value could never model: an explicit
// descriptor can be associated with several statements at once, so there
// is no single statement field to mirror it into.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, ExplicitAppParamDescCarriesItsOwnArraySize,
                  kExplicitDescriptorModes) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLHDESC explicit_apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DESC, dbc_, &explicit_apd), SQL_HANDLE_DBC, dbc_);
    ASSERT_SQL_OK(SQLSetDescField(explicit_apd, 0, SQL_DESC_ARRAY_SIZE,
                                  reinterpret_cast<SQLPOINTER>(3), 0),
                  SQL_HANDLE_DESC, explicit_apd);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, explicit_apd, 0),
                  SQL_HANDLE_STMT, stmt_);

    SQLULEN reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3u, reported) << "the associated descriptor supplies the array size";

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {10, 20, 30};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(60, ScalarInt("SELECT SUM(v) FROM #pa"));

    // Reverting to the implicit APD restores that descriptor's own value,
    // which the explicit association never touched.
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, nullptr, 0),
                  SQL_HANDLE_STMT, stmt_);
    reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1u, reported);
    EXPECT_EQ(SQL_SUCCESS, SQLFreeHandle(SQL_HANDLE_DESC, explicit_apd));
}

// -------------------------------------------------------------------
// 1e. An array size of 0 is rejected here and accepted by msodbcsql -
// deviation registry entry 25. Both legs assert their own expected
// result rather than skipping the reference, so the reference stays
// measured on every run (mssql-odbc.instructions.md 2.1).
//
// Only the SQLSetDescField spelling is asserted on the reference leg.
// The statement-attribute spellings reach the driver through a Driver
// Manager that validates them itself, and "a test that invokes
// SQLSetStmtAttr through a Driver Manager measures the Driver Manager,
// not this driver's setter" (instructions 2.2). Measured on build
// 180735 across Windows, Linux and macOS:
//   SQLSetStmtAttr(SQL_ROWSET_SIZE, 0)   -> SQL_ERROR on BOTH drivers,
//     every platform; the DM rejects it before either driver is called,
//     so no driver-level difference is observable.
//   SQLSetStmtAttr(PARAMSET_SIZE, 0)     -> msodbcsql answers SQL_SUCCESS
//     on Linux/macOS but SQL_ERROR on Windows, i.e. the Windows DM masks
//     the divergence. Platform-dependent DM behaviour is not asserted.
//   SQLSetDescField(apd, ARRAY_SIZE, 0)  -> SQL_SUCCESS on msodbcsql on
//     every platform, SQL_ERROR here. That is the real, observable
//     divergence, and it is what this case pins.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, ArraySizeZeroIsRejected, odbc_concurrency::kAllModes) {
    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 4));

    const SQLRETURN attr_rc = SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 0);
    // Captured immediately: every SQLSetStmtAttr frees the statement's
    // diagnostics on entry, so reading this after a later set would find an
    // empty record list and fail even when the rejection worked correctly.
    const std::string attr_state = ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
    const SQLRETURN desc_rc = SQLSetDescField(
        apd, 0, SQL_DESC_ARRAY_SIZE, reinterpret_cast<SQLPOINTER>(0), 0);
    const std::string desc_state = ODBCTestUtils::GetDiagState(SQL_HANDLE_DESC, apd);
    // The row-side statement spelling, and the ARD side of the descriptor
    // spelling. Neither had been measured on either leg; DM filtering has
    // already proved to be per-attribute and per-platform, and this is the
    // spelling a Driver Manager is most likely to validate as a zero rowset
    // size, so it cannot be assumed to behave like its APD twin.
    const SQLRETURN row_rc = SetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE, 0);
    SQLHDESC ard = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_ROW_DESC, &ard, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    const SQLRETURN ard_desc_rc = SQLSetDescField(
        ard, 0, SQL_DESC_ARRAY_SIZE, reinterpret_cast<SQLPOINTER>(0), 0);
    RecordProperty("row_array_size_zero_rc", static_cast<int>(row_rc));
    RecordProperty("ard_desc_array_size_zero_rc", static_cast<int>(ard_desc_rc));

    if (ComparingMsodbcsql()) {
        // SQLSetDescField reaches the driver unfiltered - the DM forwards
        // descriptor-field writes - so this one is a driver measurement.
        // msodbcsql's SQL_DESC_ARRAY_SIZE branch clamps only the upper bound.
        EXPECT_EQ(SQL_SUCCESS, desc_rc)
            << "msodbcsql accepts a zero SQL_DESC_ARRAY_SIZE";
        // `row_rc` and `ard_desc_rc` are recorded, not asserted: whether the
        // DM filters either spelling is exactly what has not been measured,
        // and the APD result above does not establish the ARD one - the DM
        // tracks the ARD's rowset size for its own fetch bookkeeping, so it
        // has a reason to validate that side which does not apply to the APD.
        // Registry entry 25 will be settled from the recorded values rather
        // than predicted from a sibling spelling.
        return;
    }

    EXPECT_EQ(SQL_ERROR, attr_rc);
    EXPECT_EQ(std::string("HY024"), attr_state);
    EXPECT_EQ(SQL_ERROR, desc_rc);
    EXPECT_EQ(std::string("HY024"), desc_state);
    // Safe on either side of the DM question: the driver rejects a zero rowset
    // size, and every DM known to filter this spelling also rejects it, so the
    // application sees SQL_ERROR regardless of which layer answered.
    EXPECT_EQ(SQL_ERROR, row_rc);
    EXPECT_EQ(SQL_ERROR, ard_desc_rc);

    // A rejected set must leave the previous value in place, or the failure
    // would silently resize the application's array.
    SQLULEN reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(4u, reported);
}

// -------------------------------------------------------------------
// 1f. The upper bound is NOT part of that divergence. msodbcsql's
// validator is keyed on the attribute, not the field: the row-side
// spellings clamp to INT32_MAX while SQL_ATTR_PARAMSET_SIZE sits under
// "Attributes with no validation" and is stored verbatim. Making the
// descriptor canonical must not quietly impose the row-side bound on the
// parameter side, so this asserts on both legs.
//
// Return codes and read-back values only: the 01S02 record that
// accompanies the clamp is not retrievable through the Windows Driver
// Manager on either driver (measured, build 180735), so asserting it
// would again be measuring the DM rather than the driver. The unit test
// `row_array_size_clamps_but_paramset_size_stores_verbatim` pins the
// diagnostic at the driver boundary, where it is unambiguous.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, OverlargeParamsetSizeIsStoredVerbatim,
                  odbc_concurrency::kAllModes) {
    const SQLULEN over = static_cast<SQLULEN>(INT32_MAX) + 1000;
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, over))
        << "PARAMSET_SIZE has no upper clamp on either driver";

    SQLULEN reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAMSET_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(over, reported);

    // The row-side spelling, in the validator's clamping case, does bound it.
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetStmtULen(SQL_ATTR_ROW_ARRAY_SIZE, over));
    reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_ROW_ARRAY_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(static_cast<SQLULEN>(INT32_MAX), reported);

    // SQL_ROWSET_SIZE shares that same validator case, so it clamps too. Kept
    // on both legs because this is a new SQL_SUCCESS_WITH_INFO where the driver
    // previously returned plain SQL_SUCCESS - the reference leg is what makes
    // "parity fix" a measurement rather than a claim.
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SetStmtULen(SQL_ROWSET_SIZE, over));
    reported = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ROWSET_SIZE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(static_cast<SQLULEN>(INT32_MAX), reported);
}

// -------------------------------------------------------------------
// 1g. AB#49060: a row-wise batch driven only through the APD/IPD descriptor
// fields (bind type, bind offset, status array, processed count).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, DescriptorSpellingsDriveARowWiseBatch) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    struct Row {
        SQLINTEGER id;
        SQLLEN id_ind;
        SQLINTEGER v;
        SQLLEN v_ind;
    };
    // Row 0 is slack the offset skips; rows 1..3 are the batch.
    Row rows[4] = {};
    for (int i = 0; i < 4; ++i) {
        rows[i].id = i;
        rows[i].v = i * 11;
    }
    SQLLEN offset = sizeof(Row);
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].id, 0,
                                   &rows[0].id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].v, 0,
                                   &rows[0].v_ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLHDESC apd = SQL_NULL_HDESC;
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_ARRAY_SIZE,
                                  reinterpret_cast<SQLPOINTER>(3), 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_TYPE,
                                  reinterpret_cast<SQLPOINTER>(sizeof(Row)), 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_OFFSET_PTR, &offset, 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLSetDescField(ipd, 0, SQL_DESC_ARRAY_STATUS_PTR, status, 0),
                  SQL_HANDLE_DESC, ipd);
    ASSERT_SQL_OK(SQLSetDescField(ipd, 0, SQL_DESC_ROWS_PROCESSED_PTR, &processed, 0),
                  SQL_HANDLE_DESC, ipd);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("1:11,2:22,3:33",
              ScalarString("SELECT STRING_AGG(CONCAT(id, ':', v), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"))
        << "APD bind type strided by the struct and the offset skipped row 0";
    EXPECT_EQ(3u, processed) << "IPD SQL_DESC_ROWS_PROCESSED_PTR received the count";
    for (int i = 0; i < 3; ++i) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, status[i]) << "IPD status array, set " << i;
    }
}

// -------------------------------------------------------------------
// 1h. AB#49060: the operation array set as the APD's
// SQL_DESC_ARRAY_STATUS_PTR skips ignored sets. Only the rows that reach the
// server are asserted: msodbcsql mis-indexes the status array (11b).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, DescriptorOperationArraySkipsIgnoredSets) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {1, 2, 3, 4};
    SQLLEN ind[4] = {0, 0, 0, 0};
    SQLUSMALLINT operation[4] = {SQL_PARAM_PROCEED, SQL_PARAM_IGNORE,
                                 SQL_PARAM_PROCEED, SQL_PARAM_IGNORE};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);

    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_ARRAY_SIZE,
                                  reinterpret_cast<SQLPOINTER>(4), 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_ARRAY_STATUS_PTR, operation, 0),
                  SQL_HANDLE_DESC, apd);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("1,3",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 1i. AB#49060: each parameter-side attribute and its descriptor field are
// one value, in both directions.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, ParameterAttributesAndDescriptorFieldsAgree,
                  odbc_concurrency::kAllModes) {
    SQLHDESC apd = SQL_NULL_HDESC;
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);

    SQLLEN offset = 0;
    SQLUSMALLINT operations[2] = {};
    SQLUSMALLINT status[2] = {};
    SQLULEN processed = 0;
    struct Case {
        SQLINTEGER attribute;
        SQLHDESC desc;
        SQLSMALLINT field;
        SQLPOINTER value;
    };
    const Case cases[] = {
        {SQL_ATTR_PARAM_BIND_OFFSET_PTR, apd, SQL_DESC_BIND_OFFSET_PTR, &offset},
        {SQL_ATTR_PARAM_OPERATION_PTR, apd, SQL_DESC_ARRAY_STATUS_PTR, operations},
        {SQL_ATTR_PARAM_STATUS_PTR, ipd, SQL_DESC_ARRAY_STATUS_PTR, status},
        {SQL_ATTR_PARAMS_PROCESSED_PTR, ipd, SQL_DESC_ROWS_PROCESSED_PTR, &processed},
    };
    for (const Case& c : cases) {
        ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(c.attribute, c.value));
        SQLPOINTER read = nullptr;
        ASSERT_SQL_OK(SQLGetDescField(c.desc, 0, c.field, &read, 0, nullptr),
                      SQL_HANDLE_DESC, c.desc);
        EXPECT_EQ(c.value, read) << "attribute " << c.attribute << " -> field " << c.field;

        ASSERT_SQL_OK(SQLSetDescField(c.desc, 0, c.field, nullptr, 0), SQL_HANDLE_DESC,
                      c.desc);
        read = &offset;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, c.attribute, &read, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(nullptr, read) << "field " << c.field << " -> attribute " << c.attribute;
    }

    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, 32));
    SQLINTEGER bindType = 0;
    ASSERT_SQL_OK(SQLGetDescField(apd, 0, SQL_DESC_BIND_TYPE, &bindType, 0, nullptr),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(32, bindType);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_TYPE,
                                  reinterpret_cast<SQLPOINTER>(SQL_PARAM_BIND_BY_COLUMN), 0),
                  SQL_HANDLE_DESC, apd);
    SQLULEN reported = 99;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_PARAM_BIND_TYPE, &reported, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(static_cast<SQLULEN>(SQL_PARAM_BIND_BY_COLUMN), reported);
}

// -------------------------------------------------------------------
// 1j. An explicit APD shared by two statements is one header: the size set
// through one is the batch the other executes.
// -------------------------------------------------------------------
ODBC_TEST_F_MODES(ParamArrayTest, ASharedExplicitApdCarriesItsSizeToTheOtherStatement,
                  kExplicitDescriptorModes) {
    ExecDirect(kGuardTable);
    SQLHSTMT writer = AllocStmt();
    SQLHDESC shared = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLAllocHandle(SQL_HANDLE_DESC, dbc_, &shared), SQL_HANDLE_DBC, dbc_);
    ASSERT_SQL_OK(SQLSetStmtAttr(writer, SQL_ATTR_APP_PARAM_DESC, shared, 0),
                  SQL_HANDLE_STMT, writer);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, shared, 0),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetStmtAttr(writer, SQL_ATTR_PARAMSET_SIZE,
                                 reinterpret_cast<SQLPOINTER>(3), 0),
                  SQL_HANDLE_STMT, writer);

    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");
    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {5, 6, 7};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(18, ScalarInt("SELECT SUM(v) FROM #pa"));

    FreeStmt(writer);
    ASSERT_SQL_OK(SQLSetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, nullptr, 0),
                  SQL_HANDLE_STMT, stmt_);
    SQLFreeHandle(SQL_HANDLE_DESC, shared);
}

// -------------------------------------------------------------------
// 1k. The APD's bind-offset pointer is read at every execute.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, RepointingTheApdBindOffsetMovesTheNextExecute) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, 0)");
    SQLINTEGER ids[4] = {10, 20, 30, 40};
    SQLLEN ind[4] = {0, 0, 0, 0};
    SQLLEN none = 0;
    SQLLEN two = 2 * sizeof(SQLINTEGER);  // the indicator array is all zeroes either way
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 2));
    SQLHDESC apd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_OFFSET_PTR, &none, 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_BIND_OFFSET_PTR, &two, 0),
                  SQL_HANDLE_DESC, apd);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("10,20,30,40",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 1l. A single-set execute publishes its processed count through the IPD
// spelling of the pointer.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ScalarExecutePublishesProcessedThroughTheIpdSpelling) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, 1)");
    SQLINTEGER id = 5;
    SQLLEN ind = 0;
    SQLULEN processed = 0xDEAD;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER,
                                   10, 0, &id, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLSetDescField(ipd, 0, SQL_DESC_ROWS_PROCESSED_PTR, &processed, 0),
                  SQL_HANDLE_DESC, ipd);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1u, processed);
}

// -------------------------------------------------------------------
// 1m. With a cursor open the statement is not executing, so the descriptor
// writes gated mid-execute must succeed and drive the next batch.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ParameterControlsCanChangeWhileACursorIsOpen) {
    ExecDirect(kGuardTable);
    ExecDirect("SELECT 1 UNION ALL SELECT 2");  // leaves a cursor open on stmt_

    SQLHDESC apd = SQL_NULL_HDESC;
    SQLHDESC ipd = SQL_NULL_HDESC;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_APP_PARAM_DESC, &apd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_IMP_PARAM_DESC, &ipd, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    SQLUSMALLINT status[2] = {0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;
    EXPECT_SQL_OK(SQLSetDescField(ipd, 0, SQL_DESC_ARRAY_STATUS_PTR, status, 0),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_SQL_OK(SQLSetDescField(ipd, 0, SQL_DESC_ROWS_PROCESSED_PTR, &processed, 0),
                  SQL_HANDLE_DESC, ipd);
    EXPECT_SQL_OK(SQLSetDescField(apd, 0, SQL_DESC_ARRAY_SIZE,
                                  reinterpret_cast<SQLPOINTER>(2), 0),
                  SQL_HANDLE_DESC, apd);
    EXPECT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, SQL_PARAM_BIND_BY_COLUMN));
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);

    Prepare("INSERT INTO #pa (id, v) VALUES (?, 0)");
    SQLINTEGER ids[2] = {7, 8};
    SQLLEN ind[2] = {0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2u, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[1]);
    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa"));
}

// -------------------------------------------------------------------
// 2. SQLRowCount reports the SUM across parameter sets, not the last
// set's count. msodbcsql accumulates into `rowsaffected` for the whole
// bulk operation (sqlctokn.cpp:2246).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayInsertAggregatesRowCount) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLLEN affected = -12345;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, affected) << "each set inserts one row, so the batch is 3";
}

// -------------------------------------------------------------------
// 3. The indicator array strides by sizeof(SQLLEN) independently of the
// value array, so NULLs must land on exactly the rows that asked for
// them.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayHandlesMixedNullAndNonNull) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {7, 0, 9, 0};
    SQLLEN id_ind[4] = {0, 0, 0, 0};
    SQLLEN v_ind[4] = {0, SQL_NULL_DATA, 0, SQL_NULL_DATA};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, v_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 4));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(4, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa WHERE v IS NULL"));
    EXPECT_EQ("2,4",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa WHERE v IS NULL"));
}

// -------------------------------------------------------------------
// 4. Character and binary values stride by BufferLength, not by the C
// type's width. A driver using a fixed width here would read every row
// from the wrong offset.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayHandlesVariableWidthBuffers) {
    ExecDirect("CREATE TABLE #pa_v (id int, s varchar(20), b varbinary(8))");
    Prepare("INSERT INTO #pa_v (id, s, b) VALUES (?, ?, ?)");

    constexpr SQLLEN kTextStride = 12;
    constexpr SQLLEN kBinStride = 4;
    SQLINTEGER ids[3] = {1, 2, 3};
    char text[3 * kTextStride] = {};
    std::strcpy(&text[0 * kTextStride], "alpha");
    std::strcpy(&text[1 * kTextStride], "beta");
    std::strcpy(&text[2 * kTextStride], "gamma");
    unsigned char bin[3 * kBinStride] = {
        0xDE, 0xAD, 0x00, 0x00,
        0xBE, 0xEF, 0xCA, 0x00,
        0x01, 0x02, 0x03, 0x04,
    };
    SQLLEN id_ind[3] = {0, 0, 0};
    SQLLEN text_ind[3] = {SQL_NTS, SQL_NTS, SQL_NTS};
    SQLLEN bin_ind[3] = {2, 3, 4};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 20, 0, text, kTextStride, text_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_BINARY,
                                   SQL_VARBINARY, 8, 0, bin, kBinStride, bin_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("alpha,beta,gamma",
              ScalarString("SELECT STRING_AGG(s, ',') WITHIN GROUP (ORDER BY id) "
                           "FROM #pa_v"));
    EXPECT_EQ("DEAD,BEEFCA,01020304",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(20), b, 2), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_v"));
}

// -------------------------------------------------------------------
// A parameter array is serialized through the same PacketWriter as a scalar
// execute, so an unmappable character in any parameter set substitutes the
// same way - but array execution completes through finish_parameter_array
// rather than finish_execute, so it needs its own drain/post of the
// code-page loss flag. Without it the 01000 the attribute advertises never
// fires for an array, and the undrained flag leaks into the next statement's
// verdict (AB#47598).
//
// Both halves are asserted: the warning on the array execute, and the *next*
// statement coming back clean. The second is what catches a missing drain,
// which a single-statement test cannot see.
//
// Skipped under comparison: parity-deviations entry 23 - msodbcsql consults
// this attribute only on the retrieval direction, so it returns plain
// SQL_SUCCESS for a parameter however the attribute is set.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayUnmappableCharacterWarnsWhenAsked) {
    SKIP_IF_COMPARING_MSODBCSQL();

    const std::string collation =
        ScalarString("SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS VARCHAR(128))");
    if (collation.find("Latin1_General") == std::string::npos ||
        collation.find("_UTF8") != std::string::npos) {
        GTEST_SKIP() << "needs a single-byte Latin1 collation, server has " << collation;
    }

    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                                    reinterpret_cast<SQLPOINTER>(SQL_WARN_YES), 0),
                  SQL_HANDLE_DBC, dbc_);

    ExecDirect("CREATE TABLE #pa_cp (id int, s varchar(8))");
    Prepare("INSERT INTO #pa_cp (id, s) VALUES (?, ?)");

    // Three sets; only the middle one carries U+65E5, so the warning has to
    // survive a clean set following the substituted one.
    constexpr SQLLEN kStride = 4;  // two UTF-16 units plus room
    SQLINTEGER ids[3] = {1, 2, 3};
    SQLWCHAR text[3 * (kStride / sizeof(SQLWCHAR))] = {};
    text[0] = 'a';
    text[kStride / sizeof(SQLWCHAR)] = 0x65E5;
    text[2 * (kStride / sizeof(SQLWCHAR))] = 'c';
    SQLLEN id_ind[3] = {0, 0, 0};
    SQLLEN text_ind[3] = {sizeof(SQLWCHAR), sizeof(SQLWCHAR), sizeof(SQLWCHAR)};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                   SQL_VARCHAR, 8, 0, text, kStride, text_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01000");

    // The substituted set stored '?' (63); its neighbours are untouched.
    EXPECT_EQ("97,63,99",
              ScalarString("SELECT STRING_AGG(CAST(ASCII(s) AS varchar(8)), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_cp"));

    // The flag must have been drained, not merely read: a following statement
    // with nothing unmappable must come back clean.
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 1));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    Prepare("INSERT INTO #pa_cp (id, s) VALUES (?, ?)");
    SQLINTEGER clean_id = 4;
    SQLWCHAR clean_text[] = {'z'};
    SQLLEN clean_id_ind = 0;
    SQLLEN clean_text_ind = sizeof(SQLWCHAR);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &clean_id, 0, &clean_id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                   SQL_VARCHAR, 8, 0, clean_text, sizeof(clean_text),
                                   &clean_text_ind),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SUCCESS, SQLExecute(stmt_))
        << "an undrained flag would warn again on an unrelated statement";

    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_COPT_SS_WARN_ON_CP_ERROR,
                                    reinterpret_cast<SQLPOINTER>(SQL_WARN_NO), 0),
                  SQL_HANDLE_DBC, dbc_);
}

// -------------------------------------------------------------------
// 5. A realistic executemany shape: several C types striding side by
// side, each with its own width. Getting one stride wrong corrupts only
// that column, which a single-type test would miss.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayHandlesMultipleTypesTogether) {
    ExecDirect("CREATE TABLE #pa_m (id int, big bigint, d float, s nvarchar(20), "
               "ts datetime2(3), g uniqueidentifier)");
    Prepare("INSERT INTO #pa_m (id, big, d, s, ts, g) VALUES (?, ?, ?, ?, ?, ?)");

    constexpr int kRows = 3;
    SQLINTEGER ids[kRows] = {1, 2, 3};
    SQLBIGINT bigs[kRows] = {1234567890123LL, -42LL, 0LL};
    SQLDOUBLE ds[kRows] = {1.5, -2.25, 0.0};
    SQLWCHAR names[kRows][10] = {};
    // u"" not L"": SQLWCHAR is UTF-16 everywhere, but wchar_t is 4 bytes on
    // Linux, so memcpy of a L"" literal lands UTF-32 in a UTF-16 buffer and the
    // value terminates after its first character. Silent wrong data, so the
    // width these memcpys assume is checked rather than left to the comment.
    static_assert(sizeof(SQLWCHAR) == sizeof(char16_t),
                  "SQLWCHAR must be 2 bytes for these u\"\" literals to copy");
    std::memcpy(names[0], u"one", 4 * sizeof(char16_t));
    std::memcpy(names[1], u"two", 4 * sizeof(char16_t));
    std::memcpy(names[2], u"three", 6 * sizeof(char16_t));
    SQL_TIMESTAMP_STRUCT ts[kRows] = {};
    for (int i = 0; i < kRows; ++i) {
        ts[i].year = static_cast<SQLSMALLINT>(2020 + i);
        ts[i].month = 1;
        ts[i].day = static_cast<SQLUSMALLINT>(i + 1);
        ts[i].hour = 12;
        ts[i].minute = 30;
        ts[i].second = 15;
        ts[i].fraction = 0;
    }
    SQLGUID guids[kRows] = {};
    for (int i = 0; i < kRows; ++i) {
        guids[i].Data1 = static_cast<unsigned long>(0x11111111 * (i + 1));
        guids[i].Data2 = 0x2222;
        guids[i].Data3 = 0x3333;
        for (int b = 0; b < 8; ++b) {
            guids[i].Data4[b] = static_cast<unsigned char>(b + i);
        }
    }
    SQLLEN ind[kRows] = {0, 0, 0};
    SQLLEN name_ind[kRows] = {SQL_NTS, SQL_NTS, SQL_NTS};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SBIGINT,
                                   SQL_BIGINT, 19, 0, bigs, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_DOUBLE,
                                   SQL_DOUBLE, 15, 0, ds, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_WCHAR,
                                   SQL_WVARCHAR, 20, 0, names, sizeof(names[0]),
                                   name_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 5, SQL_PARAM_INPUT, SQL_C_TYPE_TIMESTAMP,
                                   SQL_TYPE_TIMESTAMP, 23, 3, ts, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 6, SQL_PARAM_INPUT, SQL_C_GUID,
                                   SQL_GUID, 36, 0, guids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kRows));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(kRows, ScalarInt("SELECT COUNT(*) FROM #pa_m"));
    EXPECT_EQ("one,two,three",
              ScalarString("SELECT STRING_AGG(s, ',') WITHIN GROUP (ORDER BY id) "
                           "FROM #pa_m"));
    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa_m WHERE big = 1234567890123"));
    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa_m WHERE d = -2.25"));
    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa_m WHERE ts = "
                           "'2022-01-03T12:30:15'"));
    EXPECT_EQ(kRows, ScalarInt("SELECT COUNT(DISTINCT g) FROM #pa_m"));
}

// -------------------------------------------------------------------
// 6. mssql-python resets PARAMSET_SIZE to 1 and reuses the statement.
// A driver that kept the previous array size would read past the scalar
// buffers on the next execute. This is the regression that guards it.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ScalarExecuteAfterArrayUsesOneRow) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));

    // Back to scalar, exactly as SQLResetStmt_wrap leaves the statement.
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 1));
    SQLINTEGER one_id = 99;
    SQLINTEGER one_val = 42;
    SQLLEN one_ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &one_id, 0, &one_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &one_val, 0, &one_ind),
                  SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(4, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id = 99 AND v = 42"));
    SQLLEN affected = -1;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, affected);
}

// -------------------------------------------------------------------
// 7. PARAMSET_SIZE = 1 is the default and must stay byte-for-byte the
// scalar path — the array machinery must not engage.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArraySizeOneMatchesScalarExecute) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER id = 5;
    SQLINTEGER val = 6;
    SQLLEN ind = 0;
    SQLULEN processed = 0xDEAD;
    SQLUSMALLINT status = 0xFFFF;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &id, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &val, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 1));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, &status));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa"));
    SQLLEN affected = -1;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, affected);
    // The pointer is live regardless of paramset size: an application that
    // binds it and runs a one-row executemany reads this back.
    EXPECT_EQ(1u, processed);
    // msodbcsql writes the processed pointer for a scalar execute but never the
    // status array: every cmdp.rgfArrayStatus write in sqlctokn.cpp sits behind
    // BULK_OP_IN_PROGRESS, which one parameter set does not enter.
    EXPECT_EQ(SQLUSMALLINT{0xFFFF}, status)
        << "status array untouched by a scalar execute";
}

// -------------------------------------------------------------------
// 7b. The processed pointer is written for a plain scalar execute too,
// including through SQLExecDirect and for a statement with no parameter
// markers at all - msodbcsql writes 1 at sqlccmd.cpp:3493 even then.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ScalarExecuteWritesParamsProcessed) {
    ExecDirect(kGuardTable);

    SQLULEN processed = 0xDEAD;
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    SQLINTEGER id = 1;
    SQLINTEGER val = 2;
    SQLLEN ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &id, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &val, 0, &ind),
                  SQL_HANDLE_STMT, stmt_);

    SqlTString sql =
        ODBCTestUtils::ToSqlTStr("INSERT INTO #pa (id, v) VALUES (?, ?)");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, sql.data(), SQL_NTS), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(1u, processed) << "parameterized scalar execute";

    // A statement with no markers still reports one processed set.
    processed = 0xDEAD;
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
    SqlTString plain =
        ODBCTestUtils::ToSqlTStr("INSERT INTO #pa (id, v) VALUES (99, 1)");
    ASSERT_SQL_OK(SQLExecDirect(stmt_, plain.data(), SQL_NTS), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(1u, processed) << "parameterless statement";
}

// -------------------------------------------------------------------
// 8. Measured msodbcsql rule: parameter-array execution does NOT stop at
// a failing set (sqlctokn.cpp:2341 - "we don't stop on ERROR token in
// parameter array execution"). Row 2 violates the CHECK constraint; rows
// 1 and 3 must still be written, and the failure must be reported.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, MiddleRowFailureStillRunsLaterRows) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {10, 500, 30}; // 500 violates CHECK (v < 100)
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    // No status array is bound, so the failure surfaces as SQL_ERROR.
    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "23000");

    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa"))
        << "the set after the failing one must still execute";
    EXPECT_EQ("1,3",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 9. Measured msodbcsql rule: a bound SQL_ATTR_PARAM_STATUS_PTR makes a
// row failure visible to the caller, so the overall return is downgraded
// from SQL_ERROR to SQL_SUCCESS_WITH_INFO. The identical batch without
// the array stays SQL_ERROR (Variation 8).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, StatusArrayDowngradesReturnCode) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {10, 500, 30};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_));

    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);
    EXPECT_EQ(3u, processed);
    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa"));
}

// -------------------------------------------------------------------
// 9b. The downgrade above is not limited to *partial* failure.
// Measured on msodbcsql 18.6.2.1: a 3-set batch where every set
// violates a CHECK constraint still returns SQL_SUCCESS_WITH_INFO when
// a status array is bound - its rule (sqlctokn.cpp:2341-2360) has no
// all-failed branch, because the sets did run and the status array
// describes each one. Runs on both legs: this is parity.
//
// Total *client-side* failure is different and is SQL_ERROR on both
// drivers, because nothing reaches the wire and no set runs. The status
// array is still written - see case 26b.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, EverySetFailingServerSideStillDowngradesWithAStatusArray) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    // Every value violates the CHECK constraint, so no set can commit.
    SQLINTEGER vals[3] = {500, 600, 700};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_))
        << "a bound status array downgrades even when no set survived";
    SQLFreeStmt(stmt_, SQL_CLOSE);

    for (int i = 0; i < 3; ++i) {
        EXPECT_EQ(SQL_PARAM_ERROR, status[i]) << "set " << i;
    }
    EXPECT_EQ(3u, processed);
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa"));
}

// -------------------------------------------------------------------
// 10. SQL_ATTR_PARAMS_PROCESSED_PTR ends at the number of sets the
// driver walked, which is the full array on a clean run.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ParamsProcessedCountsEverySet) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[5] = {1, 2, 3, 4, 5};
    SQLINTEGER vals[5] = {1, 2, 3, 4, 5};
    SQLLEN ind[5] = {0, 0, 0, 0, 0};
    SQLULEN processed = 0xDEAD;
    SQLUSMALLINT status[5] = {0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 5));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(5u, processed);
    for (int i = 0; i < 5; ++i) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, status[i]) << "set " << i;
    }
}

// -------------------------------------------------------------------
// 11. SQL_PARAM_IGNORE skips a set without sending it (sqlccmd.cpp:3218).
// Which rows reach the server is identical on both drivers; the status
// array reporting is asserted separately in Variation 11b because
// msodbcsql mis-indexes it.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, IgnoredParameterSetsAreSkipped) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {1, 2, 3, 4};
    SQLLEN ind[4] = {0, 0, 0, 0};
    SQLUSMALLINT operation[4] = {SQL_PARAM_PROCEED, SQL_PARAM_IGNORE,
                                 SQL_PARAM_PROCEED, SQL_PARAM_IGNORE};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 4));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, operation));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("1,3",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));

    SQLLEN affected = -1;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, affected) << "ignored sets contribute no rows";
}

// -------------------------------------------------------------------
// 11b. status[i] must describe parameter set i, and the processed count
// must reach the paramset size, even when the FIRST set is ignored.
//
// This is what msodbcsql's own TestRowWiseParamArraysPaspAfterIgnore
// (MplatNativeTests/gql/paramarray.cpp) asserts. Retail 18.6.2.1
// predates the fixes that made it pass - msodbcsql PR 6629 ("Fix row
// increment logic in OnDone to properly handle SQL_PARAM_IGNORE") and
// PR 6882 ("Fix RowProcessed increment logic") - and instead reports
// status[0] = SQL_PARAM_SUCCESS with processed = 3, shifting every later
// status down one slot. Measured against the installed driver, hence the
// skip on the comparison leg: this asserts the *fixed* contract.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, IgnoredSetStatusesAreReportedPerSet) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {1, 2, 3, 4};
    SQLINTEGER vals[4] = {1, 2, 3, 4};
    SQLLEN ind[4] = {0, 0, 0, 0};
    SQLUSMALLINT status[4] = {0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 4));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    // Trailing ignores: both drivers agree here.
    SQLUSMALLINT trailing[4] = {SQL_PARAM_PROCEED, SQL_PARAM_IGNORE,
                                SQL_PARAM_PROCEED, SQL_PARAM_IGNORE};
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, trailing));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[3]);
    EXPECT_EQ(4u, processed);

    // Leading ignore: this is where msodbcsql shifts.
    ExecOnProbe("DELETE FROM #pa");
    SQLUSMALLINT leading[4] = {SQL_PARAM_IGNORE, SQL_PARAM_PROCEED,
                               SQL_PARAM_PROCEED, SQL_PARAM_PROCEED};
    for (int i = 0; i < 4; ++i) {
        status[i] = 0xFFFF;
    }
    processed = 0xDEAD;
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, leading));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[0]) << "set 0 was the ignored one";
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[3]);
    EXPECT_EQ(4u, processed);
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));

    // Every set ignored: nothing is sent, every slot is UNUSED.
    ExecOnProbe("DELETE FROM #pa");
    SQLUSMALLINT all_ignored[4] = {SQL_PARAM_IGNORE, SQL_PARAM_IGNORE,
                                   SQL_PARAM_IGNORE, SQL_PARAM_IGNORE};
    for (int i = 0; i < 4; ++i) {
        status[i] = 0xFFFF;
    }
    processed = 0xDEAD;
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, all_ignored));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa"));
    for (int i = 0; i < 4; ++i) {
        EXPECT_EQ(SQL_PARAM_UNUSED, status[i]) << "set " << i;
    }
    EXPECT_EQ(4u, processed);

    SQLLEN affected = -1;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(-1, affected) << "no set ran, so there is no count at all";
}

// -------------------------------------------------------------------
// 11c. Only SQL_PARAM_IGNORE skips a set. msodbcsql tests for that one
// value and lets every other bit pattern through (sqlccmd.cpp:3218,
// :6605, sqlctokn.cpp:2396) rather than validating the operation array,
// so a garbage entry proceeds instead of failing the set. Measured on
// both drivers, hence no skip: this is parity, not a deviation.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, UnknownOperationValueProceedsLikeProceed) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {10, 20, 30};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;
    // 7 is neither SQL_PARAM_PROCEED (0) nor SQL_PARAM_IGNORE (1).
    SQLUSMALLINT operations[3] = {SQL_PARAM_PROCEED, 7, SQL_PARAM_PROCEED};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, operations));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"))
        << "an unrecognised operation value must not skip or fail its set";
    EXPECT_EQ(6, ScalarInt("SELECT SUM(id) FROM #pa"));
    EXPECT_EQ(3u, processed);
    for (int i = 0; i < 3; ++i) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, status[i]) << "set " << i;
    }
}

// -------------------------------------------------------------------
// 12. SQL_ATTR_PARAM_BIND_OFFSET_PTR displaces the whole array before
// the per-row stride applies, so the batch starts at element 1 rather
// than 0. Both offset and stride must be honoured, and the offset is
// read at execute time.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, BindOffsetShiftsTheWholeArray) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[4] = {10, 20, 30, 40};
    SQLINTEGER vals[4] = {1, 2, 3, 4};
    SQLLEN ind[4] = {0, 0, 0, 0};
    SQLLEN offset = sizeof(SQLINTEGER); // skip element 0 of the value arrays

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 2));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_BIND_OFFSET_PTR, &offset));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    // The offset also shifts the indicator array, which is all zeroes here, so
    // only the values move: sets 0 and 1 read ids[1], ids[2].
    EXPECT_EQ("20,30",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 13. Row-wise binding: SQL_ATTR_PARAM_BIND_TYPE is the size of one
// application structure, and every pointer - value and indicator alike -
// strides by it. msodbcsql implements this as
// `dwOffset = pADesc->dwBindType` (sqlcfunc.cpp BindOffset).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, RowWiseBindingWalksStructures) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    struct Row {
        SQLINTEGER id;
        SQLLEN id_ind;
        SQLINTEGER v;
        SQLLEN v_ind;
    };
    Row rows[3] = {};
    for (int i = 0; i < 3; ++i) {
        rows[i].id = i + 1;
        rows[i].id_ind = 0;
        rows[i].v = (i + 1) * 11;
        rows[i].v_ind = 0;
    }

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].id, 0,
                                   &rows[0].id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].v, 0,
                                   &rows[0].v_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, sizeof(Row)));
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ("11,22,33",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), v), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"));
}

// -------------------------------------------------------------------
// 14. Divergence: msodbcsql takes parameter arrays on SQLExecDirect too,
// batching one sp_executesql per set (sqlccmd.cpp:3310). mssql-odbc
// refuses with HYC00 until AB#47939 wires that up - nothing shipped
// drives it (mssql-python's executemany always prepares first), and
// running only the first set would lose the rest silently.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ExecDirectParameterArrayIsRefused) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect(kGuardTable);

    SQLINTEGER ids[3] = {7, 8, 9};
    SQLINTEGER vals[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    SqlTString sql =
        ODBCTestUtils::ToSqlTStr("INSERT INTO #pa (id, v) VALUES (?, ?)");
    EXPECT_EQ(SQL_ERROR, SQLExecDirect(stmt_, sql.data(), SQL_NTS));
    EXPECT_EQ("HYC00", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa"))
        << "a refused array must not execute its first set";
}

// -------------------------------------------------------------------
// 14b. The same refusal with no parameter markers at all. msodbcsql
// sizes the loop from dwArraySize alone (sqlccmd.cpp:3192-3199), so the
// statement runs PARAMSET_SIZE times there. Executing it once here would
// drop the other sets with no diagnostic - refuse instead.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ExecDirectArrayWithNoMarkersIsRefused) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect(kGuardTable);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    SqlTString sql =
        ODBCTestUtils::ToSqlTStr("INSERT INTO #pa (id, v) VALUES (1, 1)");
    EXPECT_EQ(SQL_ERROR, SQLExecDirect(stmt_, sql.data(), SQL_NTS));
    EXPECT_EQ("HYC00", ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_));
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa"))
        << "refusing must not leave one set executed";
}

// -------------------------------------------------------------------
// 15. Under manual commit every parameter set joins the same
// transaction, so a rollback discards the whole batch.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayRollsBackWithTheTransaction) {
    ExecDirect("CREATE TABLE #pa_txn (id int)");
    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_ATTR_AUTOCOMMIT,
                                    reinterpret_cast<SQLPOINTER>(SQL_AUTOCOMMIT_OFF),
                                    0),
                  SQL_HANDLE_DBC, dbc_);

    SqlTString sql = ODBCTestUtils::ToSqlTStr("INSERT INTO #pa_txn (id) VALUES (?)");
    ASSERT_SQL_OK(SQLPrepare(stmt_, sql.data(), SQL_NTS), SQL_HANDLE_STMT, stmt_);
    SQLINTEGER ids[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    ASSERT_SQL_OK(SQLEndTran(SQL_HANDLE_DBC, dbc_, SQL_ROLLBACK), SQL_HANDLE_DBC,
                  dbc_);

    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa_txn"))
        << "every set must be inside the rolled-back transaction";

    ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_ATTR_AUTOCOMMIT,
                                    reinterpret_cast<SQLPOINTER>(SQL_AUTOCOMMIT_ON),
                                    0),
                  SQL_HANDLE_DBC, dbc_);
}

// -------------------------------------------------------------------
// 16. Under autocommit each set commits on its own, so the sets that ran
// before a failing one are durable. This is the flip side of Variation
// 8 and is what makes partial failure observable to the application.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayCommitsEveryRowUnderAutocommit) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLINTEGER vals[3] = {10, 500, 30};
    SQLLEN ind[3] = {0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));

    // A fresh statement sees the committed effects of the successful sets.
    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa"));
}

ODBC_TEST_F_MODES(ParamArrayTest, SelectArrayPreservesEmptyAndNullResults,
                  odbc_concurrency::kAllModes) {
    Prepare("SELECT value FROM (VALUES (CAST(? AS int))) AS source(value) "
            "WHERE value IS NULL OR value > 0");
    SQLINTEGER values[3] = {0, 7, 9};
    SQLLEN indicators[3] = {0, SQL_NULL_DATA, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 3, status, &processed);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));

    SQLSMALLINT columns = -1;
    ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, columns);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    SQLINTEGER value = -1;
    SQLLEN length = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NULL_DATA, length);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(9);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(3u, processed);
    for (const auto item : status) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, item);
    }
}

// -------------------------------------------------------------------
// 19. DIVERGENCE (mssql-odbc only): data-at-execution needs
// SQLParamData/SQLPutData to drive one set at a time, which cannot be
// reconciled with running the whole array inside a single ODBC call
// here. Measured on msodbcsql 18.6: the same binding returns
// SQL_NEED_DATA and parks the connection in the Need Data state (every
// later call on it answers HY010 until the sequence is driven or
// cancelled), so msodbcsql genuinely supports the combination.
// mssql-odbc refuses with HYC00 rather than sending a placeholder with
// no data behind it, and leaves the statement immediately reusable.
// mssql-python already falls back to a scalar row loop for its DAE path
// (SQLExecuteMany_wrap in ddbc_bindings.cpp), so this combination is
// unreachable from the Python driver.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, DataAtExecutionWithArrayIsRefused) {
    SKIP_IF_COMPARING_MSODBCSQL();

    ExecDirect("CREATE TABLE #pa_dae (s varchar(20))");
    Prepare("INSERT INTO #pa_dae (s) VALUES (?)");

    SQLLEN dae_ind[2] = {SQL_LEN_DATA_AT_EXEC(3), SQL_LEN_DATA_AT_EXEC(3)};
    SQLCHAR token[2] = {1, 2};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 20, 0, token, 1, dae_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 2));

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYC00");
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa_dae"));
}

// -------------------------------------------------------------------
// 20. SQL_ATTR_QUERY_TIMEOUT bounds the WHOLE call, not each parameter
// set. Five sets of roughly one second each against a two-second budget
// must stop partway with HYT00; a driver that restarted the budget per
// set would run all five and report success.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, QueryTimeoutBoundsTheWholeArray) {
    ExecDirect("CREATE TABLE #pa_slow (v int)");
    Prepare("INSERT INTO #pa_slow (v) VALUES (?); WAITFOR DELAY '00:00:01'");

    SQLINTEGER vals[5] = {1, 2, 3, 4, 5};
    SQLLEN ind[5] = {0, 0, 0, 0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 5));
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_QUERY_TIMEOUT, 2));

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYT00");

    const SQLINTEGER written = ScalarInt("SELECT COUNT(*) FROM #pa_slow");
    EXPECT_LT(written, 5) << "the budget must cut the array short";
}

// -------------------------------------------------------------------
// 21. msodbcsql's own BindColumns (MplatNativeTests/gql/paramarray.cpp)
// binds every column-wise array with a NULL StrLen_or_IndPtr. There is
// then no indicator array to stride at all, and the character parameter
// falls back to "NUL-terminated". A driver that unconditionally advanced
// the indicator pointer by sizeof(SQLLEN) per set would turn that null
// into a wild pointer.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ColumnWiseArrayWithNullIndicatorPointers) {
    ExecDirect("CREATE TABLE #pa_ni (id int, s char(1))");
    Prepare("INSERT INTO #pa_ni (id, s) VALUES (?, ?)");

    SQLINTEGER ids[3] = {10, 20, 30};
    // One character plus a NUL each, exactly as msodbcsql's rgcCharActual.
    SQLCHAR chars[3][2] = {{'a', 0}, {'b', 0}, {'c', 0}};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_CHAR, 1, 0, chars, sizeof(chars[0]),
                                   nullptr),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_ni"));
    EXPECT_EQ("a,b,c",
              ScalarString("SELECT STRING_AGG(s, ',') WITHIN GROUP (ORDER BY id) "
                           "FROM #pa_ni"));
    EXPECT_EQ("10,20,30",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), id), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_ni"));
}

// -------------------------------------------------------------------
// 22. msodbcsql's row-wise RowStruct interleaves five different C types
// with a per-member SQLLEN indicator. Every member sits at a different
// offset inside the structure, so a wrong row stride corrupts one column
// while leaving the others plausible - which the single-type row-wise
// case (Variation 13) cannot catch.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, RowWiseArrayWalksMixedTypeStructures) {
    ExecDirect("CREATE TABLE #pa_rw (c1 int, c2 char(1), c3 date, c4 real, "
               "c5 time(0))");
    Prepare("INSERT INTO #pa_rw (c1, c2, c3, c4, c5) VALUES (?, ?, ?, ?, ?)");

    // Mirrors msodbcsql's RowStruct: value/indicator pairs, mixed widths.
    struct RowStruct {
        SQLINTEGER c1;
        SQLLEN c1Ind;
        SQLCHAR c2[2];
        SQLLEN c2Ind;
        SQL_DATE_STRUCT c3;
        SQLLEN c3Ind;
        SQLREAL c4;
        SQLLEN c4Ind;
        SQL_TIME_STRUCT c5;
        SQLLEN c5Ind;
    };

    constexpr int kRows = 3;
    RowStruct rows[kRows] = {};
    for (int i = 0; i < kRows; ++i) {
        rows[i].c1 = (i + 1) * 100;
        rows[i].c1Ind = 0;
        rows[i].c2[0] = static_cast<SQLCHAR>('x' + i);
        rows[i].c2[1] = 0;
        rows[i].c2Ind = SQL_NTS;
        rows[i].c3.year = static_cast<SQLSMALLINT>(2021 + i);
        rows[i].c3.month = static_cast<SQLUSMALLINT>(i + 1);
        rows[i].c3.day = static_cast<SQLUSMALLINT>(10 + i);
        rows[i].c3Ind = 0;
        rows[i].c4 = static_cast<SQLREAL>(i) + 0.5f;
        rows[i].c4Ind = 0;
        rows[i].c5.hour = static_cast<SQLUSMALLINT>(1 + i);
        rows[i].c5.minute = static_cast<SQLUSMALLINT>(2 + i);
        rows[i].c5.second = static_cast<SQLUSMALLINT>(3 + i);
        rows[i].c5Ind = 0;
    }

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].c1, 0,
                                   &rows[0].c1Ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_CHAR, 1, 0, &rows[0].c2,
                                   sizeof(rows[0].c2), &rows[0].c2Ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 3, SQL_PARAM_INPUT, SQL_C_TYPE_DATE,
                                   SQL_TYPE_DATE, 10, 0, &rows[0].c3, 0,
                                   &rows[0].c3Ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 4, SQL_PARAM_INPUT, SQL_C_FLOAT,
                                   SQL_REAL, 7, 0, &rows[0].c4, 0,
                                   &rows[0].c4Ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 5, SQL_PARAM_INPUT, SQL_C_TYPE_TIME,
                                   SQL_TYPE_TIME, 8, 0, &rows[0].c5, 0,
                                   &rows[0].c5Ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, sizeof(RowStruct)));
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kRows));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(kRows, ScalarInt("SELECT COUNT(*) FROM #pa_rw"));
    EXPECT_EQ("100,200,300",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), c1), ',') "
                           "WITHIN GROUP (ORDER BY c1) FROM #pa_rw"));
    EXPECT_EQ("x,y,z",
              ScalarString("SELECT STRING_AGG(c2, ',') WITHIN GROUP "
                           "(ORDER BY c1) FROM #pa_rw"));
    EXPECT_EQ("2021-01-10,2022-02-11,2023-03-12",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(10), c3, 23), ',') "
                           "WITHIN GROUP (ORDER BY c1) FROM #pa_rw"));
    EXPECT_EQ("01:02:03,02:03:04,03:04:05",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(8), c5), ',') "
                           "WITHIN GROUP (ORDER BY c1) FROM #pa_rw"));
    EXPECT_EQ(1, ScalarInt("SELECT COUNT(*) FROM #pa_rw WHERE c4 = 2.5"));
}

// -------------------------------------------------------------------
// 23. Ported from msodbcsql's RegressionsODBC Variation_76
// ("SQL_ATTR_PARAMS_PROCESSED_PTR on server-side error with row-wise
// parameter arrays and NaN rejected by CHECK constraint"). Six row-wise
// sets, the fourth carrying NaN.
//
// Shared contract: the set that failed is marked SQL_PARAM_ERROR and is
// itself counted as processed, and a bound status array downgrades the
// return to SQL_SUCCESS_WITH_INFO.
//
// NaN raises SQLSTATE 42000, a *batch-aborting* float domain error, and
// both drivers pack every set into one TDS batch - so the abort kills the
// remainder: the counter stops at the failing set, the sets after it are
// left SQL_PARAM_UNUSED, and only the sets before it are written.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ParamsProcessedCountsTheFailingSet) {
    // Unnamed: a constraint name is tempdb-wide, so concurrent sessions would collide.
    ExecDirect("CREATE TABLE #pa_nan (val real NOT NULL CHECK (val = val))");
    // Prepared, not SQLExecDirect: arrays are refused on that path (case 14),
    // which would mask the batch-abort behaviour this case exists to pin down.
    Prepare("INSERT INTO #pa_nan (val) VALUES (?)");

    struct RowData {
        SQLREAL val;
        SQLLEN valInd;
    };

    constexpr SQLULEN kParamSetSize = 6;
    constexpr SQLUSMALLINT kSentinel = 0xFFFF;
    const float nan_value = std::numeric_limits<float>::quiet_NaN();
    const float values[kParamSetSize] = {1.0f, 1.0f, 3.0f, nan_value, 4.0f, 5.0f};

    RowData rows[kParamSetSize] = {};
    SQLUSMALLINT paramOps[kParamSetSize] = {};
    SQLUSMALLINT paramStatus[kParamSetSize] = {};
    SQLULEN paramsProcessed = 0;
    for (SQLULEN i = 0; i < kParamSetSize; ++i) {
        rows[i].val = values[i];
        rows[i].valInd = 0;
        paramOps[i] = SQL_PARAM_PROCEED;
        paramStatus[i] = kSentinel;
    }

    ASSERT_EQ(SQL_SUCCESS,
              SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, sizeof(RowData)));
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kParamSetSize));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, paramOps));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, paramStatus));
    ASSERT_EQ(SQL_SUCCESS,
              SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &paramsProcessed));
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_FLOAT,
                                   SQL_REAL, 0, 0, &rows[0].val, 0,
                                   &rows[0].valInd),
                  SQL_HANDLE_STMT, stmt_);

    const SQLRETURN rc = SQLExecute(stmt_);
    EXPECT_TRUE(rc == SQL_ERROR || rc == SQL_SUCCESS_WITH_INFO)
        << "NaN must be rejected, rc=" << rc;

    EXPECT_EQ(SQL_PARAM_SUCCESS, paramStatus[0]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, paramStatus[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, paramStatus[2]);
    EXPECT_EQ(SQL_PARAM_ERROR, paramStatus[3]);
    EXPECT_EQ(4u, paramsProcessed)
        << "the counter stops at the set whose error aborted the batch";
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_nan"))
        << "only the sets before the aborting one are written";

    // mssql-odbc pre-fills the whole status array with SQL_PARAM_UNUSED before
    // executing, so the sets the abort skipped say so. msodbcsql only writes
    // the slots it reached and leaves the rest as the caller left them.
    if (ComparingMsodbcsql()) {
        return;
    }
    EXPECT_EQ(SQL_PARAM_UNUSED, paramStatus[4]);
    EXPECT_EQ(SQL_PARAM_UNUSED, paramStatus[5]);
}

// -------------------------------------------------------------------
// 18. A zero BufferLength gives every set the same address, so an array
// insert writes the first value N times. That is msodbcsql's behaviour
// (BindOffset uses cbValueMax verbatim) and is asserted here so the
// inherited quirk is a decision on record rather than an accident.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayWithZeroBufferLengthAliasesOneValue) {
    ExecDirect("CREATE TABLE #pa_z (s varchar(10))");
    Prepare("INSERT INTO #pa_z (s) VALUES (?)");

    char text[3][8] = {"aaa", "bbb", "ccc"};
    SQLLEN ind[3] = {SQL_NTS, SQL_NTS, SQL_NTS};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_VARCHAR, 10, 0, text, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_z"));
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_z WHERE s = 'aaa'"))
        << "a zero stride makes every set read the same buffer";
}

// -------------------------------------------------------------------
// 24. Row-wise binding and SQL_PARAM_IGNORE together. 11 and 13 cover the
// two separately; only their combination pins down that a skipped set
// still advances the struct stride, so the sets after it read their own
// row instead of sliding into the gap. Ported from PR #512's
// ParameterArrayRowWiseHonorsIgnore.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, RowWiseArrayHonorsIgnoreForSkippedSets) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    struct Row {
        SQLINTEGER id;
        SQLLEN id_ind;
        SQLINTEGER v;
        SQLLEN v_ind;
    };
    constexpr SQLULEN kSets = 4;
    Row rows[kSets] = {};
    for (SQLULEN i = 0; i < kSets; ++i) {
        rows[i].id = static_cast<SQLINTEGER>(i + 1);
        rows[i].id_ind = 0;
        rows[i].v = static_cast<SQLINTEGER>((i + 1) * 11);
        rows[i].v_ind = 0;
    }

    SQLUSMALLINT ops[kSets] = {SQL_PARAM_PROCEED, SQL_PARAM_IGNORE,
                               SQL_PARAM_PROCEED, SQL_PARAM_PROCEED};
    constexpr SQLUSMALLINT kSentinel = 0xFFFF;
    SQLUSMALLINT status[kSets] = {kSentinel, kSentinel, kSentinel, kSentinel};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].id, 0,
                                   &rows[0].id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, &rows[0].v, 0,
                                   &rows[0].v_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAM_BIND_TYPE, sizeof(Row)));
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kSets));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, ops));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS,
              SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id = 2"));
    EXPECT_EQ("11,33,44",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(11), v), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa"))
        << "the skipped set must advance the stride, not shift later sets";

    SQLLEN affected = -1;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, affected);

    // Retail 18.6.2.1 predates msodbcsql 63a70fb07, so its ignored-set
    // bookkeeping still shifts; 11b records that divergence in full.
    if (ComparingMsodbcsql()) {
        return;
    }
    EXPECT_EQ(kSets, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[3]);
}

// -------------------------------------------------------------------
// 25. A row-returning statement executed once per parameter set.
//
// A "parameter set" is one row of the bound arrays: PARAMSET_SIZE = 3
// over ids = {1, 2, 3} is three sets, and the statement runs three
// times, once per set. "Row-returning" means each of those runs produces
// a result set of its own - here INSERT ... OUTPUT inserted.id hands
// back the id it just wrote - so three runs produce three result sets,
// while ODBC exposes only one current result set per statement handle.
//
// Retail msodbcsql 18.6.2.1 (SQL_DRIVER_VER 18.06.0002) delivers all
// three result sets. Bookkeeping is deferred until navigation completes.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, RowReturningArrayOnThePreparedPath) {
    ExecDirect("CREATE TABLE #pa_out2 (id int)");
    Prepare("INSERT INTO #pa_out2 (id) OUTPUT inserted.id VALUES (?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    const SQLRETURN rc = SQLExecute(stmt_);
    // Any later call on this handle clears its diagnostics, so read them first.
    const std::string diag = ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, rc);
    EXPECT_TRUE(diag.empty());
    for (int expected = 1; expected <= 3; ++expected) {
        FetchIntResult(expected);
        if (expected < 3) {
            ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
        }
    }
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(3u, processed);
    for (const auto item : status) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, item);
    }
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_out2"));
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

// -------------------------------------------------------------------
// 26. DIVERGENCE (mssql-odbc only): a set the driver itself cannot build
// reports like any other failing set and does not stop the sets around
// it, wherever it sits. Case 8 covers only a server-side CHECK violation,
// which never exercises the client-side build path; set 0 additionally
// used to abort the whole batch because it also carried the parameter
// declaration.
//
// Measured on msodbcsql 18.6.2.1: a client-side conversion failure stops
// the array - SQL_ERROR, the status array untouched, *processed = the
// 1-based index of the failing set, and nothing written. Its
// continue-after-error rule (sqlctokn.cpp:2341) governs server ERROR
// tokens, not sets it could not convert.
//
// This driver has already streamed the earlier sets onto the wire by the
// time the failing one is converted, so they commit. That is partial
// success, so the return code stays SQL_SUCCESS_WITH_INFO with the detail
// in the status array - the same answer this suite asserts for a
// server-side partial failure in case 9. msodbcsql's SQL_ERROR is a
// total-failure code and does not transfer to a batch that committed
// rows: a caller that reads it as "nothing ran" and retries double-inserts.
// Recorded in AB#47945.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ConversionFailureIsReportedPerSetWhereverItSits) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect("CREATE TABLE #pa_cv (v int)");

    constexpr SQLLEN kStride = 8;
    for (int bad_row = 0; bad_row < 3; ++bad_row) {
        ExecOnProbe("DELETE FROM #pa_cv", bad_row == 0 ? SQL_NO_DATA : SQL_SUCCESS);
        ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_RESET_PARAMS), SQL_HANDLE_STMT, stmt_);
        Prepare("INSERT INTO #pa_cv (v) VALUES (?)");

        char text[3 * kStride] = {};
        for (int i = 0; i < 3; ++i) {
            std::strcpy(&text[i * kStride], i == bad_row ? "abc" : (i == 0   ? "10"
                                                                   : i == 1 ? "11"
                                                                            : "12"));
        }
        SQLLEN ind[3] = {SQL_NTS, SQL_NTS, SQL_NTS};
        SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
        SQLULEN processed = 0xDEAD;

        ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                       SQL_INTEGER, 10, 0, text, kStride, ind),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
        ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
        ASSERT_EQ(SQL_SUCCESS,
                  SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

        const SQLRETURN rc = SQLExecute(stmt_);
        const std::string state = StmtDiagState();
        SQLFreeStmt(stmt_, SQL_CLOSE);

        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc)
            << "sets committed ahead of the failure make this partial success, "
               "which the status array describes; SQL_ERROR would invite a "
               "retry that double-inserts them, bad set "
            << bad_row;
        EXPECT_EQ("22018", state)
            << "the failing set has to say why, bad set " << bad_row;
        EXPECT_EQ(SQL_PARAM_ERROR, status[bad_row]) << "bad set " << bad_row;
        EXPECT_EQ(3u, processed) << "bad set " << bad_row;
        EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa_cv"))
            << "a set the driver cannot build must not stop the others, bad set "
            << bad_row;
        for (int i = 0; i < 3; ++i) {
            if (i != bad_row) {
                EXPECT_EQ(SQL_PARAM_SUCCESS, status[i])
                    << "set " << i << ", bad set " << bad_row;
            }
        }
    }
}

// -------------------------------------------------------------------
// 26b. When *every* set fails to convert, no set reaches the wire, so
// nothing ran and the call is SQL_ERROR - not the SQL_SUCCESS_WITH_INFO
// a bound status array buys a partly-committed batch (case 9b).
//
// The return code and the empty table are shared: msodbcsql sends
// nothing on any client-side failure, and here neither do we. The status
// array is not shared - measured, msodbcsql leaves it untouched (0xFFFF
// sentinel) because it stops before writing, while this driver marks
// every set SQL_PARAM_ERROR. That write is why the return code cannot be
// justified by "no per-set detail to report"; it is justified by nothing
// having executed.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, EverySetFailingToConvertIsError) {
    ExecDirect("CREATE TABLE #pa_cv_all (v int)");
    Prepare("INSERT INTO #pa_cv_all (v) VALUES (?)");

    constexpr SQLLEN kStride = 8;
    char text[3 * kStride] = {};
    for (int i = 0; i < 3; ++i) {
        std::strcpy(&text[i * kStride], "abc");
    }
    SQLLEN ind[3] = {SQL_NTS, SQL_NTS, SQL_NTS};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR,
                                   SQL_INTEGER, 10, 0, text, kStride, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_))
        << "no set reached the wire, so the batch did not partly succeed";
    EXPECT_EQ("22018", StmtDiagState())
        << "the caller has to be able to find out why, not just that it failed";
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa_cv_all"));

    if (ComparingMsodbcsql()) {
        // Divergence, AB#47945: msodbcsql stops before writing any status.
        for (int i = 0; i < 3; ++i) {
            EXPECT_EQ(0xFFFF, status[i]) << "set " << i << " left untouched";
        }
        return;
    }
    for (int i = 0; i < 3; ++i) {
        EXPECT_EQ(SQL_PARAM_ERROR, status[i]) << "set " << i;
    }
}

// -------------------------------------------------------------------
// 27. A set that raises a server info message degrades the batch,
// identically on both drivers: SQL_SUCCESS_WITH_INFO with every set
// reported SQL_PARAM_SUCCESS_WITH_INFO, even though all three rows
// committed. Success-with-info is the ODBC answer whenever a diagnostic
// exists, so this is parity, not degradation.
//
// Settles the question AB#47945 left open. Two earlier attempts measured
// "no diagnostic at all" because they raised the message from a trigger
// on a temp table, which SQL Server refuses; the CREATE was failing
// unnoticed. An aggregate over a NULL needs no trigger, so the case also
// keeps every object session-scoped like the rest of the suite.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, AnInfoMessageDegradesTheBatchOnBothDrivers) {
    ExecDirect("CREATE TABLE #pa_info (v int)");
    // SUM over a NULL raises 01003 "Null value is eliminated by an aggregate"
    // once per execution. A trigger would do too, but SQL Server refuses
    // triggers on temp tables and this suite keeps every object session-scoped.
    Prepare("INSERT INTO #pa_info (v) "
            "SELECT SUM(n) FROM (VALUES (?), (CAST(NULL AS int))) AS t(n)");

    SQLINTEGER vals[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    const SQLRETURN rc = SQLExecute(stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc)
        << "the aggregate warning is a 01003 diagnostic, so the call is not clean";
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_info"))
        << "every set still committed";
    EXPECT_EQ(3u, processed);
    for (int i = 0; i < 3; ++i) {
        EXPECT_EQ(SQL_PARAM_SUCCESS_WITH_INFO, status[i]) << "set " << i;
    }
}

// -------------------------------------------------------------------
// 28. Depth. Every other case in this file runs at PARAMSET_SIZE <= 7,
// which fits one TDS packet and one pass of the drain loop. The whole
// mechanism this PR introduces is packing N sp_execute RPCs into a
// single request, so the interesting failures - packet fragmentation in
// the batch serializer, the drain loop running past the first packet,
// and row-count accumulation across many DONEs - only appear at depth.
//
// The IDENTITY column is the point: seq is assigned in insertion order,
// so `seq <> id` finds any set executed out of order or duplicated,
// which a COUNT or a SUM would both miss.
//
// Every assertion here holds on both drivers; measured on msodbcsql 18.6.2.1.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayOfAThousandSetsWritesEveryRowInOrder) {
    constexpr int kSets = 1000;
    ExecDirect("CREATE TABLE #pa_big (seq int IDENTITY(1,1) NOT NULL, id int NOT NULL)");
    Prepare("INSERT INTO #pa_big (id) VALUES (?)");

    std::vector<SQLINTEGER> ids(kSets);
    std::vector<SQLLEN> ind(kSets, 0);
    std::vector<SQLUSMALLINT> status(kSets, 0xFFFF);
    for (int i = 0; i < kSets; ++i) {
        ids[static_cast<size_t>(i)] = i + 1;
    }
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids.data(), 0, ind.data()),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kSets));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status.data()));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLLEN affected = -12345;
    ASSERT_SQL_OK(SQLRowCount(stmt_, &affected), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(kSets, affected) << "one row per set, summed across the batch";

    EXPECT_EQ(static_cast<SQLULEN>(kSets), processed);
    int bad_status = -1;
    for (int i = 0; i < kSets; ++i) {
        if (status[static_cast<size_t>(i)] != SQL_PARAM_SUCCESS) {
            bad_status = i;
            break;
        }
    }
    EXPECT_EQ(-1, bad_status) << "first set not reported SQL_PARAM_SUCCESS";

    EXPECT_EQ(kSets, ScalarInt("SELECT COUNT(*) FROM #pa_big"));
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa_big WHERE seq <> id"))
        << "sets must execute in order, exactly once each";
}

// -------------------------------------------------------------------
// 29. Failure-to-set correlation at depth, on the boundaries.
//
// Mapping a server error back to the set that caused it is index
// arithmetic this PR introduced. At three sets an off-by-one is
// invisible - it lands on a neighbour that is also being asserted - so
// this drives 1000 sets and fails the first, a middle, and the last.
// Set i carries id i+1, so the failing ids are 1, 500 and 1000: the
// table check catches a shift that the status array alone would not.
//
// Every assertion here holds on both drivers; measured on msodbcsql 18.6.2.1.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ThousandSetArrayCorrelatesFailuresToTheirOwnSets) {
    constexpr int kSets = 1000;
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    std::vector<SQLINTEGER> ids(kSets);
    std::vector<SQLINTEGER> vals(kSets, 50); // under the CHECK (v < 100)
    std::vector<SQLLEN> ind(kSets, 0);
    std::vector<SQLUSMALLINT> status(kSets, 0xFFFF);
    for (int i = 0; i < kSets; ++i) {
        ids[static_cast<size_t>(i)] = i + 1;
    }
    const int failing[3] = {0, 499, 999};
    for (int index : failing) {
        vals[static_cast<size_t>(index)] = 500; // violates CHECK (v < 100)
    }
    SQLULEN processed = 0xDEAD;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids.data(), 0, ind.data()),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals.data(), 0, ind.data()),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kSets));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status.data()));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    // A bound status array downgrades the failure (case 9), on both drivers.
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_));
    // Any later call on this handle clears its diagnostics, so read them first.
    const std::string diag = ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ("23000", diag) << "the CHECK violation is the reported failure";
    EXPECT_EQ(static_cast<SQLULEN>(kSets), processed);
    for (int index : failing) {
        EXPECT_EQ(SQL_PARAM_ERROR, status[static_cast<size_t>(index)])
            << "set " << index << " violates the CHECK";
    }
    int wrongly_marked = -1;
    for (int i = 0; i < kSets; ++i) {
        const bool expected_to_fail =
            (i == failing[0] || i == failing[1] || i == failing[2]);
        if (!expected_to_fail && status[static_cast<size_t>(i)] != SQL_PARAM_SUCCESS) {
            wrongly_marked = i;
            break;
        }
    }
    EXPECT_EQ(-1, wrongly_marked) << "first healthy set not reported SQL_PARAM_SUCCESS";

    EXPECT_EQ(kSets - 3, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(0, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id IN (1, 500, 1000)"))
        << "the rows missing must be the ones whose sets were marked failed";
}

// -------------------------------------------------------------------
// A parameter array's diagnostics are ordered set by set, then by message
// priority, then in arrival order: set 1's unmapped error comes before set 2's
// mapped error and the message that follows it, and a set's null-aggregate
// warning keeps its place around that set's equally ranked mapped error
// (measured on msodbcsql 18.07.0001).
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, DiagnosticsAreOrderedBySetBeforePriority) {
    ExecDirect("CREATE TABLE #pa_order (id int PRIMARY KEY); INSERT INTO #pa_order VALUES (1)");
    Prepare("DECLARE @v int = ?; DECLARE @x int; "
            "IF @v = 1 RAISERROR ('unmapped failure', 16, 1); "
            "ELSE IF @v = 4 BEGIN SELECT @x = SUM(n) FROM (VALUES (CAST(NULL AS int)), (1)) t(n); "
            "INSERT INTO #pa_order VALUES (1); END "
            "ELSE IF @v = 5 BEGIN INSERT INTO #pa_order VALUES (1); "
            "SELECT @x = SUM(n) FROM (VALUES (CAST(NULL AS int)), (1)) t(n); END "
            "ELSE INSERT INTO #pa_order VALUES (1)");
    SQLINTEGER values[2] = {};
    SQLLEN indicators[2] = {};
    SQLUSMALLINT status[2] = {SQL_PARAM_UNUSED, SQL_PARAM_UNUSED};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 2, status, &processed);

    const auto natives_for = [&](SQLINTEGER first, SQLINTEGER second) {
        values[0] = first;
        values[1] = second;
        std::vector<SQLINTEGER> natives;
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_));
        for (SQLSMALLINT record = 1;; ++record) {
            SQLTCHAR state[6] = {};
            SQLINTEGER native = 0;
            SQLTCHAR message[512] = {};
            SQLSMALLINT length = 0;
            const SQLRETURN rc = SQLGetDiagRec(SQL_HANDLE_STMT, stmt_, record, state, &native,
                                               message, 512, &length);
            if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
                EXPECT_EQ(SQL_NO_DATA, rc);
                break;
            }
            natives.push_back(native);
        }
        EXPECT_EQ(2u, processed);
        EXPECT_EQ(SQL_PARAM_ERROR, status[0]);
        EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
        SQLFreeStmt(stmt_, SQL_CLOSE);
        return natives;
    };
    EXPECT_EQ((std::vector<SQLINTEGER>{50000, 2627, 3621}), natives_for(1, 2));
    EXPECT_EQ((std::vector<SQLINTEGER>{2627, 8153, 3621, 8153, 2627, 3621}), natives_for(5, 4));
}

// -------------------------------------------------------------------
// 30. SQLMoreResults skips unread rows, and closing before the final result
// abandons the rest of the batch without executing any parameter set twice.
// Every set here completes before the close, so all three rows exist.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, CursorApiAfterARowReturningArrayExecute) {
    ExecDirect("CREATE TABLE #pa_out3 (id int)");
    Prepare("INSERT INTO #pa_out3 (id) OUTPUT inserted.id VALUES (?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLLEN ind[3] = {0, 0, 0};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0xDEAD;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(2);
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_out3"));
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(6, ScalarInt("SELECT COUNT(*) FROM #pa_out3"));
}

ODBC_TEST_F_MODES(ParamArrayTest, PendingArrayResultKeepsConnectionBusy,
                  odbc_concurrency::kAllModes) {
    Prepare("SELECT CAST(? AS int)");
    SQLINTEGER values[2] = {1, 2};
    SQLLEN indicators[2] = {};
    BindIntArray(values, indicators, 2);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);

    SQLHSTMT probe = AllocStmt();
    SqlTString select = ODBCTestUtils::ToSqlTStr("SELECT 20");
    EXPECT_EQ(SQL_ERROR,
              SQLExecDirect(probe, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, probe, "HY000");

    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(2);
    ASSERT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    ASSERT_SQL_OK(
        SQLExecDirect(probe, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS),
        SQL_HANDLE_STMT, probe);
    FreeStmt(probe);
}

ODBC_TEST_F_MODES(ParamArrayTest, ClosingArrayCursorReleasesConnection,
                  odbc_concurrency::kAllModes) {
    Prepare("SELECT CAST(? AS int)");
    SQLINTEGER values[2] = {1, 2};
    SQLLEN indicators[2] = {};
    BindIntArray(values, indicators, 2);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);

    SQLHSTMT probe = AllocStmt();
    SqlTString select = ODBCTestUtils::ToSqlTStr("SELECT 20");
    EXPECT_EQ(SQL_ERROR,
              SQLExecDirect(probe, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, probe, "HY000");

    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(
        SQLExecDirect(probe, const_cast<SQLTCHAR*>(select.c_str()), SQL_NTS),
        SQL_HANDLE_STMT, probe);
    FreeStmt(probe);
}

ODBC_TEST_F(ParamArrayTest, ProcedureArrayDeliversEveryResultSet) {
    ExecDirect("CREATE PROCEDURE #pa_results @value int AS "
               "BEGIN SET NOCOUNT ON; SELECT @value; SELECT @value + 10; END");
    Prepare("EXEC #pa_results ?");
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 3, status, &processed);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    for (int parameter_set = 1; parameter_set <= 3; ++parameter_set) {
        FetchIntResult(parameter_set);
        ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
        FetchIntResult(parameter_set + 10);
        EXPECT_EQ(parameter_set == 3 ? SQL_NO_DATA : SQL_SUCCESS, SQLMoreResults(stmt_));
    }
    EXPECT_EQ(3u, processed);
    for (const auto item : status) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, item);
    }
}

ODBC_TEST_F_MODES(ParamArrayTest, PriorArrayInfoDoesNotWarnAgainDuringNavigationOrClose,
                  odbc_concurrency::kAllModes) {
    Prepare("DECLARE @value int = ?; IF @value = 1 PRINT 'first set info'; SELECT @value");
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    SQLUSMALLINT status[3] = {};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 3, status, &processed);

    for (const bool close_early : {false, true}) {
        SCOPED_TRACE(close_early ? "close" : "navigate");
        ASSERT_EQ(SQL_SUCCESS_WITH_INFO, SQLExecute(stmt_));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01000");
        FetchIntResult(1);
        if (close_early) {
            EXPECT_EQ(SQL_SUCCESS, SQLCloseCursor(stmt_));
            EXPECT_TRUE(ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_).empty());
        } else {
            for (int expected = 2; expected <= 3; ++expected) {
                ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
                EXPECT_TRUE(ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_).empty());
                FetchIntResult(expected);
            }
            EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
            EXPECT_TRUE(ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_).empty());
            EXPECT_EQ(3u, processed);
        }
    }
}

ODBC_TEST_F_MODES(ParamArrayTest, RowReturningArraySkipsIgnoredSets, odbc_concurrency::kAllModes) {
    Prepare("SELECT CAST(? AS int)");
    SQLINTEGER values[4] = {1, 2, 3, 4};
    SQLLEN indicators[4] = {};
    SQLUSMALLINT operations[4] = {SQL_PARAM_PROCEED, SQL_PARAM_IGNORE,
                                 SQL_PARAM_PROCEED, SQL_PARAM_IGNORE};
    BindIntArray(values, indicators, 4);
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_OPERATION_PTR, operations));
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(3);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
}

ODBC_TEST_F_MODES(ParamArrayTest, RowReturningArrayContinuesAfterASetError,
                  odbc_concurrency::kAllModes) {
    Prepare("DECLARE @value int = ?; IF @value = 2 "
            "RAISERROR ('parameter set rejected', 16, 1); ELSE SELECT @value");
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    SQLUSMALLINT status[3] = {0xFFFF, 0xFFFF, 0xFFFF};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 3, status, &processed);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);
    SQLRETURN rc = SQLMoreResults(stmt_);
    bool saw_error = false;
    bool saw_last_result = false;
    for (int boundary = 0; boundary < 8 && rc != SQL_NO_DATA; ++boundary) {
        ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
        if (rc == SQL_SUCCESS_WITH_INFO) {
            saw_error = true;
            EXPECT_FALSE(ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_).empty());
        }
        SQLSMALLINT columns = -1;
        ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
        if (columns > 0) {
            EXPECT_FALSE(saw_last_result);
            FetchIntResult(3);
            saw_last_result = true;
        }
        rc = SQLMoreResults(stmt_);
    }
    EXPECT_EQ(SQL_NO_DATA, rc);
    EXPECT_TRUE(saw_error);
    EXPECT_TRUE(saw_last_result);
    EXPECT_EQ(3u, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);

    // A failure in the last set is read by the SQLMoreResults that ends the
    // batch, which keeps SQL_NO_DATA as msodbcsql 18.7 does.
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    values[1] = 3;
    values[2] = 2;
    status[0] = status[1] = status[2] = 0xFFFF;
    processed = 0;
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(3);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
#ifdef _WIN32
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "42000");
#endif
    EXPECT_EQ(3u, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[1]);
    EXPECT_EQ(SQL_PARAM_ERROR, status[2]);
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

// AB#49495: a parameter set's failure is reported by the call where msodbcsql
// reads it, measured on msodbcsql 18.6.2.1. Navigation onto a set that fails
// before its first row returns SQL_SUCCESS_WITH_INFO; the fetch that meets a
// set failing after its row returns SQL_NO_DATA; navigation that discards a
// failed set's unread rest posts the error but returns SQL_SUCCESS.
ODBC_TEST_F(ParamArrayTest, SetErrorsAreReportedByTheCallThatReachesThem) {
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    SQLUSMALLINT status[3] = {};
    SQLULEN processed = 0;
    const auto reset = [&] {
        for (auto& item : status) {
            item = SQL_PARAM_UNUSED;
        }
        processed = 0;
    };

    // Set 2 divides by zero before producing a row.
    Prepare("SELECT 1 / (CAST(? AS int) - 2) AS q");
    BindIntArray(values, indicators, 3, status, &processed);
    reset();
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(-1);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLMoreResults(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22012");
    EXPECT_EQ(2u, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[0]);
    EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[2]);
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(1);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(3u, processed);
    EXPECT_EQ(SQL_PARAM_SUCCESS, status[2]);

    // Set 2 returns one row, then divides by zero.
    Prepare("SELECT 1 / (CASE WHEN CAST(? AS int) = 2 AND v = 0 THEN 0 ELSE 1 END) AS q "
            "FROM (VALUES (1), (0)) AS t(v) ORDER BY v DESC");
    SQLINTEGER value = 0;
    ASSERT_SQL_OK(SQLBindCol(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), nullptr),
                  SQL_HANDLE_STMT, stmt_);
    reset();
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    EXPECT_EQ(1, value);
    EXPECT_EQ(1u, processed);
    EXPECT_EQ(SQL_PARAM_UNUSED, status[1]) << "the error follows the row";
    // unixODBC does not surface driver diagnostics after SQL_NO_DATA, so only
    // the outputs are checked; the Rust unit tests pin the posted error.
    EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    EXPECT_EQ(2u, processed);
    EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);

    reset();
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    // The driver posts the discarded rest's error, but a Driver Manager need
    // not surface diagnostics after SQL_SUCCESS, so only the outputs are checked.
    EXPECT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    EXPECT_EQ(2u, processed);
    EXPECT_EQ(SQL_PARAM_ERROR, status[1]);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_UNBIND), SQL_HANDLE_STMT, stmt_);
}

// msodbcsql 18.6.2.1 presents a set that fails before its first row, with no
// status array bound, as an error result: no columns and no cursor to fetch
// or close, while SQLMoreResults still reaches the later sets.
ODBC_TEST_F(ParamArrayTest, FailedSetWithoutStatusArrayIsAnErrorResult) {
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    SQLULEN processed = 0;
    const auto expect_error_result = [&](const char* fetch_state) {
        // The Driver Manager may raise some of these errors itself; its list
        // is cleaned up outside unixODBC's statement lock, so keep SharedStmt
        // observers out until a non-mutating call has cleared it.
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        SQLSMALLINT columns = -1;
        ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(0, columns);
        EXPECT_EQ(SQL_ERROR, SQLFetch(stmt_));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, fetch_state);
        EXPECT_EQ(SQL_ERROR, SQLCloseCursor(stmt_));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    };

    // SQLMoreResults positions on the failed second set.
    Prepare("SELECT 1 / (CAST(? AS int) - 2) AS q");
    BindIntArray(values, indicators, 3, nullptr, &processed);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(-1);
    EXPECT_EQ(SQL_ERROR, SQLMoreResults(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22012");
    expect_error_result("24000");
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(1);
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(3u, processed);

    // SQLExecute positions on the failed first set. The Driver Manager treats
    // a failed SQLExecute as leaving no cursor and answers SQLFetch with HY010
    // without calling the driver.
    Prepare("SELECT 1 / (CAST(? AS int) - 1) AS q");
    BindIntArray(values, indicators, 3, nullptr, &processed);
    EXPECT_EQ(SQL_ERROR, SQLExecute(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "22012");
    expect_error_result("HY010");
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    FetchIntResult(1);
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

// msodbcsql 18.6.2.1 posts an error inside the rows SQLMoreResults discards
// without failing the call, but an error from a later statement of the set,
// after its row set ends, fails SQLMoreResults like any navigation error.
ODBC_TEST_F(ParamArrayTest, ErrorAfterTheRowSetFailsMoreResults) {
    SQLINTEGER values[2] = {1, 2};
    SQLLEN indicators[2] = {};
    SQLUSMALLINT status[2] = {};
    SQLULEN processed = 0;
    Prepare("DECLARE @v int = ?; SELECT @v; IF @v = 1 RAISERROR ('tail error', 16, 1)");
    BindIntArray(values, indicators, 2, status, &processed);

    for (const bool fetch_first : {false, true}) {
        SCOPED_TRACE(fetch_first ? "rows fetched" : "rows discarded");
        status[0] = status[1] = SQL_PARAM_UNUSED;
        ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
        if (fetch_first) {
            FetchIntResult(1);
        }
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, SQLMoreResults(stmt_));
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "42000");
        EXPECT_EQ(SQL_PARAM_ERROR, status[0]);
        FetchIntResult(2);
        EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
        EXPECT_EQ(2u, processed);
        EXPECT_EQ(SQL_PARAM_SUCCESS, status[1]);
    }
}

ODBC_TEST_F_MODES(ParamArrayTest, RowReturningArrayWithoutStatusReportsErrors,
                  odbc_concurrency::kAllModes) {
    Prepare("DECLARE @value int = ?; IF @value = 2 "
            "RAISERROR ('parameter set rejected', 16, 1); ELSE SELECT @value");
    SQLINTEGER values[3] = {1, 2, 3};
    SQLLEN indicators[3] = {};
    BindIntArray(values, indicators, 3);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    FetchIntResult(1);
    SQLRETURN rc = SQLMoreResults(stmt_);
    bool saw_error = false;
    bool saw_last_result = false;
    for (int boundary = 0; boundary < 8 && rc != SQL_NO_DATA; ++boundary) {
        ASSERT_TRUE(SQL_SUCCEEDED(rc) || rc == SQL_ERROR);
        if (rc == SQL_ERROR) {
            saw_error = true;
            EXPECT_FALSE(ODBCTestUtils::GetDiagState(SQL_HANDLE_STMT, stmt_).empty());
        }
        SQLSMALLINT columns = -1;
        ASSERT_SQL_OK(SQLNumResultCols(stmt_, &columns), SQL_HANDLE_STMT, stmt_);
        if (columns > 0) {
            EXPECT_FALSE(saw_last_result);
            FetchIntResult(3);
            saw_last_result = true;
        }
        rc = SQLMoreResults(stmt_);
    }
    EXPECT_EQ(SQL_NO_DATA, rc);
    EXPECT_TRUE(saw_error);
    EXPECT_TRUE(saw_last_result);
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

ODBC_TEST_F_MODES(ParamArrayTest, RowReturningArrayDrainsPartialLobOnAdvance,
                  odbc_concurrency::kAllModes) {
    Prepare("SELECT CAST(? AS int), REPLICATE(CAST('x' AS varchar(max)), 1048576)");
    SQLINTEGER values[2] = {1, 2};
    SQLLEN indicators[2] = {};
    BindIntArray(values, indicators, 2);
    ASSERT_EQ(SQL_SUCCESS, SQLExecute(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    char prefix[16] = {};
    SQLLEN length = 0;
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO,
              SQLGetData(stmt_, 2, SQL_C_CHAR, prefix, sizeof(prefix), &length));
    ASSERT_GT(std::strlen(prefix), 0u);
    EXPECT_EQ(std::string(std::strlen(prefix), 'x'), std::string(prefix));
    ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_));
    ASSERT_EQ(SQL_SUCCESS, SQLFetch(stmt_));
    SQLINTEGER value = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &value, sizeof(value), &length),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(2, value);
    ASSERT_SQL_OK(SQLCloseCursor(stmt_), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

// Not /SharedDbc: each attempt holds the shared connection for its 2 s query
// timeout, so at 8 x 20 the other workers reach the busy-retry deadline, even
// with backoff (both drivers, about 1,750 attempts each).
ODBC_TEST_F(ParamArrayTest, RowReturningArrayTimeoutDuringNavigation) {
    Prepare("SELECT CAST(? AS int); "
            "RAISERROR ('result available', 0, 1) WITH NOWAIT; "
            "WAITFOR DELAY '00:00:04'");
    SQLINTEGER values[2] = {1, 2};
    SQLLEN indicators[2] = {};
    SQLUSMALLINT status[2] = {0xFFFF, 0xFFFF};
    SQLULEN processed = 0;
    BindIntArray(values, indicators, 2, status, &processed);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_QUERY_TIMEOUT, 2));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    FetchIntResult(1);
    EXPECT_EQ(SQL_ERROR, SQLMoreResults(stmt_));
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HYT00");
    ASSERT_SQL_OK(SQLFreeStmt(stmt_, SQL_CLOSE), SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(1, ScalarInt("SELECT 1"));
}

// -------------------------------------------------------------------
// 31. One prepared statement re-executed at three different array sizes.
//
// Case 11b re-executes three times but always at size 4 with the same
// bindings, so the sp_prepare handle is only ever reused at its original
// width. Growing then shrinking is this PR's surface: the batch is built
// from a declaration cloned off the first buildable set, and a stale
// declaration or a stale size would show up as the wrong number of rows.
//
// Each phase writes its own id range and nothing is deleted between
// them, so a set leaking from the previous declaration lands in a range
// that is counted separately.
//
// Every assertion here holds on both drivers; measured on msodbcsql 18.6.2.1.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, PreparedStatementReExecutesAtDifferentArraySizes) {
    ExecDirect(kGuardTable);
    Prepare("INSERT INTO #pa (id, v) VALUES (?, ?)");

    constexpr int kMax = 7;
    SQLINTEGER ids[kMax] = {};
    SQLINTEGER vals[kMax] = {};
    SQLLEN ind[kMax] = {};
    SQLUSMALLINT status[kMax] = {};
    SQLULEN processed = 0;

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, vals, 0, ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    const int sizes[3] = {4, 7, 2};
    const int bases[3] = {100, 200, 300};
    for (int phase = 0; phase < 3; ++phase) {
        const int size = sizes[phase];
        for (int i = 0; i < kMax; ++i) {
            ids[i] = bases[phase] + i + 1;
            vals[i] = 1;
            ind[i] = 0;
            status[i] = 0xFFFF;
        }
        processed = 0xDEAD;

        ASSERT_EQ(SQL_SUCCESS,
                  SetStmtULen(SQL_ATTR_PARAMSET_SIZE, static_cast<SQLULEN>(size)));
        ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLFreeStmt(stmt_, SQL_CLOSE);

        EXPECT_EQ(static_cast<SQLULEN>(size), processed) << "phase " << phase;
        for (int i = 0; i < size; ++i) {
            EXPECT_EQ(SQL_PARAM_SUCCESS, status[i])
                << "phase " << phase << " set " << i;
        }
        for (int i = size; i < kMax; ++i) {
            EXPECT_EQ(0xFFFF, status[i])
                << "phase " << phase << " wrote past PARAMSET_SIZE at slot " << i;
        }
    }

    // 4 + 7 + 2, each in its own range: a row from a stale declaration would
    // land in the wrong bucket rather than just changing the total.
    EXPECT_EQ(13, ScalarInt("SELECT COUNT(*) FROM #pa"));
    EXPECT_EQ(4, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id BETWEEN 101 AND 199"));
    EXPECT_EQ(7, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id BETWEEN 201 AND 299"));
    EXPECT_EQ(2, ScalarInt("SELECT COUNT(*) FROM #pa WHERE id BETWEEN 301 AND 399"));
}

// -------------------------------------------------------------------
// 32. A SQL_C_SS_TIMESTAMPOFFSET array strides by the struct size, not
// by BufferLength, so binding one with BufferLength 0 - the natural
// thing to pass for a fixed C struct - still walks the array.
//
// Reading msodbcsql's BindOffset alone says the opposite: it gives every
// fixed type an explicit sizeof arm (sqlcfunc.cpp:2194-2249) but has
// none for SQL_C_SS_TIME2 or SQL_C_SS_TIMESTAMPOFFSET, so both reach
// `default: dwOffset = lpbindinfo->cbValueMax` (:2280). What that misses
// is that SQLBindParameter has already replaced cbValueMax with the
// struct size - GetLengthForFixedLengthCType (sqlcprot.h:1404-1410) has
// an arm for each, applied at sqlcdesc.cpp:3083 - so the default never
// sees the application's 0.
//
// Measured on both drivers, hence no skip. This driver aliased every set
// onto set 0 here until the stride was corrected, inserting one value N
// times under SQL_SUCCESS with no diagnostic.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, TimestampoffsetArrayStridesByItsStructSize) {
    ExecDirect("CREATE TABLE #pa_dto (id int NOT NULL, v datetimeoffset(0) NOT NULL)");
    Prepare("INSERT INTO #pa_dto (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLLEN id_ind[3] = {0, 0, 0};
    SQL_SS_TIMESTAMPOFFSET_STRUCT stamps[3] = {};
    for (int i = 0; i < 3; ++i) {
        stamps[i].year = 2024;
        stamps[i].month = 5;
        stamps[i].day = 20;
        stamps[i].hour = static_cast<SQLUSMALLINT>(10 + i); // the discriminator
        stamps[i].minute = 0;
        stamps[i].second = 0;
        stamps[i].fraction = 0;
        stamps[i].timezone_hour = 0;
        stamps[i].timezone_minute = 0;
    }
    SQLLEN stamp_ind[3] = {sizeof(SQL_SS_TIMESTAMPOFFSET_STRUCT),
                           sizeof(SQL_SS_TIMESTAMPOFFSET_STRUCT),
                           sizeof(SQL_SS_TIMESTAMPOFFSET_STRUCT)};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    // BufferLength 0, exactly as an application binds a fixed C struct.
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SS_TIMESTAMPOFFSET,
                                   SQL_SS_TIMESTAMPOFFSET, 34, 0, stamps, 0, stamp_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_dto"));
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(DISTINCT v) FROM #pa_dto"))
        << "a zero BufferLength must not collapse the array onto set 0";
    EXPECT_EQ("10,11,12",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(2), DATEPART(hour, v)), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_dto"));

    // An explicit width is the same stride, so the two agree.
    ExecOnProbe("DELETE FROM #pa_dto");
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SS_TIMESTAMPOFFSET,
                                   SQL_SS_TIMESTAMPOFFSET, 34, 0, stamps,
                                   sizeof(SQL_SS_TIMESTAMPOFFSET_STRUCT), stamp_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ("10,11,12",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(2), DATEPART(hour, v)), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_dto"));
}

// -------------------------------------------------------------------
// 32b. The same stride rule for SQL_C_SS_TIME2, the other C type that
// reaches BindOffset's cbValueMax default and is normalised out of it by
// GetLengthForFixedLengthCType. Same silent failure mode - the fix
// changed both types, so both are pinned end to end rather than one by
// measurement and one by a unit assertion.
//
// Measured on both drivers.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, Time2ArrayStridesByItsStructSize) {
    ExecDirect("CREATE TABLE #pa_t2 (id int NOT NULL, v time(0) NOT NULL)");
    Prepare("INSERT INTO #pa_t2 (id, v) VALUES (?, ?)");

    SQLINTEGER ids[3] = {1, 2, 3};
    SQLLEN id_ind[3] = {0, 0, 0};
    SQL_SS_TIME2_STRUCT times[3] = {};
    for (int i = 0; i < 3; ++i) {
        times[i].hour = static_cast<SQLUSMALLINT>(10 + i); // the discriminator
        times[i].minute = 0;
        times[i].second = 0;
        times[i].fraction = 0;
    }
    SQLLEN time_ind[3] = {sizeof(SQL_SS_TIME2_STRUCT), sizeof(SQL_SS_TIME2_STRUCT),
                          sizeof(SQL_SS_TIME2_STRUCT)};

    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG,
                                   SQL_INTEGER, 10, 0, ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    // BufferLength 0, exactly as an application binds a fixed C struct.
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SS_TIME2,
                                   SQL_SS_TIME2, 8, 0, times, 0, time_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 3));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLFreeStmt(stmt_, SQL_CLOSE);

    EXPECT_EQ(3, ScalarInt("SELECT COUNT(*) FROM #pa_t2"));
    EXPECT_EQ(3, ScalarInt("SELECT COUNT(DISTINCT v) FROM #pa_t2"))
        << "a zero BufferLength must not collapse the array onto set 0";
    EXPECT_EQ("10,11,12",
              ScalarString("SELECT STRING_AGG(CONVERT(varchar(2), DATEPART(hour, v)), ',') "
                           "WITHIN GROUP (ORDER BY id) FROM #pa_t2"));
}

// Fifty run-unique parameter sets each answer with their own result, so under the
// concurrent modes a set or result delivered to another worker's statement,
// skipped, or out of order fails here. It writes nothing, so a busy retry in
// /SharedDbc repeats no work.
ODBC_TEST_F_MODES(ParamArrayTest, RunUniqueParameterSetsAnswerInOrder,
                  odbc_concurrency::kAllModes) {
    constexpr SQLULEN kSets = 50;
    const std::string token = WorkerToken("set");
    const SQLINTEGER base = (Worker() * 1000 + Iteration() % 1000) * 100;
    SQLINTEGER ids[kSets] = {};
    SQLLEN id_ind[kSets] = {};
    char text[kSets][48] = {};
    SQLLEN text_ind[kSets] = {};
    SQLUSMALLINT status[kSets] = {};
    SQLULEN processed = 0;
    for (SQLULEN i = 0; i < kSets; ++i) {
        ids[i] = base + static_cast<SQLINTEGER>(i);
        const std::string value = token + "-" + std::to_string(i);
        std::memcpy(text[i], value.c_str(), value.size() + 1);
        text_ind[i] = SQL_NTS;
        status[i] = SQL_PARAM_UNUSED;
    }
    Prepare("SELECT CAST(? AS INT), CAST(? AS VARCHAR(48))");
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   ids, 0, id_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 47, 0,
                                   text, sizeof(text[0]), text_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, kSets));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAM_STATUS_PTR, status));
    ASSERT_EQ(SQL_SUCCESS, SetStmtPtr(SQL_ATTR_PARAMS_PROCESSED_PTR, &processed));

    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);
    for (SQLULEN i = 0; i < kSets; ++i) {
        SCOPED_TRACE(i);
        if (i > 0) {
            ASSERT_EQ(SQL_SUCCESS, SQLMoreResults(stmt_))
                << ODBCTestUtils::GetDiagMessage(SQL_HANDLE_STMT, stmt_);
        }
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
        SQLINTEGER id = -1;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_SLONG, &id, 0, nullptr), SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(ids[i], id);
        char value[64] = {};
        SQLLEN length = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_CHAR, value, sizeof(value), &length),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_STREQ(text[i], value);
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    }
    EXPECT_EQ(SQL_NO_DATA, SQLMoreResults(stmt_));
    EXPECT_EQ(kSets, processed);
    for (SQLULEN i = 0; i < kSets; ++i) {
        EXPECT_EQ(SQL_PARAM_SUCCESS, status[i]) << "set " << i;
    }
}

// -------------------------------------------------------------------
// 39. AB#50084: a parameter array reusing the plan of a data-at-execution
// SQLExecute. mssql-odbc declared the streamed parameter last, so every set
// swapped its values.
//
// Benefits-from-mock-tds: would assert the @params order and handle reuse,
// pinned meanwhile by
// streamed_prepexec_plan_binds_later_scalar_and_array_values_in_order.
// -------------------------------------------------------------------
ODBC_TEST_F(ParamArrayTest, ArrayAfterDataAtExecutionKeepsParameterOrder) {
    ExecDirect("CREATE TABLE #pa_dae_order (s varchar(50), n int)");
    Prepare("INSERT INTO #pa_dae_order (s, n) VALUES (?, ?)");

    SQLINTEGER token = 1;
    SQLLEN dae_ind = SQL_LEN_DATA_AT_EXEC(0);
    SQLINTEGER one = 1;
    SQLLEN one_ind = 0;
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 50, 0,
                                   &token, 0, &dae_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   &one, 0, &one_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_NEED_DATA, SQLExecute(stmt_));
    SQLPOINTER needed = nullptr;
    ASSERT_EQ(SQL_NEED_DATA, SQLParamData(stmt_, &needed));
    EXPECT_EQ(static_cast<SQLPOINTER>(&token), needed);
    char dae[] = "dae";
    ASSERT_SQL_OK(SQLPutData(stmt_, dae, 3), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLParamData(stmt_, &needed), SQL_HANDLE_STMT, stmt_);

    char text[2][50] = {"42", "43"};
    SQLLEN text_ind[2] = {SQL_NTS, SQL_NTS};
    SQLINTEGER nums[2] = {7, 8};
    SQLLEN num_ind[2] = {0, 0};
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 1, SQL_PARAM_INPUT, SQL_C_CHAR, SQL_VARCHAR, 50, 0,
                                   text, sizeof(text[0]), text_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLBindParameter(stmt_, 2, SQL_PARAM_INPUT, SQL_C_SLONG, SQL_INTEGER, 10, 0,
                                   nums, 0, num_ind),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_SUCCESS, SetStmtULen(SQL_ATTR_PARAMSET_SIZE, 2));
    ASSERT_SQL_OK(SQLExecute(stmt_), SQL_HANDLE_STMT, stmt_);

    EXPECT_EQ("dae:1,42:7,43:8",
              ScalarString("SELECT STRING_AGG(s + ':' + CONVERT(varchar(11), n), ',') "
                           "WITHIN GROUP (ORDER BY n) FROM #pa_dae_order"));
}
