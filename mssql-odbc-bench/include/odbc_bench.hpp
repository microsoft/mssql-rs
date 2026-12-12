// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#pragma once

#ifdef _WIN32
#include <windows.h>
#endif

#include <sql.h>
#include <sqlext.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <ostream>
#include <string>

namespace mssql::odbc::bench {

/// Row-array sizes the bound workloads exercise.
///
/// These are not round numbers picked for symmetry: each one is a cadence the
/// only supported consumer actually produces. `mssql-python`'s `Cursor.arraysize`
/// defaults to 1, so an unconfigured `fetchmany()` binds a one-row rowset;
/// applications that raise it land in the tens; and `fetchall()` caps its
/// computed batch at 1000 rows (`FetchAll_wrap` in `ddbc_bindings.cpp`). The
/// harness previously hard-coded 1024, which is a size no consumer asks for.
inline constexpr std::size_t kFetchManyDefaultRowset = 1;
inline constexpr std::size_t kFetchManyCadenceRowset = 64;
inline constexpr std::size_t kFetchAllRowset = 1000;

/// Largest rowset any workload binds, used to size the shared row buffers.
inline constexpr std::size_t kMaxRowsetSize = kFetchAllRowset;

/// Buffer size `mssql-python` hands to every `SQLGetData` LOB continuation call
/// (`DAE_CHUNK_SIZE`). Matching it is what makes the chunked workload measure
/// the same number of driver round trips the consumer would cause.
inline constexpr std::size_t kLobChunkBytes = 8192;

/// Connection and workload selection shared by the admin and timed executables.
///
/// Keeping this environment-driven lets the same binaries compare three drivers
/// without recompilation while the runner controls every connection attribute.
struct Config {
    std::string driver;
    std::string server;
    std::string database;
    std::string uid;
    std::string pwd;
    std::string trust_certificate;
    std::string encrypt;
    std::string packet_size;
    std::string packet_size_keyword;
    std::string scenario;
    std::string write_mode;
    // Only the pinned pre-MARS driver uses legacy-default (no keyword or getter).
    std::string mars_mode;
    /// Operations per `latency`, `params`, `lobwrite`, and `cursorfetch` sample;
    /// 0 keeps the catalog size.
    std::size_t calls_override = 0;

    /// Read and validate the cross-platform perf-lab environment contract.
    static Config from_environment();

    /// Build a braced ODBC string so credentials and names remain single values.
    std::string connection_string(bool include_packet_size = true) const;
};

/// Column families a benchmark table can be built from.
///
/// The shape decides schema generation, the deterministic value generator, and
/// the preflight validator together, so a table can never be filled by one rule
/// and checked by another.
enum class TableShape {
    /// Repeated fixed-width `NOT NULL` pattern; every value is inline and
    /// bindable, so it isolates conversion and rowset cost from length handling.
    fixed_pattern,
    /// Nullable inline `VARCHAR`/`NVARCHAR` with realistic length variation.
    /// Deliberately holds no `MAX` column: inline variable width and PLP are
    /// different driver paths and are measured separately.
    variable_width,
    /// `NVARCHAR(MAX)`/`VARCHAR(MAX)` values large enough that one value cannot
    /// be delivered in a single 8192-byte `SQLGetData` call.
    lob_max,
    /// The fixed pattern plus one small `NVARCHAR(MAX)` column. One MAX column
    /// is enough to make `mssql-python` abandon bound fetching for the *whole*
    /// result, so this measures the dispatch, not the LOB payload.
    mixed_lob,
    /// `sql_variant` columns, which require the zero-length `SQL_C_BINARY` probe
    /// plus `SQLColAttribute(SQL_CA_SS_VARIANT_TYPE)` before any value is read.
    sql_variant,
};

/// How a workload consumes its result set.
enum class AccessMode {
    /// Bind once, then `SQLFetchScroll` until `SQL_NO_DATA`. This is the
    /// steady-state block-fetch path.
    bound_drain,
    /// Rebind, fetch one rowset, reset the row-array size, and unbind — once per
    /// rowset. This is exactly what `mssql-python`'s `fetchmany()` does on every
    /// call, and at `arraysize = 1` the bind/unbind pair dominates the cost.
    bound_bind_cycle,
    /// `SQLFetch` with a one-row rowset and `SQLGetData` per column, which is the
    /// path a LOB or `sql_variant` column forces the entire result onto.
    row_wise_get_data,
};

/// One deterministic table: the setup executable creates exactly this catalog.
struct TableSpec {
    const char* table_name;
    TableShape shape;
    std::uint64_t row_count;
    /// Repeats of the 15-column fixed pattern; ignored by the other shapes.
    std::size_t pattern_repetitions;

