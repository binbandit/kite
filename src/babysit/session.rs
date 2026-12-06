//! Run the agent as its own job: every process it starts can be stopped
//! together, and the terminal is handed to it and taken back the way a shell
//! does for a foreground job.

use anyhow::{Context, Result};
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time;

/// How often Kite checks whether processes the agent started are still running.
const MEMBER_POLL: Duration = Duration::from_millis(50);

/// How a stopped agent ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    /// Nothing of it was running any more, so nothing was stopped.
    AlreadyGone,
    /// It exited when asked. Windows has no way to ask.
    #[cfg(unix)]
    Exited,
    /// It had to be killed, so it could not restore the terminal itself.
    Killed,
}

/// Screen and keyboard modes a terminal UI turns on and cannot turn off when
/// it is killed. Saving the cursor before leaving the alternate screen keeps
/// it in place when the agent drew inline instead.
const TERMINAL_RESET: &str = concat!(
    "\x1b7\x1b[?1049l",                             // alternate screen
    "\x1b[?2004l",                                  // bracketed paste
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l", // mouse reporting
    "\x1b[?1004l",                                  // focus reporting
    "\x1b[<u",                                      // pushed keyboard flags
    "\x1b[>4m",                                     // modified key reporting
    "\x1b[?25h",                                    // hidden cursor
    "\x1b[0m\r\n",
);

pub(super) use platform::Session;

#[cfg(unix)]
mod platform {
    use super::*;
    use std::io::{self, Write};
    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub(crate) struct Session {
        child: Child,
        /// The agent's process group, which every process it starts joins.
        group: libc::pid_t,
        terminal: Option<Terminal>,
        /// Child state changes, to follow the agent when it is suspended.
        changes: Signal,
        ended: bool,
    }

