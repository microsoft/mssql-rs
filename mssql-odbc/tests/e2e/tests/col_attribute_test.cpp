// Copyright (c) Microsoft Corporation. All rights reserved.
// col_attribute_test.cpp  –  E2E tests for SQLColAttributeW.
//
// Per-type mapping tables (concise type, type name, radix, and the sql_variant
// underlying type) are meaningfully exercised here against live server metadata.
//
// Verifies:
//   1.  NullHandle                        - SQL_NULL_HSTMT → SQL_INVALID_HANDLE
//   2.  FreshStatementReturnsSequenceError- no active stmt → HY010
//   3.  InvalidColumnOrdinal              - column 0 and past-end → 07009
//   4.  UnknownFieldIdentifier            - unreported field id → HY091
//   5.  DescCountIgnoresColumnNumber      - SQL_DESC_COUNT describes the result set
//   6.  ConciseTypePerColumnType          - int/varchar/nvarchar/decimal concise types
//   7.  ClrUdtDescriptorFields            - CLR UDT type, size, and identity fields
//   8.  ClrUdtIdentityFieldsAreEmptyForNonUdtColumns - non-UDT identity fields are empty
//   9.  TypeNameAndRadix                  - SQL_DESC_TYPE_NAME, SQL_DESC_NUM_PREC_RADIX
//   10. PrecisionScaleAndNullable         - DECIMAL(10,2), NOT NULL vs NULL
//   11. UnsignedIsFalseOnlyForSignedNumerics - nonnumeric columns are "unsigned"
//   12. DisplaySizeIsRenderedWidth        - sign, hex expansion, characters not bytes
//   13. DisplaySizeForApproximateNumerics - real/float exponential form
//   14. OctetLengthIsTransferSize         - ODBC C struct size, not TDS wire width
//   15. VerboseTypeDiffersFromConciseForTimestamps - SQL_DATETIME + subtype
//   16. DatetimeSubtypeAccompaniesTheVerboseType - SQL_DESC_DATETIME_INTERVAL_CODE
//   17. VerboseTypeMatchesConciseForNonTimestamps
//   18. SearchableIsDerivedFromTheType    - LIKE-only, unsearchable, full
//   19. IdentityColumnReportsAutoUniqueValue
//   20. AliasedColumnDoesNotReportTheAliasAsBaseColumnName
//   21. NameIsReportedInBytes             - SQL_DESC_NAME length is a byte count
//   22. NameTruncationReturnsInfo         - short buffer → SUCCESS_WITH_INFO + 01004
//   23. VariantTypeOnNonVariantColumn     - HY113
//   24. VariantUnderlyingTypeAfterProbe   - probe then SQL_CA_SS_VARIANT_TYPE
//   25. Odbc3TemporalVariantTypes         - legacy codes and SS binary fallback
//   26. Odbc38TemporalVariantTypes        - legacy codes and SS extended types
//   27. EmptyVariantProbeConsumesValueButKeepsBaseType - base type survives the probe
//   28. EmptyVariantProbeReturnsSuccessWithoutWarning - this driver's exact return
//   29. NullVariantDoesNotDisturbTheFollowingColumn - no base type byte to consume
//   30. VariantTypeIsPerColumn            - a probe answers only for its own column
//   31. VariantTypeBeforeProbeIsSequenceError - attribute before the value is read
//   32. VariantExactNumericsReportNumeric - decimal/numeric/money/smallmoney → SQL_C_NUMERIC
//   33. VariantDecimalStillDeliversAsCharacter - the SQL_C_CHAR read after the attribute
//   34. VariantBaseTypesMatchMsodbcsql    - every measured-parity base type
//   35. NameIsReportedWhileTheCursorIsOpen - alias name in both type-name fields
//   36. NameIsReportedOnceTheRowsAreRead  - the idle session reads the names
//   37. TypeCreatedAfterTheReadIsNamedAfterADatabaseChange - re-read on a database change
//   38. LookupOnTheSessionBeginsNoImplicitTransaction - the application's setting is kept
//   39. UnicodeNamesAndByteLengths - Unicode metadata fields and byte-counted lengths

#include "odbc_concurrent_test.h"
#include "odbc_test_fixture.h"
#include "odbc_sql_server_types.h"

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdlib>
#include <iterator>
#include <string>
#include <vector>

namespace {

std::basic_string<SQLWCHAR> ToSqlWString(const std::u16string& value) {
    return {value.begin(), value.end()};
}

std::u16string FromSqlWString(const SQLWCHAR* value, size_t capacity) {
    std::u16string result;
    for (size_t i = 0; i < capacity && value[i] != 0; ++i) {
        result.push_back(static_cast<char16_t>(value[i]));
    }
    return result;
}

} // namespace

class ColAttributeLiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured – set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        Connect();
    }
};

class UnicodeColAttributeLiveTest : public ColAttributeLiveTest {
protected:
    std::u16string table_name_;

    void TearDown() override {
        if (stmt_ != SQL_NULL_HSTMT && !table_name_.empty()) {
            SQLCloseCursor(stmt_);
            std::basic_string<SQLWCHAR> drop =
                ToSqlWString(u"DROP TABLE IF EXISTS [" + table_name_ + u"]");
            SQLExecDirectW(stmt_, drop.data(), SQL_NTS);
        }
        ColAttributeLiveTest::TearDown();
    }
};

class ColAttributeOdbc3LiveTest : public ODBCTest {
protected:
    void SetUp() override {
        ODBCTest::SetUp();
        if (!ODBCTestConfig::Instance().HasConnection()) {
            FAIL() << "No connection configured - set ODBC_TEST_SERVER or ODBC_TEST_CONNSTR";
        }
        ASSERT_SQL_OK(SQLSetEnvAttr(env_, SQL_ATTR_ODBC_VERSION,
                                    reinterpret_cast<SQLPOINTER>(SQL_OV_ODBC3), 0),
                      SQL_HANDLE_ENV, env_);
        Connect();
    }
};

// Single and CrossThread only: SetUp sets SQL_ATTR_ODBC_VERSION, and SharedEnv
// and SharedStmt lend an ENV that already has a connection, on which the Driver
// Manager refuses that with HY010 (measured on both drivers).
constexpr unsigned kColAttributeOdbc3Modes =
    odbc_concurrency::kSingle | odbc_concurrency::kCrossThread;

// Reads a numeric attribute, asserting the call succeeded.
static SQLLEN NumericAttr(SQLHSTMT stmt, SQLUSMALLINT col, SQLUSMALLINT field) {
    SQLLEN value = -1;
    SQLRETURN rc = SQLColAttribute(stmt, col, field, nullptr, 0, nullptr, &value);
    EXPECT_TRUE(SQL_SUCCEEDED(rc)) << "field " << field;
    return value;
}

// Reads a text attribute, asserting the call succeeded.
static std::string TextAttr(SQLHSTMT stmt, SQLUSMALLINT col, SQLUSMALLINT field) {
    SQLTCHAR value[512] = {};
    SQLSMALLINT length = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt, col, field, value, sizeof(value), &length, nullptr);
    EXPECT_TRUE(SQL_SUCCEEDED(rc)) << "field " << field;
    return ODBCTestUtils::ToNarrow(SqlTString(value));
}

