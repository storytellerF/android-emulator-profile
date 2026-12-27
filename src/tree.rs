//! One emulator launch owns one process group or Windows job. Observe leader
//! exit separately; a wrapper can exit while its descendants still hold the AVD.
use crate::cancel;
use std::{
    io,
    process::{Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(40);

#[cfg(unix)]
pub struct Tree(std::process::Child);

#[cfg(unix)]
impl Tree {
    pub fn start(mut cmd: Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0).spawn().map(Self)
    }

    fn leader(&mut self) -> io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }

    // Return false only once the process group no longer exists.
    fn signal(&mut self, signal: i32) -> io::Result<bool> {
        let pgid = self.0.id() as i32;
        let send = |sig| {
            // SAFETY: process_group(0) gave this child its own group with this ID.
            if unsafe { libc::killpg(pgid, sig) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        match send(signal) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            #[cfg(target_os = "macos")]
            Err(e)
                if e.raw_os_error() == Some(libc::EPERM)
                    && self.leader()?.is_some()
                    && group_disappeared(send, GRACE) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if self.signal(libc::SIGTERM)? {
            let start = Instant::now();
            while self.0.try_wait()?.is_none() && start.elapsed() < GRACE {
                thread::sleep(POLL);
            }
            self.signal(libc::SIGKILL)?;
        }
        until_stopped(|| self.0.try_wait())
    }
}

// Darwin can return EPERM while the last worker is a zombie awaiting reaping.
// Probe without sending another signal. Only ESRCH confirms safe guard removal.
#[cfg(all(unix, any(target_os = "macos", test)))]
fn group_disappeared(mut send: impl FnMut(i32) -> io::Result<()>, grace: Duration) -> bool {
    let start = Instant::now();
    loop {
        match send(0) {
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return true,
            Err(e) if e.raw_os_error() == Some(libc::EPERM) && start.elapsed() < grace => {
                thread::sleep(POLL);
            }
            _ => return false,
        }
    }
}

#[cfg(windows)]
pub struct Tree(Box<dyn process_wrap::std::ChildWrapper>);

#[cfg(windows)]
impl Tree {
    pub fn start(cmd: Command) -> io::Result<Self> {
        use process_wrap::std::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
        use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
        // JobObject spawns suspended and resumes only after successful assignment.
        CommandWrap::from(cmd)
            .wrap(CreationFlags(CREATE_NEW_PROCESS_GROUP))
            .wrap(JobObject)
            .wrap(KillOnDrop)
            .spawn()
            .map(Self)
    }

    fn leader(&mut self) -> io::Result<Option<ExitStatus>> {
        // Look through KillOnDrop and JobObject for the leader only. Calling
        // try_wait on the outer wrapper would also wait for surviving workers.
        self.0.inner_mut().inner_mut().try_wait()
    }

    pub fn stop(&mut self) -> io::Result<()> {
        self.0.start_kill()?;
        until_stopped(|| self.0.try_wait())
    }
}

fn until_stopped(mut poll: impl FnMut() -> io::Result<Option<ExitStatus>>) -> io::Result<()> {
    let start = Instant::now();
    while poll()?.is_none() {
        if start.elapsed() >= GRACE {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Command tree did not stop",
            ));
        }
        thread::sleep(POLL);
    }
    Ok(())
}

impl Tree {
    pub fn wait(&mut self) -> io::Result<i32> {
        loop {
            if let Some(code) = cancel::exit_code() {
                return Ok(code);
            }
            if let Some(status) = self.leader()? {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = status.signal() {
                        return Ok(128 + signal);
                    }
                }
                return Ok(status.code().unwrap_or(1));
            }
            thread::sleep(POLL);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn exiting_group_requires_confirmation_without_signalling_workers_again() {
        let mut errors = [libc::EPERM, libc::ESRCH].into_iter();
        let probe = |sig| {
            assert_eq!(sig, 0);
            Err(io::Error::from_raw_os_error(errors.next().unwrap()))
        };
        assert!(group_disappeared(probe, GRACE));
        assert!(errors.next().is_none());
    }

    #[test]
    fn live_or_unverifiable_group_does_not_authorize_guard_removal() {
        assert!(!group_disappeared(|_| Ok(()), Duration::ZERO));
        for code in [libc::EPERM, libc::EINVAL] {
            let probe = |_| Err(io::Error::from_raw_os_error(code));
            assert!(!group_disappeared(probe, Duration::ZERO));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use process_wrap::std::{ChildWrapper, CommandWrap, CommandWrapper, JobObject, KillOnDrop};
    use std::os::windows::io::{AsHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // Simulate a job assignment error by offering a query-only handle. Keep the
    // original child's normal kill/wait operations available for rollback.
    #[derive(Debug)]
    struct Restricted(Box<dyn ChildWrapper>, OwnedHandle);
    impl ChildWrapper for Restricted {
        fn inner(&self) -> &dyn ChildWrapper {
            self.0.as_ref()
        }
        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.0.as_mut()
        }
        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self.0
        }
        fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
            Some(self.1.as_handle())
        }
    }

    #[derive(Debug)]
    struct Restrict;
    impl CommandWrapper for Restrict {
        fn wrap_child(
            &mut self,
            mut child: Box<dyn ChildWrapper>,
            _: &CommandWrap,
        ) -> io::Result<Box<dyn ChildWrapper>> {
            // SAFETY: this pid belongs to the just-spawned child. The returned
            // handle, when non-null, is owned exclusively by this test wrapper.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    child.try_inner_child().unwrap().id(),
                )
            };
            if handle.is_null() {
                let _ = child.start_kill();
                let _ = child.wait();
                panic!("Cannot open test process");
            }
            Ok(Box::new(Restricted(child, unsafe {
                OwnedHandle::from_raw_handle(handle)
            })))
        }
    }

    #[test]
    fn failed_job_assignment_never_runs_user_command() {
        let root = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("cmd.exe");
        cmd.current_dir(root.path())
            .args(["/d", "/c", "echo started>marker"]);
        let error = CommandWrap::from(cmd)
            .wrap(Restrict)
            .wrap(JobObject)
            .wrap(KillOnDrop)
            .spawn()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!root.path().join("marker").exists());
    }
}
