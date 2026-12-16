// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

// A/B-mode probes for the ODBC perf lab (research branch only; see
// perf-lab/AB.md). Kept in its own header so the runners carry one-line hooks.

#pragma once

#ifdef _WIN32
#include <windows.h>
#else
#include <time.h>
#endif

#include <cstdlib>
#include <string>
#include <string_view>
#include <vector>

namespace mssql::odbc::bench::ab {

// Whole-process CPU, so the driver's runtime threads count too; Google
// Benchmark's cpu_time covers only the calling thread. Windows uses cycles
// because GetProcessTimes only advances at the ~15.6 ms scheduler tick. Linux
// reports milliseconds. The A/B analysis only uses ratios, so units never mix.
inline double process_cpu_now() {
#ifdef _WIN32
    ULONG64 cycles = 0;
    if (!QueryProcessCycleTime(GetCurrentProcess(), &cycles)) {
        return -1.0;
    }
    return static_cast<double>(cycles) / 1e6;
#else
    timespec now{};
    if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &now) != 0) {
        return -1.0;
    }
    return static_cast<double>(now.tv_sec) * 1e3 + static_cast<double>(now.tv_nsec) / 1e6;
#endif
}

// Accumulates process CPU over exactly the regions a runner adds to
// total_seconds. begin() is read before the wall clock starts and end() after it
// stops, so the probes stay out of the wall-time window.
class ProcessCpuWindow {
public:
    void begin() { start_ = process_cpu_now(); }

    void end() {
        const double now = process_cpu_now();
        if (start_ < 0.0 || now < start_) {
            valid_ = false;
        } else {
            total_ += now - start_;
        }
    }

    // Negative means unavailable; the counter is then not emitted.
    double total() const { return valid_ ? total_ : -1.0; }

private:
    double start_ = -1.0;
    double total_ = 0.0;
    bool valid_ = true;
};

// ODBC_BENCH_NAME_FILTER is a '+'-separated list of substrings of the base
// benchmark name. The A/B runner passes the same terms as --benchmark_filter, so
// an unselected workload is neither registered nor preflighted.
inline bool name_selected(std::string_view name) {
    static const std::vector<std::string> terms = [] {
        std::vector<std::string> parsed;
        std::string text;
#ifdef _WIN32
        char* value = nullptr;
        std::size_t length = 0;
        if (_dupenv_s(&value, &length, "ODBC_BENCH_NAME_FILTER") == 0 && value != nullptr) {
            text = value;
        }
        std::free(value);
#else
        const char* value = std::getenv("ODBC_BENCH_NAME_FILTER");
        text = value == nullptr ? "" : value;
#endif
        std::size_t start = 0;
        while (start <= text.size()) {
            std::size_t end = text.find('+', start);
            if (end == std::string::npos) {
                end = text.size();
            }
            if (end > start) {
                parsed.emplace_back(text.substr(start, end - start));
            }
            start = end + 1;
        }
        return parsed;
    }();
    if (terms.empty()) {
        return true;
    }
    for (const auto& term : terms) {
        if (name.find(term) != std::string_view::npos) {
            return true;
        }
    }
    return false;
}

}  // namespace mssql::odbc::bench::ab
