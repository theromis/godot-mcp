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
//!
//! A program that means to outlive the child can leave both: with a session of its own on Unix, with
//! `CREATE_BREAKAWAY_FROM_JOB` on Windows. What a child that ended by itself left running goes on
//! after [`TiedChild::release`].

use std::io;
use tokio::process::{Child, Command};

/// How long the system's kill command may take before the caller goes on without it.
#[cfg(windows)]
const KILL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A running child that is killed, with everything it started, when this value is dropped and
/// when this server is gone.
pub struct TiedChild {
    // Dropped first: it ends the child's whole process tree, not only the child.
    tie: Tie,
    /// The child itself, to read its output and to wait for it.
    pub child: Child,
}

impl TiedChild {
    /// Starts `command`. On Unix the child gets the process group of the tie, whatever the command
    /// asked for.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let tie = Tie::new()?;
        let child = tie.spawn(command.kill_on_drop(true))?;
        Ok(Self { tie, child })
    }

    /// Kills the child with everything it started. The child still has to be waited for.
    pub async fn kill_tree(&mut self) {
        #[cfg(unix)]
        self.tie.kill_group();
        // By their parents: a program that left the job is still one the child started.
        #[cfg(windows)]
        kill_process_tree(self.child.id()).await;
        let _ = self.child.start_kill();
    }

    /// Unties a child that has ended by itself: what it started and left running goes on, now and
    /// when this server is gone.
    pub fn release(mut self) {
        self.tie.release();
    }
}

/// The shell that waits, and the process group it leads.
#[cfg(unix)]
struct Tie {
    shell: Child,
    group: libc::pid_t,
    released: bool,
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
            .and_then(child_group)
            .ok_or_else(|| io::Error::other("/bin/sh has no process group"))?;
        Ok(Self {
            shell,
            group,
            released: false,
        })
    }

    fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        command.process_group(self.group).spawn()
    }

    fn kill_group(&self) {
        // SAFETY: `kill` only sends a signal. The shell leads the group and has not been waited
        // for, so the id is still this group's.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
    }

    /// Ends the shell alone. It is killed while its pipe is still open, so it never gets to the
    /// command that kills the group.
    fn release(&mut self) {
        let _ = self.shell.start_kill();
        self.released = true;
    }
}

#[cfg(unix)]
impl Drop for Tie {
    fn drop(&mut self) {
        if !self.released {
            self.kill_group();
        }
    }
}

/// The process group id of a child started with `process_group(0)`, or `None` for an id that
/// is no child's group: `kill(0)` would signal the server's own process group and `kill(-1)`
/// every process of the user.
#[cfg(unix)]
fn child_group(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|group| *group > 1)
}

/// The job object. Closing its last handle, which the system does for a server that is gone,
/// ends every process in it. The handle is not inheritable, so no other child keeps it open.
#[cfg(windows)]
struct Tie(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Tie {
    fn new() -> io::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::CreateJobObjectW;

        // SAFETY: no attributes and no name are passed; the handle is checked before it is owned.
        let job = Self(unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(handle)
        });
        job.set_limits(true)?;
        Ok(job)
    }

    fn set_limits(&self, kill_on_close: bool) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // Since 4.8 a Godot without a console starts other programs (`OS.execute`,
        // `OS.create_process`) with `CREATE_BREAKAWAY_FROM_JOB`, which a job has to allow for them
        // to start at all.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if kill_on_close {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: the job is open, and the pointer and the size describe `limits`.
        let set = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// What is left in the job stays in it for good, and may still start programs outside it.
    fn release(&mut self) {
        let _ = self.set_limits(false);
    }

    fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        let mut child = command.spawn()?;
        self.hold(&mut child)?;
        Ok(child)
    }

    fn hold(&self, child: &mut Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("the child ended while it was started"))?;
        // SAFETY: both handles are open for the whole call.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            let refused = io::Error::last_os_error();
            // A process that has ended is refused too, and needs no job.
            if !matches!(child.try_wait(), Ok(Some(_))) {
                return Err(refused);
            }
        }
        Ok(())
    }
}

