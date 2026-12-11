// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

// Checks TimedServerCpu against scripted counter reads; needs no server.

#include "odbc_bench.hpp"

#include <cmath>
#include <cstddef>
#include <iostream>
#include <optional>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

namespace {

using mssql::odbc::bench::ServerCpu;
using mssql::odbc::bench::ServerCpuReader;
using mssql::odbc::bench::TimedServerCpu;

// Returns SQL Server's counters as scripted, one entry per read, and fails on a
// read the script does not expect.
class ScriptedCounters final : public ServerCpuReader {
public:
    explicit ScriptedCounters(std::vector<std::optional<ServerCpu>> reads)
        : reads_(std::move(reads)) {}

    std::optional<ServerCpu> read() override {
        if (next_ == reads_.size()) {
            throw std::logic_error("read beyond the script");
        }
        return reads_[next_++];
    }

    std::size_t reads() const {
        return next_;
    }

private:
    std::vector<std::optional<ServerCpu>> reads_;
    std::size_t next_ = 0;
};

ServerCpu at(double worker, std::optional<double> process) {
    ServerCpu cpu;
    cpu.worker_seconds = worker;
    cpu.process_seconds = process;
    return cpu;
}

int failures = 0;

void check(bool ok, const std::string& what) {
    if (!ok) {
        std::cerr << "FAILED: " << what << '\n';
        ++failures;
    }
}

bool close_to(double actual, double expected) {
    return std::fabs(actual - expected) < 1e-9;
}

// What a write sample looks like: its untimed TRUNCATE, commits and validation
// advance the counters between and around the timed windows.
void windows_leave_out_the_cpu_between_them() {
    ScriptedCounters counters({at(100.0, 1000.0), at(100.5, 1000.7), at(104.5, 1004.7),
                               at(104.75, 1005.0)});
    TimedServerCpu cpu(&counters);
    cpu.open();
    cpu.close();
    cpu.open();
    cpu.close();
    const auto total = cpu.total();
    check(total.has_value(), "two windows are measured");
    check(total && close_to(total->worker_seconds, 0.75), "worker CPU is the windows' 0.5 + 0.25 s");
    check(total && total->process_seconds && close_to(*total->process_seconds, 1.0),
          "process CPU is the windows' 0.7 + 0.3 s");
}

void a_read_without_the_process_counter_drops_it_for_the_sample() {
    ScriptedCounters counters(
        {at(10.0, 20.0), at(11.0, 21.0), at(12.0, std::nullopt), at(14.0, 23.0)});
    TimedServerCpu cpu(&counters);
    cpu.open();
    cpu.close();
    cpu.open();
    cpu.close();
    const auto total = cpu.total();
    check(total && close_to(total->worker_seconds, 3.0), "worker CPU survives a missing process counter");
    check(total && !total->process_seconds, "process CPU is dropped when one read lacks it");
}

void a_failed_read_leaves_the_sample_unmeasured_and_stops_reading() {
    ScriptedCounters counters({at(1.0, 2.0), std::nullopt});
    TimedServerCpu cpu(&counters);
    cpu.open();
    cpu.close();
    cpu.open();
    cpu.close();
    check(!cpu.total(), "a sample with a failed read reports no CPU");
    check(counters.reads() == 2, "no read follows a failed one");
}

void no_reader_or_no_window_measures_nothing() {
    TimedServerCpu unread(nullptr);
    unread.open();
    unread.close();
    check(!unread.total(), "without a reader there is no CPU");

    ScriptedCounters counters({});
    TimedServerCpu unopened(&counters);
    check(!unopened.total(), "without a window there is no CPU");
}

void an_open_window_has_no_total() {
    ScriptedCounters counters({at(1.0, 1.0), at(2.0, 2.0), at(3.0, 3.0)});
    TimedServerCpu cpu(&counters);
    cpu.open();
    cpu.close();
    cpu.open();
    check(!cpu.total(), "a sample whose last window is still open reports no CPU");
}

void windows_must_alternate() {
    ScriptedCounters counters({at(1.0, 1.0)});
    TimedServerCpu cpu(&counters);
    bool closed_unopened = false;
    try {
        cpu.close();
    } catch (const std::logic_error&) {
        closed_unopened = true;
    }
    check(closed_unopened, "closing a window that is not open throws");
    cpu.open();
    bool opened_twice = false;
    try {
        cpu.open();
    } catch (const std::logic_error&) {
        opened_twice = true;
    }
    check(opened_twice, "opening a window twice throws");
}

std::string refusal(const char* what) {
    try {
        TimedServerCpu::require_closed(what);
    } catch (const std::logic_error& error) {
        return error.what();
    }
    return {};
}

// A runner's untimed TRUNCATE, commits and checks call require_closed, so one
// moved inside a window fails the sample instead of adding its CPU to the share.
void untimed_requests_are_refused_inside_a_window() {
    check(refusal("a commit").empty(), "an untimed request runs outside every window");
    TimedServerCpu cpu(nullptr);
    cpu.open();
    check(refusal("a commit") == "a commit ran inside a SQL Server CPU window",
          "an untimed request is refused inside a window, even one that measures nothing");
    cpu.close();
    check(refusal("a commit").empty(), "an untimed request runs once the window closes");
}

void a_window_left_open_by_a_failed_sample_stops_guarding() {
    {
        TimedServerCpu cpu(nullptr);
        cpu.open();
    }
    check(refusal("a commit").empty(), "a window destroyed while open no longer refuses requests");
}

}  // namespace

int main() {
    windows_leave_out_the_cpu_between_them();
    a_read_without_the_process_counter_drops_it_for_the_sample();
    a_failed_read_leaves_the_sample_unmeasured_and_stops_reading();
    no_reader_or_no_window_measures_nothing();
    an_open_window_has_no_total();
    windows_must_alternate();
    untimed_requests_are_refused_inside_a_window();
    a_window_left_open_by_a_failed_sample_stops_guarding();
    if (failures != 0) {
        std::cerr << failures << " check(s) failed\n";
        return 1;
    }
    std::cout << "TimedServerCpu: all checks passed\n";
    return 0;
}
