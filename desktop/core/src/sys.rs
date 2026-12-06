//! The `Sys` seam (DESIGN §5.1) — the only place that spawns processes,
//! opens sockets, sends signals, and touches files. Tests inject the
//! `FakeSys` from `crate::testing`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use url::Url;

use crate::consts::{PROBE_TIMEOUT, RUN_TIMEOUT};
use crate::env::child_env;

/// THE only process constructor in this crate: every child goes through
/// it, and on Windows it is created with the `CREATE_NO_WINDOW` flag, so
/// the GUI-subsystem desktop app never spawns a console (a bare
/// `std::process::Command` would, for EVERY child — `wmic` and
/// `taskkill` flash consoles too).
fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)] // mut is only used in the (windows) cfg block
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Output of one short-lived command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl RunOutput {
    /// `code == Some(0)`.
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// stdout + stderr in one string (for diagnostics).
    pub fn combined(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.clone()
        } else if self.stdout.is_empty() {
            self.stderr.clone()
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

/// Outcome of a readiness probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Status(u16),
    /// TCP connect accepted, no HTTP spoken (https only, until #374
    /// swaps in a CA-verified GET — design #377 §6 T3).
    Listening,
    Unreachable,
}

/// Signals the reaper / stop path can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Interrupt,
    Kill,
}

/// How to spawn the session sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Truncated, 0600, receives stdout+stderr.
    pub log: PathBuf,
}

/// A spawned sidecar child.
pub trait Child: Send {
    fn pid(&self) -> u32;
    /// `Some(exit)` once exited; `exit == None` = killed by signal.
    fn try_wait(&mut self) -> io::Result<Option<Option<i32>>>;
    /// unix: `kill(pid, SIGINT)`; windows: `kill()`.
    fn interrupt(&mut self);
    /// SIGKILL / TerminateProcess; errors ignored (already dead).
    fn kill(&mut self);
}

/// The side-effect seam.
pub trait Sys: Send {
    /// RUN_TIMEOUT; `NotFound` if the program is missing.
    fn run(&self, program: &Path, args: &[&str]) -> io::Result<RunOutput>;
    fn spawn(&self, spec: SpawnSpec) -> io::Result<Box<dyn Child>>;
    /// GET, PROBE_TIMEOUT, no redirects followed.
    fn probe(&self, url: &Url) -> Probe;
    /// `Ok(None)` if NotFound.
    fn read(&self, path: &Path) -> io::Result<Option<String>>;
    /// mkdir -p, tmp+rename, 0600.
    fn write_private(&self, path: &Path, contents: &str) -> io::Result<()>;
    /// NotFound = Ok.
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// `ps -o command= -p <pid>`; None if not alive.
    fn cmdline_of(&self, pid: u32) -> Option<String>;
    fn signal(&self, pid: u32, sig: Signal);
    fn sleep(&self, d: Duration);
    fn now(&self) -> std::time::Instant;
}

/// The real implementation. `child_env` =
/// `env::child_env(std::env::vars_os())` at construction: the sanitized
/// parent with the web token removed and `PEAKBOT_NO_OPEN=1` appended.
/// Captured once; later parent mutations are not observed.
pub struct RealSys {
    child_env: Vec<(OsString, OsString)>,
    run_timeout: Duration,
}

impl RealSys {
    /// Capture the child environment once from the current process env.
    pub fn new() -> RealSys {
        Self {
            child_env: child_env(std::env::vars_os()),
            run_timeout: RUN_TIMEOUT,
        }
    }

    /// Overrides the `run` timeout (test-only helper). Not part of the
    /// locked §5.1 surface.
    pub fn with_run_timeout(timeout: Duration) -> RealSys {
        Self {
            child_env: child_env(std::env::vars_os()),
            run_timeout: timeout,
        }
    }

    /// **Test-only addition:** overrides the child environment and the
    /// `run` timeout so integration tests can use deterministic env
    /// values without mutating the actual process environment. Not
    /// part of the locked §5.1 surface.
    #[cfg(test)]
    fn with_env(parent_env: Vec<(OsString, OsString)>) -> RealSys {
        Self {
            child_env: child_env(parent_env),
            run_timeout: RUN_TIMEOUT,
        }
    }
}

impl Default for RealSys {
    fn default() -> Self {
        Self::new()
    }
}

