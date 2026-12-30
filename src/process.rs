//! Running another family CLI as a child process, bounded in time, with its
//! output captured. One CLI that hangs (on a dialog, a prompt, a stalled
//! connection) is killed at its deadline rather than wedging the run.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How often a running child is looked at.
const POLL: Duration = Duration::from_millis(50);

/// What a bounded run came to.
#[derive(Debug)]
pub struct Ran {
    /// The exit code; `None` when it was killed at the deadline or by a
    /// signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// It was still running at the deadline and was killed.
    pub timed_out: bool,
}

/// The first executable `bin` on `PATH`.
pub fn locate(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|cand| is_executable(cand))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Run `bin args…` with nothing on stdin (or `input`), and wait at most
/// `timeout`. A spawn failure is the error; everything after is in [`Ran`].
pub fn run(
    bin: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Ran> {
    let mut command = Command::new(bin);
    // Its own process group, so a kill at the deadline reaches whatever it
    // started too: a grandchild holding the pipes open would otherwise
    // outlive it and keep this run waiting.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // A child that exits without reading is not an error here.
        let _ = stdin.write_all(bytes);
    }
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        let _ = err_tx.send(buf);
    });
    let started = Instant::now();
    let (code, timed_out) = loop {
        match child.try_wait()? {
            Some(status) => break (status.code(), false),
            None if started.elapsed() >= timeout => {
                kill_group(&mut child);
                let _ = child.wait();
                break (None, true);
            }
            None => std::thread::sleep(POLL),
        }
    };
    // Output still open after the child ended belongs to something it left
    // running: wait a moment for it, never for ever.
    let drain = if timed_out {
        DRAIN_AFTER_KILL
    } else {
        timeout
            .saturating_sub(started.elapsed())
            .max(DRAIN_AFTER_KILL)
    };
    Ok(Ran {
        code,
        stdout: out_rx.recv_timeout(drain).unwrap_or_default(),
        stderr: err_rx.recv_timeout(DRAIN_AFTER_KILL).unwrap_or_default(),
        timed_out,
    })
}

/// How long a run waits for output after its child has ended.
const DRAIN_AFTER_KILL: Duration = Duration::from_secs(2);

/// Kill the child's whole process group, and the child itself.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: kill(2) with a negative pid signals that process group;
        // the group is the child's own (process_group(0) above).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(test)]
pub mod test_support {
    //! Executable scripts for tests that stand in for another CLI.

    use std::path::{Path, PathBuf};

    /// Write `body` as an executable `/bin/sh` script named `name` in `dir`.
    pub fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::script;
    use super::*;

    #[test]
    fn a_run_captures_output_and_the_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "t", "cat; echo out; echo err >&2; exit 3");
        let ran = run(&bin, &[], Some(b"in\n"), Duration::from_secs(10)).unwrap();
        assert_eq!(ran.code, Some(3));
        assert_eq!(ran.stdout, b"in\nout\n");
        assert_eq!(ran.stderr, b"err\n");
        assert!(!ran.timed_out);
    }

    #[test]
    fn what_a_hung_child_started_is_killed_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "t", "sleep 30 &\nwait");
        let started = Instant::now();
        let ran = run(&bin, &[], None, Duration::from_millis(300)).unwrap();
        assert!(ran.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_child_that_hangs_is_killed_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "t", "exec sleep 30");
        let started = Instant::now();
        let ran = run(&bin, &[], None, Duration::from_millis(300)).unwrap();
        assert!(ran.timed_out);
        assert_eq!(ran.code, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_missing_binary_is_a_spawn_error() {
        assert!(run(
            Path::new("/nonexistent/taxc-test"),
            &[],
            None,
            Duration::from_secs(1)
        )
        .is_err());
    }
}
