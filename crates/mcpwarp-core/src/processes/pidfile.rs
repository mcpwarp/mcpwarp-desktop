//! `<run>/<name>.<generation>.json` per running child (one file per run, so
//! a predecessor that is still stopping can't delete it), so a child left behind by an app
//! that died (macOS has no parent-death signal) is killed at the next
//! start. A pid is killed only if its start time still matches, so a
//! reused pid is never touched.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PidFile {
    pub pid: u32,
    /// The child leads its own process group.
    pub pgid: u32,
    /// Unix seconds, as the OS reports it.
    pub start_time: u64,
    pub exe: String,
}

fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

/// When `pid` started (Unix seconds), if it is running.
pub fn start_time(pid: u32) -> Option<u64> {
    let mut sys = System::new();
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid).map(|p| p.start_time())
}

/// Records a freshly spawned child. A pid the OS doesn't know (a test
/// double) is not recorded.
pub fn write(dir: &Path, name: &str, pid: u32, exe: &str) {
    let Some(start_time) = start_time(pid) else {
        return;
    };
    let file = PidFile {
        pid,
        pgid: pid,
        start_time,
        exe: exe.to_owned(),
    };
    let r = std::fs::create_dir_all(dir).and_then(|()| {
        std::fs::write(
            path(dir, name),
            serde_json::to_vec(&file).unwrap_or_default(),
        )
    });
    if let Err(e) = r {
        tracing::warn!(error = %e, name, "could not write the pidfile");
    }
}

pub fn remove(dir: &Path, name: &str) {
    let _ = std::fs::remove_file(path(dir, name));
}

fn kill_group(f: &PidFile) {
    #[cfg(unix)]
    {
        // SAFETY: plain syscall; the group was checked to still be ours.
        unsafe {
            libc::killpg(f.pgid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let mut sys = System::new();
        let pid = Pid::from_u32(f.pid);
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        if let Some(p) = sys.process(pid) {
            p.kill();
        }
    }
}

/// Kills every recorded child that is still the same process, and deletes
/// every pidfile. Returns the pids it killed.
pub fn sweep(dir: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut killed = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        if let Some(f) = std::fs::read(&p)
            .ok()
            .and_then(|b| serde_json::from_slice::<PidFile>(&b).ok())
            && start_time(f.pid) == Some(f.start_time)
        {
            tracing::warn!(
                pid = f.pid,
                exe = f.exe,
                "killing a server left over from a previous run"
            );
            kill_group(&f);
            killed.push(f.pid);
        }
        let _ = std::fs::remove_file(&p);
    }
    killed
}
