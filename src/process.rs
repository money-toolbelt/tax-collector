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
    // outlive it and keep this run waiting. A group of its own is out of a
    // Ctrl-C's reach, so it gets one only with a slot the interrupt handler
    // reads; without one it stays in taxc's group.
    let slot = Live::reserve();
    #[cfg(unix)]
    if slot.is_some() {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    let own_group = slot.is_some();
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
    // Recorded before anything can block on it.
    if let Some(slot) = &slot {
        slot.set(child.id());
    }
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // A child that exits without reading is not an error here.
        let _ = stdin.write_all(bytes);
    }
    let out = Collector::start(child.stdout.take().expect("piped"));
    let err = Collector::start(child.stderr.take().expect("piped"));
    let started = Instant::now();
    let (code, timed_out) = loop {
        match child.try_wait()? {
            Some(status) => break (status.code(), false),
            None if started.elapsed() >= timeout => {
                kill_group(&mut child, own_group);
                let _ = child.wait();
                break (None, true);
            }
            None => std::thread::sleep(POLL),
        }
    };
    // Output still open after the child ended belongs to something it left
    // running: wait a moment, then stop it and keep what was read.
    // Reaped: a group left with no member is let go at once, so its id is
    // never signalled after the system may have given it out again. One
    // with members keeps its id (an id is not reused while its group
    // lives).
    let mut group = own_group;
    if let Some(slot) = &slot {
        if !group_lives(child.id()) {
            slot.clear();
            group = false;
        }
    }
    let mut cut_off = false;
    if !(out.wait(DRAIN) && err.wait(DRAIN)) {
        kill_group(&mut child, group);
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

/// Room for this many children at once; one more runs in taxc's own group.
const LIVE_SLOTS: usize = 32;
static LIVE: [std::sync::atomic::AtomicI32; LIVE_SLOTS] =
    [const { std::sync::atomic::AtomicI32::new(0) }; LIVE_SLOTS];

/// A slot taken for a child not spawned yet.
const RESERVED: i32 = -1;

impl Live {
    /// A free slot, held until the run ends.
    fn reserve() -> Option<Live> {
        use std::sync::atomic::Ordering;
        install_interrupt_handler();
        (0..LIVE_SLOTS)
            .find(|&i| {
                LIVE[i]
                    .compare_exchange(0, RESERVED, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
            .map(Live)
    }

    fn set(&self, pid: u32) {
        if let Ok(pid) = i32::try_from(pid) {
            LIVE[self.0].store(pid, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn clear(&self) {
        LIVE[self.0].store(RESERVED, std::sync::atomic::Ordering::SeqCst);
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
                // A signal the launcher set to be ignored (`nohup`, a script
                // in the background) stays ignored: taxc then outlives it,
                // as it was asked to, and so do its children.
                // SAFETY: sigaction with no new action only reads the
                // current one into `old`.
                let ignored = unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                        && old.sa_sigaction == libc::SIG_IGN
                };
                if ignored {
                    continue;
                }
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

/// Whether the process group led by `pid` still has a member.
fn group_lives(pid: u32) -> bool {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(pid) {
        // SAFETY: signal 0 only checks that the group exists.
        return unsafe { libc::kill(-pid, 0) } == 0;
    }
    false
}

/// Kill the child's whole process group (when it has one of its own that
/// is known to live), and the child itself.
fn kill_group(child: &mut std::process::Child, group: bool) {
    #[cfg(unix)]
    if group {
        if let Ok(pid) = i32::try_from(child.id()) {
            // SAFETY: kill(2) with a negative pid signals that process
            // group, the child's own (process_group(0) above).
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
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

    /// Run by [`an_interrupt_stops_the_children_with_taxc`] in a process of
    /// its own: a run of a child that writes its pid and sleeps.
    #[test]
    #[ignore = "a helper the interrupt test runs"]
    fn interrupt_helper() {
        let Some(dir) = std::env::var_os("TAXC_INTERRUPT_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let bin = script(
            &dir,
            "t",
            "echo $$ > \"$(dirname \"$0\")/child.pid\"\nexec sleep 30",
        );
        let _ = run(&bin, &[], None, Duration::from_secs(60));
    }

    /// The helper test in a process of its own, running a child; its pid,
    /// and the child's once it is running. `ignore_hangup` starts it as
    /// `nohup` would.
    fn start_helper(dir: &std::path::Path, ignore_hangup: bool) -> (std::process::Child, i32) {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::interrupt_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("TAXC_INTERRUPT_DIR", dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if ignore_hangup {
            // SAFETY: signal(2) is async-signal-safe, as pre_exec requires;
            // an ignored disposition is kept across exec.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        let helper = command.spawn().unwrap();
        let pid_file = dir.join("child.pid");
        let started = Instant::now();
        while !pid_file.is_file()
            || std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .is_empty()
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the helper never ran its child"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let child = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        (helper, child)
    }

    fn signal(pid: u32, sig: libc::c_int) {
        // SAFETY: signals a process this test started.
        unsafe {
            libc::kill(i32::try_from(pid).unwrap(), sig);
        }
    }

    /// Waits until `pid` is gone, for at most 5 seconds.
    fn assert_gone(pid: i32) {
        let gone = Instant::now();
        // SAFETY: signal 0 only asks whether the process exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                gone.elapsed() < Duration::from_secs(5),
                "the child outlived taxc"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn an_interrupt_stops_the_children_with_taxc() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let (mut helper, child) = start_helper(dir.path(), false);
        signal(helper.id(), libc::SIGTERM);
        let status = helper.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        assert_gone(child);
    }

    #[test]
    fn a_hangup_the_launcher_ignored_stays_ignored() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let (mut helper, child) = start_helper(dir.path(), true);
        signal(helper.id(), libc::SIGHUP);
        std::thread::sleep(Duration::from_millis(500));
        assert!(helper.try_wait().unwrap().is_none(), "taxc ended on SIGHUP");
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(child, 0) }, 0, "the child ended");
        // The signals it was not told to ignore still stop both.
        signal(helper.id(), libc::SIGTERM);
        let status = helper.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        assert_gone(child);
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
