// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SQL Server's own CPU while a workload runs, which the MARS ON/OFF gate's
//! allowances are derived from (`perf-lab/mars-gate-policy.md`). The counters
//! and query are the ODBC harness's (`kServerCpuQuery` in
//! `mssql-odbc-bench/src/odbc_bench.cpp`), so both gates measure the same CPU.

use std::env;
use std::time::{Duration, Instant};

use mssql_tds::connection::tds_client::{ResultSet, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::datatypes::column_values::ColumnValues;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use crate::{bench_env, create_context};

const QUERY: &str = "SELECT (SELECT CAST(COALESCE(SUM(CAST(total_cpu_usage_ms AS bigint)), 0) AS bigint) \
                     FROM sys.dm_os_schedulers WHERE status = N'VISIBLE ONLINE'), \
                     CAST(process_user_time_ms + process_kernel_time_ms AS bigint) FROM sys.dm_os_sys_info";
/// The process counter advances in 15.6 ms clock ticks on Windows.
const MIN_DURATION: Duration = Duration::from_secs(2);
const MIN_ITERATIONS: u64 = 3;

/// Whole milliseconds of CPU since SQL Server started, 0 where it reports none
/// (Express and LocalDB report no scheduler CPU).
#[derive(Clone, Copy, Debug)]
pub struct Counters {
    /// Its schedulers' workers' (`sys.dm_os_schedulers`): statement execution.
    pub workers_ms: i64,
    /// Every thread's of its process, user and kernel (`sys.dm_os_sys_info`),
    /// which includes the socket I/O the schedulers do not count.
    pub process_ms: i64,
}

/// Reads SQL Server's CPU counters on `client`'s connection.
pub async fn counters(client: &mut TdsClient) -> Result<Counters, String> {
    client
        .execute(QUERY.to_owned(), ())
        .await
        .map_err(|e| e.to_string())?;
    let row = client.next_row().await.map_err(|e| e.to_string())?;
    client.close_query().await.map_err(|e| e.to_string())?;
    match row.as_deref() {
        Some(
            &[
                ColumnValues::BigInt(workers_ms),
                ColumnValues::BigInt(process_ms),
            ],
        ) => Ok(Counters {
            workers_ms,
            process_ms,
        }),
        other => Err(format!("unexpected CPU counters {other:?}")),
    }
}

/// Only `native-perf pairs full` asks for SQL Server's CPU.
fn requested() -> bool {
    env::args_os().any(|arg| arg == "--bench") && env::var("BENCH_SERVER_CPU").as_deref() == Ok("1")
}

/// This process's CPU on every thread, user and kernel. Windows advances its
/// process times in clock ticks (15.6 ms), so there it also counts the cycles
/// the process's threads ran, which do not wait for a tick.
#[derive(Clone, Copy, Debug)]
pub struct ClientCpu {
    pub seconds: f64,
    pub cycles: Option<u64>,
}

#[cfg(windows)]
pub fn client_cpu() -> Option<ClientCpu> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    let mut cycles = 0u64;
    // SAFETY: the current process's pseudo-handle needs no closing, and each
    // pointer is to a local that the call only writes.
    let (times, counted) = unsafe {
        let process = GetCurrentProcess();
        (
            GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user),
            QueryProcessCycleTime(process, &mut cycles),
        )
    };
    if times == 0 || counted == 0 {
        return None;
    }
    // FILETIME counts 100 ns intervals.
    let intervals = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Some(ClientCpu {
        seconds: (intervals(kernel) + intervals(user)) as f64 / 1e7,
        cycles: Some(cycles),
    })
}

#[cfg(unix)]
pub fn client_cpu() -> Option<ClientCpu> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the call only writes the local timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut now) } != 0 {
        return None;
    }
    Some(ClientCpu {
        seconds: now.tv_sec as f64 + now.tv_nsec as f64 / 1e9,
        cycles: None,
    })
}

/// The cycles the calling thread has run, where the platform counts cycles.
#[cfg(windows)]
fn thread_cycles() -> Option<u64> {
    use windows_sys::Win32::System::Threading::GetCurrentThread;
    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let mut cycles = 0u64;
    // SAFETY: the current thread's pseudo-handle needs no closing, and the
    // call only writes the local.
    (unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) } != 0).then_some(cycles)
}

#[cfg(unix)]
fn thread_cycles() -> Option<u64> {
    None
}

/// A pass's iterations, their own wall time, and the cycles the calling
/// thread spent building their inputs, where the platform counts cycles.
struct Pass {
    iterations: u64,
    wall: Duration,
    setup_cycles: Option<u64>,
}

