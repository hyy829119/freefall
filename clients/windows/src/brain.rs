//! The bundled brain (public #1213).
//!
//! The MSI puts the client in `bin\` (on PATH) and the brain's Python one
//! folder up, in `brain\python\`. A client started by hand connected to a
//! brain nobody had started and stopped at "connection refused". Now, when
//! nothing listens at `--brain` and the bundled brain is there, the client
//! starts it, waits until it listens, and stops it when the run ends, as the
//! Linux AppImage's AppRun does. If the brain exits first, or never listens,
//! the error carries the brain's own output.
//!
//! OS-neutral: the tests stand a shell script in for the brain's Python.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use freefall_client_core::owner::{self, Place};

/// How long a brain may take to listen. Its first start can be slow while
/// Windows scans the files; the Start menu entry waits as long.
pub const START_WAIT: Duration = Duration::from_secs(60);
/// How long stopping the brain may take in all: graceful cleanup after closing
/// stdin, the kill if it hangs, the wait for it to exit, and the readers that
/// collect what it printed.
pub const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a brain whose stdin closed may take to clean up and exit before it
/// is killed (capped at half the stop budget when a shorter bound is given).
const CLEANUP_WAIT: Duration = Duration::from_secs(2);
/// The most brain output lines kept for an error (the last ones).
const KEEP_LINES: usize = 200;

/// The bundled brain's Python for the client at `exe`:
/// `<install>\bin\freefall-windows.exe` -> `<install>\brain\python\python.exe`.
/// None outside an install (a cargo build, a copied binary).
pub fn bundled_python(exe: &Path) -> Option<PathBuf> {
    let python = exe.parent()?.parent()?.join("brain").join("python").join("python.exe");
    python.is_file().then_some(python)
}

/// Whether `path` sits inside a standard Windows system/install directory where
/// parent-directory `.venv` discovery must never run.
pub fn is_system_install_path(path: &Path) -> bool {
    path.components().any(|c| {
        let std::path::Component::Normal(seg) = c else {
            return false;
        };
        let Some(s) = seg.to_str() else {
            return false;
        };
        s.eq_ignore_ascii_case("program files")
            || s.eq_ignore_ascii_case("program files (x86)")
            || s.eq_ignore_ascii_case("programdata")
            || s.eq_ignore_ascii_case("windows")
    })
}

/// How `freefall-app.exe` locates the brain's Python:
/// 1. Installer-bundled Python (`brain/python/python.exe` beside `exe` or one
///    folder above `bin/`), always isolated with `-I`.
/// 2. Development checkout `.venv/Scripts/python.exe` — ONLY when `exe` is not
///    inside a system/install folder, has no MSI launcher markers nearby, never
///    inspects a filesystem root (`C:\.venv`), and the ancestor holds a full
///    Freefall repository signature (`pyproject.toml`, `src/freefall/__init__.py`,
///    and `clients/Cargo.toml`).
pub fn resolve_app_brain_python(exe: &Path) -> Option<(PathBuf, Vec<&'static str>, bool)> {
    let dir = exe.parent()?;
    for root in [Some(dir), dir.parent()].into_iter().flatten() {
        let bundled = root.join("brain").join("python").join("python.exe");
        if bundled.is_file() {
            // -I: isolated, so user site-packages and PYTHONPATH cannot load code
            // into the brain; -u keeps its log unbuffered (-I ignores PYTHONUNBUFFERED);
            // -X utf8 guarantees UTF-8 pipes on Chinese/non-UTF-8 Windows code pages.
            return Some((bundled, vec!["-I", "-B", "-u", "-X", "utf8"], true));
        }
    }
    if is_system_install_path(exe) {
        return None;
    }
    // An MSI install placed in a custom folder (e.g. `C:\Freefall\bin\`) carries
    // `freefall.cmd` / `freefall-brain.cmd` in the install root; never walk above it.
    let has_msi_marker = [Some(dir), dir.parent()]
        .into_iter()
        .flatten()
        .any(|root| root.join("freefall.cmd").is_file() || root.join("freefall-brain.cmd").is_file());
    if has_msi_marker {
        return None;
    }
    dir.ancestors()
        .take(5)
        .filter(|d| {
            // Never trust a filesystem/drive root (e.g. `C:\.venv`).
            if d.parent().is_none() {
                return false;
            }
            let is_checkout = d.join("pyproject.toml").is_file()
                && d.join("src").join("freefall").join("__init__.py").is_file()
                && d.join("clients").join("Cargo.toml").is_file();
            if !is_checkout {
                return false;
            }
            // Only allow `.venv` discovery when `exe` is a Cargo build inside this
            // checkout (`<repo>/clients/target/...`) or directly at `<repo>/`.
            dir == *d || dir.starts_with(d.join("clients").join("target"))
        })
        .map(|d| d.join(".venv").join("Scripts").join("python.exe"))
        .find(|p| p.is_file())
        .map(|p| (p, vec!["-B", "-u", "-X", "utf8"], false))
}