// Runs a single-value integer query on |stmt| and closes its cursor.
static SQLINTEGER ScalarInt(SQLHSTMT stmt, const std::string& sql) {
    SqlTString wide = ODBCTestUtils::ToSqlTStr(sql);
    EXPECT_SQL_OK(SQLExecDirect(stmt, const_cast<SQLTCHAR*>(wide.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, stmt);
    EXPECT_SQL_OK(SQLFetch(stmt), SQL_HANDLE_STMT, stmt);
    SQLINTEGER value = -1;
    SQLLEN indicator = 0;
    EXPECT_SQL_OK(SQLGetData(stmt, 1, SQL_C_SLONG, &value, sizeof(value), &indicator),
                  SQL_HANDLE_STMT, stmt);
    SQLCloseCursor(stmt);
    return value;
}

static void ExpectVariantType(SQLHSTMT stmt, SQLUSMALLINT col, SQLLEN expected) {
    SCOPED_TRACE("column " + std::to_string(col));
    SQLCHAR probe = 0;
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt, col, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt);
    EXPECT_EQ(expected, NumericAttr(stmt, col, SQL_CA_SS_VARIANT_TYPE));
}

static constexpr const char* TEMPORAL_VARIANTS_QUERY =
    "SELECT CAST(CAST('2026-09-03' AS DATE) AS SQL_VARIANT),"
    " CAST(CAST('2026-09-03T12:34:00' AS SMALLDATETIME) AS SQL_VARIANT),"
    " CAST(CAST('2026-09-03T12:34:56.123' AS DATETIME) AS SQL_VARIANT),"
    " CAST(CAST('2026-09-03T12:34:56.1234567' AS DATETIME2(7)) AS SQL_VARIANT),"
    " CAST(CAST('12:34:56.1234567' AS TIME(7)) AS SQL_VARIANT),"
    " CAST(CAST('2026-09-03T12:34:56.1234567+05:30' AS DATETIMEOFFSET(7))"
    " AS SQL_VARIANT)";

TEST(ColAttributeTest, NullHandle) {
    SQLLEN value = 0;
    SQLRETURN rc = SQLColAttribute(
        SQL_NULL_HSTMT, 1, SQL_DESC_CONCISE_TYPE, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_INVALID_HANDLE, rc);
}

// The Driver Manager answers HY010 before the driver runs, for msodbcsql too.
// Called directly, both drivers report HY007; the unit tests in
// src/api/col_attribute.rs and src/api/cancel.rs cover that path.
ODBC_TEST_F_MODES(ColAttributeLiveTest, FreshStatementReturnsSequenceError,
                  odbc_concurrency::kAllModes) {
    SQLLEN value = 0;
    // The DM's HY010 is cleaned up before unixODBC takes its statement lock.
    std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_DESC_CONCISE_TYPE, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");
    SQLULEN timeout = 0;
    ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                  SQL_HANDLE_STMT, stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, InvalidColumnOrdinal, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS INT) AS c1");
    {
        // unixODBC posts column 0's 07009 itself; see FreshStatementReturnsSequenceError.
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
        for (SQLUSMALLINT col : {static_cast<SQLUSMALLINT>(0), static_cast<SQLUSMALLINT>(2)}) {
            SQLLEN value = 0;
            SQLRETURN rc =
                SQLColAttribute(stmt_, col, SQL_DESC_CONCISE_TYPE, nullptr, 0, nullptr, &value);
            EXPECT_EQ(SQL_ERROR, rc) << "column " << col;
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07009");
        }
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }
    SQLCloseCursor(stmt_);
}

// A result without columns is not a cursor specification: both drivers count
// zero columns and report 07005 for a column field (msodbcsql's
// SQLColAttributeW, sqlcdesc.cpp). unixODBC answers in state S4 itself with
// 24000 (DriverManager/SQLColAttribute.c), before either driver runs.
ODBC_TEST_F_MODES(ColAttributeLiveTest, NoColumnResultIsNotCursorSpecification,
                  odbc_concurrency::kAllModes) {
    ExecDirect("DECLARE @unused INT");
    {
        std::unique_lock<OdbcDiagnosticsMutex> lock(diagnostics_mutex_);
#ifdef _WIN32
        EXPECT_EQ(0, NumericAttr(stmt_, 1, SQL_DESC_COUNT));
#endif
        for (SQLUSMALLINT col : {static_cast<SQLUSMALLINT>(1), static_cast<SQLUSMALLINT>(2)}) {
            SQLLEN value = 0;
            SQLRETURN rc =
                SQLColAttribute(stmt_, col, SQL_DESC_CONCISE_TYPE, nullptr, 0, nullptr, &value);
            EXPECT_EQ(SQL_ERROR, rc) << "column " << col;
#ifdef _WIN32
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "07005");
#else
            EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "24000");
#endif
        }
        SQLULEN timeout = 0;
        ASSERT_SQL_OK(SQLGetStmtAttr(stmt_, SQL_ATTR_QUERY_TIMEOUT, &timeout, 0, nullptr),
                      SQL_HANDLE_STMT, stmt_);
    }
}

// An identifier this driver does not report is rejected rather than answered
// with a silent zero. msodbcsql reports a wider set, so only compare our leg.
ODBC_TEST_F_MODES(ColAttributeLiveTest, UnknownFieldIdentifier, odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect("SELECT CAST(1 AS INT) AS c1");
    SQLLEN value = 0;
    SQLRETURN rc = SQLColAttribute(stmt_, 1, 9999, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY091");
    SQLCloseCursor(stmt_);
}

// SQL_DESC_COUNT describes the result set, so it answers for a column number
// that would otherwise be out of range.
ODBC_TEST_F_MODES(ColAttributeLiveTest, DescCountIgnoresColumnNumber, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS a, 2 AS b, 3 AS c");
    EXPECT_EQ(3, NumericAttr(stmt_, 1, SQL_DESC_COUNT));
    EXPECT_EQ(3, NumericAttr(stmt_, 99, SQL_DESC_COUNT));
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, ConciseTypePerColumnType, odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(1 AS INT) AS i, CAST('a' AS VARCHAR(10)) AS v,"
        " CAST(N'b' AS NVARCHAR(10)) AS n, CAST(1.5 AS DECIMAL(10,2)) AS d");
    EXPECT_EQ(SQL_INTEGER, NumericAttr(stmt_, 1, SQL_DESC_CONCISE_TYPE));
    EXPECT_EQ(SQL_VARCHAR, NumericAttr(stmt_, 2, SQL_DESC_CONCISE_TYPE));
    EXPECT_EQ(SQL_WVARCHAR, NumericAttr(stmt_, 3, SQL_DESC_CONCISE_TYPE));
    EXPECT_EQ(SQL_DECIMAL, NumericAttr(stmt_, 4, SQL_DESC_CONCISE_TYPE));
    SQLCloseCursor(stmt_);
}

// Alias types are numbered per database, so COLMETADATA names one only by its
// UserType. msodbcsql reads the names from systypes when an alias-typed column
// is first described and after each database change (sqlccmd.cpp
// RefreshShilohUDTCache), on the session when it is idle and on a separate
// login while rows are pending, and reports them for both type-name fields
// (sqlcdesc.cpp GetIRDField).
class AliasTypeLiveTest : public ColAttributeLiveTest {
protected:
    void TearDown() override {
        SQLCloseCursor(stmt_);
        // A transaction left open by a failed run would roll the drops back at
        // disconnect.
        ExecDirectIgnoreError("IF @@TRANCOUNT > 0 ROLLBACK; SET IMPLICIT_TRANSACTIONS OFF");
        for (const std::string& name : typeNames_) {
            ExecDirectIgnoreError("DROP TYPE dbo." + name);
        }
        ColAttributeLiveTest::TearDown();
    }