    /// Return the exact projected width used to size buffers and verify metadata.
    std::size_t column_count() const;

    /// Zero-based index of the `INT` column carrying the row identity, which the
    /// preflight coverage check reads.
    std::size_t row_id_column() const;

    /// Driver-independent payload volume for one full retrieval, derived from the
    /// same generator formulas that fill the table. Computing it up front keeps
    /// per-cell accounting out of the timed loop for the variable-length shapes.
    std::uint64_t logical_bytes_total() const;
};

/// Defines one stable measurement whose name is also the comparison key.
///
/// The name encodes table shape, row count, column count, and access shape, so a
/// benchmark id stays meaningful in a report that no longer has the catalog next
/// to it — and stays identical across the candidate, baseline, and Microsoft legs.
struct WorkloadSpec {
    const char* benchmark_name;
    const char* scenario;
    const TableSpec* table;
    AccessMode access;
    /// Row-array size for the bound modes; always 1 for `row_wise_get_data`.
    std::size_t rowset_size;
};

/// Number of distinct tables the admin executable creates.
inline constexpr std::size_t kTableCount = 8;

/// Number of measured workloads in the catalog.
inline constexpr std::size_t kWorkloadCount = 13;

/// Return the fixed table catalog used by setup, cleanup, and validation.
const std::array<TableSpec, kTableCount>& tables();

/// Return the fixed workload catalog used by validation and measurement.
const std::array<WorkloadSpec, kWorkloadCount>& workloads();

/// A small unprepared call whose cost is per-call driver overhead rather than
/// payload: `SQLExecDirectW` of `SELECT 1`, `SQLFetch`, `SQLCloseCursor`.
///
/// A sample is a fixed batch of complete call cycles on one held connection, so
/// microsecond-scale differences accumulate into a wall time the comparator's
/// ratios can resolve.
struct LatencySpec {
    const char* benchmark_name;
    /// Statement length in UTF-16 units. 0 sends plain `SELECT 1`; a larger value
    /// pads it with a trailing block comment to exactly this length.
    std::size_t text_chars;
    std::size_t calls_per_sample;
};

inline constexpr std::size_t kLatencyWorkloadCount = 2;

/// Return the fixed small-call latency catalog (scenario `latency`).
const std::array<LatencySpec, kLatencyWorkloadCount>& latency_workloads();

/// `mssql-python` `performance/` workloads replayed as ODBC call sequences.
enum class PyCursorWorkload {
    /// `query_scalar`: `SELECT CAST(? AS INT)` with a new `int` per call.
    query_scalar,
    /// `param_count_int_N`: N `int` markers in one `VALUES` aggregate.
    param_count_int,
    /// `param_count_nvarchar_100`: 20-character ASCII `str` markers.
    param_count_nvarchar,
    /// `param_types_mixed_10`: ten Python types bound and selected back.
    param_types_mixed,
    /// `insert_lob_varbinary_*`: one `bytes` value streamed with `SQLPutData`.
    insert_lob_varbinary,
    /// `insert_lob_nvarchar_*`: one ASCII `str` value streamed with `SQLPutData`.
    insert_lob_nvarchar,
    /// `fetchmany_mixed_1000_batch100`.
    fetchmany_mixed,
};

/// One `mssql-python` benchmark workload and the ODBC calls its sample repeats.
struct PyCursorSpec {
    const char* benchmark_name;
    /// `params`, `lobwrite`, or `cursorfetch`.
    const char* scenario;
    /// The `mssql-python` `performance/` workload this replays.
    const char* python_name;
    PyCursorWorkload kind;
    /// Parameter count, or streamed payload bytes for the LOB inserts.
    std::size_t size;
    /// `cursor.execute` (plus fetch) operations per sample.
    std::size_t operations_per_sample;
};

inline constexpr std::size_t kPyCursorWorkloadCount = 8;

/// Return the fixed `params`/`lobwrite`/`cursorfetch` catalog.
const std::array<PyCursorSpec, kPyCursorWorkloadCount>& py_cursor_workloads();

/// One SQLAlchemy 2.1 (`mssql+mssqlpython`) or Django (`mssql-django`,
/// `python_driver="mssql_python"`) operation, as the ODBC calls mssql-python 1.18
/// makes for it.
enum class OrmWorkload {
    /// Pool checkout, `SELECT 1` scalar, reset-on-return rollback on a
    /// manual-commit connection.
    sqlalchemy_checkout_select1,
    /// `Model.objects.get(pk=...)` on an autocommit connection: prepare per
    /// execute and the release of the prepared handle on cursor close.
    django_get_by_pk,
    /// `mssql_python.connect()` and `close()` with `pooling(enabled=False)`, on a
    /// new connection handle.
    connect_close,
};

struct OrmSpec {
    const char* benchmark_name;
    /// `orm` or `connect`.
    const char* scenario;
    OrmWorkload kind;
    /// Framework operations per sample.
    std::size_t operations_per_sample;
};

inline constexpr std::size_t kOrmWorkloadCount = 3;

/// Return the fixed `orm`/`connect` catalog.
const std::array<OrmSpec, kOrmWorkloadCount>& orm_workloads();

/// Owns one ODBC handle chain so every workload uses the same connection lifecycle.
class OdbcSession {
public:
    /// Connect using ODBC 3.8 and allocate the reusable statement handle.
    explicit OdbcSession(const Config& config);
    ~OdbcSession();