/// Runs `routine` on a fresh `setup()` input until it has run at least
/// `min_iterations` times and for `min_duration` of its own wall time.
fn run_pass<T>(
    min_iterations: u64,
    min_duration: Duration,
    mut setup: impl FnMut() -> T,
    mut routine: impl FnMut(T),
) -> Pass {
    let mut pass = Pass {
        iterations: 0,
        wall: Duration::ZERO,
        setup_cycles: Some(0),
    };
    while pass.iterations < min_iterations || pass.wall < min_duration {
        let before = thread_cycles();
        let input = setup();
        pass.setup_cycles = match (pass.setup_cycles, before, thread_cycles()) {
            (Some(total), Some(before), Some(after)) => Some(total + (after - before)),
            _ => None,
        };
        let start = Instant::now();
        routine(input);
        pass.wall += start.elapsed();
        pass.iterations += 1;
    }
    pass
}

/// The cycles this process ran over a pass outside its setup, where the
/// platform counts cycles. `native-perf` divides them by MARS off's own
/// cycles, which a setup would dilute. It divides seconds by MARS off's wall
/// time instead, where the setup both modes run alike cancels, so seconds span
/// the whole pass and keep the driver's tasks that run on between iterations.
fn client_cycles(
    before: ClientCpu,
    after: ClientCpu,
    setup: Option<u64>,
) -> Result<Option<u64>, &'static str> {
    let (Some(before), Some(after)) = (before.cycles, after.cycles) else {
        return Ok(None);
    };
    let setup = setup.ok_or("its setup's cycles were not counted")?;
    (after - before)
        .checked_sub(setup)
        .map(Some)
        .ok_or("its setup ran more cycles than the pass")
}

/// Runs `routine` on a fresh `setup()` input until it has run at least
/// `MIN_ITERATIONS` times and for `MIN_DURATION`, and records by `id`, in
/// `server-cpu-mars_<off|on>.json`, those iterations, their own wall time, the
/// CPU each of SQL Server's counters advanced meanwhile, and the client's own
/// CPU over the pass, which `native-perf` reports but does not gate. A monitor
/// connection with MARS off reads SQL Server's counters before and after, so it
/// shares none of the measured connection's MARS machinery.
///
/// Call it only for a benchmark Criterion measured, as for
/// [`record_allocations`](crate::alloc::record_allocations). A counter SQL
/// Server does not report is left out, and `native-perf` reports its share as
/// not measured. A `setup` must send nothing to SQL Server: its CPU lands in the
/// pass's counters, which `native-perf` divides by the routines' own wall time.
pub fn record_server_cpu<T>(
    rt: &Runtime,
    id: &str,
    setup: impl FnMut() -> T,
    routine: impl FnMut(T),
) {
    if !requested() {
        return;
    }
    let mut monitor = rt
        .block_on(connect_monitor())
        .map_err(|error| eprintln!("{id}: SQL Server CPU not measured: {error}"))
        .ok();
    let cpu = measure(
        rt,
        id,
        monitor.as_mut(),
        MIN_ITERATIONS,
        MIN_DURATION,
        setup,
        routine,
    );
    if let Some(mut monitor) = monitor
        && let Err(error) = rt.block_on(monitor.close_connection())
    {
        eprintln!("{id}: closing the CPU monitor failed: {error}");
    }
    if let Some(cpu) = cpu {
        crate::record("server-cpu", id, cpu);
    }
}

/// One pass's record: SQL Server's counters where `monitor` reads them, and
/// the client's. `None` when it measured neither.
fn measure<T>(
    rt: &Runtime,
    id: &str,
    mut monitor: Option<&mut TdsClient>,
    min_iterations: u64,
    min_duration: Duration,
    setup: impl FnMut() -> T,
    routine: impl FnMut(T),
) -> Option<Value> {
    let before = monitor.as_deref_mut().map(|m| rt.block_on(counters(m)));
    let client_before = client_cpu();
    let pass = run_pass(min_iterations, min_duration, setup, routine);
    let client_after = client_cpu();
    let after = monitor.map(|m| rt.block_on(counters(m)));
    let mut cpu = json!({"iterations": pass.iterations, "wall_seconds": pass.wall.as_secs_f64()});
    let mut measured = false;
    match (before, after) {
        (Some(Ok(before)), Some(Ok(after))) => {
            for (counter, before, after) in [
                ("server_cpu_seconds", before.workers_ms, after.workers_ms),
                (
                    "server_process_cpu_seconds",
                    before.process_ms,
                    after.process_ms,
                ),
            ] {
                if before > 0 && after > 0 {
                    cpu[counter] = json!((after - before) as f64 / 1000.0);
                    measured = true;
                } else {
                    eprintln!("{id}: {counter} not measured: SQL Server reports none");
                }
            }
        }
        (Some(Err(error)), _) | (_, Some(Err(error))) => {
            eprintln!("{id}: SQL Server CPU not measured: {error}");
        }
        _ => {}
    }
    match (client_before, client_after) {
        (Some(before), Some(after)) => {
            cpu["client_cpu_seconds"] = json!(after.seconds - before.seconds);
            match client_cycles(before, after, pass.setup_cycles) {
                Ok(Some(cycles)) => cpu["client_cpu_cycles"] = json!(cycles),
                Ok(None) => {}
                Err(error) => eprintln!("{id}: client cycles not measured: {error}"),
            }
            measured = true;
        }
        _ => eprintln!("{id}: client CPU not measured"),
    }
    measured.then_some(cpu)
}

