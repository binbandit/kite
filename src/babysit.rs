//! Supervise an agent babysitting a PR until the PR is merged or closed.

use std::{
    env,
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Args, ValueEnum};
use serde::Deserialize;
use tokio::{
    process::{Child, Command},
    time::{self, Instant, MissedTickBehavior},
};

use crate::ui::say;

const AGENT_ENV: &str = "KITE_AGENT";
const WINDOWS_EXTENSIONS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];
const MEMBER_POLL: Duration = Duration::from_millis(50);
const TERMINAL_RESET: &str = "\x1b7\x1b[?1049l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[<u\x1b[>4m\x1b[?25h\x1b[0m\r\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Agent {
    Claude,
    Codex,
}
impl Agent {
    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
    fn args(self, prompt: &str) -> Vec<String> {
        vec![prompt.into()]
    }
}
#[derive(Args, Debug, Default)]
#[group(multiple = false)]
pub(crate) struct AgentFlags {
    /// Babysit with Claude Code
    #[arg(long, requires = "babysit")]
    claude: bool,
    /// Babysit with Codex
    #[arg(long, requires = "babysit")]
    codex: bool,
}
impl AgentFlags {
    pub(crate) fn chosen(&self) -> Option<Agent> {
        self.claude
            .then_some(Agent::Claude)
            .or_else(|| self.codex.then_some(Agent::Codex))
    }
}
pub(crate) struct Harness(Agent, PathBuf);
impl Harness {
    pub(crate) fn locate(flag: Option<Agent>) -> Result<Self> {
        let agent = choose_agent(flag, env::var(AGENT_ENV).ok().as_deref())?;
        let name = agent.program();
        let miss = || {
            format!(
                "`{name}` was not found on PATH. Install it, or choose another agent: {}.",
                agent_flags()
            )
        };
        let program = find_program(&launch_names(name), env::var_os("PATH")).with_context(miss)?;
        Ok(Self(agent, program))
    }
    pub(crate) async fn babysit(self, url: &str) -> Result<()> {
        let name = self.0.program();
        say!(info "Babysitting {url} with {name}. Kite closes it once the pull request is merged or closed.");
        let mut stop = platform::StopSignals::register()?;
        let args = self.0.args(&babysit_prompt(url));
        let s = Duration::from_secs;
        let watch = Watch {
            gh: OsString::from("gh"),
            poll: s(30),
            timeout: s(20),
            grace: s(5),
            tty: true,
        };
        match supervise(&self.1, &args, url, &watch, stop.recv()).await? {
            Ending::AgentExited(status, left) => {
                let extra = ["", " and closed what it left running"][usize::from(left)];
                let msg =
                    format!("{name} failed ({status}), so Kite stopped babysitting {url}{extra}.");
                ensure!(status.success(), "{msg}");
                say!(dim "{name} exited; stopped babysitting {url}{extra}");
                Ok(())
            }
            Ending::PullRequest(ending) => {
                say!(ok "{url} {ending}. Closed {name}.");
                Ok(())
            }
            Ending::Interrupted => bail!("Interrupted. Closed {name}."),
        }
    }
}
struct Watch {
    gh: OsString,
    poll: Duration,
    timeout: Duration,
    grace: Duration,
    tty: bool,
}
#[derive(Debug, PartialEq, Eq)]
enum Ending {
    AgentExited(ExitStatus, bool),
    PullRequest(&'static str),
    Interrupted,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    AlreadyGone,
    #[cfg(unix)]
    Exited,
    Killed,
}
async fn supervise(
    program: &Path,
    args: &[String],
    url: &str,
    watch: &Watch,
    stop: impl Future<Output = ()>,
) -> Result<Ending> {
    let mut session = platform::Session::start(program, args, watch.tty)?;
    let mut ending = {
        let (exited, closed) = (session.wait(), wait_until_closed(url, watch));
        tokio::pin!(exited, closed, stop);
        tokio::select! {
            biased;
            () = &mut stop => Ending::Interrupted,
            status = &mut exited => Ending::AgentExited(status?, false),
            ending = &mut closed => Ending::PullRequest(ending),
        }
    };
    let stopped = session.stop(watch.grace).await;
    session.restore_terminal(stopped.as_ref().ok().copied());
    let stopped = stopped.context("Could not stop the agent")?;
    if let Ending::AgentExited(_, closed_leftovers) = &mut ending {
        *closed_leftovers = stopped != Stop::AlreadyGone;
    }
    Ok(ending)
}
fn choose_agent(flag: Option<Agent>, configured: Option<&str>) -> Result<Agent> {
    if let Some(agent) = flag {
        return Ok(agent);
    }
    let flags = agent_flags();
    match configured.map(str::trim).filter(|n| !n.is_empty()) {
        None => bail!(
            "Choose the agent to babysit with: {flags}. To make one the default, set {AGENT_ENV} to its name."
        ),
        Some(name) => {
            let err = format!(
                "{AGENT_ENV} is `{name}`, which is not a supported agent. Choose one of: {flags}."
            );
            Agent::from_str(name, true).map_err(|_| anyhow!(err))
        }
    }
}
fn agent_flags() -> String {
    let fs: Vec<_> = Agent::value_variants()
        .iter()
        .map(|a| format!("--{}", a.program()))
        .collect();
    fs.join(", ")
}
fn launch_names(name: &str) -> Vec<String> {
    if cfg!(windows) {
        with_extensions(name, &WINDOWS_EXTENSIONS)
    } else {
        vec![name.into()]
    }
}
fn with_extensions(name: &str, exts: &[&str]) -> Vec<String> {
    exts.iter().map(|e| format!("{name}{e}")).collect()
}
fn find_program(names: &[String], path: Option<OsString>) -> Option<PathBuf> {
    env::split_paths(&path?)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| launchable(p))
}
#[cfg(unix)]
pub(crate) fn launchable(path: &Path) -> bool {
    let exec = |f: std::fs::Metadata| {
        f.is_file() && std::os::unix::fs::PermissionsExt::mode(&f.permissions()) & 0o111 != 0
    };
    std::fs::metadata(path).is_ok_and(exec)
}
#[cfg(windows)]
pub(crate) fn launchable(path: &Path) -> bool {
    path.is_file()
}
fn babysit_prompt(url: &str) -> String {
    format!(
        "Use the `babysit-pr` skill from bin-stack to babysit {url}. If that skill is not installed, say so and suggest `npx skills add binbandit/bin-stack --skill babysit-pr`."
    )
}
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
enum PrState {
    Open,
    Merged,
    Closed,
}
impl PrState {
    fn ending(self) -> Option<&'static str> {
        match self {
            Self::Open => None,
            Self::Merged => Some("was merged"),
            Self::Closed => Some("was closed without merging"),
        }
    }
}
async fn wait_until_closed(url: &str, watch: &Watch) -> &'static str {
    let mut ticks = time::interval_at(Instant::now() + watch.poll, watch.poll);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if let Ok(Ok(state)) =
            time::timeout(watch.timeout, pull_request_state(&watch.gh, url)).await
            && let Some(ending) = state.ending()
        {
            return ending;
        }
    }
}
async fn pull_request_state(gh: &OsStr, url: &str) -> Result<PrState> {
    let mut c = Command::new(gh);
    c.args(["pr", "view", url, "--json", "state"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = c.output().await.context("Could not run GitHub CLI")?;
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "GitHub CLI error: {}", err.trim());
    parse_state(&String::from_utf8_lossy(&out.stdout))
}
fn parse_state(raw: &str) -> Result<PrState> {
    #[derive(Deserialize)]
    struct View {
        state: PrState,
    }
    let err = "Could not read the pull request state from GitHub CLI";
    serde_json::from_str::<View>(raw)
        .map(|v| v.state)
        .context(err)
}
fn write_terminal_reset() {
    let mut o = io::stdout().lock();
    let _ = o
        .write_all(TERMINAL_RESET.as_bytes())
        .and_then(|()| o.flush());
}
#[cfg(unix)]
mod platform {
    use super::*;
    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub(super) struct StopSignals([Signal; 3]);
    impl StopSignals {
        pub(super) fn register() -> Result<Self> {
            let s = |k| signal(k).context("Could not watch for interrupts");
            Ok(Self([
                s(SignalKind::interrupt())?,
                s(SignalKind::terminate())?,
                s(SignalKind::hangup())?,
            ]))
        }
        pub(super) async fn recv(&mut self) {
            let [a, b, c] = &mut self.0;
            tokio::select! { _ = a.recv() => {}, _ = b.recv() => {}, _ = c.recv() => {} }
        }
    }
    pub(super) struct Session {
        child: Child,
        group: libc::pid_t,
        tty: Option<(Option<libc::termios>, libc::pid_t, bool)>,
        changes: Signal,
        ended: bool,
    }
    impl Session {
        pub(super) fn start(program: &Path, args: &[String], use_terminal: bool) -> Result<Self> {
            let is_tty = use_terminal && unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
            let mut tty = is_tty.then(|| {
                let mut m = std::mem::MaybeUninit::<libc::termios>::uninit();
                let ok = unsafe { libc::tcgetattr(libc::STDIN_FILENO, m.as_mut_ptr()) } == 0;
                (
                    ok.then(|| unsafe { m.assume_init() }),
                    unsafe { libc::getpgrp() },
                    false,
                )
            });
            let changes = signal(SignalKind::child()).context("Could not watch the agent")?;
            let mut cmd = Command::new(program);
            cmd.args(args).process_group(0).kill_on_drop(true);
            if let Some((_, _, handed)) = tty.as_mut().filter(|(_, k, _)| is_fg(*k)) {
                *handed = true;
                // SAFETY: only async-signal-safe calls before exec.
                unsafe {
                    cmd.pre_exec(|| {
                        set_fg_pgrp(libc::getpgrp());
                        Ok(())
                    });
                }
            }
            let child = cmd.spawn().map_err(|err| {
                restore_tty(&mut tty, false);
                anyhow::Error::new(err).context(format!("Could not start {}", program.display()))
            })?;
            let pid = child.id().and_then(|p| libc::pid_t::try_from(p).ok());
            let group = pid.context("The agent exited before Kite could watch it")?;
            Ok(Self {
                child,
                group,
                tty,
                changes,
                ended: false,
            })
        }
        pub(super) async fn wait(&mut self) -> Result<ExitStatus> {
            loop {
                tokio::select! {
                    status = self.child.wait() => return status.context("Could not wait for the agent"),
                    _ = self.changes.recv() => self.follow_suspend(),
                }
            }
        }
        pub(super) async fn stop(&mut self, grace: Duration) -> Result<Stop> {
            if !group_alive(self.group) || !self.signal(libc::SIGTERM) {
                self.ended = true;
                return Ok(Stop::AlreadyGone);
            }
            self.signal(libc::SIGCONT);
            if time::timeout(grace, self.exit()).await.is_ok() {
                return Ok(Stop::Exited);
            }
            self.signal(libc::SIGKILL);
            self.exit().await?;
            Ok(Stop::Killed)
        }
        pub(super) fn restore_terminal(&mut self, stop: Option<Stop>) {
            restore_tty(&mut self.tty, stop == Some(Stop::Killed));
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
        fn signal(&self, sig: libc::c_int) -> bool {
            !self.ended && unsafe { libc::kill(-self.group, sig) } == 0
        }
        fn follow_suspend(&mut self) {
            if self.tty.is_none() {
                return;
            }
            let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
            let flags = libc::WSTOPPED | libc::WNOHANG;
            let rc =
                unsafe { libc::waitid(libc::P_PID, self.group as libc::id_t, &mut info, flags) };
            if rc != 0 || info.si_signo != libc::SIGCHLD {
                return;
            }
            restore_tty(&mut self.tty, false);
            unsafe { libc::kill(0, libc::SIGTSTP) };
            if let Some((_, kite, handed)) = &mut self.tty
                && is_fg(*kite)
            {
                set_fg_pgrp(self.group);
                *handed = true;
            }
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
    fn is_fg(kite: libc::pid_t) -> bool {
        unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == kite }
    }
    fn restore_tty(tty: &mut Option<(Option<libc::termios>, libc::pid_t, bool)>, reset: bool) {
        let Some((modes, kite, handed)) = tty else {
            return;
        };
        if std::mem::take(handed) {
            set_fg_pgrp(*kite);
        }
        if !is_fg(*kite) {
            return;
        }
        if let Some(m) = modes {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, m) };
        }
        if reset && unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1 {
            write_terminal_reset();
        }
    }
    fn set_fg_pgrp(pgrp: libc::pid_t) {
        unsafe {
            let (mut block, mut prev) = (std::mem::zeroed(), std::mem::zeroed());
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut prev);
            libc::tcsetpgrp(libc::STDIN_FILENO, pgrp);
            libc::pthread_sigmask(libc::SIG_SETMASK, &prev, std::ptr::null_mut());
        }
    }
    fn group_alive(group: libc::pid_t) -> bool {
        unsafe { libc::kill(-group, 0) == 0 && has_live_member(group) }
    }
    #[cfg(target_os = "linux")]
    fn has_live_member(group: libc::pid_t) -> bool {
        let live = |p: std::fs::DirEntry| {
            p.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
                && std::fs::read_to_string(p.path().join("stat"))
                    .is_ok_and(|s| running_in_group(&s, group))
        };
        std::fs::read_dir("/proc").map_or(true, |procs| procs.flatten().any(live))
    }
    #[cfg(not(target_os = "linux"))]
    fn has_live_member(_: libc::pid_t) -> bool {
        true
    }
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn running_in_group(stat: &str, group: libc::pid_t) -> bool {
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|s| s.parse::<i64>().ok());
        num(2) == Some(i64::from(group))
            && match f.first() {
                Some(&("Z" | "X" | "x")) => num(17).is_some_and(|t| t > 1),
                Some(_) => true,
                None => false,
            }
    }
}
#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::c_void,
        mem::{size_of, zeroed},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Console::{
                CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
                STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
            },
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
                QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            },
            Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
        },
    };
    pub(super) struct StopSignals(tokio::signal::windows::CtrlC);
    impl StopSignals {
        pub(super) fn register() -> Result<Self> {
            let s = tokio::signal::windows::ctrl_c().context("Could not watch for interrupts")?;
            Ok(Self(s))
        }
        pub(super) async fn recv(&mut self) {
            self.0.recv().await;
        }
    }
    pub(super) struct Session {
        child: Child,
        job: HANDLE,
        console: Option<(Option<CONSOLE_MODE>, Option<CONSOLE_MODE>)>,
    }
    impl Session {
        pub(super) fn start(program: &Path, args: &[String], use_terminal: bool) -> Result<Self> {
            let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            let job_err = || {
                format!(
                    "Could not create a job for the agent: {}",
                    io::Error::last_os_error()
                )
            };
            ensure!(!job.is_null(), "{}", job_err());
            let mut lim = unsafe { zeroed::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() };
            lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let sz = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            let ptr = ptr::from_ref(&lim).cast::<c_void>();
            let ok =
                unsafe { SetInformationJobObject(job, JobObjectExtendedLimitInformation, ptr, sz) }
                    != 0;
            if !ok {
                let msg = job_err();
                unsafe { CloseHandle(job) };
                bail!("{msg}");
            }
            let console = use_terminal.then(|| (mode(STD_INPUT_HANDLE), mode(STD_OUTPUT_HANDLE)));
            let mut c = Command::new(program);
            c.args(args)
                .creation_flags(CREATE_SUSPENDED)
                .kill_on_drop(true);
            let child = c.spawn().map_err(|e| {
                unsafe { CloseHandle(job) };
                anyhow::Error::new(e).context(format!("Could not start {}", program.display()))
            })?;
            let s = Self {
                child,
                job,
                console,
            };
            let proc = s
                .child
                .raw_handle()
                .context("Could not add the agent to its job")?;
            let ok = unsafe { AssignProcessToJobObject(s.job, proc) } != 0;
            let msg = format!(
                "Could not add the agent to its job: {}",
                io::Error::last_os_error()
            );
            ensure!(ok, "{msg}");
            resume(&s.child).context("Could not start the agent")?;
            Ok(s)
        }
        pub(super) async fn wait(&mut self) -> Result<ExitStatus> {
            self.child
                .wait()
                .await
                .context("Could not wait for the agent")
        }
        pub(super) async fn stop(&mut self, _: Duration) -> Result<Stop> {
            if !has_processes(self.job) {
                return Ok(Stop::AlreadyGone);
            }
            unsafe { TerminateJobObject(self.job, 1) };
            self.wait().await?;
            while has_processes(self.job) {
                time::sleep(MEMBER_POLL).await;
            }
            Ok(Stop::Killed)
        }
        pub(super) fn restore_terminal(&mut self, stop: Option<Stop>) {
            let Some((in_m, out_m)) = self.console else {
                return;
            };
            if stop == Some(Stop::Killed)
                && mode(STD_OUTPUT_HANDLE)
                    .is_some_and(|m| m & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0)
            {
                write_terminal_reset();
            }
            for (h, saved) in [(STD_INPUT_HANDLE, in_m), (STD_OUTPUT_HANDLE, out_m)] {
                if let Some(m) = saved {
                    unsafe { SetConsoleMode(GetStdHandle(h), m) };
                }
            }
        }
    }
    impl Drop for Session {
        fn drop(&mut self) {
            unsafe {
                TerminateJobObject(self.job, 1);
                CloseHandle(self.job);
            }
            self.restore_terminal(None);
        }
    }
    fn has_processes(job: HANDLE) -> bool {
        unsafe {
            let mut info = zeroed::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>();
            let ptr = ptr::from_mut(&mut info).cast::<c_void>();
            let sz = size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32;
            let cls = JobObjectBasicAccountingInformation;
            QueryInformationJobObject(job, cls, ptr, sz, ptr::null_mut()) != 0
                && info.ActiveProcesses > 0
        }
    }
    fn resume(child: &Child) -> io::Result<()> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the agent already exited"))?;
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut resumed = 0;
        unsafe {
            let mut e = zeroed::<THREADENTRY32>();
            e.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut more = Thread32First(snap, &mut e) != 0;
            while more {
                if e.th32OwnerProcessID == pid {
                    let t = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                    if !t.is_null() {
                        resumed += usize::from(ResumeThread(t) != u32::MAX);
                        CloseHandle(t);
                    }
                }
                more = Thread32Next(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        (resumed > 0)
            .then_some(())
            .ok_or_else(|| io::Error::other("its suspended thread could not be resumed"))
    }
    fn mode(handle: STD_HANDLE) -> Option<CONSOLE_MODE> {
        let mut m = 0;
        (unsafe { GetConsoleMode(GetStdHandle(handle), &mut m) } != 0).then_some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    const URL: &str = "https://example.invalid/pull/1";

    #[test]
    fn agent_selection_lookup_and_pr_state_parsing() {
        let p = babysit_prompt("https://github.com/o/r/pull/7");
        assert!(p.contains("`babysit-pr` skill") && p.contains("https://github.com/o/r/pull/7"));
        assert!(Agent::Claude.program() == "claude" && Agent::Codex.program() == "codex");
        for a in Agent::value_variants() {
            assert_eq!(a.args(&p), [p.as_str()]);
        }
        let fl = |claude, codex| AgentFlags { claude, codex }.chosen();
        assert!(fl(true, false) == Some(Agent::Claude) && fl(false, true) == Some(Agent::Codex));
        assert_eq!(AgentFlags::default().chosen(), None);
        assert_eq!(
            choose_agent(Some(Agent::Codex), Some("claude")).unwrap(),
            Agent::Codex
        );
        assert_eq!(choose_agent(None, Some(" Codex ")).unwrap(), Agent::Codex);
        for cfg in [None, Some(""), Some("gpt")] {
            let e = efmt(choose_agent(None, cfg));
            assert!(
                e.contains("--claude, --codex") && e.contains("KITE_AGENT"),
                "{e}"
            );
        }
        ehas(choose_agent(None, Some("gpt")), "KITE_AGENT is `gpt`");
        let a = TempDir::new("kite-babysit-npm");
        let b = TempDir::new("kite-babysit-native");
        let mk = |d: &Path, n: &str| {
            #[cfg(unix)]
            write_exec(d, n, "");
            #[cfg(windows)]
            d.write(n, "");
        };
        mk(&a, "codex.cmd");
        mk(&b, "codex.exe");
        let path = env::join_paths([&a.path, &b.path]).unwrap();
        let names = with_extensions("codex", &WINDOWS_EXTENSIONS);
        let got = find_program(&names, Some(path.clone()));
        assert_eq!(got, Some(a.join("codex.cmd")));
        mk(&a, "codex.exe");
        assert_eq!(find_program(&names, Some(path)), Some(a.join("codex.exe")));
        if cfg!(windows) {
            assert_eq!(launch_names("codex"), names);
        }
        for (raw, want) in [
            (r#"{"state":"OPEN"}"#, None),
            (r#"{"state":"MERGED"}"#, Some("was merged")),
            (r#"{"state":"CLOSED"}"#, Some("was closed without merging")),
        ] {
            assert_eq!(parse_state(raw).unwrap().ending(), want);
        }
        assert!(parse_state(r#"{"state":"DRAFT"}"#).is_err() && parse_state("").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_process_group_stat_and_path_lookup() {
        let stat = |st, g, t| {
            format!(
                "4242 (node (codex) 1) {st} 4241 {g} 4241 34816 4241 4194560 1170 0 0 0 4 1 0 0 20 0 {t} 0 1180 1205010432 12000"
            )
        };
        let chk = |s: &str, exp| assert_eq!(platform::running_in_group(s, 4241), exp, "{s}");
        chk(&stat("S", "4241", 1), true);
        chk(&stat("R", "4241", 11), true);
        chk(&stat("T", "4241", 1), true);
        chk(&stat("Z", "4241", 1), false);
        chk(&stat("X", "4241", 1), false);
        chk(&stat("S", "4240", 1), false);
        chk("garbage", false);
        chk(&stat("Z", "4241", 2), true);
        let dirs: Vec<_> = (0..3).map(|_| TempDir::new("kite-babysit-path")).collect();
        fs::create_dir(dirs[0].join("codex")).unwrap();
        dirs[1].write("codex", "");
        sh(&dirs[2], "codex", "");
        let path = env::join_paths(dirs.iter().map(|d| &d.path)).unwrap();
        let names = launch_names("codex");
        let got = find_program(&names, Some(path.clone()));
        assert_eq!(got, Some(dirs[2].join("codex")));
        assert!(find_program(&launch_names("claude"), Some(path)).is_none());
        assert!(find_program(&names, None).is_none());
    }

    #[cfg(unix)]
    fn sh(d: &Path, n: &str, body: &str) -> PathBuf {
        let p = d.join(n);
        let script = format!("#!/bin/sh\n{body}\n");
        let mut c = std::process::Command::new("sh");
        c.args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"]);
        assert!(c.arg(script).arg(&p).status().unwrap().success());
        p
    }
    #[cfg(unix)]
    fn fake_gh(d: &Path, hanging: usize, state: &str) -> Watch {
        let s = format!(
            "dir=$(dirname \"$0\")\necho call >> \"$dir/gh-calls\"\nif [ \"$(wc -l < \"$dir/gh-calls\")\" -le {hanging} ]; then echo $$ >> \"$dir/gh-hung\"; exec sleep 600; fi\nprintf '{{\"state\":\"{state}\"}}\\n'"
        );
        let (ms, sec) = (Duration::from_millis, Duration::from_secs);
        Watch {
            gh: sh(d, "gh", &s).into_os_string(),
            poll: ms(100),
            timeout: sec(3),
            grace: ms(500),
            tty: false,
        }
    }
    #[cfg(unix)]
    fn pids(d: &Path, n: &str) -> Vec<i32> {
        let s = fs::read_to_string(d.join(n)).unwrap_or_default();
        s.lines().map(|l| l.trim().parse().unwrap()).collect()
    }
    #[cfg(unix)]
    fn running(pid: i32) -> bool {
        let mut c = std::process::Command::new("ps");
        let s = out(&c
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap());
        !s.trim().is_empty() && !s.trim().starts_with('Z')
    }
    #[cfg(unix)]
    async fn gone(pid: i32) -> bool {
        for _ in 0..40 {
            if !running(pid) {
                return true;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
    #[cfg(unix)]
    async fn until(p: PathBuf) {
        while !p.exists() {
            time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(unix)]
    fn zombie_in(group: i32) -> i32 {
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            unsafe {
                libc::setpgid(0, group);
                libc::_exit(0);
            }
        }
        unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            let flags = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags);
        }
        pid
    }
    #[cfg(unix)]
    fn reap(pid: i32) {
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
    }
    #[cfg(unix)]
    async fn group_of(d: &Path) -> i32 {
        until(d.join("launcher.pid")).await;
        time::sleep(Duration::from_millis(50)).await;
        pids(d, "launcher.pid")[0]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_and_timed_out_lookups_are_killed() {
        let (f, t0) = (TempDir::new("kite-bs"), std::time::Instant::now());
        let (w, a) = (fake_gh(&f, 1000, "OPEN"), sh(&f, "agent", "exec sleep 600"));
        let stop = async {
            while pids(&f, "gh-hung").is_empty() {
                time::sleep(Duration::from_millis(20)).await;
            }
        };
        let e = supervise(&a, &[], URL, &w, stop).await.unwrap();
        assert_eq!(e, Ending::Interrupted);
        let hung = pids(&f, "gh-hung");
        assert!(t0.elapsed() < Duration::from_secs(30) && hung.len() == 1 && gone(hung[0]).await);
        let f = TempDir::new("kite-bs");
        let (w, a) = (fake_gh(&f, 1, "MERGED"), sh(&f, "agent", "exec sleep 600"));
        let e = supervise(&a, &[], URL, &w, std::future::pending())
            .await
            .unwrap();
        assert_eq!(e, Ending::PullRequest("was merged"));
        assert!(f.read("gh-calls").lines().count() == 2 && gone(pids(&f, "gh-hung")[0]).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_and_exiting_clean_up_process_groups_and_report_status() {
        let (f, t0) = (TempDir::new("kite-bs"), std::time::Instant::now());
        let trap = "sh -c 'trap \"\" TERM; echo $$ > \"$1\"; while :; do sleep 1; done'";
        let l = sh(&f, "launcher", &format!("{trap} agent \"$1\" &\nwait"));
        let w = fake_gh(&f, 0, "OPEN");
        let pf = f.join("agent-pid");
        let args = [pf.display().to_string()];
        let stop = async {
            until(pf.clone()).await;
            time::sleep(Duration::from_millis(50)).await;
        };
        let e = supervise(&l, &args, URL, &w, stop).await.unwrap();
        assert_eq!(e, Ending::Interrupted);
        assert!(t0.elapsed() >= w.grace && !running(pids(&f, "agent-pid")[0]));
        let f = TempDir::new("kite-bs");
        let body =
            format!("{trap} server \"$1\" &\nwhile [ ! -s \"$1\" ]; do sleep 0.05; done\nexit 0");
        let (w, a) = (fake_gh(&f, 0, "OPEN"), sh(&f, "agent", &body));
        let args = [f.join("server-pid").display().to_string()];
        let run = supervise(&a, &args, URL, &w, std::future::pending());
        let e = time::timeout(Duration::from_secs(20), run)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(e, Ending::AgentExited(s, true) if s.success()));
        assert!(gone(pids(&f, "server-pid")[0]).await);
        let f = TempDir::new("kite-bs");
        let (w, a) = (fake_gh(&f, 0, "OPEN"), sh(&f, "agent", "exit 42"));
        let e = supervise(&a, &[], URL, &w, std::future::pending())
            .await
            .unwrap();
        assert!(matches!(e, Ending::AgentExited(s, false) if s.code() == Some(42)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_priority_and_unreaped_zombies() {
        let f = TempDir::new("kite-bs");
        let (w, m) = (fake_gh(&f, 0, "OPEN"), f.join("exiting"));
        let a = sh(&f, "agent", "touch \"$1\"");
        let args = [m.display().to_string()];
        for _ in 0..20 {
            let _ = fs::remove_file(&m);
            let stop = std::future::poll_fn(|_| {
                if m.exists() {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            });
            let e = supervise(&a, &args, URL, &w, stop).await.unwrap();
            assert_eq!(e, Ending::Interrupted);
        }
        let f = TempDir::new("kite-bs");
        let wait = "echo $$ > \"$1.pid\"\nwhile [ ! -e \"$1.go\" ]; do sleep 0.05; done";
        let (w, l) = (fake_gh(&f, 0, "OPEN"), sh(&f, "launcher", wait));
        let args = [f.join("launcher").display().to_string()];
        let rel = async {
            let z = zombie_in(group_of(&f).await);
            f.write("launcher.go", "");
            z
        };
        let sup = supervise(&l, &args, URL, &w, std::future::pending());
        let (e, z) = tokio::join!(time::timeout(Duration::from_secs(5), sup), rel);
        reap(z);
        assert!(matches!(e.unwrap().unwrap(), Ending::AgentExited(s, false) if s.success()));
        let f = TempDir::new("kite-bs");
        let spin = "echo $$ > \"$1.pid\"\nwhile :; do sleep 0.05; done";
        let (w, l) = (fake_gh(&f, 0, "OPEN"), sh(&f, "launcher", spin));
        let args = [f.join("launcher").display().to_string()];
        let z = std::cell::Cell::new(0);
        let run = supervise(&l, &args, URL, &w, async {
            z.set(zombie_in(group_of(&f).await))
        });
        let e = time::timeout(Duration::from_secs(5), run).await;
        reap(z.get());
        assert_eq!(e.unwrap().unwrap(), Ending::Interrupted);
        assert!(!running(pids(&f, "launcher.pid")[0]));
    }
}