impl Sys for RealSys {
    /// `env_clear` + `child_env`, stdin null,
    /// stdout/stderr piped and drained on two reader threads, `try_wait`
    /// polled until the timeout then kill → `Err(TimedOut)`. `NotFound`
    /// if the program is missing.
    fn run(&self, program: &Path, args: &[&str]) -> io::Result<RunOutput> {
        let mut child = command(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .envs(self.child_env.iter().cloned())
            .spawn()?;
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let out_thread = thread::spawn(move || drain(stdout));
        let err_thread = thread::spawn(move || drain(stderr));
        let deadline = Instant::now() + self.run_timeout;
        loop {
            match child.try_wait()? {
                Some(status) => {
                    let stdout = out_thread.join().unwrap_or_default();
                    let stderr = err_thread.join().unwrap_or_default();
                    return Ok(RunOutput {
                        code: status.code(),
                        stdout,
                        stderr,
                    });
                }
                None => {
                    if Instant::now() >= deadline {
                        child.kill().ok();
                        let _ = child.wait();
                        // Detach the readers on timeout: a grandchild may
                        // have inherited the pipes (no process group by
                        // design, §2), and joining would block past the
                        // timeout. The result is discarded anyway.
                        drop(out_thread);
                        drop(err_thread);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "sidecar command timed out",
                        ));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// `env_clear` + `child_env`, stdin null, stdout+stderr
    /// → `spec.log` (truncated, 0600 on unix).
    fn spawn(&self, spec: SpawnSpec) -> io::Result<Box<dyn Child>> {
        if let Some(parent) = spec.log.parent() {
            fs::create_dir_all(parent)?;
        }
        let log_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&spec.log)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&spec.log, fs::Permissions::from_mode(0o600))?;
        }
        let child = command(&spec.program)
            .args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file.try_clone()?))
            .stderr(Stdio::from(log_file))
            .env_clear()
            .envs(self.child_env.iter().cloned())
            .spawn()?;
        Ok(Box::new(RealChild(child)))
    }

    /// GET with PROBE_TIMEOUT, no redirects. Any HTTP status (incl.
    /// 4xx/5xx) → `Status(code)`; transport-level failure →
    /// `Unreachable`. https URLs get a plain TCP connect (core ureq has
    /// no TLS — design #377 §6 T3; #374 replaces this branch).
    fn probe(&self, url: &Url) -> Probe {
        if url.scheme() == "https" {
            let addr: std::net::SocketAddr = format!("127.0.0.1:{}", url.port().unwrap_or(443))
                .parse()
                .expect("a loopback addr is valid");
            return match std::net::TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) {
                Ok(_) => Probe::Listening,
                Err(_) => Probe::Unreachable,
            };
        }
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(PROBE_TIMEOUT))
            .max_redirects(0)
            // 4xx/5xx must surface as Probe::Status, not as an error we
            // would misreport as Unreachable.
            .http_status_as_error(false)
            .build();
        let agent = ureq::Agent::new_with_config(config);
        match agent.get(url.as_str()).call() {
            Ok(resp) => Probe::Status(resp.status().as_u16()),
            // Belt and braces: even if the flag is ever flipped, a
            // status code is a status code, not "unreachable".
            Err(ureq::Error::StatusCode(code)) => Probe::Status(code),
            Err(_) => Probe::Unreachable,
        }
    }

    fn read(&self, path: &Path) -> io::Result<Option<String>> {
        match fs::read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write_private(&self, path: &Path, contents: &str) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(contents.as_bytes())?;
            f.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn cmdline_of(&self, pid: u32) -> Option<String> {
        #[cfg(unix)]
        {
            let out = command("ps")
                .args(["-o", "command=", "-p", &pid.to_string()])
                .env_clear()
                .envs(self.child_env.iter().cloned())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let cmd = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!cmd.is_empty()).then_some(cmd)
        }
        #[cfg(windows)]
        {
            // Not exercised (unix is the only tested target); best
            // effort via wmic.
            let out = command("wmic")
                .args([
                    "process",
                    "where",
                    &format!("ProcessId={pid}"),
                    "get",
                    "CommandLine",
                ])
                .env_clear()
                .envs(self.child_env.iter().cloned())
                .output()
                .ok()?;
            let cmd = String::from_utf8_lossy(&out.stdout)
                .lines()
                .nth(1)?
                .trim()
                .to_string();
            (!cmd.is_empty() && cmd != "No Instance(s) Available.").then_some(cmd)
        }
    }

    fn signal(&self, pid: u32, sig: Signal) {
        #[cfg(unix)]
        {
            let code = match sig {
                Signal::Interrupt => libc::SIGINT,
                Signal::Kill => libc::SIGKILL,
            };
            let _ = unsafe { libc::kill(pid as libc::pid_t, code) };
        }
        #[cfg(windows)]
        {
            // No signal delivery on Windows; best effort via taskkill.
            let pid_s = pid.to_string();
            let args: Vec<String> = match sig {
                Signal::Interrupt => vec!["/pid".into(), pid_s],
                Signal::Kill => vec!["/pid".into(), pid_s, "/f".into()],
            };
            let _ = command("taskkill")
                .args(&args)
                .env_clear()
                .envs(self.child_env.iter().cloned())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn sleep(&self, d: Duration) {
        thread::sleep(d);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A spawned sidecar child (§5.1 `Child`).
struct RealChild(std::process::Child);

impl Child for RealChild {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn try_wait(&mut self) -> io::Result<Option<Option<i32>>> {
        Ok(self.0.try_wait()?.map(|status| status.code()))
    }

    fn interrupt(&mut self) {
        #[cfg(unix)]
        {
            // kill(pid, SIGINT); errors ignored (the child may be gone).
            let _ = unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGINT) };
        }
        #[cfg(windows)]
        {
            // Windows has no SIGINT; terminate (DESIGN §2 keeps the
            // Windows differences in RealSys).
            self.0.kill().ok();
        }
    }

    fn kill(&mut self) {
        // SIGKILL / TerminateProcess; errors ignored (already dead).
        self.0.kill().ok();
    }
}

/// Read a pipe to EOF on a helper thread (so `run` never deadlocks on a
/// full pipe buffer).
fn drain(mut reader: impl Read + Send + 'static) -> String {
    let mut s = String::new();
    let _ = reader.read_to_string(&mut s);
    s
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Issue #502: the actual child process (via real `run`) must see
    /// the AppImage-sanitized env — not the raw parent env. The
    /// `with_env` test seam injects a deterministic parent env so the
    /// test is CI-deterministic.
    ///
    /// Proves (real child, no FakeSys):
    ///   - LD_LIBRARY_PATH AppImage entries stripped
    ///   - PEAKBOT_WEB_TOKEN removed
    ///   - PEAKBOT_NO_OPEN=1 present
    ///   - PATH AppImage entries stripped
    #[test]
    fn real_sys_child_env_is_sanitized_and_overlaid() {
        // Build an AppImage-shaped parent env via the test seam.
        let parent: Vec<(OsString, OsString)> = vec![
            ("APPDIR".into(), "/tmp/.mount_real".into()),
            ("APPIMAGE".into(), "/tmp/x.AppImage".into()),
            ("ARGV0".into(), "peakbot-desktop".into()),
            ("OWD".into(), "/tmp".into()),
            (
                "PATH".into(),
                "/tmp/.mount_real/usr/bin:/usr/bin:/opt/local/bin".into(),
            ),
            (
                "LD_LIBRARY_PATH".into(),
                "/tmp/.mount_real/usr/lib:/usr/lib/x86_64-linux-gnu".into(),
            ),
            ("HOME".into(), "/home/u".into()),
            ("PEAKBOT_WEB_TOKEN".into(), "real-secret".into()),
            ("PEAKBOT_NO_OPEN".into(), "0".into()),
        ];

        // with_env is the test-only seam for injecting a parent env
        // into RealSys (required for #502 deterministic tests).
        let sys = RealSys::with_env(parent);

        // Child command: `env` prints the full environment.
        let out = sys.run(Path::new("env"), &[]).expect("env command runs");

        // Build a map of the child's env for assertions.
        let child_env: std::collections::HashMap<String, String> = out
            .stdout
            .lines()
            .filter_map(|l| {
                let parts: Vec<&str> = l.splitn(2, '=').collect();
                if parts.len() == 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            })
            .collect();

        // APPDIR plumbing must be gone.
        for key in ["APPDIR", "APPIMAGE", "ARGV0", "OWD"] {
            assert!(
                !child_env.contains_key(key),
                "{key} must be removed in the child env; child saw: {:?}",
                child_env.get(key)
            );
        }

        // PATH: non-AppImage entries only.
        let child_path = child_env
            .get("PATH")
            .expect("PATH must be present in child env");
        assert!(
            !child_path.starts_with("/tmp/.mount_real"),
            "PATH must not start with an APPDIR entry; got {child_path:?}"
        );
        assert!(
            child_path.contains("/usr/bin"),
            "PATH must keep non-APPDIR entries; got {child_path:?}"
        );

        // LD_LIBRARY_PATH: non-AppImage entries only.
        let child_ld = child_env
            .get("LD_LIBRARY_PATH")
            .expect("LD_LIBRARY_PATH must be present in child env");
        assert!(
            !child_ld.starts_with("/tmp/.mount_real"),
            "LD_LIBRARY_PATH must not start with an APPDIR entry; got {child_ld:?}"
        );
        assert!(
            child_ld.contains("/usr/lib/x86_64-linux-gnu"),
            "LD_LIBRARY_PATH must keep non-APPDIR entries; got {child_ld:?}"
        );

        // Token removed.
        assert!(
            !child_env.contains_key("PEAKBOT_WEB_TOKEN"),
            "PEAKBOT_WEB_TOKEN must be removed; child saw: {:?}",
            child_env.get("PEAKBOT_WEB_TOKEN")
        );

        // No-open normalized to exactly 1.
        assert_eq!(
            child_env.get("PEAKBOT_NO_OPEN"),
            Some(&"1".to_string()),
            "PEAKBOT_NO_OPEN must be exactly 1; child saw: {:?}",
            child_env.get("PEAKBOT_NO_OPEN")
        );
    }

    /// Same as above but via `spawn` — the session child's env path
    /// (the original #502 bug). The spawned child writes its env to
    /// a file; the parent reads it back and asserts.
    #[test]
    fn real_sys_spawn_child_env_is_sanitized_and_overlaid() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("child_env.txt");
        let log_file = dir.path().join("session.log");

        // The child command: write the env to env_file, exit 0.
        let script = dir.path().join("write_env.sh");
        let script_body = format!("#!/bin/sh\nenv > {}\n", env_file.to_string_lossy());
        std::fs::write(&script, script_body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Build an AppImage-shaped parent env via the test seam.
        let parent: Vec<(OsString, OsString)> = vec![
            ("APPDIR".into(), "/tmp/.mount_spawn".into()),
            ("APPIMAGE".into(), "/tmp/y.AppImage".into()),
            ("ARGV0".into(), "peakbot-desktop".into()),
            ("OWD".into(), "/tmp".into()),
            ("PATH".into(), "/tmp/.mount_spawn/usr/bin:/usr/bin".into()),
            (
                "LD_LIBRARY_PATH".into(),
                "/tmp/.mount_spawn/usr/lib:/usr/lib/x86_64-linux-gnu".into(),
            ),
            ("HOME".into(), "/home/u".into()),
            ("PEAKBOT_WEB_TOKEN".into(), "spawn-secret".into()),
            ("PEAKBOT_NO_OPEN".into(), "0".into()),
        ];

        let sys = RealSys::with_env(parent);

        let mut child = sys
            .spawn(SpawnSpec {
                program: script,
                args: vec![],
                log: log_file,
            })
            .expect("spawn the child");

        // Wait for the child to exit (it's fast).
        let exit = loop {
            if let Some(code) = child.try_wait().unwrap() {
                break code;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(exit, Some(0), "the child must exit 0");

        // Read the env the child saw.
        let child_env_text = std::fs::read_to_string(&env_file).expect("read child env");
        let child_env: std::collections::HashMap<String, String> = child_env_text
            .lines()
            .filter_map(|l| {
                let parts: Vec<&str> = l.splitn(2, '=').collect();
                if parts.len() == 2 {
                    Some((parts[0].to_string(), parts[1].to_string()))
                } else {
                    None
                }
            })
            .collect();

        // Same assertions as the `run` test.
        for key in ["APPDIR", "APPIMAGE", "ARGV0", "OWD"] {
            assert!(
                !child_env.contains_key(key),
                "spawned child must not see {key}"
            );
        }
        assert!(
            !child_env.contains_key("PEAKBOT_WEB_TOKEN"),
            "spawned child must not see PEAKBOT_WEB_TOKEN"
        );
        assert_eq!(
            child_env.get("PEAKBOT_NO_OPEN"),
            Some(&"1".to_string()),
            "spawned child must see PEAKBOT_NO_OPEN=1"
        );
        let child_path = child_env
            .get("PATH")
            .expect("PATH present in spawned child");
        assert!(
            !child_path.starts_with("/tmp/.mount_spawn"),
            "spawned child PATH must not start with APPDIR entry"
        );
        let child_ld = child_env
            .get("LD_LIBRARY_PATH")
            .expect("LD_LIBRARY_PATH present in spawned child");
        assert!(
            !child_ld.starts_with("/tmp/.mount_spawn"),
            "spawned child LD_LIBRARY_PATH must not start with APPDIR entry"
        );
    }
}
