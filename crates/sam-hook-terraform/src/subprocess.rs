//! `samcli/lib/utils/subprocess_utils.py::invoke_subprocess_with_loading_pattern`: runs a
//! process while printing `.` to stderr every 0.5s (INFO level), or streaming its stdout
//! lines as debug logs (DEBUG level).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::error::py_os_error;
use crate::pyfmt::repr_str;

/// `LoadingPatternError`; `message` is `str(exception)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadingPatternError {
    pub message: String,
}

impl LoadingPatternError {
    fn new(ex: String) -> Self {
        LoadingPatternError {
            message: format!("Failed to execute the subprocess. {ex}"),
        }
    }
}

/// Python `str(list_of_str)`.
pub(crate) fn repr_args(args: &[String]) -> String {
    let parts: Vec<String> = args.iter().map(|a| repr_str(a)).collect();
    format!("[{}]", parts.join(", "))
}

const LOADING_PATTERN_RATE: Duration = Duration::from_millis(500);

/// `invoke_subprocess_with_loading_pattern(command_args={"args": args, "cwd": cwd})`;
/// `debug` is "the effective log level is below INFO". Returns the process stdout.
pub fn invoke_subprocess_with_loading_pattern(
    args: &[String],
    cwd: &Path,
    debug: bool,
) -> Result<String, LoadingPatternError> {
    let spawn_failed = |e: &std::io::Error| {
        // Popen's FileNotFoundError names the executable
        let filename = (e.kind() == std::io::ErrorKind::NotFound).then(|| args[0].as_str());
        LoadingPatternError::new(format!(
            "Subprocess execution failed {}. {}",
            repr_args(args),
            py_os_error(e, filename)
        ))
    };
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .current_dir(cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_failed(&e))?;

    let keep_printing = Arc::new(AtomicBool::new(!debug));
    let printer = {
        let keep = Arc::clone(&keep_printing);
        std::thread::spawn(move || {
            while keep.load(Ordering::SeqCst) {
                let mut err = std::io::stderr();
                let _ = err.write_all(b".");
                let _ = err.flush();
                let mut waited = Duration::ZERO;
                while waited < LOADING_PATTERN_RATE && keep.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(50));
                    waited += Duration::from_millis(50);
                }
            }
        })
    };

    // stderr is drained on its own thread so a chatty process cannot block on a full pipe
    // while stdout is read (upstream reads stderr only after stdout's EOF).
    let stderr_reader = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let mut process_output = String::new();
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let decoded = String::from_utf8_lossy(&line).trim().to_string();
                    if debug {
                        tracing::debug!("{}", decoded);
                    }
                    process_output.push_str(&decoded);
                }
            }
        }
    }
    let process_stderr = stderr_reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let status = child.wait();
    keep_printing.store(false, Ordering::SeqCst);
    let _ = printer.join();
    {
        let mut err = std::io::stderr();
        let _ = err.write_all(b"\n");
        let _ = err.flush();
    }
    let status = status.map_err(|e| spawn_failed(&e))?;
    if !status.success() {
        let code = returncode(status);
        return Err(LoadingPatternError::new(format!(
            "The process {} returned a non-zero exit code {code}.\n{process_stderr}",
            repr_args(args)
        )));
    }
    Ok(process_output)
}

/// `Popen.returncode` as text: the exit code, or `-<signal>` for a signalled process (Unix
/// only; on Windows every exit has a code).
fn returncode(status: std::process::ExitStatus) -> String {
    if let Some(c) = status.code() {
        return c.to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        format!("-{}", status.signal().unwrap_or(0))
    }
    #[cfg(not(unix))]
    {
        "-0".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn signalled_exit_is_minus_signal() {
        let args: Vec<String> = ["sh", "-c", "kill -9 $$"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = invoke_subprocess_with_loading_pattern(&args, Path::new("."), true).unwrap_err();
        assert!(
            err.message.contains("returned a non-zero exit code -9."),
            "{}",
            err.message
        );
    }

    #[test]
    fn missing_executable() {
        let args = vec![
            "samrs-definitely-missing-cmd".to_string(),
            "init".to_string(),
        ];
        let err = invoke_subprocess_with_loading_pattern(&args, Path::new("."), true).unwrap_err();
        assert_eq!(
            err.message,
            "Failed to execute the subprocess. Subprocess execution failed \
             ['samrs-definitely-missing-cmd', 'init']. [Errno 2] No such file or directory: \
             'samrs-definitely-missing-cmd'"
        );
    }

    #[test]
    fn non_zero_exit_carries_stderr() {
        let args: Vec<String> = ["sh", "-c", "echo out; echo boom >&2; exit 3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = invoke_subprocess_with_loading_pattern(&args, Path::new("."), true).unwrap_err();
        assert_eq!(
            err.message,
            "Failed to execute the subprocess. The process ['sh', '-c', 'echo out; echo boom >&2; exit 3'] \
             returned a non-zero exit code 3.\nboom\n"
        );
        let ok = invoke_subprocess_with_loading_pattern(
            &["sh".into(), "-c".into(), "echo a; echo b".into()],
            Path::new("."),
            false,
        )
        .unwrap();
        assert_eq!(ok, "ab");
    }
}
