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
    /// Something it started still held its output open after it ended, and
    /// was stopped: the output may be short.
    pub cut_off: bool,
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
    let _live = Live::add(child.id());
    let out = Collector::start(child.stdout.take().expect("piped"));
    let err = Collector::start(child.stderr.take().expect("piped"));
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
    // running: wait a moment, then stop it and keep what was read.
    let mut cut_off = false;
    if !(out.wait(DRAIN) && err.wait(DRAIN)) {
        kill_group(&mut child);
        out.wait(DRAIN);
        err.wait(DRAIN);
        cut_off = true;
    }
    Ok(Ran {
        code,
        stdout: out.take(),
        stderr: err.take(),
        timed_out,
        cut_off,
    })
}

/// One pipe read to its end on a thread of its own, into a buffer this side
/// can take at any time.
struct Collector {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Collector {
    fn start(mut pipe: impl Read + Send + 'static) -> Collector {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, done) = std::sync::mpsc::channel();
        let sink = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend_from_slice(&chunk[..n]),
                }
            }
            let _ = tx.send(());
        });
        Collector { buf, done }
    }

    /// Whether the pipe reached its end within `wait`.
    fn wait(&self, wait: Duration) -> bool {
        !matches!(
            self.done.recv_timeout(wait),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        )
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(
            &mut *self
                .buf
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The process groups of the children running now, so an interrupt of taxc
/// stops them too: each child has a group of its own, which a Ctrl-C at the
/// terminal does not reach.
struct Live(usize);

/// Room for this many children at once; more run, unrecorded.
const LIVE_SLOTS: usize = 32;
static LIVE: [std::sync::atomic::AtomicI32; LIVE_SLOTS] =
    [const { std::sync::atomic::AtomicI32::new(0) }; LIVE_SLOTS];

impl Live {
    fn add(pid: u32) -> Option<Live> {
        use std::sync::atomic::Ordering;
        install_interrupt_handler();
        let pid = i32::try_from(pid).ok()?;
        (0..LIVE_SLOTS)
            .find(|&i| {
                LIVE[i]
                    .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
            .map(Live)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE[self.0].store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// On SIGINT, SIGTERM or SIGHUP: kill every live child's group, then die of
/// the same signal.
fn install_interrupt_handler() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            extern "C" fn on_signal(sig: libc::c_int) {
                for slot in &LIVE {
                    let pid = slot.load(std::sync::atomic::Ordering::SeqCst);
                    if pid > 0 {
                        // SAFETY: kill(2) is async-signal-safe.
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                        }
                    }
                }
                // SAFETY: signal(2) and raise(3) are async-signal-safe; the
                // default action ends the process as the signal would have.
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::raise(sig);
                }
            }
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: installs a handler that only calls
                // async-signal-safe functions.
                unsafe {
                    libc::signal(
                        sig,
                        on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                    );
                }
            }
        });
    }
}

/// How long a run waits for output after its child has ended.
const DRAIN: Duration = Duration::from_secs(2);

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
    fn output_held_open_after_the_child_ends_is_cut_off_not_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "t", "echo partial; sleep 30 &\nexit 0");
        let started = Instant::now();
        let ran = run(&bin, &[], None, Duration::from_secs(60)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(ran.code, Some(0));
        assert!(ran.cut_off);
        assert_eq!(ran.stdout, b"partial\n");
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