    impl Session {
        /// Starts `program` in a new process group. With `use_terminal`, and
        /// when Kite is the terminal's foreground job, the agent becomes the
        /// foreground job until Kite takes the terminal back.
        pub(crate) fn start(program: &Path, args: &[String], use_terminal: bool) -> Result<Self> {
            let mut terminal = use_terminal.then(Terminal::open).flatten();
            let changes = signal(SignalKind::child()).context("Could not watch the agent")?;
            let mut command = Command::new(program);
            command.args(args).process_group(0).kill_on_drop(true);
            if let Some(terminal) = terminal.as_mut().filter(|t| t.is_foreground()) {
                terminal.handed = true;
                // SAFETY: `take_terminal` runs in the forked child before
                // exec, and makes only async-signal-safe calls.
                unsafe { command.pre_exec(take_terminal) };
            }
            let child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    if let Some(terminal) = &mut terminal {
                        terminal.restore(false);
                    }
                    return Err(error)
                        .with_context(|| format!("Could not start {}", program.display()));
                }
            };
            let group = child
                .id()
                .and_then(|pid| libc::pid_t::try_from(pid).ok())
                .context("The agent exited before Kite could watch it")?;
            Ok(Self {
                child,
                group,
                terminal,
                changes,
                ended: false,
            })
        }

        /// Waits until the agent exits, following it when it is suspended.
        /// Processes it started may still be running. Cancelling this is safe.
        pub(crate) async fn wait(&mut self) -> Result<ExitStatus> {
            loop {
                tokio::select! {
                    status = self.child.wait() => return status.context("Could not wait for the agent"),
                    _ = self.changes.recv() => self.follow_suspend(),
                }
            }
        }

        /// Asks every process in the agent's group to exit, so a terminal UI
        /// can restore the screen, and kills the group after `grace`.
        pub(crate) async fn stop(&mut self, grace: Duration) -> Result<Stop> {
            // An agent that quit may have left nothing running, and a group
            // with no members must not be signalled. The last of them can
            // also exit just before the signal, which then reaches nothing.
            if !group_alive(self.group) || !self.signal(libc::SIGTERM) {
                self.ended = true;
                return Ok(Stop::AlreadyGone);
            }
            // A suspended agent only sees SIGTERM once it is continued.
            self.signal(libc::SIGCONT);
            if time::timeout(grace, self.exit()).await.is_ok() {
                return Ok(Stop::Exited);
            }
            self.signal(libc::SIGKILL);
            self.exit().await?;
            Ok(Stop::Killed)
        }

        /// Returns the terminal to Kite with its modes from before the agent
        /// started. After `Stop::Killed` it also turns off screen modes the
        /// agent could not.
        pub(crate) fn restore_terminal(&mut self, stop: Option<Stop>) {
            if let Some(terminal) = &mut self.terminal {
                terminal.restore(stop == Some(Stop::Killed));
            }
        }

        async fn exit(&mut self) -> Result<()> {
            self.child
                .wait()
                .await
                .context("Could not wait for the agent")?;
            while group_alive(self.group) {
                time::sleep(MEMBER_POLL).await;
            }
            self.ended = true;
            Ok(())
        }

        /// Whether `signal` reached a process in the agent's group.
        fn signal(&self, signal: libc::c_int) -> bool {
            // SAFETY: `kill` only sends a signal. The group cannot be reused
            // while it has members, and `ended` is set once it has none.
            !self.ended && unsafe { libc::kill(-self.group, signal) } == 0
        }

        /// When the agent is suspended, as with Ctrl-Z, suspends Kite's own
        /// job too, so the shell gets the terminal back. Once Kite is
        /// continued, the agent is handed the terminal and continued.
        fn follow_suspend(&mut self) {
            let Some(terminal) = &mut self.terminal else {
                return;
            };
            if !suspended(self.group) {
                return;
            }
            terminal.restore(false);
            // SAFETY: `kill` only sends a signal, here to Kite's own job,
            // which stops until the shell continues it.
            unsafe { libc::kill(0, libc::SIGTSTP) };
            terminal.hand_to(self.group);
            // SAFETY: as in `signal`. The launcher has not been reaped.
            unsafe { libc::kill(-self.group, libc::SIGCONT) };
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if !self.ended && group_alive(self.group) {
                self.signal(libc::SIGKILL);
            }
            self.restore_terminal(None);
        }
    }

    /// Runs in the agent's process after fork and before exec, where its new
    /// process group is already set, to make that group the foreground job.
    fn take_terminal() -> io::Result<()> {
        // SAFETY: async-signal-safe calls on this process's own terminal.
        without_sigttou(|| unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp()) });
        Ok(())
    }

    /// Runs `f` with SIGTTOU blocked, so a background process can change the
    /// terminal's foreground job without being stopped.
    fn without_sigttou<T>(f: impl FnOnce() -> T) -> T {
        // SAFETY: the sets are initialised by `sigemptyset` and
        // `pthread_sigmask` before they are read.
        unsafe {
            let mut block = std::mem::zeroed::<libc::sigset_t>();
            let mut previous = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut previous);
            let result = f();
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            result
        }
    }

    /// Whether a process in `group` is still running. Zombies do not count:
    /// an init that never reaps orphans can leave them in the group forever.
    fn group_alive(group: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the group has a process. macOS
        // reports a group holding only zombies as not permitted.
        unsafe { libc::kill(-group, 0) == 0 && has_live_member(group) }
    }

    /// Linux's `kill` also finds zombies, so the group's members are read
    /// from `/proc` to find one still running.
    #[cfg(target_os = "linux")]
    fn has_live_member(group: libc::pid_t) -> bool {
        let Ok(processes) = std::fs::read_dir("/proc") else {
            return true;
        };
        processes.flatten().any(|process| {
            process
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
                && std::fs::read_to_string(process.path().join("stat"))
                    .is_ok_and(|stat| running_in_group(&stat, group))
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn has_live_member(_group: libc::pid_t) -> bool {
        true
    }

    /// Whether a `/proc/<pid>/stat` line is a running process in `group`.
    /// A process whose main thread exited shows as a zombie while its other
    /// threads still run, so a zombie with more than one thread still counts.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn running_in_group(stat: &str, group: libc::pid_t) -> bool {
        // The command name can contain spaces and parentheses, so fields are
        // counted from the last `)`: state is the first, process group the
        // third, and thread count the eighteenth.
        let Some((_, fields)) = stat.rsplit_once(')') else {
            return false;
        };
        let fields: Vec<&str> = fields.split_whitespace().collect();
        let field = |index: usize| {
            fields
                .get(index)
                .and_then(|field| field.parse::<i64>().ok())
        };
        if field(2) != Some(i64::from(group)) {
            return false;
        }
        match fields.first() {
            Some(&("Z" | "X" | "x")) => field(17).is_some_and(|threads| threads > 1),
            Some(_) => true,
            None => false,
        }
    }

    /// Reports, without reaping, whether the agent's launcher has stopped.
    fn suspended(pid: libc::pid_t) -> bool {
        // SAFETY: `waitid` writes only to `info`. WSTOPPED without WEXITED
        // never reaps, so exits are still collected by `Child::wait`.
        unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WSTOPPED | libc::WNOHANG,
            ) == 0
                && info.si_signo == libc::SIGCHLD
        }
    }

    /// The terminal on standard input, and Kite's job in it.
    struct Terminal {
        modes: Option<libc::termios>,
        kite: libc::pid_t,
        /// Whether the agent's group is the foreground job because Kite made it so.
        handed: bool,
    }

    impl Terminal {
        fn open() -> Option<Self> {
            // SAFETY: `isatty` and `getpgrp` only read process state.
            if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
                return None;
            }
            let mut modes = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: `tcgetattr` only writes to `modes`, which is read only
            // after it reports success.
            let modes = unsafe { libc::tcgetattr(libc::STDIN_FILENO, modes.as_mut_ptr()) == 0 }
                .then(|| unsafe { modes.assume_init() });
            Some(Self {
                modes,
                kite: unsafe { libc::getpgrp() },
                handed: false,
            })
        }

        fn is_foreground(&self) -> bool {
            // SAFETY: `tcgetpgrp` only reads terminal state.
            unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == self.kite }
        }

        /// Gives the terminal to `group`, only while Kite holds it, so a job
        /// continued in the background never takes it from the shell.
        fn hand_to(&mut self, group: libc::pid_t) {
            if self.is_foreground() {
                // SAFETY: as in `take_terminal`.
                without_sigttou(|| unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, group) });
                self.handed = true;
            }
        }

        fn restore(&mut self, reset_screen: bool) {
            if std::mem::take(&mut self.handed) {
                // SAFETY: as in `take_terminal`.
                without_sigttou(|| unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, self.kite) });
            }
            if !self.is_foreground() {
                return;
            }
            if let Some(modes) = &self.modes {
                // SAFETY: `modes` was read from this terminal by `tcgetattr`.
                unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, modes) };
            }
            // SAFETY: `isatty` only reads process state.
            if reset_screen && unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1 {
                let mut stdout = io::stdout().lock();
                let _ = stdout.write_all(TERMINAL_RESET.as_bytes());
                let _ = stdout.flush();
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::io::{self, Write};
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    pub(crate) struct Session {
        child: Child,
        /// Holds every process the agent starts. Closing it kills them.
        job: Job,
        console: Option<Console>,
    }

    impl Session {
        pub(crate) fn start(program: &Path, args: &[String], use_terminal: bool) -> Result<Self> {
            let job = Job::new().context("Could not create a job for the agent")?;
            let console = use_terminal.then(Console::save);
            // Started suspended, so the launcher is in the job before it can
            // start anything, and everything it starts joins the job too.
            let child = Command::new(program)
                .args(args)
                .creation_flags(CREATE_SUSPENDED)
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("Could not start {}", program.display()))?;
            job.assign(&child)
                .context("Could not add the agent to its job")?;
            resume(&child).context("Could not start the agent")?;
            Ok(Self {
                child,
                job,
                console,
            })
        }

        /// Waits until the agent exits. Processes it started may still be running.
        pub(crate) async fn wait(&mut self) -> Result<ExitStatus> {
            self.child
                .wait()
                .await
                .context("Could not wait for the agent")
        }

        /// Windows has no signal asking a console program to exit, so the
        /// agent and everything it started are terminated straight away.
        pub(crate) async fn stop(&mut self, _grace: Duration) -> Result<Stop> {
            if !self.job.has_processes() {
                return Ok(Stop::AlreadyGone);
            }
            self.job.terminate();
            self.wait().await?;
            while self.job.has_processes() {
                time::sleep(MEMBER_POLL).await;
            }
            Ok(Stop::Killed)
        }

        pub(crate) fn restore_terminal(&mut self, stop: Option<Stop>) {
            if let Some(console) = &self.console {
                console.restore(stop == Some(Stop::Killed));
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.job.terminate();
            self.restore_terminal(None);
        }
    }

    /// Resumes the threads of a process started suspended.
    fn resume(child: &Child) -> io::Result<()> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the agent already exited"))?;
        // SAFETY: the snapshot handle is checked, used only here, and closed.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut resumed = 0;
        // SAFETY: `entry` is sized as the API requires, and each thread
        // handle is checked and closed after use.
        unsafe {
            let mut entry = zeroed::<THREADENTRY32>();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        if ResumeThread(thread) != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        if resumed == 0 {
            return Err(io::Error::other(
                "its suspended thread could not be resumed",
            ));
        }
        Ok(())
    }

    struct Job(HANDLE);

    impl Job {
        fn new() -> io::Result<Self> {
            // SAFETY: null arguments ask for an unnamed job with default security.
            let job = Self(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) });
            if job.0.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a zeroed limit structure is valid, and the size passed
            // matches the structure.
            let set = unsafe {
                let mut limits = zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    ptr::from_ref(&limits).cast::<c_void>(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        fn assign(&self, child: &Child) -> io::Result<()> {
            let process = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("the agent already exited"))?;
            // SAFETY: both handles are open for the duration of the call.
            if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn has_processes(&self) -> bool {
            // SAFETY: a zeroed accounting structure is valid, and the size
            // passed matches it.
            unsafe {
                let mut info = zeroed::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>();
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    ptr::from_mut(&mut info).cast::<c_void>(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    ptr::null_mut(),
                ) != 0
                    && info.ActiveProcesses > 0
            }
        }

        fn terminate(&self) {
            // SAFETY: the job handle is open until drop.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `CreateJobObjectW`.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Console input and output modes from before the agent started.
    struct Console {
        input: Option<CONSOLE_MODE>,
        output: Option<CONSOLE_MODE>,
    }

    impl Console {
        fn save() -> Self {
            Self {
                input: mode(STD_INPUT_HANDLE),
                output: mode(STD_OUTPUT_HANDLE),
            }
        }

        fn restore(&self, reset_screen: bool) {
            // Control sequences are only understood while the agent's output
            // mode still has them turned on.
            if reset_screen
                && mode(STD_OUTPUT_HANDLE)
                    .is_some_and(|mode| mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0)
            {
                let mut stdout = io::stdout().lock();
                let _ = stdout.write_all(TERMINAL_RESET.as_bytes());
                let _ = stdout.flush();
            }
            for (handle, saved) in [
                (STD_INPUT_HANDLE, self.input),
                (STD_OUTPUT_HANDLE, self.output),
            ] {
                if let Some(saved) = saved {
                    // SAFETY: the standard handle belongs to this process.
                    unsafe { SetConsoleMode(GetStdHandle(handle), saved) };
                }
            }
        }
    }

    fn mode(handle: windows_sys::Win32::System::Console::STD_HANDLE) -> Option<CONSOLE_MODE> {
        let mut mode = 0;
        // SAFETY: `GetConsoleMode` only writes to `mode`.
        (unsafe { GetConsoleMode(GetStdHandle(handle), &mut mode) } != 0).then_some(mode)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::platform::running_in_group;

    #[test]
    fn only_running_processes_in_the_group_count_as_members() {
        let stat = |state: &str, group: &str, threads: u32| {
            format!(
                "4242 (node (codex) 1) {state} 4241 {group} 4241 34816 4241 4194560 \
                 1170 0 0 0 4 1 0 0 20 0 {threads} 0 1180 1205010432 12000"
            )
        };
        assert!(running_in_group(&stat("S", "4241", 1), 4241));
        assert!(running_in_group(&stat("R", "4241", 11), 4241));
        assert!(running_in_group(&stat("T", "4241", 1), 4241));
        assert!(!running_in_group(&stat("Z", "4241", 1), 4241));
        assert!(!running_in_group(&stat("X", "4241", 1), 4241));
        assert!(!running_in_group(&stat("S", "4240", 1), 4241));
        assert!(!running_in_group("garbage", 4241));
        // The main thread exited while a worker thread still runs.
        assert!(running_in_group(&stat("Z", "4241", 2), 4241));
    }
}
