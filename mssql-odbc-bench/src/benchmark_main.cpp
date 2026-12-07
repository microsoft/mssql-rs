// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#include "odbc_bench.hpp"

#include <benchmark/benchmark.h>

#include <exception>
#include <iostream>
#include <memory>
#include <string>
#include <vector>

namespace {

using mssql::odbc::bench::RetrievalMetrics;
using mssql::odbc::bench::ServerCpuProbe;
using mssql::odbc::bench::WorkloadRunner;

// Publish wall-time-derived throughput alongside phase timings so the report can
// compare end-to-end cost while retaining enough context to diagnose a shift.
void set_counters(benchmark::State& state, const RetrievalMetrics& metrics) {
    state.counters["rows"] = static_cast<double>(metrics.rows);
    state.counters["cells"] = static_cast<double>(metrics.cells);
    state.counters["logical_bytes"] = static_cast<double>(metrics.logical_bytes);
    state.counters["rows_per_second"] =
        static_cast<double>(metrics.rows) / metrics.total_seconds;
    state.counters["cells_per_second"] =
        static_cast<double>(metrics.cells) / metrics.total_seconds;
    state.counters["logical_bytes_per_second"] =
        static_cast<double>(metrics.logical_bytes) / metrics.total_seconds;
    if (metrics.calls != 0) {
        // Batched small operations have no phase timestamps; per-call time is the
        // headline instead.
        state.counters["calls"] = static_cast<double>(metrics.calls);
        state.counters["us_per_call"] =
            metrics.total_seconds * 1e6 / static_cast<double>(metrics.calls);
    } else {
        state.counters["execute_ms"] = metrics.execute_seconds * 1000.0;
        if (metrics.metadata_bind_seconds >= 0.0) {
            state.counters["metadata_bind_ms"] = metrics.metadata_bind_seconds * 1000.0;
        }
        state.counters["fetch_ms"] = metrics.fetch_seconds * 1000.0;
    }
    if (metrics.execute_calls != 0) {
        state.counters["execute_calls"] = static_cast<double>(metrics.execute_calls);
    }
    if (metrics.connect_packet_size != 0) {
        state.counters["connect_packet_size"] = metrics.connect_packet_size;
    }
    // Zero for the bound modes. On the row-at-a-time workloads it is the number of
    // driver round trips the consumer's access pattern forced, which is the thing
    // that actually differs between drivers there.
    state.counters["get_data_calls"] = static_cast<double>(metrics.get_data_calls);
    state.SetItemsProcessed(static_cast<std::int64_t>(metrics.rows));
    state.SetBytesProcessed(static_cast<std::int64_t>(metrics.logical_bytes));
}

// Run one sample and publish its counters. `probe` brackets the sample outside
// its timed region.
template <typename Sample>
void measure(benchmark::State& state, ServerCpuProbe& probe, Sample&& sample) {
    const auto cpu_before = probe.read();
    const RetrievalMetrics metrics = sample();
    const auto cpu_after = probe.read();
    state.SetIterationTime(metrics.total_seconds);
    set_counters(state, metrics);
    if (cpu_before && cpu_after) {
        state.counters["server_cpu_seconds"] = cpu_after->worker_seconds - cpu_before->worker_seconds;
        if (cpu_before->process_seconds && cpu_after->process_seconds) {
            state.counters["server_process_cpu_seconds"] =
                *cpu_after->process_seconds - *cpu_before->process_seconds;
        }
    }
}

// Register a runner that owns its own timing; `execute()` is one sample.
template <typename Runner>
void register_runner(Runner* runner, std::string& benchmark_error, ServerCpuProbe& probe) {
    benchmark::RegisterBenchmark(
        runner->name(),
        [runner, &benchmark_error, &probe](benchmark::State& state) {
            if (!benchmark_error.empty()) {
                state.SkipWithError(benchmark_error.c_str());
                return;
            }
            try {
                for (auto _ : state) {
                    (void)_;
                    measure(state, probe, [runner] { return runner->execute(); });
                }
            } catch (const std::exception& error) {
                benchmark_error = error.what();
                state.SkipWithError(benchmark_error.c_str());
            }
        })
        ->Iterations(1)
        ->UseManualTime()
        ->Unit(benchmark::kMillisecond);
}

}  // namespace