/// Kills a process with everything it started. `None` (a child already reaped) does nothing.
#[cfg(windows)]
async fn kill_process_tree(pid: Option<u32>) {
    // taskkill says what it killed: with the server's own streams that text would land between the
    // protocol frames.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Some(pid) = pid.filter(|pid| *pid != 0) else {
        return;
    };
    let killed = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = tokio::time::timeout(KILL_WAIT, killed).await;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::TiedChild;
    use crate::util::process_runs;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    /// Tells the child of `starts_a_program` to end while its program runs.
    const QUITS: &str = "GODOT_MCP_TEST_QUITS";

    /// This test program again, running only the named test below, which is ignored otherwise.
    fn this_program(test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("this test program"));
        command
            .args(["--ignored", "--exact", "--nocapture"])
            .arg(format!("tied_child::tests::{test}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    /// The child of the tests: it starts a program that runs for half a minute and prints both
    /// ids. Then it waits for that program or, with `QUITS`, ends with the exit code 3.
    #[test]
    #[ignore = "started by the tests of this module"]
    fn starts_a_program() {
        // Its output is this test's only: the program would inherit it on Windows and keep it open.
        #[cfg(windows)]
        crate::cli_runner::make_std_handles_private();
        let (program, args): (_, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "30", "127.0.0.1"])
        } else {
            ("sleep", &["30"])
        };
        let mut started = std::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a program");
        println!("ids {} {}", std::process::id(), started.id());
        if std::env::var_os(QUITS).is_some() {
            std::process::exit(3);
        }
        let _ = started.wait();
    }

    /// The child above as a command that ends with the exit code 3 and leaves its program running.
    pub(crate) fn leaving_a_program_running() -> Command {
        let mut command = this_program("starts_a_program");
        command.env(QUITS, "1");
        command
    }

    /// The ids in a line the child above prints: its own and the one of the program it started.
    pub(crate) fn reported_ids(line: &str) -> Option<[u32; 2]> {
        let (child, program) = line.split_once("ids ")?.1.split_once(' ')?;
        Some([child.parse().ok()?, program.parse().ok()?])
    }

    /// Starts the child above, and returns it with its id and the id of the program it started.
    async fn child_and_grandchild(quits: bool) -> (TiedChild, [u32; 2]) {
        let mut command = if quits {
            leaving_a_program_running()
        } else {
            this_program("starts_a_program")
        };
        let mut tied = TiedChild::spawn(&mut command).expect("spawn");
        let mut report = BufReader::new(tied.child.stdout.take().expect("stdout")).lines();
        let pids = loop {
            let line = report.next_line().await.expect("read").expect("the ids");
            if let Some(pids) = reported_ids(&line) {
                break pids;
            }
        };
        assert!(process_runs(pids[1]), "{pids:?}");
        (tied, pids)
    }

    async fn assert_ended(pids: &[u32]) {
        for _ in 0..100 {
            if !pids.iter().any(|pid| process_runs(*pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("still running: {pids:?}");
    }

    /// What a server that closes normally does. A child of the child would otherwise go on alone.
    #[tokio::test]
    async fn dropping_it_ends_the_child_and_what_the_child_started() {
        let (tied, pids) = child_and_grandchild(false).await;

        drop(tied);

        assert_ended(&pids).await;
    }

    /// What a run that reached its time limit gets, while the server goes on.
    #[tokio::test]
    async fn killing_it_ends_the_child_and_what_the_child_started() {
        let (mut tied, pids) = child_and_grandchild(false).await;

        tied.kill_tree().await;

        let status = tied.child.wait().await.expect("wait");
        assert!(!status.success(), "{status}");
        assert_ended(&pids).await;
    }

    /// A script may start a local server and quit: that server is no part of the run.
    #[tokio::test]
    async fn releasing_it_leaves_alone_what_the_ended_child_started() {
        let (mut tied, [_, grandchild]) = child_and_grandchild(true).await;
        let status = tied.child.wait().await.expect("wait");
        assert_eq!(status.code(), Some(3));
        #[cfg(unix)]
        let shell = tied.tie.shell.id().expect("the shell waits");

        tied.release();

        #[cfg(unix)]
        assert_ended(&[shell]).await;
        // Time to end for a grandchild that was killed with the tie.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(process_runs(grandchild), "it ended with the tie");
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

    /// Ids that are not a child's own group are never signalled: 0 is the server's own group
    /// and 1 (as `-1`) every process of the user. Checked on the id mapping, since a call that
    /// did signal them would end the test run or the whole session.
    #[cfg(unix)]
    #[test]
    fn only_a_childs_own_group_is_signalled() {
        assert_eq!(super::child_group(0), None);
        assert_eq!(super::child_group(1), None);
        assert_eq!(super::child_group(u32::MAX), None);
        assert_eq!(super::child_group(4242), Some(4242));
    }

    /// Windows puts no ended process into a job, but a run that was over that fast is still a run.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_child_that_has_already_ended_keeps_its_exit_code() {
        let mut child = Command::new("cmd")
            .args(["/c", "exit 3"])
            .spawn()
            .expect("start cmd");
        assert_ended(&[child.id().expect("id")]).await;

        super::Tie::new()
            .and_then(|tie| tie.hold(&mut child))
            .expect("nothing to hold");

        assert_eq!(child.wait().await.expect("wait").code(), Some(3));
    }

    /// `OS.execute` of a Godot 4.8 without a console starts a program this way, and Windows
    /// refuses to start it in a job that does not allow it.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_child_may_start_a_program_outside_the_job() {
        let tied =
            TiedChild::spawn(&mut this_program("starts_a_program_outside_the_job")).expect("spawn");
        let output = tied.child.wait_with_output().await.expect("wait");
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(report.contains("1 passed"), "{report}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "started by the_child_may_start_a_program_outside_the_job"]
    fn starts_a_program_outside_the_job() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;

        let status = std::process::Command::new("cmd")
            .args(["/c", "exit 0"])
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .status()
            .expect("start cmd");
        assert!(status.success());
    }
}
