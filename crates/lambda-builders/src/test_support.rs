//! Test helpers shared by the workflow tests.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write an executable `#!/bin/sh` script at `path` (mode 0755) through a child `sh`.
///
/// A file this process writes itself is open for writing in every child that another test
/// thread forks meanwhile, until that child execs (`O_CLOEXEC` closes it only then). Exec'ing
/// the script in that window fails with ETXTBSY, "Text file busy". Here the only writer is a
/// `cat` in another process, which has exited before this returns.
pub(crate) fn write_script(path: &Path, body: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(body.as_bytes())
        .expect("write script");
    let status = child.wait().expect("wait for /bin/sh");
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// r31: `ruby_bundler`'s `subprocess_bundler_maps_output_and_exit_codes` failed once under
    /// four parallel `make check` runs with `[Errno 26] Text file busy` on its fake `bundle`.
    /// 4 threads write and exec 60 scripts each while 4 others fork `/bin/true` non-stop.
    /// Written in-process (`fs::write` + `set_permissions`, as the tests did), 3 to 7 of the
    /// 240 execs failed with ETXTBSY in each of 3 runs
    /// (`analysis/r31-resource-order-data/etxtbsy_probe.rs`).
    #[test]
    fn write_script_is_never_text_file_busy() {
        let stop = Arc::new(AtomicBool::new(false));
        let forkers: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = Command::new("/bin/true").status();
                    }
                })
            })
            .collect();
        let runners: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let t = tempfile::tempdir().unwrap();
                    for i in 0..60 {
                        let exe = t.path().join(format!("s{i}"));
                        write_script(&exe, "#!/bin/sh\nexit 0\n");
                        let status = Command::new(&exe).status().unwrap();
                        assert!(status.success());
                    }
                })
            })
            .collect();
        let results: Vec<_> = runners.into_iter().map(|h| h.join()).collect();
        stop.store(true, Ordering::Relaxed);
        for f in forkers {
            f.join().unwrap();
        }
        for r in results {
            r.unwrap();
        }
    }
}
