use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Parameters for launching an external tool process directly without a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRequest {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub low_priority: bool,
}

impl ProcessRequest {
    #[must_use]
    pub fn new(executable: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            executable: executable.into(),
            args,
            working_dir: None,
            low_priority: false,
        }
    }

    #[must_use]
    pub fn with_working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn with_low_priority(mut self, low_priority: bool) -> Self {
        self.low_priority = low_priority;
        self
    }
}

/// Captured result of running an external process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub exit_code: i32,
    pub cancelled: bool,
    pub output: String,
}

/// Abstraction for executing external processes, allowing deterministic mocking in tests.
pub trait ProcessRunner: Send + Sync {
    fn run(
        &self,
        request: &ProcessRequest,
        cancel: &Arc<AtomicBool>,
        on_line: &mut dyn FnMut(&str),
    ) -> std::io::Result<ProcessOutput>;
}

/// Production process runner backed by `std::process::Command` with direct argument passing
/// (never invokes a shell), merged stdout/stderr line streaming, and prompt cancellation.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessRunner;

impl ProcessRunner for SystemProcessRunner {
    fn run(
        &self,
        request: &ProcessRequest,
        cancel: &Arc<AtomicBool>,
        on_line: &mut dyn FnMut(&str),
    ) -> std::io::Result<ProcessOutput> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(ProcessOutput {
                exit_code: -1,
                cancelled: true,
                output: String::new(),
            });
        }

        let mut command = Command::new(&request.executable);
        command
            .args(&request.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(dir) = &request.working_dir {
            command.current_dir(dir);
        }

        if request.low_priority {
            apply_low_priority(&mut command);
        }

        let mut child = command.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel::<String>();
        let stdout_handle = stdout.map(|pipe| {
            let sender = tx.clone();
            thread::spawn(move || stream_pipe_lines(pipe, sender))
        });
        let stderr_handle = stderr.map(|pipe| {
            let sender = tx.clone();
            thread::spawn(move || stream_pipe_lines(pipe, sender))
        });
        drop(tx);

        let mut output = String::new();
        let mut cancelled = false;

        loop {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break;
            }

            match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                Ok(line) => {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(&line);
                    on_line(&line);
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        drop(rx);
        let status = child.wait()?;

        if let Some(handle) = stdout_handle {
            let _ = handle.join();
        }
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }

        let exit_code = if cancelled {
            -1
        } else {
            status.code().unwrap_or(-1)
        };

        Ok(ProcessOutput {
            exit_code,
            cancelled,
            output,
        })
    }
}

fn stream_pipe_lines<R: Read>(pipe: R, sender: mpsc::Sender<String>) {
    let mut reader = BufReader::new(pipe);
    let mut buf = [0u8; 4096];
    let mut line_bytes = Vec::new();
    let mut prev_was_cr = false;

    loop {
        let count = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };

        for &byte in &buf[..count] {
            if byte == b'\n' {
                if prev_was_cr {
                    prev_was_cr = false;
                    continue;
                }
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                line_bytes.clear();
                if sender.send(line).is_err() {
                    return;
                }
            } else if byte == b'\r' {
                prev_was_cr = true;
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                line_bytes.clear();
                if sender.send(line).is_err() {
                    return;
                }
            } else {
                prev_was_cr = false;
                line_bytes.push(byte);
            }
        }
    }

    if !line_bytes.is_empty() {
        let line = String::from_utf8_lossy(&line_bytes).into_owned();
        let _ = sender.send(line);
    }
}

#[cfg(windows)]
fn apply_low_priority(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
    command.creation_flags(IDLE_PRIORITY_CLASS);
}

#[cfg(unix)]
fn apply_low_priority(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    const PRIO_PROCESS: i32 = 0;

    extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }

    // SAFETY: `setpriority` is async-signal-safe and only adjusts the child's own nice value.
    unsafe {
        command.pre_exec(|| {
            let _ = setpriority(PRIO_PROCESS, 0, 19);
            Ok(())
        });
    }
}

#[cfg(not(any(windows, unix)))]
fn apply_low_priority(_command: &mut Command) {}