/// Construct a unique, non-predictable filename for a materialized embedded setup script.
pub fn setup_script_filename(stem: &str, pid: u32, nonce_hi: u64, nonce_lo: u64) -> String {
    let clean: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let label = if clean.is_empty() { "setup" } else { clean.as_str() };
    format!("freefall-{label}-{pid}-{nonce_hi:016x}{nonce_lo:016x}.ps1")
}

/// Parse `--replace-pid <pid>` or `--replace-pid=<pid>` passed when an
/// unelevated instance hands off cleanly to a freshly elevated instance.
pub fn parse_replace_pid<I, S>(args: I) -> Option<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if let Some(rest) = s.strip_prefix("--replace-pid=") {
            return rest.parse::<u32>().ok().filter(|&pid| pid > 0);
        }
        if s == "--replace-pid" {
            return iter
                .next()
                .and_then(|v| v.as_ref().parse::<u32>().ok())
                .filter(|&pid| pid > 0);
        }
    }
    None
}

/// The brain command `freefall-brain.cmd` runs, on `addr`, with UTF-8 output (#1439).
pub fn command(python: &Path, addr: SocketAddr) -> Command {
    let mut cmd = Command::new(python);
    // -I: isolated, so user site-packages, PYTHONPATH and PYTHONUSERBASE
    // cannot load code into the brain (as freefall-brain.cmd). -X utf8, unlike
    // freefall-brain.cmd (a console): a pipe gets the ANSI code page
    // otherwise, and read_lines reads UTF-8.
    cmd.args(["-I", "-B", "-X", "utf8", "-m", "freefall.cli", "serve", "--host"])
        .arg(addr.ip().to_string())
        .arg("--port")
        .arg(addr.port().to_string())
        // The brain exits when its stdin closes: when this client exits,
        // even if it crashes, so no brain outlives the run.
        .env("FREEFALL_EXIT_WITH_APP", "1")
        // A brain given an owner token serves only the app holding it.
        .env_remove(owner::TOKEN_ENV);
    cmd
}

/// Same as [`command`], asking the brain to read its per-launch owner token
/// from the first line of stdin instead of the process environment block
/// (#1739, #2275).
pub fn command_owned(python: &Path, addr: SocketAddr) -> Command {
    let mut cmd = command(python, addr);
    cmd.arg("--owner-token-stdin");
    cmd
}

