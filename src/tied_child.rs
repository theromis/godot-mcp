//! A child process that ends with this server, however this server ends.
//!
//! `kill_on_drop` needs a server that still runs its destructors. One that is killed with a
//! signal, or that crashes, runs none, and its child goes on with nobody left who could use it or
//! end it. So the operating system has to end the child:
//!
//! - On Windows the child is put into a job object, which ends with the server's handle to it.
//! - Unix has nothing of the kind on every system: macOS cannot signal a child when its parent
//!   dies, and Linux does so when the thread that started the child ends, which a Tokio worker may
//!   do while the server goes on. There a shell waits for the end of a pipe that only this server
//!   holds open. The system closes the pipe with the server, and the shell kills its own process
//!   group, which the child is in.

use std::io;
use tokio::process::{Child, Command};

/// A running child that is killed, with everything it started, when this value is dropped and
/// when this server is gone.
pub struct TiedChild {
    // Dropped first: it ends the child's whole process tree, not only the child.
    _tie: Tie,
    _child: Child,
}

impl TiedChild {
    /// Starts `command`. On Unix the child gets the process group of the tie, whatever the command
    /// asked for.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let tie = Tie::new()?;
        let child = tie.spawn(command.kill_on_drop(true))?;
        Ok(Self {
            _tie: tie,
            _child: child,
        })
    }
}

/// The shell that waits, and the process group it leads.
#[cfg(unix)]
struct Tie {
    _shell: Child,
    group: libc::pid_t,
}

#[cfg(unix)]
impl Tie {
    /// `kill 0` signals the shell's own process group, so it can never reach a process that was
    /// given the id of one that ended.
    const WAIT_THEN_KILL: &str = "read -r _; kill -9 0";

    fn new() -> io::Result<Self> {
        let shell = Command::new("/bin/sh")
            .args(["-c", Self::WAIT_THEN_KILL, "godot-mcp-tie"])
            // It runs nothing but built-in commands.
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // A group of its own: in the server's, it would kill the server's client too.
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| io::Error::new(err.kind(), format!("cannot run /bin/sh: {err}")))?;
        let group = shell
            .id()
            .and_then(crate::cli_runner::child_group)
            .ok_or_else(|| io::Error::other("/bin/sh has no process group"))?;
        Ok(Self {
            _shell: shell,
            group,
        })
    }

    fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        command.process_group(self.group).spawn()
    }
}

#[cfg(unix)]
impl Drop for Tie {
    fn drop(&mut self) {
        // SAFETY: `kill` only sends a signal. The shell leads the group and has not been waited
        // for, so the id is still this group's.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
    }
}

/// The job object. Closing its last handle, which the system does for a server that is gone,
/// ends every process in it. The handle is not inheritable, so no other child keeps it open.
#[cfg(windows)]
struct Tie(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Tie {
    fn new() -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: no attributes and no name are passed; the handle is checked before it is owned.
        let job = unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(handle)
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the job is open, and the pointer and the size describe `limits`.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(job))
    }

    fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let child = command.spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("the child ended while it was started"))?;
        // SAFETY: both handles are open for the whole call.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(child)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::TiedChild;
    use crate::util::process_runs;
    use std::time::Duration;
    use tokio::process::Command;

    /// What a server that closes normally does. A child of the child would otherwise go on alone.
    #[tokio::test]
    async fn dropping_it_ends_the_child_and_what_the_child_started() {
        let dir = tempfile::tempdir().expect("temp dir");
        let record = dir.path().join("pids.txt");
        let output = std::fs::File::create(&record).expect("create record");
        let tied = TiedChild::spawn(
            Command::new("/bin/sh")
                .args(["-c", "sleep 30 & echo $$ $!; wait"])
                .stdout(output),
        )
        .expect("spawn");
        let mut pids: Vec<u32> = Vec::new();
        for _ in 0..100 {
            let text = std::fs::read_to_string(&record).expect("read record");
            if text.ends_with('\n') {
                pids = text
                    .split_whitespace()
                    .map(|pid| pid.parse().expect("pid"))
                    .collect();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pids.len(), 2, "the child did not report itself");
        assert!(pids.iter().all(|pid| process_runs(*pid)));

        drop(tied);

        for _ in 0..100 {
            if !pids.iter().any(|pid| process_runs(*pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("still running: {pids:?}");
    }

    /// A program that cannot be started is an error at once, not a child that never answers.
    #[tokio::test]
    async fn a_program_that_is_not_there_is_reported() {
        let missing = TiedChild::spawn(&mut Command::new("/nonexistent/godot"));
        assert_eq!(
            missing.err().map(|err| err.kind()),
            Some(std::io::ErrorKind::NotFound)
        );
    }
}