    std::string CreateAliasType() {
        // Concurrent workers share the database, so the time alone could repeat.
        static std::atomic<unsigned> sequence{0};
        const std::string name =
            "mssqlrs_alias_" +
            std::to_string(std::chrono::steady_clock::now().time_since_epoch().count()) + "_" +
            std::to_string(sequence++);
        ExecDirect("CREATE TYPE dbo." + name + " FROM varchar(17)");
        typeNames_.push_back(name);
        return name;
    }

    // CAST accepts only system types (error 243), so the rows come from a
    // table variable declared with the alias type.
    void SelectAliasColumn(const std::string& typeName) {
        ExecDirect("SET NOCOUNT ON;"
                   " DECLARE @t TABLE (alias_col " + typeName + ", base_col varchar(5));"
                   " INSERT @t VALUES ('first', 'x'), ('second', 'y');"
                   " SELECT alias_col, base_col FROM @t ORDER BY base_col");
    }

    void FetchAliasValues() {
        for (const char* expected : {"first", "second"}) {
            ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
            SQLCHAR value[32] = {};
            SQLLEN valueLen = 0;
            ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, value, sizeof(value), &valueLen),
                          SQL_HANDLE_STMT, stmt_);
            EXPECT_STREQ(expected, reinterpret_cast<const char*>(value));
        }
        EXPECT_EQ(SQL_NO_DATA, SQLFetch(stmt_));
    }

    void SetCatalog(const std::string& name) {
        SqlTString catalog = ODBCTestUtils::ToSqlTStr(name);
        ASSERT_SQL_OK(SQLSetConnectAttr(dbc_, SQL_ATTR_CURRENT_CATALOG,
                                        const_cast<SQLTCHAR*>(catalog.c_str()), SQL_NTS),
                      SQL_HANDLE_DBC, dbc_);
    }

private:
    std::vector<std::string> typeNames_;
};

// Not /SharedEnv or /SharedDbc: concurrent CREATE and DROP TYPE from other
// workers deadlock the best-effort systypes lookup (error 1205), which then
// falls back to the base type name. msodbcsql fails the same way at 8 x 20.
constexpr unsigned kAliasTypeModes =
    odbc_concurrency::kSingle | odbc_concurrency::kCrossThread | odbc_concurrency::kSharedStmt;

// The first description happens with the cursor's rows pending, so the names
// are read without touching the session that is serving them.
//
// Skipped under comparison: parity-deviations entry 31. msodbcsql's separate
// login takes neither the session's encryption settings nor its DSN's, so
// against a server that forces encryption with a certificate the client trusts
// only through TrustServerCertificate, as CI's does, its lookup fails and the
// column keeps its base type name. Where that login succeeds, msodbcsql 18.6.2.1
// reports the alias name too.
ODBC_TEST_F_MODES(AliasTypeLiveTest, NameIsReportedWhileTheCursorIsOpen, kAliasTypeModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    const std::string typeName = CreateAliasType();
    SelectAliasColumn(typeName);

    EXPECT_EQ(typeName, TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));
    EXPECT_EQ(typeName, TextAttr(stmt_, 1, SQL_DESC_LOCAL_TYPE_NAME));
    EXPECT_EQ("varchar", TextAttr(stmt_, 2, SQL_DESC_TYPE_NAME));
    EXPECT_EQ("varchar", TextAttr(stmt_, 2, SQL_DESC_LOCAL_TYPE_NAME));
    FetchAliasValues();
}

// Once every row has been read the session is idle and answers itself.
ODBC_TEST_F_MODES(AliasTypeLiveTest, NameIsReportedOnceTheRowsAreRead, kAliasTypeModes) {
    const std::string typeName = CreateAliasType();
    SelectAliasColumn(typeName);
    FetchAliasValues();

    EXPECT_EQ(typeName, TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));
    EXPECT_EQ(typeName, TextAttr(stmt_, 1, SQL_DESC_LOCAL_TYPE_NAME));
}

// No supported server sends the "Type added." message msodbcsql also watches
// for (sqlcerr.cpp), so a type created after the read keeps its base type name
// until a database change, even one that returns to the same database. Each
// column is described after its rows are read, so both drivers read the names
// on the session.
ODBC_TEST_F_MODES(AliasTypeLiveTest, TypeCreatedAfterTheReadIsNamedAfterADatabaseChange,
                  kAliasTypeModes) {
    const std::string earlier = CreateAliasType();
    SelectAliasColumn(earlier);
    FetchAliasValues();
    EXPECT_EQ(earlier, TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));
    SQLCloseCursor(stmt_);

    const std::string later = CreateAliasType();
    SelectAliasColumn(later);
    FetchAliasValues();
    EXPECT_EQ("varchar", TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));
    SQLCloseCursor(stmt_);

    const std::string database = ODBCTestConfig::Instance().Database();
    SetCatalog(database == "master" ? "tempdb" : "master");
    SetCatalog(database);
    SelectAliasColumn(later);
    FetchAliasValues();
    EXPECT_EQ(later, TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));
}

// The application can enable implicit transactions itself. msodbcsql reads the
// names inside sp_executesql with the option turned off there (sqlcstr.cpp
// g_szSqlUdtQuery), so the lookup on the idle session neither begins a
// transaction nor changes the application's setting.
ODBC_TEST_F_MODES(AliasTypeLiveTest, LookupOnTheSessionBeginsNoImplicitTransaction,
                  kAliasTypeModes) {
    const std::string typeName = CreateAliasType();
    SelectAliasColumn(typeName);
    FetchAliasValues();

    SQLHSTMT other = AllocStmt();
    SqlTString implicitOn = ODBCTestUtils::ToSqlTStr("SET IMPLICIT_TRANSACTIONS ON");
    ASSERT_SQL_OK(SQLExecDirect(other, const_cast<SQLTCHAR*>(implicitOn.c_str()), SQL_NTS),
                  SQL_HANDLE_STMT, other);
    ASSERT_EQ(0, ScalarInt(other, "SELECT @@TRANCOUNT"));

    EXPECT_EQ(typeName, TextAttr(stmt_, 1, SQL_DESC_TYPE_NAME));

    EXPECT_EQ(0, ScalarInt(other, "SELECT @@TRANCOUNT"));
    EXPECT_EQ(2, ScalarInt(other, "SELECT @@OPTIONS & 2"));
}