/// Whether something accepts connections at `addr`.
pub fn listening(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// A brain this client started. Dropping it stops the brain.
pub struct StartedBrain {
    child: Child,
    output: Arc<Mutex<Vec<String>>>,
    readers: Vec<JoinHandle<()>>,
}

impl StartedBrain {
    /// Start `cmd` and wait up to `wait` for it to listen at `addr`. The
    /// error says why it did not, with what the brain printed.
    pub fn start(cmd: Command, addr: SocketAddr, wait: Duration) -> Result<Self, String> {
        Self::start_inner(cmd, addr, wait, None)
    }

    /// Start `cmd` (which carries `--owner-token-stdin`), deliver `token` on
    /// the first line of stdin while keeping stdin open for exit-with-app, and
    /// wait up to `wait` for it to listen at `addr` (#2275).
    pub fn start_owned(cmd: Command, addr: SocketAddr, wait: Duration, token: &str) -> Result<Self, String> {
        Self::start_inner(cmd, addr, wait, Some(token))
    }

    fn start_inner(
        mut cmd: Command,
        addr: SocketAddr,
        wait: Duration,
        stdin_token: Option<&str>,
    ) -> Result<Self, String> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start the bundled brain ({}): {e}",
                    cmd.get_program().to_string_lossy()
                )
            })?;
        if let Some(token) = stdin_token
            && let Some(stdin) = child.stdin.as_mut()
            && let Err(e) = writeln!(stdin, "{token}").and_then(|()| stdin.flush())
        {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot pass owner token to the bundled brain: {e}"));
        }
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(read_lines(out, output.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(read_lines(err, output.clone()));
        }
        let mut brain = StartedBrain { child, output, readers };
        let start = Instant::now();
        loop {
            if let Ok(Some(status)) = brain.child.try_wait() {
                brain.stop();
                return Err(format!(
                    "the brain exited ({}) before it listened on {addr}.{}",
                    describe(status),
                    brain.printed()
                ));
            }
            if listening(addr) {
                return Ok(brain);
            }
            if start.elapsed() >= wait {
                brain.stop();
                return Err(format!(
                    "the brain did not listen on {addr} within {} s, so it was stopped.{}",
                    wait.as_secs(),
                    brain.printed()
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The brain's notes so far (missing keys, the checker it fell back to).
    pub fn notes(&self) -> Vec<String> {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().filter(|l| l.starts_with("note:")).cloned().collect()
    }

    /// When the brain has exited during the run: why, with its output.
    pub fn exited(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok().flatten()?;
        self.stop();
        Some(format!(
            "the brain exited ({}) during the run.{}",
            describe(status),
            self.printed()
        ))
    }

    /// Stop the brain and collect the rest of its output. Safe to repeat.
    fn stop(&mut self) {
        if let Some(why) = self.stop_within(STOP_WAIT) {
            eprintln!("freefall: {why}");
        }
    }

    /// Stop the brain, waiting at most `wait` in all for graceful cleanup on
    /// stdin EOF, killing it if it hangs, waiting for it to exit, and for its
    /// output to close. `Some(why)` when something did not stop in time: a kill
    /// that did not land, or a process the brain started that still holds its
    /// output open after the brain is gone.
    ///
    /// Both waits are real: a brain wedged in the kernel, and a checker the
    /// brain started that inherited its pipes, outlive the brain itself.
    /// Waiting for either forever hangs the client on quit, with nothing on
    /// screen and no way out but closing the terminal.
    fn stop_within(&mut self, wait: Duration) -> Option<String> {
        let pid = self.child.id();
        let start = Instant::now();
        let deadline = start + wait;
        // A closed stdin makes the brain exit through its cleanup, which
        // deletes ~/.freefall/control-<port>.json; kill only one that hangs.
        // It took 0.02 s on Windows 11. The brain's own SIGTERM fallback comes
        // 5 s after stdin closes, so for this client the kill below is first.
        drop(self.child.stdin.take());
        let grace_until = start + CLEANUP_WAIT.min(wait / 2);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < grace_until {
            std::thread::sleep(Duration::from_millis(50));
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        return Some(format!(
                            "the brain (pid {pid}) did not stop within {} s; it may still be running",
                            wait.as_secs()
                        ));
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
        // A reader ends when its pipe closes. A process the brain started
        // can keep that pipe open after the brain is gone, so the join gets
        // the rest of the deadline: the client stops waiting and says so.
        let readers = std::mem::take(&mut self.readers);
        if readers.is_empty() {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for reader in readers {
                let _ = reader.join();
            }
            let _ = tx.send(());
        });
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => None,
            Err(_) => Some(format!(
                "the brain's output was still open {} s after it stopped: a process it started is holding it",
                wait.as_secs()
            )),
        }
    }

    /// What the brain printed, one `brain:` line each, for an error.
    fn printed(&self) -> String {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if lines.is_empty() {
            return " It printed nothing.".into();
        }
        let mut text = String::from(" Its output:");
        for line in lines.iter() {
            text.push_str("\nbrain: ");
            text.push_str(line);
        }
        text
    }
}

impl Drop for StartedBrain {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_lines(stream: impl Read + Send + 'static, output: Arc<Mutex<Vec<String>>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::new();
        while matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            let line = String::from_utf8_lossy(&buf).trim_end().to_string();
            buf.clear();
            let mut lines = output.lock().unwrap_or_else(|e| e.into_inner());
            lines.push(line);
            if lines.len() > KEEP_LINES {
                lines.remove(0);
            }
        }
    })
}

fn describe(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "stopped by a signal".into(),
    }
}