// Register only the selected scenario after an untimed correctness preflight, then
// let Google Benchmark own repetition and raw JSON emission.
int main(int argc, char** argv) {
    if (argc == 2 && std::string(argv[1]) == "--odbc-list-workloads") {
        mssql::odbc::bench::print_workload_catalog(std::cout);
        return 0;
    }
    benchmark::Initialize(&argc, argv);
    if (benchmark::ReportUnrecognizedArguments(argc, argv)) {
        return 2;
    }

    try {
        const auto config = mssql::odbc::bench::Config::from_environment();
        mssql::odbc::bench::OdbcSession session(config);
        ServerCpuProbe probe(config);
        benchmark::AddCustomContext("odbc_driver", config.driver);
        benchmark::AddCustomContext("odbc_mars", config.mars_mode);
        benchmark::AddCustomContext("odbc_scenario", config.scenario);
        benchmark::AddCustomContext("odbc_packet_size", config.packet_size);
        benchmark::AddCustomContext("odbc_write_mode", config.write_mode);
        benchmark::AddCustomContext("odbc_calls_override", std::to_string(config.calls_override));
        std::vector<std::unique_ptr<WorkloadRunner>> runners;
        runners.reserve(mssql::odbc::bench::workloads().size());

        for (const auto& spec : mssql::odbc::bench::workloads()) {
            if (!config.scenario.empty() && config.scenario != spec.scenario) {
                continue;
            }
            auto runner = std::make_unique<WorkloadRunner>(session, spec);
            runner->preflight();
            runners.push_back(std::move(runner));
        }

        std::string benchmark_error;
        for (auto& runner : runners) {
            WorkloadRunner* const current = runner.get();
            benchmark::RegisterBenchmark(
                current->spec().benchmark_name,
                [current, &benchmark_error, &probe](benchmark::State& state) {
                    if (!benchmark_error.empty()) {
                        state.SkipWithError(benchmark_error.c_str());
                        return;
                    }
                    try {
                        for (auto _ : state) {
                            (void)_;
                            measure(state, probe, [current] { return current->retrieve(); });
                        }
                    } catch (const std::exception& error) {
                        benchmark_error = error.what();
                        state.SkipWithError(benchmark_error.c_str());
                    }
                })
                ->Iterations(1)
                ->UseManualTime()
                ->Unit(benchmark::kMillisecond);
        }

        std::unique_ptr<mssql::odbc::bench::ParameterArrayWriteRunner> write_runner;
        if (config.scenario.empty() || config.scenario == "write") {
            write_runner =
                std::make_unique<mssql::odbc::bench::ParameterArrayWriteRunner>(
                    session, config.write_mode);
            write_runner->preflight();
            register_runner(write_runner.get(), benchmark_error, probe);
        }

        std::vector<std::unique_ptr<mssql::odbc::bench::ExecuteManyWriteRunner>>
            execute_many_runners;
        if (config.scenario.empty() ||
            config.scenario == mssql::odbc::bench::kExecuteManyScenario) {
            for (const auto shape : {mssql::odbc::bench::ExecuteManyShape::c3,
                                     mssql::odbc::bench::ExecuteManyShape::c10}) {
                auto runner = std::make_unique<mssql::odbc::bench::ExecuteManyWriteRunner>(
                    session, shape);
                runner->preflight();
                register_runner(runner.get(), benchmark_error, probe);
                execute_many_runners.push_back(std::move(runner));
            }
        }

        std::vector<std::unique_ptr<mssql::odbc::bench::LatencyRunner>> latency_runners;
        if (config.scenario.empty() || config.scenario == "latency") {
            for (const auto& spec : mssql::odbc::bench::latency_workloads()) {
                auto runner = std::make_unique<mssql::odbc::bench::LatencyRunner>(
                    session, spec, config.calls_override);
                runner->preflight();
                register_runner(runner.get(), benchmark_error, probe);
                latency_runners.push_back(std::move(runner));
            }
        }

        std::vector<std::unique_ptr<mssql::odbc::bench::PyCursorRunner>> py_cursor_runners;
        for (const auto& spec : mssql::odbc::bench::py_cursor_workloads()) {
            if (!config.scenario.empty() && config.scenario != spec.scenario) {
                continue;
            }
            auto runner = std::make_unique<mssql::odbc::bench::PyCursorRunner>(
                session, spec, config.calls_override);
            runner->preflight();
            register_runner(runner.get(), benchmark_error, probe);
            py_cursor_runners.push_back(std::move(runner));
        }

        std::vector<std::unique_ptr<mssql::odbc::bench::OrmRunner>> orm_runners;
        for (const auto& spec : mssql::odbc::bench::orm_workloads()) {
            if (!config.scenario.empty() && config.scenario != spec.scenario) {
                continue;
            }
            auto runner = std::make_unique<mssql::odbc::bench::OrmRunner>(session, spec, config);
            runner->preflight();
            register_runner(runner.get(), benchmark_error, probe);
            orm_runners.push_back(std::move(runner));
        }

        mssql::odbc::bench::MarsOverlapRunner overlap(session);
        if (config.scenario == mssql::odbc::bench::kMarsOverlapScenario) {
            overlap.execute();  // untimed preflight
            register_runner(&overlap, benchmark_error, probe);
        }

        const auto count = benchmark::RunSpecifiedBenchmarks();
        benchmark::Shutdown();
        if (count == 0) {
            std::cerr << "No ODBC benchmarks matched the filter\n";
            return 1;
        }
        if (!benchmark_error.empty()) {
            std::cerr << "ODBC benchmark failed: " << benchmark_error << '\n';
            return 1;
        }
    } catch (const std::exception& error) {
        benchmark::Shutdown();
        std::cerr << "ODBC benchmark failed: " << error.what() << '\n';
        return 1;
    }

    return 0;
}
