// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Running a runtime's command line, behind a trait so the runtimes can be
//! tested without a container engine.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::ops::ControlFlow;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// How many lines of a child's output wait for the handler at most.
const STREAM_QUEUE_LINES: usize = 1024;

/// One command to run.
#[derive(Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    /// Set in the child's environment only. A value here can be a secret, so
    /// it never goes on the command line, where other users can read it.
    pub env: Vec<(String, String)>,
}

impl Invocation {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    pub fn args<I>(mut self, args: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
}

impl fmt::Debug for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("Invocation")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &names)
            .finish()
    }
}

/// What a command printed and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// `None` when the process was ended by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// How a streamed command stopped being read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamEnd {
    /// The command closed its output.
    Exited,
    /// The line handler asked to stop and the command was ended.
    Stopped,
    /// The time ran out and the command was ended.
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamOutcome {
    pub end: StreamEnd,
    /// The exit code, only for a command that ended on its own.
    pub code: Option<i32>,
    pub stderr: String,
}

pub trait CommandRunner {
    /// Runs the command to completion.
    fn output(&self, invocation: &Invocation) -> io::Result<CommandOutput>;

    /// Runs the command and hands each line it prints to `on_line` as it
    /// arrives, until it exits, `on_line` breaks, or `timeout` passes. The
    /// command is ended in the last two cases.
    fn stream(
        &self,
        invocation: &Invocation,
        timeout: Option<Duration>,
        on_line: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> io::Result<StreamOutcome>;
}

/// Runs commands as child processes.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn output(&self, invocation: &Invocation) -> io::Result<CommandOutput> {
        let output = command(invocation).output()?;
        Ok(CommandOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn stream(
        &self,
        invocation: &Invocation,
        timeout: Option<Duration>,
        on_line: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> io::Result<StreamOutcome> {
        let mut child = command(invocation)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        // Bounded, so a child that writes faster than the handler reads is
        // slowed by the pipe instead of filling memory.
        let (sender, lines) = mpsc::sync_channel(STREAM_QUEUE_LINES);
        let stdout_reader = thread::spawn(move || {
            for line in read_lines(stdout) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let (stderr_sender, stderr_received) = mpsc::channel();
        thread::spawn(move || {
            let mut text = Vec::new();
            let _ = BufReader::new(stderr).read_to_end(&mut text);
            let _ = stderr_sender.send(String::from_utf8_lossy(&text).into_owned());
        });

        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let end = loop {
            // Checked first: a child that writes faster than the handler
            // reads would otherwise always have a line waiting.
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break StreamEnd::TimedOut;
            }
            let line = match deadline {
                Some(deadline) => {
                    lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => lines.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match line {
                Ok(line) if on_line(&line).is_break() => break StreamEnd::Stopped,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break StreamEnd::TimedOut,
                Err(RecvTimeoutError::Disconnected) => break StreamEnd::Exited,
            }
        };
        // A command can close its output and go on running, so the time it
        // was given also covers its exit.
        let status = match end {
            StreamEnd::Exited => wait_until(&mut child, deadline)?,
            _ => None,
        };
        let Some(status) = status else {
            // A process the command started can keep its pipes open after the
            // command is gone, so the readers are left to finish by themselves.
            let _ = child.kill();
            child.wait()?;
            return Ok(StreamOutcome {
                end: if end == StreamEnd::Exited {
                    StreamEnd::TimedOut
                } else {
                    end
                },
                code: None,
                stderr: String::new(),
            });
        };
        let _ = stdout_reader.join();
        let stderr = stderr_received
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default();
        Ok(StreamOutcome {
            end,
            code: status.code(),
            stderr,
        })
    }
}

/// The status of `child` once it exits, or `None` if `deadline` comes first.
fn wait_until(child: &mut Child, deadline: Option<Instant>) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn command(invocation: &Invocation) -> Command {
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .envs(invocation.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null());
    command
}

fn read_lines(reader: impl Read) -> impl Iterator<Item = String> {
    BufReader::new(reader)
        .split(b'\n')
        .map_while(Result::ok)
        .map(|mut line| {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            String::from_utf8_lossy(&line).into_owned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(windows: &str, unix: &str) -> Invocation {
        if cfg!(windows) {
            Invocation::new("cmd").args(["/C", windows])
        } else {
            Invocation::new("sh").args(["-c", unix])
        }
    }

    #[test]
    fn debug_hides_environment_values() {
        let invocation = Invocation::new("docker").env("MSSQL_SA_PASSWORD", "hunter2");
        let shown = format!("{invocation:?}");
        assert!(shown.contains("MSSQL_SA_PASSWORD"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn output_captures_streams_and_exit_code() {
        let output = SystemRunner
            .output(&shell(
                "echo out& echo err 1>&2& exit 3",
                "echo out; echo err >&2; exit 3",
            ))
            .unwrap();
        assert_eq!(output.code, Some(3));
        assert_eq!(output.stdout.trim(), "out");
        assert_eq!(output.stderr.trim(), "err");
    }

    #[test]
    fn output_passes_the_environment_to_the_child() {
        let invocation = shell("echo %SQLCMD_TEST_SECRET%", "echo $SQLCMD_TEST_SECRET")
            .env("SQLCMD_TEST_SECRET", "s3cret");
        let output = SystemRunner.output(&invocation).unwrap();
        assert_eq!(output.stdout.trim(), "s3cret");
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let result = SystemRunner.output(&Invocation::new("sqlcmd-no-such-program"));
        assert!(result.is_err());
    }

    #[test]
    fn stream_hands_over_every_line_and_the_exit_code() {
        let mut seen = Vec::new();
        let outcome = SystemRunner
            .stream(
                &shell("echo one& echo two& exit 2", "echo one; echo two; exit 2"),
                None,
                &mut |line| {
                    seen.push(line.to_string());
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert_eq!(seen, ["one", "two"]);
        assert_eq!(outcome.end, StreamEnd::Exited);
        assert_eq!(outcome.code, Some(2));
    }

    #[test]
    fn stream_ends_the_command_when_the_handler_breaks() {
        let slow = shell(
            "echo first& ping -n 30 127.0.0.1 >nul",
            "echo first; sleep 30",
        );
        let started = Instant::now();
        let outcome = SystemRunner
            .stream(&slow, None, &mut |_| ControlFlow::Break(()))
            .unwrap();
        assert_eq!(outcome.end, StreamEnd::Stopped);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn stream_ends_the_command_when_the_time_runs_out() {
        let slow = shell("ping -n 30 127.0.0.1 >nul", "sleep 30");
        let started = Instant::now();
        let outcome = SystemRunner
            .stream(&slow, Some(Duration::from_millis(300)), &mut |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(outcome.end, StreamEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[cfg(unix)]
    #[test]
    fn stream_keeps_the_time_limit_for_a_command_that_closes_its_output_and_runs_on() {
        let started = Instant::now();
        let outcome = SystemRunner
            .stream(
                &shell("", "exec 1>&-; sleep 30"),
                Some(Duration::from_millis(300)),
                &mut |_| ControlFlow::Continue(()),
            )
            .unwrap();
        assert_eq!(outcome.end, StreamEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[cfg(unix)]
    #[test]
    fn stream_stops_at_the_time_limit_even_when_lines_keep_coming() {
        let started = Instant::now();
        let outcome = SystemRunner
            .stream(
                &shell("", "while :; do echo line; done"),
                Some(Duration::from_millis(300)),
                &mut |_| {
                    // Slower than the child writes, so a line is always queued.
                    thread::sleep(Duration::from_millis(5));
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert_eq!(outcome.end, StreamEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stream_keeps_stderr() {
        let failing = shell("echo bad 1>&2& exit 1", "echo bad >&2; exit 1");
        let outcome = SystemRunner
            .stream(&failing, None, &mut |_| ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(outcome.stderr.trim(), "bad");
        assert_eq!(outcome.code, Some(1));
    }
}