const PROBE_WAIT: Duration = Duration::from_secs(1);

/// Result of [`ensure`]: the brain process this run owns (if any), the URL to
/// connect to (possibly moved off a port held by another program or another
/// Freefall session), and the owner token to prove in `session.create`.
pub struct Ensured {
    pub started: Option<StartedBrain>,
    pub url: String,
    pub owner_token: Option<String>,
}

/// Before a run. A launcher (the Start menu entry) that started a brain for
/// `url` gave its token in the environment: while something listens there,
/// that brain must prove it. Otherwise, in an install, start the bundled brain
/// with a fresh owner token when nothing listens at `url`, or on the next free
/// port when another program or another owner-only Freefall session holds it
/// (#1739). A plain Freefall brain someone else runs is used as it is.
/// Outside an install nothing is started.
pub fn ensure(url: &str, exe: &Path, wait: Duration) -> Result<Ensured, String> {
    ensure_with(url, exe, wait, owner::from_env(url))
}

/// [`ensure`] with the launcher's token for `url` (None: no launcher).
pub fn ensure_with(url: &str, exe: &Path, wait: Duration, launcher: Option<String>) -> Result<Ensured, String> {
    let unverified = || Ensured {
        started: None,
        url: url.to_string(),
        owner_token: None,
    };
    let addr = freefall_client_core::transport::loopback_addr(url)?;
    if let Some(token) = launcher
        && listening(addr)
    {
        return Ok(Ensured {
            owner_token: Some(token),
            ..unverified()
        });
    }
    let Some(python) = bundled_python(exe) else {
        return Ok(unverified());
    };
    match owner::place(addr, &|a| owner::listener(a, PROBE_WAIT))? {
        Place::Use(_) => Ok(unverified()),
        Place::Start { addr, moved } => {
            if let Some(note) = moved {
                eprintln!("{note}");
            }
            eprintln!("Starting the bundled brain on {addr}. It stops when this run ends.");
            let token = owner::random_hex()?;
            let started = StartedBrain::start_owned(command_owned(&python, addr), addr, wait, &token)?;
            Ok(Ensured {
                started: Some(started),
                url: owner::url(addr),
                owner_token: Some(token),
            })
        }
    }
}