    OdbcSession(const OdbcSession&) = delete;
    OdbcSession& operator=(const OdbcSession&) = delete;

    /// Environment handle for runners that allocate their own connections.
    SQLHENV environment() const;

    /// Connection handle for runners that allocate and free their own statements.
    SQLHDBC connection() const;

    /// Expose the statement only to the runner that controls its complete lifecycle.
    SQLHSTMT statement() const;

    /// Separate statement used for setup and validation outside timed regions.
    SQLHSTMT admin_statement() const;

    /// Execute setup/cleanup SQL and drain every result before reusing the statement.
    void execute_non_query(const std::string& sql);

    /// Select explicit transaction mode for write workloads.
    void set_autocommit(bool enabled);

    /// Commit the current transaction.
    void commit();

    /// Roll back the current transaction without throwing during error cleanup.
    void rollback_noexcept() noexcept;

    /// Verify setup row counts through the same driver path used by the benchmark.
    std::uint64_t query_count(const std::string& qualified_table);

private:
    /// Release child-before-parent and remain safe during partial construction.
    void release() noexcept;

    SQLHENV env_ = SQL_NULL_HENV;
    SQLHDBC dbc_ = SQL_NULL_HDBC;
    SQLHSTMT stmt_ = SQL_NULL_HSTMT;
    SQLHSTMT admin_stmt_ = SQL_NULL_HSTMT;
};

/// SQL Server's CPU since it started.
struct ServerCpu {
    /// Used by the workers of its schedulers, to the millisecond.
    double worker_seconds = 0;
    /// Used by every thread of its process, in user and kernel mode, when SQL
    /// Server reports it. It includes the socket I/O the schedulers do not count,
    /// but advances in clock ticks (15.6 ms on Windows), so it describes only
    /// samples far longer than that.
    std::optional<double> process_seconds;
};

/// Reads SQL Server's CPU counters.
class ServerCpuReader {
public:
    virtual ~ServerCpuReader() = default;
    virtual std::optional<ServerCpu> read() = 0;
};

/// SQL Server's CPU, read from a second connection so the measured one runs
/// nothing extra. It counts all of SQL Server, so it describes the benchmark
/// only where nothing else runs there, as on the perf hosts.
///
/// Evidence for the MARS gate policy (`perf-lab/mars-gate-policy.md`); no verdict
/// depends on it. It measures nothing without `VIEW SERVER STATE`, and stops
/// measuring after any failed read rather than failing the benchmark.
class ServerCpuProbe final : public ServerCpuReader {
public:
    explicit ServerCpuProbe(const Config& config);
    ~ServerCpuProbe() override;

    ServerCpuProbe(const ServerCpuProbe&) = delete;
    ServerCpuProbe& operator=(const ServerCpuProbe&) = delete;

    std::optional<ServerCpu> read() override;

private:
    std::unique_ptr<OdbcSession> monitor_;
};

/// SQL Server's CPU over the intervals a sample times. A runner opens and closes
/// it where it reads its clock, so the CPU of its untimed setup, cleanup and
/// checks, such as a write's TRUNCATE, commits and validation query, stays out of
/// a share the gate divides by the timed seconds.
class TimedServerCpu {
public:
    /// Measures nothing without a reader.
    explicit TimedServerCpu(ServerCpuReader* reader) noexcept : reader_(reader) {}
    ~TimedServerCpu();