// Matches retail msodbcsql 18.6.2.1. GetIRDField in
// Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp copies these four UDT name-pool entries,
// keeps SQL_DESC_TYPE_NAME as "udt", and returns empty entries for non-UDT columns.
ODBC_TEST_F_MODES(ColAttributeLiveTest, ClrUdtDescriptorFields, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(NULL AS geography) AS geography_col, "
               "CAST(NULL AS geometry) AS geometry_col, "
               "CAST(NULL AS hierarchyid) AS hierarchyid_col");

    struct UdtColumn {
        SQLUSMALLINT ordinal;
        SQLLEN size;
        const char* typeName;
        const char* assemblyTypeNamePrefix;
    };
    const UdtColumn columns[] = {
        {1, 0, "geography",
         "Microsoft.SqlServer.Types.SqlGeography, Microsoft.SqlServer.Types"},
        {2, 0, "geometry",
         "Microsoft.SqlServer.Types.SqlGeometry, Microsoft.SqlServer.Types"},
        {3, 892, "hierarchyid",
         "Microsoft.SqlServer.Types.SqlHierarchyId, Microsoft.SqlServer.Types"},
    };

    for (const auto& column : columns) {
        EXPECT_EQ(SQL_SS_UDT, NumericAttr(stmt_, column.ordinal, SQL_DESC_TYPE))
            << "column " << column.ordinal;
        EXPECT_EQ(SQL_SS_UDT, NumericAttr(stmt_, column.ordinal, SQL_DESC_CONCISE_TYPE))
            << "column " << column.ordinal;
        EXPECT_EQ(column.size, NumericAttr(stmt_, column.ordinal, SQL_DESC_LENGTH))
            << "column " << column.ordinal;
        EXPECT_EQ(column.size, NumericAttr(stmt_, column.ordinal, SQL_DESC_PRECISION))
            << "column " << column.ordinal;
        EXPECT_EQ(column.size, NumericAttr(stmt_, column.ordinal, SQL_DESC_OCTET_LENGTH))
            << "column " << column.ordinal;
        EXPECT_EQ(0, NumericAttr(stmt_, column.ordinal, SQL_DESC_DISPLAY_SIZE))
            << "column " << column.ordinal;
        EXPECT_EQ(ODBCTestConfig::Instance().Database(),
                  TextAttr(stmt_, column.ordinal, SQL_CA_SS_UDT_CATALOG_NAME))
            << "column " << column.ordinal;
        EXPECT_EQ("sys", TextAttr(stmt_, column.ordinal, SQL_CA_SS_UDT_SCHEMA_NAME))
            << "column " << column.ordinal;
        EXPECT_EQ(column.typeName,
                  TextAttr(stmt_, column.ordinal, SQL_CA_SS_UDT_TYPE_NAME))
            << "column " << column.ordinal;
        const std::string assemblyTypeName =
            TextAttr(stmt_, column.ordinal, SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME);
        EXPECT_EQ(0u, assemblyTypeName.find(column.assemblyTypeNamePrefix))
            << "column " << column.ordinal << ": " << assemblyTypeName;
        EXPECT_EQ("udt", TextAttr(stmt_, column.ordinal, SQL_DESC_TYPE_NAME))
            << "column " << column.ordinal;
    }
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, ClrUdtIdentityFieldsAreEmptyForNonUdtColumns,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS int)");

    for (SQLUSMALLINT field : {
             static_cast<SQLUSMALLINT>(SQL_CA_SS_UDT_CATALOG_NAME),
             static_cast<SQLUSMALLINT>(SQL_CA_SS_UDT_SCHEMA_NAME),
             static_cast<SQLUSMALLINT>(SQL_CA_SS_UDT_TYPE_NAME),
             static_cast<SQLUSMALLINT>(SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME),
         }) {
        EXPECT_EQ("", TextAttr(stmt_, 1, field)) << "field " << field;
    }
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, TypeNameAndRadix, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS INT) AS i, CAST(1.5 AS FLOAT) AS f,"
               " CAST('a' AS VARCHAR(10)) AS v");

    SQLTCHAR name[64] = {};
    SQLSMALLINT nameLen = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_DESC_TYPE_NAME, name, sizeof(name), &nameLen, nullptr);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("int", ODBCTestUtils::ToNarrow(SqlTString(name)));

    // Exact numerics are base 10, approximate are base 2, non-numerics have none.
    EXPECT_EQ(10, NumericAttr(stmt_, 1, SQL_DESC_NUM_PREC_RADIX));
    EXPECT_EQ(2, NumericAttr(stmt_, 2, SQL_DESC_NUM_PREC_RADIX));
    EXPECT_EQ(0, NumericAttr(stmt_, 3, SQL_DESC_NUM_PREC_RADIX));
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, PrecisionScaleAndNullable, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1.5 AS DECIMAL(10,2)) AS d,"
               " CAST(NULL AS INT) AS n");
    EXPECT_EQ(10, NumericAttr(stmt_, 1, SQL_DESC_PRECISION));
    EXPECT_EQ(2, NumericAttr(stmt_, 1, SQL_DESC_SCALE));
    EXPECT_EQ(SQL_NULLABLE, NumericAttr(stmt_, 2, SQL_DESC_NULLABLE));
    SQLCloseCursor(stmt_);
}

// `tinyint` is the only unsigned integer SQL Server exposes.
// SQL_DESC_UNSIGNED is SQL_FALSE only for the signed numeric types. Every
// nonnumeric column is "unsigned" by the ODBC definition, which is the opposite
// of the intuitive reading and the easiest field to get backwards.
ODBC_TEST_F_MODES(ColAttributeLiveTest, UnsignedIsFalseOnlyForSignedNumerics,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(1 AS TINYINT) AS c1, CAST(1 AS SMALLINT) AS c2,"
        "       CAST(1 AS INT) AS c3, CAST(1 AS BIGINT) AS c4,"
        "       CAST(1 AS REAL) AS c5, CAST(1 AS FLOAT) AS c6,"
        "       CAST(1 AS DECIMAL(10,2)) AS c7, CAST(1 AS BIT) AS c8,"
        "       CAST('a' AS VARCHAR(10)) AS c9, CAST(N'a' AS NVARCHAR(10)) AS c10,"
        "       CAST(0x01 AS VARBINARY(8)) AS c11, CAST('2020-01-01' AS DATE) AS c12,"
        "       CAST(SYSDATETIME() AS DATETIME2(3)) AS c13, NEWID() AS c14,"
        "       CAST(1 AS MONEY) AS c15");
    // tinyint is the one unsigned integer.
    EXPECT_EQ(SQL_TRUE, NumericAttr(stmt_, 1, SQL_DESC_UNSIGNED)) << "tinyint";
    // money is reported as SQL_DECIMAL, so it is a signed numeric too.
    for (SQLUSMALLINT col : {2, 3, 4, 5, 6, 7, 15}) {
        EXPECT_EQ(SQL_FALSE, NumericAttr(stmt_, col, SQL_DESC_UNSIGNED))
            << "signed numeric column " << col;
    }
    for (SQLUSMALLINT col : {8, 9, 10, 11, 12, 13, 14}) {
        EXPECT_EQ(SQL_TRUE, NumericAttr(stmt_, col, SQL_DESC_UNSIGNED))
            << "nonnumeric column " << col;
    }
    SQLCloseCursor(stmt_);
}

// Display size is the rendered width, not the column size: an int needs a
// character for the sign, a GUID renders as 36, and binary renders as two hex
// characters per byte.
ODBC_TEST_F_MODES(ColAttributeLiveTest, DisplaySizeIsRenderedWidth, odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(1 AS INT) AS c1, CAST(1 AS TINYINT) AS c2,"
        "       CAST(1 AS SMALLINT) AS c3, CAST(1 AS BIGINT) AS c4,"
        "       NEWID() AS c5, CAST(0x01 AS BINARY(8)) AS c6,"
        "       CAST(1 AS DECIMAL(10,2)) AS c7, CAST(1 AS BIT) AS c8,"
        "       CAST('a' AS VARCHAR(10)) AS c9, CAST(N'a' AS NVARCHAR(10)) AS c10");
    EXPECT_EQ(11, NumericAttr(stmt_, 1, SQL_DESC_DISPLAY_SIZE)) << "int";
    EXPECT_EQ(3, NumericAttr(stmt_, 2, SQL_DESC_DISPLAY_SIZE)) << "tinyint";
    EXPECT_EQ(6, NumericAttr(stmt_, 3, SQL_DESC_DISPLAY_SIZE)) << "smallint";
    EXPECT_EQ(20, NumericAttr(stmt_, 4, SQL_DESC_DISPLAY_SIZE)) << "bigint";
    EXPECT_EQ(36, NumericAttr(stmt_, 5, SQL_DESC_DISPLAY_SIZE)) << "uniqueidentifier";
    EXPECT_EQ(16, NumericAttr(stmt_, 6, SQL_DESC_DISPLAY_SIZE)) << "binary(8)";
    // Precision plus the sign and the decimal point.
    EXPECT_EQ(12, NumericAttr(stmt_, 7, SQL_DESC_DISPLAY_SIZE)) << "decimal(10,2)";
    EXPECT_EQ(1, NumericAttr(stmt_, 8, SQL_DESC_DISPLAY_SIZE)) << "bit";
    EXPECT_EQ(10, NumericAttr(stmt_, 9, SQL_DESC_DISPLAY_SIZE)) << "varchar(10)";
    // Characters, not bytes.
    EXPECT_EQ(10, NumericAttr(stmt_, 10, SQL_DESC_DISPLAY_SIZE)) << "nvarchar(10)";
    SQLCloseCursor(stmt_);
}