/// The hint added to "cannot reach the brain" when this client did not
/// start one (no bundled brain next to it, or a brain that stopped).
pub const START_HINT: &str = "Start the brain first: run freefall-brain.cmd in another terminal and leave it open, \
     or start Freefall from the Start menu. If you pass --brain with another port, give the brain the same port \
     (freefall-brain.cmd --port N).";

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    #[test]
    fn the_bundled_python_is_one_folder_above_bin() {
        let root = std::env::temp_dir().join(format!("freefall-brain-layout-{}", std::process::id()));
        let python = root.join("brain").join("python");
        std::fs::create_dir_all(&python).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin").join("freefall-windows.exe");
        assert_eq!(bundled_python(&exe), None, "no python.exe yet");
        std::fs::write(python.join("python.exe"), b"").unwrap();
        assert_eq!(bundled_python(&exe), Some(python.join("python.exe")));
        assert_eq!(bundled_python(Path::new("freefall-windows.exe")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_command_is_freefall_brain_cmd_with_utf8_output_on_the_clients_port() {
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let cmd = command(Path::new("python.exe"), addr);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "-I",
                "-B",
                "-X",
                "utf8",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8799"
            ]
        );
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("FREEFALL_EXIT_WITH_APP".as_ref(), Some("1".as_ref()))));
        assert!(envs.contains(&("FREEFALL_OWNER_TOKEN".as_ref(), None)));

        let owned = command_owned(Path::new("python.exe"), addr);
        let owned_args: Vec<_> = owned.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(owned_args.contains(&"--owner-token-stdin".to_string()));
        let owned_envs: Vec<_> = owned.get_envs().collect();
        assert!(
            owned_envs.contains(&("FREEFALL_OWNER_TOKEN".as_ref(), None)),
            "owner token must not enter child process environment (#2275)"
        );
    }

    #[test]
    fn port_zero_is_refused_before_looking_for_a_bundled_brain() {
        let exe = Path::new("freefall-windows.exe");
        let error = ensure_with("ws://127.0.0.1:0/v1/session", exe, Duration::ZERO, None)
            .err()
            .expect("port 0 cannot be used to reach the brain");
        assert!(error.contains("port 0"), "{error}");
    }

    #[test]
    fn nothing_starts_outside_an_install_or_when_a_brain_listens() {
        let exe = Path::new("freefall-windows.exe");
        let addr = free_addr();
        let ensured = ensure(&format!("ws://{addr}/v1/session"), exe, START_WAIT).unwrap();
        assert!(ensured.started.is_none() && ensured.owner_token.is_none());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let ensured = ensure(&url, exe, START_WAIT).unwrap();
        assert!(ensured.started.is_none() && ensured.owner_token.is_none());
        assert_eq!(ensured.url, url);
        assert!(ensure("ws://example.com:8765/v1/session", exe, START_WAIT).is_err());

        // With a launcher token for a listening brain, that token is kept.
        let token = Some(owner::random_hex().unwrap());
        let ensured = ensure_with(&url, exe, START_WAIT, token.clone()).unwrap();
        assert_eq!(ensured.owner_token, token);
        let gone = format!("ws://{addr}/v1/session");
        let ensured = ensure_with(&gone, exe, START_WAIT, token).unwrap();
        assert!(ensured.started.is_none() && ensured.owner_token.is_none());
    }

    #[test]
    fn a_missing_brain_program_says_so() {
        let err = StartedBrain::start(Command::new("freefall-no-such-python"), free_addr(), START_WAIT)
            .err()
            .unwrap();
        assert!(
            err.starts_with("cannot start the bundled brain (freefall-no-such-python):"),
            "{err}"
        );
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_exits_at_once_reports_its_own_output() {
        let cmd = sh("echo 'brain python: test'; echo 'ModuleNotFoundError: No module named freefall' >&2; exit 3");
        let addr = free_addr();
        let err = StartedBrain::start(cmd, addr, START_WAIT).err().unwrap();
        assert!(
            err.starts_with(&format!("the brain exited (exit code 3) before it listened on {addr}.")),
            "{err}"
        );
        assert!(
            err.contains("\nbrain: ModuleNotFoundError: No module named freefall"),
            "{err}"
        );
        assert!(err.contains("\nbrain: brain python: test"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_brain_that_never_listens_is_stopped() {
        let start = Instant::now();
        let err = StartedBrain::start(sh("exec sleep 30"), free_addr(), Duration::from_millis(500))
            .err()
            .unwrap();
        assert!(err.contains("did not listen"), "{err}");
        assert!(err.ends_with("It printed nothing."), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10), "stopped, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn a_listening_brain_is_used_and_stopped_on_drop() {
        // A stand-in brain that prints a note and then listens until killed.
        let addr = free_addr();
        let script = format!(
            "echo 'note: model x needs KEY, which is not set'; \
             exec python3 -c 'import socket, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); time.sleep(60)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        assert_eq!(brain.notes(), ["note: model x needs KEY, which is not set"]);
        assert!(brain.exited().is_none(), "still running");
        drop(brain);
        assert!(!listening(addr), "the brain stopped with the run");
    }

    /// A stand-in brain that listens and leaves a child holding its output
    /// open, the way a checker subprocess it started does.
    #[cfg(unix)]
    fn with_a_leftover_child(addr: SocketAddr) -> (Command, PathBuf) {
        let pidfile = std::env::temp_dir().join(format!("freefall-leftover-{}-{}", std::process::id(), addr.port()));
        let script = format!(
            "sleep 60 & echo $! > {}; exec python3 -c 'import socket, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); \
             s.listen(); time.sleep(60)'",
            pidfile.display(),
            addr.port()
        );
        (sh(&script), pidfile)
    }

    #[cfg(unix)]
    fn kill_leftover(pidfile: &Path) {
        let pid = std::fs::read_to_string(pidfile).unwrap_or_default().trim().to_string();
        if !pid.is_empty() {
            let _ = std::process::Command::new("kill").args(["-9", &pid]).status();
        }
        let _ = std::fs::remove_file(pidfile);
    }

    #[cfg(unix)]
    #[test]
    fn dropping_the_brain_does_not_wait_for_a_process_it_left_behind() {
        // The brain's own child inherits its stdout and stderr, so those
        // pipes stay open after the brain is killed. A client that waits for
        // the pipes to close never finishes quitting.
        let addr = free_addr();
        let (cmd, pidfile) = with_a_leftover_child(addr);
        let brain = StartedBrain::start(cmd, addr, Duration::from_secs(20)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(brain);
            let _ = tx.send(());
        });
        let dropped = rx.recv_timeout(Duration::from_secs(10));
        kill_leftover(&pidfile);
        assert!(
            dropped.is_ok(),
            "dropping the brain never returned: a process it started held its output open"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stopping_says_when_a_process_the_brain_started_still_holds_its_output() {
        let addr = free_addr();
        let (cmd, pidfile) = with_a_leftover_child(addr);
        let mut brain = StartedBrain::start(cmd, addr, Duration::from_secs(20)).unwrap();
        let why = brain.stop_within(Duration::from_secs(2));
        kill_leftover(&pidfile);
        let why = why.expect("a process still held the brain's output open, so stopping had something to say");
        assert!(why.contains("output was still open 2 s after it stopped"), "{why}");
        // Safe to repeat: nothing left to wait for.
        assert_eq!(brain.stop_within(Duration::from_secs(2)), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_dies_during_the_run_says_why() {
        let addr = free_addr();
        let script = format!(
            "exec python3 -c 'import socket, sys, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); \
             time.sleep(1); print(\"error: boom\", file=sys.stderr); sys.exit(4)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let why = loop {
            if let Some(why) = brain.exited() {
                break why;
            }
            assert!(Instant::now() < deadline, "the stand-in brain should exit");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(
            why,
            "the brain exited (exit code 4) during the run. Its output:\nbrain: error: boom"
        );
    }

    #[test]
    fn a_brain_whose_stdin_closes_gets_to_clean_up_before_any_kill() {
        // A stand-in brain that listens, and on stdin EOF writes a marker
        // (as the real one deletes its control file) a moment later.
        let addr = free_addr();
        let marker = std::env::temp_dir().join(format!("freefall-brain-cleanup-{}", addr.port()));
        let _ = std::fs::remove_file(&marker);
        // CI sets FREEFALL_PYTHON; elsewhere the Python on PATH.
        let python = std::env::var("FREEFALL_PYTHON")
            .unwrap_or_else(|_| (if cfg!(windows) { "python" } else { "python3" }).into());
        let mut cmd = Command::new(python);
        cmd.arg("-c")
            .arg(format!(
                "import socket, sys, time; s = socket.socket(); s.bind(('127.0.0.1', {})); s.listen(); \
                 sys.stdin.buffer.read(); time.sleep(0.3); open(sys.argv[1], 'w').close()",
                addr.port()
            ))
            .arg(&marker);
        let brain = StartedBrain::start(cmd, addr, Duration::from_secs(20)).unwrap();
        drop(brain);
        assert!(marker.exists(), "killed before its cleanup ran");
        std::fs::remove_file(&marker).unwrap();
    }

    #[test]
    fn resolve_app_brain_python_blocks_installed_and_untrusted_venv_walks() {
        let base = std::env::temp_dir().join(format!("freefall-brain-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // 1. Bundled installer Python always wins and runs isolated (-I).
        let inst = base.join("Program Files").join("Freefall");
        let bundled_py = inst.join("brain").join("python").join("python.exe");
        let exe_inst = inst.join("bin").join("freefall-app.exe");
        std::fs::create_dir_all(bundled_py.parent().unwrap()).unwrap();
        std::fs::create_dir_all(exe_inst.parent().unwrap()).unwrap();
        std::fs::write(&bundled_py, b"").unwrap();
        std::fs::write(&exe_inst, b"").unwrap();
        let (py, flags, is_bundled) = resolve_app_brain_python(&exe_inst).expect("bundled python");
        assert_eq!(py, bundled_py);
        assert!(is_bundled && flags.contains(&"-I"));

        // 2. Program Files install without bundled python NEVER falls back to an ancestor .venv.
        std::fs::remove_file(&bundled_py).unwrap();
        let fake_venv = base.join(".venv").join("Scripts").join("python.exe");
        std::fs::create_dir_all(fake_venv.parent().unwrap()).unwrap();
        std::fs::create_dir_all(base.join("src").join("freefall")).unwrap();
        std::fs::create_dir_all(base.join("clients")).unwrap();
        std::fs::write(&fake_venv, b"").unwrap();
        std::fs::write(base.join("pyproject.toml"), b"").unwrap();
        std::fs::write(base.join("src").join("freefall").join("__init__.py"), b"").unwrap();
        std::fs::write(base.join("clients").join("Cargo.toml"), b"").unwrap();
        assert!(resolve_app_brain_python(&exe_inst).is_none());

        // 3. Custom MSI install folder (e.g. C:\Freefall\bin\) with freefall.cmd never walks up.
        let custom_msi = base.join("Freefall");
        let exe_custom = custom_msi.join("bin").join("freefall-app.exe");
        std::fs::create_dir_all(exe_custom.parent().unwrap()).unwrap();
        std::fs::write(custom_msi.join("freefall.cmd"), b"@echo off\n").unwrap();
        std::fs::write(&exe_custom, b"").unwrap();
        assert!(resolve_app_brain_python(&exe_custom).is_none());

        // 4. Random non-repo folder with a stray .venv is rejected.
        let random_dir = base.join("stray");
        let stray_venv = random_dir.join(".venv").join("Scripts").join("python.exe");
        let stray_exe = random_dir.join("freefall-app.exe");
        std::fs::create_dir_all(stray_venv.parent().unwrap()).unwrap();
        std::fs::write(&stray_venv, b"").unwrap();
        std::fs::write(&stray_exe, b"").unwrap();
        // Remove base repo markers so ancestor walk cannot match `base` either.
        std::fs::remove_file(base.join("clients").join("Cargo.toml")).unwrap();
        assert!(resolve_app_brain_python(&stray_exe).is_none());

        // 5. Genuine dev checkout (`repo/clients/target/release/freefall-app.exe`) resolves `.venv`.
        let repo = base.join("dev-repo");
        let dev_venv = repo.join(".venv").join("Scripts").join("python.exe");
        let dev_exe = repo
            .join("clients")
            .join("target")
            .join("release")
            .join("freefall-app.exe");
        std::fs::create_dir_all(dev_venv.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dev_exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(repo.join("src").join("freefall")).unwrap();
        std::fs::write(&dev_venv, b"").unwrap();
        std::fs::write(&dev_exe, b"").unwrap();
        std::fs::write(repo.join("pyproject.toml"), b"").unwrap();
        std::fs::write(repo.join("src").join("freefall").join("__init__.py"), b"").unwrap();
        std::fs::write(repo.join("clients").join("Cargo.toml"), b"").unwrap();
        let (py2, flags2, is_bundled2) = resolve_app_brain_python(&dev_exe).expect("dev venv");
        assert_eq!(py2, dev_venv);
        assert!(!is_bundled2 && !flags2.contains(&"-I"));

        // 5b. An unrelated `bin/freefall-app.exe` placed inside a folder that happens to
        //     have repo-like files above it is still rejected (must be under `clients/target/`).
        let decoy_exe = repo.join("bin").join("freefall-app.exe");
        std::fs::create_dir_all(decoy_exe.parent().unwrap()).unwrap();
        std::fs::write(&decoy_exe, b"").unwrap();
        assert!(resolve_app_brain_python(&decoy_exe).is_none());

        // 6. Setup script filename sanitization and uniqueness shape.
        let name = setup_script_filename("llama-server/../bad", 42, 0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
        assert_eq!(name, "freefall-llama-serverbad-42-0123456789abcdeffedcba9876543210.ps1");
        assert!(!name.contains("..") && !name.contains('/') && !name.contains('\\'));

        // 7. On-demand elevation handoff CLI parser.
        assert_eq!(parse_replace_pid(["--replace-pid", "12345"]), Some(12345));
        assert_eq!(parse_replace_pid(["--foo", "--replace-pid=9876"]), Some(9876));
        assert_eq!(parse_replace_pid(["--replace-pid", "0"]), None);
        assert_eq!(parse_replace_pid(["--replace-pid", "abc"]), None);
        assert_eq!(parse_replace_pid(["--replace-pid"]), None);
        assert_eq!(parse_replace_pid(["--other"]), None);

        let _ = std::fs::remove_dir_all(&base);
    }
}