    TimedServerCpu(const TimedServerCpu&) = delete;
    TimedServerCpu& operator=(const TimedServerCpu&) = delete;

    void open();
    void close();

    /// The windows' summed CPU; empty without a reader or a closed window, or
    /// after any failed read. The process counter is kept only if every read
    /// reported it.
    std::optional<ServerCpu> total() const;

    /// Throws while a window is open on this thread: `what` is a request the
    /// sample does not time, so its CPU must stay out of every window.
    static void require_closed(const char* what);

private:
    ServerCpuReader* reader_;
    std::optional<ServerCpu> opened_at_;
    bool open_ = false;
    bool failed_ = false;
    bool process_ = true;
    std::size_t windows_ = 0;
    ServerCpu sum_;
};

/// Recreate deterministic tables and verify their row counts before timing begins.
void setup_benchmark_tables(OdbcSession& session);

/// Remove benchmark-owned tables so shared perf databases do not accumulate state.
void cleanup_benchmark_tables(OdbcSession& session);

/// Print the exact DDL, generator, and projection SQL for the whole catalog.
///
/// This needs no connection, so the generated T-SQL can be reviewed or replayed
/// against a server without provisioning the perf lab first — which is the only
/// way to check the generators offline, since they are assembled in C++.
void print_benchmark_sql(std::ostream& output);

/// Emit scenario and stable workload id, tab-separated, without connecting.
void print_workload_catalog(std::ostream& output);

/// Separates the end-to-end timing boundary from diagnostic phase timings.
///
/// Regression decisions use total_seconds; phase values help explain a change.
struct RetrievalMetrics {
    std::uint64_t rows = 0;
    std::uint64_t cells = 0;
    std::uint64_t logical_bytes = 0;
    /// `SQLGetData` calls issued, including LOB continuations and variant probes.
    /// Zero for the bound modes, where the driver moves whole rowsets instead.
    std::uint64_t get_data_calls = 0;
    double total_seconds = 0.0;
    double execute_seconds = 0.0;
    /// Time between execute and the start of fetching. Negative when the workload
    /// has no one-time metadata phase (`bind_cycle_*` re-describes and re-binds
    /// inside the fetch loop), in which case no counter is emitted.
    double metadata_bind_seconds = 0.0;
    double fetch_seconds = 0.0;
    /// Number of SQLExecute calls used to submit a write workload.
    std::uint64_t execute_calls = 0;
    /// Operations in a `LatencyRunner` or `PyCursorRunner` sample, which record no
    /// phase timestamps; zero for every other workload.
    std::uint64_t calls = 0;
    /// Actual login packet size of the short-lived HDBCs in the connect workload.
    SQLUINTEGER connect_packet_size = 0;
    /// SQL Server's CPU over the timed intervals, when a reader measured it.
    std::optional<ServerCpu> server_cpu;
};

inline constexpr char kMarsOverlapScenario[] = "mars_overlap";

class MarsOverlapRunner {
public:
    explicit MarsOverlapRunner(OdbcSession& session) : session_(session) {}
    static const char* name();
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    OdbcSession& session_;
};

/// Drives one workload and validates that the timed work stays correct.
class WorkloadRunner {
public:
    /// Materialize the workload's column descriptors and row-array buffers.
    WorkloadRunner(OdbcSession& session, const WorkloadSpec& spec);
    ~WorkloadRunner();

    WorkloadRunner(const WorkloadRunner&) = delete;
    WorkloadRunner& operator=(const WorkloadRunner&) = delete;

    /// Return the catalog entry used as the stable Google Benchmark identity.
    const WorkloadSpec& spec() const;

    /// Exercise a full untimed fetch and validate rowsets, indicators, and values.
    void preflight();

    /// Measure execution through complete result consumption with validation
    /// disabled, and SQL Server's CPU over that interval when `cpu` is set.
    RetrievalMetrics retrieve(ServerCpuReader* cpu);

private:
    /// Hide ODBC headers and mutable fetch state from benchmark registration code.
    class Impl;
    std::unique_ptr<Impl> impl_;
};

/// Runs the 2,000-row, three-column executemany write workload.
///
/// Parameter-array mode is used by the candidate and Microsoft reference.
/// Sequential mode gives the pinned Rust baseline an honest comparison even
/// when that commit rejects `SQL_ATTR_PARAMSET_SIZE > 1`.
class ParameterArrayWriteRunner {
public:
    explicit ParameterArrayWriteRunner(OdbcSession& session, std::string mode);
    ~ParameterArrayWriteRunner();