// The approximate numerics report the width of their rendered exponential form,
// which is unrelated to both the column size and the wire width.
ODBC_TEST_F_MODES(ColAttributeLiveTest, DisplaySizeForApproximateNumerics,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(1 AS REAL) AS c1, CAST(1 AS FLOAT) AS c2");
    EXPECT_EQ(14, NumericAttr(stmt_, 1, SQL_DESC_DISPLAY_SIZE)) << "real";
    EXPECT_EQ(24, NumericAttr(stmt_, 2, SQL_DESC_DISPLAY_SIZE)) << "float";
    SQLCloseCursor(stmt_);
}

// SQL_DESC_OCTET_LENGTH is the size of the ODBC transfer representation, so the
// temporal types report their C struct size, not the TDS payload width. A date
// is 3 bytes on the wire but transfers as a 6-byte SQL_DATE_STRUCT; reporting
// the wire width would have callers allocate short.
ODBC_TEST_F_MODES(ColAttributeLiveTest, OctetLengthIsTransferSize, odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST('2020-01-01' AS DATE) AS c1,"
        "       CAST(SYSDATETIME() AS TIME(3)) AS c2,"
        "       CAST(SYSDATETIME() AS DATETIME) AS c3,"
        "       CAST(SYSDATETIME() AS SMALLDATETIME) AS c4,"
        "       CAST(SYSDATETIME() AS DATETIME2(7)) AS c5,"
        "       CAST(SYSDATETIMEOFFSET() AS DATETIMEOFFSET(7)) AS c6,"
        "       CAST(1 AS INT) AS c7, NEWID() AS c8,"
        "       CAST('a' AS VARCHAR(10)) AS c9, CAST(N'a' AS NVARCHAR(10)) AS c10");
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQL_DATE_STRUCT)),
              NumericAttr(stmt_, 1, SQL_DESC_OCTET_LENGTH))
        << "date";
    EXPECT_EQ(12, NumericAttr(stmt_, 2, SQL_DESC_OCTET_LENGTH)) << "time(3)";
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQL_TIMESTAMP_STRUCT)),
              NumericAttr(stmt_, 3, SQL_DESC_OCTET_LENGTH))
        << "datetime";
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQL_TIMESTAMP_STRUCT)),
              NumericAttr(stmt_, 4, SQL_DESC_OCTET_LENGTH))
        << "smalldatetime";
    EXPECT_EQ(static_cast<SQLLEN>(sizeof(SQL_TIMESTAMP_STRUCT)),
              NumericAttr(stmt_, 5, SQL_DESC_OCTET_LENGTH))
        << "datetime2(7)";
    EXPECT_EQ(20, NumericAttr(stmt_, 6, SQL_DESC_OCTET_LENGTH)) << "datetimeoffset(7)";
    // The non-temporal types transfer at their wire width.
    EXPECT_EQ(4, NumericAttr(stmt_, 7, SQL_DESC_OCTET_LENGTH)) << "int";
    EXPECT_EQ(16, NumericAttr(stmt_, 8, SQL_DESC_OCTET_LENGTH)) << "uniqueidentifier";
    EXPECT_EQ(10, NumericAttr(stmt_, 9, SQL_DESC_OCTET_LENGTH)) << "varchar(10)";
    // Bytes, not characters.
    EXPECT_EQ(20, NumericAttr(stmt_, 10, SQL_DESC_OCTET_LENGTH)) << "nvarchar(10)";
    SQLCloseCursor(stmt_);
}

// SQL_DESC_TYPE is the verbose field: the timestamp family collapses to
// SQL_DATETIME with the member in SQL_DESC_DATETIME_INTERVAL_CODE, while
// SQL_DESC_CONCISE_TYPE keeps SQL_TYPE_TIMESTAMP.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VerboseTypeDiffersFromConciseForTimestamps,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(SYSDATETIME() AS DATETIME) AS c1,"
        "       CAST(SYSDATETIME() AS SMALLDATETIME) AS c2,"
        "       CAST(SYSDATETIME() AS DATETIME2(3)) AS c3");
    for (SQLUSMALLINT col : {1, 2, 3}) {
        EXPECT_EQ(SQL_DATETIME, NumericAttr(stmt_, col, SQL_DESC_TYPE))
            << "verbose type, column " << col;
        EXPECT_EQ(SQL_TYPE_TIMESTAMP, NumericAttr(stmt_, col, SQL_DESC_CONCISE_TYPE))
            << "concise type, column " << col;
    }
    SQLCloseCursor(stmt_);
}

// Having collapsed the verbose type to SQL_DATETIME, the driver still answers
// which member it was. msodbcsql rejects this field through SQLColAttribute, so
// only our leg is compared.
ODBC_TEST_F_MODES(ColAttributeLiveTest, DatetimeSubtypeAccompaniesTheVerboseType,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect(
        "SELECT CAST(SYSDATETIME() AS DATETIME) AS c1,"
        "       CAST(SYSDATETIME() AS DATETIME2(3)) AS c2,"
        "       CAST(1 AS INT) AS c3");
    EXPECT_EQ(SQL_CODE_TIMESTAMP, NumericAttr(stmt_, 1, SQL_DESC_DATETIME_INTERVAL_CODE));
    EXPECT_EQ(SQL_CODE_TIMESTAMP, NumericAttr(stmt_, 2, SQL_DESC_DATETIME_INTERVAL_CODE));
    // Not a datetime, so there is no subtype.
    EXPECT_EQ(0, NumericAttr(stmt_, 3, SQL_DESC_DATETIME_INTERVAL_CODE));
    SQLCloseCursor(stmt_);
}

// date, time and datetimeoffset sit outside the ODBC datetime range, so the
// verbose and concise fields agree.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VerboseTypeMatchesConciseForNonTimestamps,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST('2020-01-01' AS DATE) AS c1,"
        "       CAST(SYSDATETIME() AS TIME(3)) AS c2,"
        "       CAST(SYSDATETIMEOFFSET() AS DATETIMEOFFSET(3)) AS c3,"
        "       CAST(1 AS INT) AS c4");
    for (SQLUSMALLINT col : {1, 2, 3, 4}) {
        EXPECT_EQ(NumericAttr(stmt_, col, SQL_DESC_CONCISE_TYPE),
                  NumericAttr(stmt_, col, SQL_DESC_TYPE))
            << "column " << col;
    }
    SQLCloseCursor(stmt_);
}

