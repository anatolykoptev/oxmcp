use std::io;
use std::mem::MaybeUninit;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::time::Duration;

pub(crate) struct ProcessGroup(Option<libc::pid_t>);

impl ProcessGroup {
    pub(crate) fn new(pid: u32) -> Self {
        Self(Some(pid as libc::pid_t))
    }

    pub(crate) async fn wait_for_exit(&self) -> io::Result<()> {
        let Some(pid) = self.0 else {
            return Ok(());
        };
        // Most discovery processes exit promptly on EOF. Keep WNOWAIT until the
        // group is stopped, backing off for children that take longer to exit.
        let mut delay = Duration::from_millis(1);
        loop {
            match exited(pid) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_millis(25));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn terminate(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: a negative PID addresses precisely this child's process group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid can write a siginfo_t. WNOWAIT keeps the PID allocated
    // until the rest of the process group has been stopped.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as _,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // The zeroed si_pid stays zero when there is no state change.
    Ok(unsafe { info.assume_init().si_pid() } == pid)
}

/// The executable of the first process in group `pgid` that runs from inside an application
/// bundle, or an error when the group cannot be listed.
#[cfg(target_os = "macos")]
pub(crate) fn app_bundle_member(pgid: libc::pid_t) -> io::Result<Option<PathBuf>> {
    // `PROC_PGRP_ONLY` in <sys/proc_info.h>; the libc crate does not export it.
    const PROC_PGRP_ONLY: u32 = 2;
    const PID_SIZE: usize = std::mem::size_of::<libc::pid_t>();
    const BUNDLE_EXECUTABLE: &[u8] = b".app/Contents/MacOS/";
    // SAFETY: a null buffer of size 0 asks proc_listpids only for the byte size of the list.
    let size = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid as u32, std::ptr::null_mut(), 0) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    // A process can join the group between the two calls, and a full buffer may be a cut list.
    let mut pids = vec![0; size as usize / PID_SIZE + 16];
    let count = loop {
        let capacity = (pids.len() * PID_SIZE) as libc::c_int;
        // SAFETY: the buffer holds `capacity` writable bytes.
        let written = unsafe {
            libc::proc_listpids(
                PROC_PGRP_ONLY,
                pgid as u32,
                pids.as_mut_ptr().cast(),
                capacity,
            )
        };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        if written < capacity {
            break written as usize / PID_SIZE;
        }
        pids.resize(pids.len() * 2, 0);
    };
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    for &pid in &pids[..count] {
        // SAFETY: the buffer holds `path.len()` writable bytes.
        let length =
            unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        if length <= 0 {
            let error = io::Error::last_os_error();
            // A member that exited since the listing is not in the group any more.
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error);
        }
        let executable = std::ffi::OsStr::from_bytes(&path[..length as usize]);
        if executable
            .as_bytes()
            .windows(BUNDLE_EXECUTABLE.len())
            .any(|window| window == BUNDLE_EXECUTABLE)
        {
            return Ok(Some(PathBuf::from(executable)));
        }
    }
    Ok(None)
}

/// A copy of `/bin/sleep` at `<dir>/Fake.app/Contents/MacOS/Fake`, signed again because the
/// kernel kills a system binary that was copied.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn fake_app(dir: &std::path::Path) -> PathBuf {
    let executable_dir = dir.join("Fake.app/Contents/MacOS");
    std::fs::create_dir_all(&executable_dir).unwrap();
    let fake = executable_dir.join("Fake");
    std::fs::copy("/bin/sleep", &fake).unwrap();
    let signed = std::process::Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(&fake)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    fake
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    use super::*;

    fn group_of(program: &Path) -> io::Result<Option<PathBuf>> {
        let mut leader = Command::new(program)
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        let found = app_bundle_member(leader.id() as libc::pid_t);
        leader.kill().unwrap();
        leader.wait().unwrap();
        found
    }

    #[test]
    fn a_group_that_runs_from_an_app_bundle_names_its_executable() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_app(dir.path());

        assert_eq!(group_of(&fake).unwrap(), Some(fake.canonicalize().unwrap()));
    }

    #[test]
    fn a_group_outside_any_bundle_has_no_member() {
        assert_eq!(group_of(Path::new("/bin/sleep")).unwrap(), None);
    }
}