    ParameterArrayWriteRunner(const ParameterArrayWriteRunner&) = delete;
    ParameterArrayWriteRunner& operator=(const ParameterArrayWriteRunner&) = delete;

    const char* name() const;
    void preflight();
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    class Impl;
    std::unique_ptr<Impl> impl_;
};

/// Scenario filter value for the `mssql-python`-shaped executemany workloads.
inline constexpr char kExecuteManyScenario[] = "pywrite";

/// Column sets of the `pywrite` scenario.
enum class ExecuteManyShape {
    /// SMALLINT id, ASCII name, naive datetime.
    c3,
    /// Three integer widths, three ASCII strings, two datetimes, two Decimals.
    c10,
};

/// Replays one `mssql-python` `Cursor.executemany` call on a 1,000-row batch.
///
/// The existing `write` workload binds INT/NVARCHAR/BIGINT, which is not what
/// `mssql-python` sends: its Python-side type detection narrows integers to the
/// smallest fitting type and binds ASCII `str` and money-range `Decimal` as
/// `SQL_C_CHAR`/`SQL_VARCHAR`. This scenario ignores `ODBC_BENCH_WRITE_MODE`, so
/// every leg, including the pinned baseline, runs the same parameter-array call
/// sequence.
class ExecuteManyWriteRunner {
public:
    ExecuteManyWriteRunner(OdbcSession& session, ExecuteManyShape shape);
    ~ExecuteManyWriteRunner();

    ExecuteManyWriteRunner(const ExecuteManyWriteRunner&) = delete;
    ExecuteManyWriteRunner& operator=(const ExecuteManyWriteRunner&) = delete;

    const char* name() const;
    void preflight();
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    class Impl;
    std::unique_ptr<Impl> impl_;
};

/// Runs one small-call latency workload on its own statement handle.
///
/// Statement text goes through the W entry points on every platform, matching
/// `mssql-python`, even where the rest of the harness is built narrow (Linux).
class LatencyRunner {
public:
    /// `calls_override` replaces the catalog batch size when non-zero.
    LatencyRunner(OdbcSession& session, const LatencySpec& spec,
                  std::size_t calls_override);
    ~LatencyRunner();

    LatencyRunner(const LatencyRunner&) = delete;
    LatencyRunner& operator=(const LatencyRunner&) = delete;

    const char* name() const;

    /// Check the result shape once, then run an untimed, validated warm-up batch.
    void preflight();

    /// Time one batch; every call still checks its fetched value.
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    class Impl;
    std::unique_ptr<Impl> impl_;
};

/// Replays `mssql-python` `Cursor.execute`/`fetchone`/`fetchmany` on one
/// statement handle with the ODBC calls, entry points, and binding rules of
/// `cursor.py` and `ddbc_bindings.cpp`. Python-side conversion is not measured.
class PyCursorRunner {
public:
    /// `operations_override` replaces the catalog sample size when non-zero.
    PyCursorRunner(OdbcSession& session, const PyCursorSpec& spec,
                   std::size_t operations_override);
    ~PyCursorRunner();

    PyCursorRunner(const PyCursorRunner&) = delete;
    PyCursorRunner& operator=(const PyCursorRunner&) = delete;

    const char* name() const;

    /// Create the workload's temporary table, if any, then run validated warm-up
    /// operations.
    void preflight();

    /// Time one sample of `operations_per_sample` validated operations.
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    class Impl;
    std::unique_ptr<Impl> impl_;
};

/// Replays SQLAlchemy and Django operations as mssql-python issues them: a new
/// statement handle per `cursor()`, prepare per parameterized execute, rowset
/// `fetchmany`, and the transaction end of the framework.
class OrmRunner {
public:
    /// `config` supplies the operation override and, for `connect_close`, the
    /// connection string.
    OrmRunner(OdbcSession& session, const OrmSpec& spec, const Config& config);
    ~OrmRunner();

    OrmRunner(const OrmRunner&) = delete;
    OrmRunner& operator=(const OrmRunner&) = delete;

    const char* name() const;

    /// Create the workload's temporary table, if any, then run validated warm-up
    /// operations.
    void preflight();

    /// Time one sample of `operations_per_sample` validated operations.
    RetrievalMetrics execute(ServerCpuReader* cpu);

private:
    class Impl;
    std::unique_ptr<Impl> impl_;
};

}  // namespace mssql::odbc::bench
