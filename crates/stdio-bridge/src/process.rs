//! The process layer: spawn a child in its own process group (Unix) or job
//! object (Windows) with piped stdio, stop it gracefully, report its exit.
//! `npm`/`node` and `uv` spawn grandchildren, so signals always go to the
//! whole group, never just the pid.

use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

/// Go's `syscall.ForkLock`. A child forked while a socket of ours is open
/// holds it until it execs, and for good where close-on-exec is set in a
/// second step (macOS has no `SOCK_CLOEXEC`), so a listener we close can
/// keep its port in some unrelated child. Spawns hold this for writing
/// until the child has exec'd; code whose sockets must not outlive their
/// close (a port picked for a child) opens and closes them holding it for
/// reading.
pub static FORK_LOCK: RwLock<()> = RwLock::new(());

/// What to run. Resolved by the caller; nothing here looks at config.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchSpec {
    /// A path, or a bare name looked up on the child's `PATH`.
    pub program: String,
    pub args: Vec<String>,
    /// Set on top of the inherited environment, or as the whole environment
    /// with `clear_env`.
    pub env: Vec<(String, String)>,
    /// Start from an empty environment instead of this process's.
    pub clear_env: bool,
    pub cwd: Option<PathBuf>,
}

/// Arguments and env values may hold secrets: only counts and names show.
impl std::fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("program", &self.program)
            .field("args", &self.args.len())
            .field(
                "env",
                &self.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            )
            .field("clear_env", &self.clear_env)
            .field("cwd", &self.cwd)
            .finish()
    }
}

/// How a child ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    /// `SIGTERM` and the like (Unix).
    pub signal: Option<String>,
    pub uptime: Duration,
}

/// Graceful stop: close stdin, wait `eof_grace`; then `SIGTERM` to the
/// group (Windows: terminate the job), wait `term_grace`; then `SIGKILL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopTimings {
    pub eof_grace: Duration,
    pub term_grace: Duration,
}

impl Default for StopTimings {
    fn default() -> Self {
        Self {
            eof_grace: Duration::from_secs(2),
            term_grace: Duration::from_secs(2),
        }
    }
}

pub struct ChildPipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

/// A running child. Dropping it kills the direct child (process-wrap's
/// `KillOnDrop`); use [`stop`](Self::stop) to end the whole tree politely.
pub struct ChildProcess {
    child: Box<dyn ChildWrapper>,
    pid: u32,
    started: Instant,
    exit: Option<Exit>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ParentDeathSignal;

#[cfg(target_os = "linux")]
impl process_wrap::tokio::CommandWrapper for ParentDeathSignal {
    fn pre_spawn(
        &mut self,
        command: &mut tokio::process::Command,
        _: &CommandWrap,
    ) -> io::Result<()> {
        // Caveat: Linux sends the signal when the *thread* that forked exits,
        // not the process. Spawns happen on tokio worker threads, which live
        // as long as the runtime; a spawn from a short-lived thread (e.g.
        // `spawn_blocking`) could kill the child early.
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: prctl and getppid are async-signal-safe and touch no
        // shared state.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // The parent may have died before prctl took effect.
                if libc::getppid() != parent {
                    return Err(io::Error::other("the parent exited during spawn"));
                }
                Ok(())
            });
        }
        Ok(())
    }
}

impl ChildProcess {
    pub fn spawn(spec: &LaunchSpec) -> io::Result<(Self, ChildPipes)> {
        let mut cmd = tokio::process::Command::new(&spec.program);
        if spec.clear_env {
            cmd.env_clear();
        }
        cmd.args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        let mut wrap = CommandWrap::from(cmd);
        #[cfg(unix)]
        wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(target_os = "linux")]
        wrap.wrap(ParentDeathSignal);
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;
            wrap.wrap(process_wrap::tokio::CreationFlags(CREATE_NO_WINDOW));
            wrap.wrap(process_wrap::tokio::JobObject);
        }
        wrap.wrap(KillOnDrop);
        // Returns once the child has exec'd (or failed to).
        let mut child = {
            let _fork = FORK_LOCK.write().unwrap_or_else(|e| e.into_inner());
            wrap.spawn()?
        };
        let pid = child.id().unwrap_or_default();
        let missing = || io::Error::other("child pipes missing");
        let pipes = ChildPipes {
            stdin: child.stdin().take().ok_or_else(missing)?,
            stdout: child.stdout().take().ok_or_else(missing)?,
            stderr: child.stderr().take().ok_or_else(missing)?,
        };
        Ok((
            Self {
                child,
                pid,
                started: Instant::now(),
                exit: None,
            },
            pipes,
        ))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Waits for the child to exit, then kills whatever is left of its
    /// group (grandchildren it didn't take along).
    pub async fn wait(&mut self) -> Exit {
        if let Some(e) = &self.exit {
            return e.clone();
        }
        let status = self.child.wait().await;
        self.kill_group();
        let exit = to_exit(status.ok(), self.started.elapsed());
        self.exit = Some(exit.clone());
        exit
    }

    /// The graceful stop, for a child whose stdin the caller already
    /// closed. Returns within `eof_grace + term_grace` plus reaping.
    pub async fn stop(&mut self, t: StopTimings) -> Exit {
        if let Ok(e) = tokio::time::timeout(t.eof_grace, self.wait()).await {
            return e;
        }
        #[cfg(unix)]
        {
            let _ = self.child.signal(libc::SIGTERM);
            if let Ok(e) = tokio::time::timeout(t.term_grace, self.wait()).await {
                return e;
            }
        }
        let _ = self.child.start_kill();
        self.wait().await
    }

    fn kill_group(&mut self) {
        #[cfg(unix)]
        {
            let _ = self.child.signal(libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = self.child.start_kill();
        }
    }
}

fn to_exit(status: Option<ExitStatus>, uptime: Duration) -> Exit {
    let code = status.and_then(|s| s.code());
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.and_then(|s| s.signal()).map(signal_name)
    };
    #[cfg(not(unix))]
    let signal = None;
    Exit {
        code,
        signal,
        uptime,
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        libc::SIGILL => "SIGILL".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGBUS => "SIGBUS".into(),
        libc::SIGFPE => "SIGFPE".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        libc::SIGTERM => "SIGTERM".into(),
        n => format!("signal {n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_arguments_or_env_values() {
        let spec = LaunchSpec {
            program: "npx".into(),
            args: vec!["--token=hunter2".into()],
            env: vec![("API_KEY".into(), "s3cret".into())],
            clear_env: false,
            cwd: None,
        };
        let shown = format!("{spec:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("s3cret"),
            "{shown}"
        );
        assert!(
            shown.contains("npx") && shown.contains("API_KEY"),
            "{shown}"
        );
    }
}