// Searchability is derived from the type: the LOB text types take only LIKE and
// xml/image take neither, so a blanket SQL_PRED_SEARCHABLE overstates them.
ODBC_TEST_F_MODES(ColAttributeLiveTest, SearchableIsDerivedFromTheType,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST('a' AS VARCHAR(10)) AS c1, CAST(N'a' AS NVARCHAR(10)) AS c2,"
        "       CAST('2020-01-01' AS DATE) AS c3, CAST(1 AS INT) AS c4,"
        "       CAST(0x01 AS VARBINARY(8)) AS c5, NEWID() AS c6,"
        "       CAST('a' AS TEXT) AS c7, CAST(N'a' AS NTEXT) AS c8,"
        "       CAST(0x01 AS IMAGE) AS c9, CAST('<x/>' AS XML) AS c10");
    EXPECT_EQ(SQL_PRED_SEARCHABLE, NumericAttr(stmt_, 1, SQL_DESC_SEARCHABLE)) << "varchar";
    EXPECT_EQ(SQL_PRED_SEARCHABLE, NumericAttr(stmt_, 2, SQL_DESC_SEARCHABLE)) << "nvarchar";
    EXPECT_EQ(SQL_PRED_SEARCHABLE, NumericAttr(stmt_, 3, SQL_DESC_SEARCHABLE)) << "date";
    EXPECT_EQ(SQL_PRED_BASIC, NumericAttr(stmt_, 4, SQL_DESC_SEARCHABLE)) << "int";
    EXPECT_EQ(SQL_PRED_BASIC, NumericAttr(stmt_, 5, SQL_DESC_SEARCHABLE)) << "varbinary";
    EXPECT_EQ(SQL_PRED_BASIC, NumericAttr(stmt_, 6, SQL_DESC_SEARCHABLE)) << "uniqueidentifier";
    EXPECT_EQ(SQL_PRED_CHAR, NumericAttr(stmt_, 7, SQL_DESC_SEARCHABLE)) << "text";
    EXPECT_EQ(SQL_PRED_CHAR, NumericAttr(stmt_, 8, SQL_DESC_SEARCHABLE)) << "ntext";
    EXPECT_EQ(SQL_PRED_NONE, NumericAttr(stmt_, 9, SQL_DESC_SEARCHABLE)) << "image";
    EXPECT_EQ(SQL_PRED_NONE, NumericAttr(stmt_, 10, SQL_DESC_SEARCHABLE)) << "xml";
    SQLCloseCursor(stmt_);
}

// SQL_DESC_AUTO_UNIQUE_VALUE reflects IDENTITY, which needs a real table since
// a projected expression is never an identity column.
ODBC_TEST_F(ColAttributeLiveTest, IdentityColumnReportsAutoUniqueValue) {
    ExecDirect("CREATE TABLE #colattr_identity (id INT IDENTITY(1,1), val INT)");
    ExecDirect("SELECT id, val FROM #colattr_identity");
    EXPECT_EQ(SQL_TRUE, NumericAttr(stmt_, 1, SQL_DESC_AUTO_UNIQUE_VALUE)) << "identity";
    EXPECT_EQ(SQL_FALSE, NumericAttr(stmt_, 2, SQL_DESC_AUTO_UNIQUE_VALUE)) << "plain int";
    SQLCloseCursor(stmt_);
    ExecDirect("DROP TABLE #colattr_identity");
}

// SQL_DESC_NAME and SQL_DESC_LABEL report the alias; SQL_DESC_BASE_COLUMN_NAME
// must not. Without FOR BROWSE the server sends no base-column name, so ODBC
// asks for an empty string rather than the alias.
ODBC_TEST_F(ColAttributeLiveTest, AliasedColumnDoesNotReportTheAliasAsBaseColumnName) {
    ExecDirect("CREATE TABLE #colattr_alias (source_col INT)");
    ExecDirect("SELECT source_col AS alias_col FROM #colattr_alias");

    SQLTCHAR buf[64] = {};
    SQLSMALLINT len = 0;
    ASSERT_SQL_OK(
        SQLColAttribute(stmt_, 1, SQL_DESC_NAME, buf, sizeof(buf), &len, nullptr),
        SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("alias_col", ODBCTestUtils::ToNarrow(SqlTString(buf)));

    len = 0;
    std::fill(std::begin(buf), std::end(buf), 0);
    ASSERT_SQL_OK(
        SQLColAttribute(stmt_, 1, SQL_DESC_BASE_COLUMN_NAME, buf, sizeof(buf), &len, nullptr),
        SQL_HANDLE_STMT, stmt_);
    EXPECT_NE("alias_col", ODBCTestUtils::ToNarrow(SqlTString(buf)))
        << "the alias must not be reported as the base column name";

    SQLCloseCursor(stmt_);
    ExecDirect("DROP TABLE #colattr_alias");
}

// The wide entry point reports string lengths in bytes, not characters.
ODBC_TEST_F_MODES(ColAttributeLiveTest, NameIsReportedInBytes, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS abcd");
    SQLTCHAR name[32] = {};
    SQLSMALLINT nameLen = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_DESC_NAME, name, sizeof(name), &nameLen, nullptr);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ("abcd", ODBCTestUtils::ToNarrow(SqlTString(name)));
    EXPECT_EQ(static_cast<SQLSMALLINT>(4 * sizeof(SQLTCHAR)), nameLen);
    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, NameTruncationReturnsInfo, odbc_concurrency::kAllModes) {
    ExecDirect("SELECT 1 AS averylongcolumnname");
    SQLTCHAR name[3] = {};
    SQLSMALLINT nameLen = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_DESC_NAME, name, sizeof(name), &nameLen, nullptr);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    SQLCloseCursor(stmt_);
}

// Benefits-from-mock-tds: a mock could return COLMETADATA with non-ASCII names
// directly, isolating SQLColAttributeW from server DDL behavior.
ODBC_TEST_F_MODES(UnicodeColAttributeLiveTest, UnicodeNamesAndByteLengths,
                  odbc_concurrency::kSingle | odbc_concurrency::kCrossThread |
                      odbc_concurrency::kSharedEnv | odbc_concurrency::kSharedDbc) {
    const std::string token = WorkerToken("unicode");
    const std::u16string table =
        u"#colattr_" + std::u16string(token.begin(), token.end()) + u"_\u8868";
    table_name_ = table;
    const std::u16string column = u"column_\u5217\U0001F600";
    const std::u16string label = u"label_\u540D\U0001F600";
    std::u16string create = u"DROP TABLE IF EXISTS [" + table + u"]; CREATE TABLE [" + table +
                            u"] ([" + column + u"] INT NOT NULL)";
    std::basic_string<SQLWCHAR> wide_sql = ToSqlWString(create);
    ASSERT_SQL_OK(SQLExecDirectW(stmt_, wide_sql.data(), SQL_NTS), SQL_HANDLE_STMT, stmt_);

    std::u16string select =
        u"SELECT [" + column + u"] AS [" + label + u"] FROM [" + table + u"]";
    wide_sql = ToSqlWString(select);
    ASSERT_SQL_OK(SQLExecDirectW(stmt_, wide_sql.data(), SQL_NTS), SQL_HANDLE_STMT, stmt_);

    const struct {
        SQLUSMALLINT field;
        const std::u16string* expected;
    } textFields[] = {
        {SQL_DESC_NAME, &label},
        {SQL_DESC_LABEL, &label},
    };
    for (const auto& test : textFields) {
        SQLWCHAR value[128] = {};
        SQLSMALLINT length = 0;
        ASSERT_SQL_OK(SQLColAttributeW(stmt_, 1, test.field, value, sizeof(value), &length,
                                       nullptr),
                      SQL_HANDLE_STMT, stmt_);
        EXPECT_EQ(*test.expected, FromSqlWString(value, std::size(value))) << test.field;
        EXPECT_EQ(static_cast<SQLSMALLINT>(test.expected->size() * sizeof(SQLWCHAR)), length)
            << test.field;
    }

    SQLWCHAR shortName[9] = {};
    SQLSMALLINT length = 0;
    SQLRETURN rc = SQLColAttributeW(stmt_, 1, SQL_DESC_NAME, shortName, sizeof(shortName),
                                    &length, nullptr);
    EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
    EXPECT_EQ(static_cast<SQLSMALLINT>(label.size() * sizeof(SQLWCHAR)), length);
    EXPECT_EQ(label.substr(0, 8), FromSqlWString(shortName, std::size(shortName)));
    EXPECT_EQ(static_cast<SQLWCHAR>(0xD83D), shortName[7]);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");

    SQLCloseCursor(stmt_);
}