async fn connect_monitor() -> Result<TdsClient, String> {
    let env = bench_env().ok_or("missing connection settings")?;
    let mut context = create_context();
    context.mars_enabled = false;
    TdsConnectionProvider {}
        .create_client(context, &env.datasource(), None)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{ClientCpu, client_cpu, client_cycles};
    use std::hint::black_box;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    // nextest runs each test in a process of its own, so no other test's work
    // reaches this process's counters.

    fn spin(rounds: u64) {
        let mut x = 0u64;
        for i in 0..rounds {
            x = black_box(x.wrapping_mul(31).wrapping_add(i));
        }
    }

    #[test]
    fn client_cpu_counts_every_thread_of_this_process_and_no_wait() {
        let start = client_cpu().expect("client CPU");
        let (worked_tx, worked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        // Only a counter of the whole process sees work on another thread while
        // this one waits for it. The worker lives until the reads are done, so
        // how a platform counts an exited thread does not matter.
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while client_cpu().expect("client CPU").seconds - start.seconds < 0.05
                && Instant::now() < deadline
            {
                spin(100_000);
            }
            worked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        worked_rx.recv().unwrap();
        let worked = client_cpu().expect("client CPU");
        thread::sleep(Duration::from_millis(200));
        let waited = client_cpu().expect("client CPU");
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(
            worked.seconds - start.seconds >= 0.05,
            "{start:?} -> {worked:?} after up to 10 s of work on another thread"
        );
        assert!(
            waited.seconds - worked.seconds < 0.1,
            "{worked:?} -> {waited:?} over a 200 ms sleep"
        );
        #[cfg(windows)]
        {
            let cycles = |cpu: ClientCpu| cpu.cycles.expect("Windows also counts cycles");
            let (start, worked, waited) = (cycles(start), cycles(worked), cycles(waited));
            assert!(
                (waited - worked) * 10 < worked - start,
                "cycles {start} -> {worked} working -> {waited} sleeping"
            );
        }
    }

    #[test]
    fn client_cycles_leave_out_the_cycles_of_the_setup() {
        let at = |seconds, cycles| ClientCpu { seconds, cycles };
        let (before, after) = (at(1.0, Some(1_000)), at(1.5, Some(5_000)));
        assert_eq!(client_cycles(before, after, Some(1_500)), Ok(Some(2_500)));
        assert_eq!(client_cycles(at(1.0, None), at(1.5, None), None), Ok(None));
        assert_eq!(
            client_cycles(before, after, None),
            Err("its setup's cycles were not counted")
        );
        assert_eq!(
            client_cycles(before, after, Some(4_001)),
            Err("its setup ran more cycles than the pass")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_record_keeps_its_routines_cycles_and_leaves_out_its_setups() {
        use super::measure;
        let rt = crate::runtime();
        let cycles = || {
            client_cpu()
                .and_then(|cpu| cpu.cycles)
                .expect("Windows counts cycles")
        };
        for (setup_spins, routine_spins) in [(2_000_000, 0), (0, 2_000_000)] {
            let before = cycles();
            let cpu = measure(
                &rt,
                "spin",
                None,
                5,
                Duration::ZERO,
                || spin(setup_spins),
                |()| spin(routine_spins),
            )
            .expect("the client's CPU is measured");
            let total = cycles() - before;
            assert_eq!(cpu["iterations"], 5);
            let recorded = cpu["client_cpu_cycles"].as_u64().expect("cycles recorded");
            if setup_spins > 0 {
                assert!(
                    recorded * 10 < total,
                    "a spinning setup's pass recorded {recorded} of its {total} cycles"
                );
            } else {
                assert!(
                    recorded <= total && recorded * 10 >= total * 9,
                    "a spinning routine's pass recorded {recorded} of its {total} cycles"
                );
            }
        }
    }
}