// The variant attribute is rejected outright on a column that is not a
// sql_variant, rather than reporting a type the caller would then trust.
//
// msodbcsql-specific: msodbcsql returns SUCCESS here. Its `SQL_CA_SS_VARIANT_TYPE`
// case sets `wError = IDS_S1_113` and then plain `break`s, where the neighbouring
// `SQL_CA_SS_VARIANT_SERVER_TYPE` case does `SETRC_SERR_GOTO(retcode, ErrorRet)`
// with the same error — so the diagnostic it prepares is never actually returned.
// Recorded in the divergence table in docs/typed-columnar-fetch-plan.md.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantTypeOnNonVariantColumn,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect("SELECT CAST(1 AS INT) AS c1");
    SQLLEN value = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_CA_SS_VARIANT_TYPE, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY113");
    SQLCloseCursor(stmt_);
}

// The full sequence an application uses to read a sql_variant: describe the
// column, probe it with a zero-length SQL_C_BINARY read, then ask for the
// underlying C type. The underlying type belongs to the value, so it tracks the
// row rather than the column.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantUnderlyingTypeAfterProbe,
                  odbc_concurrency::kAllModes) {
    ExecDirect(
        "SELECT CAST(42 AS SQL_VARIANT) AS v"
        " UNION ALL SELECT CAST(CAST('abc' AS VARCHAR(10)) AS SQL_VARIANT)");

    SQLSMALLINT dataType = 0;
    SQLRETURN rc = SQLDescribeCol(
        stmt_, 1, nullptr, 0, nullptr, &dataType, nullptr, nullptr, nullptr);
    ASSERT_SQL_OK(rc, SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_SS_VARIANT, dataType);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    // The probe is keyed on a zero buffer length, not on a null pointer:
    // mssql-python passes NULL here, but it dlopen's the driver directly, while
    // these tests go through the Driver Manager, which rejects a null
    // TargetValuePtr with HY009 before the driver ever sees the call.
    SQLCHAR probe = 0;
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_NE(SQL_NULL_DATA, indicator);
    EXPECT_EQ(SQL_C_SLONG, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

    // Second row holds a different base type in the same column.
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_C_CHAR, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeOdbc3LiveTest, Odbc3TemporalVariantTypes, kColAttributeOdbc3Modes) {
    ExecDirect(TEMPORAL_VARIANTS_QUERY);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 1, SQL_C_DATE));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 2, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 3, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 4, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 5, SQL_C_BINARY));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 6, SQL_C_BINARY));

    SQLCloseCursor(stmt_);
}

ODBC_TEST_F_MODES(ColAttributeLiveTest, Odbc38TemporalVariantTypes, odbc_concurrency::kAllModes) {
    ExecDirect(TEMPORAL_VARIANTS_QUERY);

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 1, SQL_C_DATE));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 2, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 3, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 4, SQL_C_TIMESTAMP));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 5, SQL_C_SS_TIME2));
    ASSERT_NO_FATAL_FAILURE(ExpectVariantType(stmt_, 6, SQL_C_SS_TIMESTAMPOFFSET));

    SQLCloseCursor(stmt_);
}

// AB#47537 follow-up: the empty-value case of the zero-length SQL_C_BINARY
// probe now *consumes* the column (there was nothing left to deliver), so this
// pins the interaction with variant base-type tracking -- the two live in
// different state (`last_captured` vs `last_variant_base`), and nothing else
// would catch a future change that cleared both together.
//
// This is the exact sequence mssql-python runs on a sql_variant column
// (`ddbc_bindings.cpp`): zero-length SQL_C_BINARY probe, then
// SQLColAttribute(SQL_CA_SS_VARIANT_TYPE), then a read using the reported C
// type. The base type must still be answerable after the probe consumed the
// value, and the follow-up read must report SQL_NO_DATA rather than handing
// back a stale value.
//
// Measured on both legs: base type SQL_C_BINARY and a SQL_NO_DATA re-read agree
// exactly. The probe's own return code is the one divergence -- msodbcsql
// 18.6.2.1 answers SQL_SUCCESS_WITH_INFO/01004 for a variant wrapping an empty
// value where this driver answers SQL_SUCCESS (a bare empty `varbinary(8)`,
// with no variant wrapper, is plain SQL_SUCCESS on both). ASSERT_SQL_OK accepts
// either, so this test asserts the parts that matter without pinning that
// difference; it is invisible to mssql-python, whose probe is gated on
// SQL_SUCCEEDED.
ODBC_TEST_F_MODES(ColAttributeLiveTest, EmptyVariantProbeConsumesValueButKeepsBaseType,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(CAST('' AS VARBINARY(8)) AS SQL_VARIANT) AS v");
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN indicator = -999;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator), SQL_HANDLE_STMT,
                  stmt_);
    EXPECT_EQ(0, indicator) << "an empty value reports zero bytes, not SQL_NULL_DATA";

    // The probe consumed the value; the base type must survive it.
    EXPECT_EQ(SQL_C_BINARY, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

    // Nothing remained, so the column is done rather than re-readable.
    EXPECT_EQ(SQL_NO_DATA, SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator));

    SQLCloseCursor(stmt_);
}

// The one divergence on this path, asserted on both legs rather than skipped so
// CI keeps measuring the reference driver. msodbcsql 18.6.2.1 — the build
// pinned by `msodbcsqlVersion` in `.pipeline/validation-pipeline.yml` — answers
// SQL_SUCCESS_WITH_INFO/01004 for a variant wrapping an empty value, where this
// driver answers SQL_SUCCESS. Registry entry 13 records the decision; if a
// later msodbcsql build stops warning here, this test is what reports it.
ODBC_TEST_F_MODES(ColAttributeLiveTest, EmptyVariantProbeReturnsSuccessWithoutWarning,
                  odbc_concurrency::kAllModes) {
    const char* target = std::getenv("ODBC_TEST_TARGET");
    const bool comparing_msodbcsql = target && std::string(target) == "msodbcsql";

    ExecDirect("SELECT CAST(CAST('' AS VARBINARY(8)) AS SQL_VARIANT) AS v");
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN indicator = -999;
    SQLRETURN rc = SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator);
    if (comparing_msodbcsql) {
        EXPECT_EQ(SQL_SUCCESS_WITH_INFO, rc);
        EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "01004");
    } else {
        EXPECT_EQ(SQL_SUCCESS, rc);
    }
    EXPECT_EQ(0, indicator);

    SQLCloseCursor(stmt_);
}

// A NULL sql_variant is just a zero length on the wire, with no base type or
// property byte following it. Reading those anyway would consume the next
// column's bytes, so the column after the variant is what actually proves it.
ODBC_TEST_F_MODES(ColAttributeLiveTest, NullVariantDoesNotDisturbTheFollowingColumn,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(NULL AS SQL_VARIANT) AS v, CAST(12345 AS INT) AS following");

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_NULL_DATA, indicator);

    SQLINTEGER following = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 2, SQL_C_SLONG, &following, sizeof(following), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(12345, following);

    SQLCloseCursor(stmt_);
}

// The base type belongs to the value that was probed, so probing one variant
// column must not answer for another.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantTypeIsPerColumn, odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect("SELECT CAST(42 AS SQL_VARIANT) AS a,"
               " CAST(CAST('x' AS VARCHAR(5)) AS SQL_VARIANT) AS b");

    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLCHAR probe = 0;
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_EQ(SQL_C_SLONG, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

    // Column 2 has not been probed, so it has no type to report yet -- it must
    // not inherit column 1's.
    SQLLEN value = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 2, SQL_CA_SS_VARIANT_TYPE, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");

    SQLCloseCursor(stmt_);
}

// Without the probe there is no value to report a type for; msodbcsql relies on
// the same ordering, so this only pins our diagnostic.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantTypeBeforeProbeIsSequenceError,
                  odbc_concurrency::kAllModes) {
    SKIP_IF_COMPARING_MSODBCSQL();
    ExecDirect("SELECT CAST(42 AS SQL_VARIANT) AS v");
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);
    SQLLEN value = 0;
    SQLRETURN rc =
        SQLColAttribute(stmt_, 1, SQL_CA_SS_VARIANT_TYPE, nullptr, 0, nullptr, &value);
    EXPECT_EQ(SQL_ERROR, rc);
    EXPECT_SQLSTATE(SQL_HANDLE_STMT, stmt_, "HY010");
    SQLCloseCursor(stmt_);
}

// The exact numerics report SQL_C_NUMERIC, which is what tells a caller the
// value is a decimal rather than a string. mssql-python routes on this answer
// alone -- SQL_C_CHAR made it hand back `str` instead of `decimal.Decimal`
// (AB#47702). `money` and `smallmoney` are included because msodbcsql answers
// SQL_C_NUMERIC for them too, matching the SQL_DECIMAL it reports for a money
// column, and because they arrive as distinct TDS base types (MONEYN width 8
// and 4) that the driver maps separately.
//
// This compares against msodbcsql: the value is the whole point of the test.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantExactNumericsReportNumeric,
                  odbc_concurrency::kAllModes) {
    struct Case {
        const char* label;
        const char* expr;
    };
    const Case cases[] = {
        {"decimal", "CAST(999.99 AS DECIMAL(18, 4))"},
        {"numeric", "CAST(888.88 AS NUMERIC(10, 2))"},
        {"money", "CAST(12.34 AS MONEY)"},
        {"smallmoney", "CAST(12.34 AS SMALLMONEY)"},
        // No CAST: SQL Server stores a bare decimal literal as `numeric`.
        {"implicit numeric", "45.67"},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.label);
        ExecDirect(std::string("SELECT CAST(") + c.expr + " AS SQL_VARIANT) AS v");
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLCHAR probe = 0;
        SQLLEN indicator = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_NE(SQL_NULL_DATA, indicator);
        EXPECT_EQ(SQL_C_NUMERIC, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

        SQLCloseCursor(stmt_);
    }
}

// Reporting SQL_C_NUMERIC describes the value, not the delivery path: the
// character fetch that mssql-python actually performs after reading the
// attribute has to keep working, digits intact. Compared against msodbcsql,
// which renders the same padded form.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantDecimalStillDeliversAsCharacter,
                  odbc_concurrency::kAllModes) {
    ExecDirect("SELECT CAST(CAST(999.99 AS DECIMAL(18, 4)) AS SQL_VARIANT) AS v");
    ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

    SQLCHAR probe = 0;
    SQLLEN indicator = 0;
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                  SQL_HANDLE_STMT, stmt_);
    ASSERT_EQ(SQL_C_NUMERIC, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

    SQLCHAR text[64] = {0};
    ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_CHAR, text, sizeof(text), &indicator),
                  SQL_HANDLE_STMT, stmt_);
    EXPECT_STREQ("999.9900", reinterpret_cast<const char*>(text));

    SQLCloseCursor(stmt_);
}

// Every base type whose answer is measured to agree with msodbcsql, in one
// place. Spot-checking a couple of types is what let the exact-numeric answer
// (AB#47702) and the `tinyint` signedness answer both survive unnoticed.
//
// This list is hand-written, so it does not by itself stop a new base type from
// going unchecked. What does is `variant_c_type`'s match, which enumerates every
// `TdsDataType` instead of ending in a `_` arm: adding a type fails to compile
// until someone answers for it, and this table is where the answer gets pinned
// against msodbcsql.
//
// Temporal types are covered separately above because their expected values
// depend on the declared ODBC version.
ODBC_TEST_F_MODES(ColAttributeLiveTest, VariantBaseTypesMatchMsodbcsql,
                  odbc_concurrency::kAllModes) {
    struct Case {
        const char* label;
        const char* expr;
        SQLSMALLINT expected;
    };
    const Case cases[] = {
        {"bit", "CAST(1 AS BIT)", SQL_C_BIT},
        // Unsigned: tinyint is 0-255 on the server, so a signed answer would
        // make a caller read 200 as -56.
        {"tinyint", "CAST(200 AS TINYINT)", SQL_C_UTINYINT},
        {"smallint", "CAST(300 AS SMALLINT)", SQL_C_SSHORT},
        {"int", "CAST(42 AS INT)", SQL_C_SLONG},
        {"bigint", "CAST(42 AS BIGINT)", SQL_C_SBIGINT},
        {"real", "CAST(1.5 AS REAL)", SQL_C_FLOAT},
        {"float", "CAST(1.5 AS FLOAT)", SQL_C_DOUBLE},
        {"decimal", "CAST(1.5 AS DECIMAL(18, 4))", SQL_C_NUMERIC},
        {"numeric", "CAST(1.5 AS NUMERIC(10, 2))", SQL_C_NUMERIC},
        {"money", "CAST(1.5 AS MONEY)", SQL_C_NUMERIC},
        {"smallmoney", "CAST(1.5 AS SMALLMONEY)", SQL_C_NUMERIC},
        {"char", "CAST('ab' AS CHAR(2))", SQL_C_CHAR},
        {"varchar", "CAST('ab' AS VARCHAR(10))", SQL_C_CHAR},
        {"nchar", "CAST(N'ab' AS NCHAR(2))", SQL_C_WCHAR},
        {"nvarchar", "CAST(N'ab' AS NVARCHAR(10))", SQL_C_WCHAR},
        {"binary", "CAST(0x01 AS BINARY(1))", SQL_C_BINARY},
        {"varbinary", "CAST(0x01 AS VARBINARY(10))", SQL_C_BINARY},
        {"uniqueidentifier", "CAST(NEWID() AS UNIQUEIDENTIFIER)", SQL_C_GUID},
    };

    for (const Case& c : cases) {
        SCOPED_TRACE(c.label);
        ExecDirect(std::string("SELECT CAST(") + c.expr + " AS SQL_VARIANT) AS v");
        ASSERT_SQL_OK(SQLFetch(stmt_), SQL_HANDLE_STMT, stmt_);

        SQLCHAR probe = 0;
        SQLLEN indicator = 0;
        ASSERT_SQL_OK(SQLGetData(stmt_, 1, SQL_C_BINARY, &probe, 0, &indicator),
                      SQL_HANDLE_STMT, stmt_);
        ASSERT_NE(SQL_NULL_DATA, indicator);
        EXPECT_EQ(c.expected, NumericAttr(stmt_, 1, SQL_CA_SS_VARIANT_TYPE));

        SQLCloseCursor(stmt_);
    }
}
