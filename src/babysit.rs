//! Hand a shipped pull request to an agent harness, and close that harness
//! once the pull request is merged or closed.

mod session;

use anyhow::{Context, Result, anyhow};
use clap::{Args, ValueEnum};
use colored::*;
use serde::Deserialize;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::{self, Instant, MissedTickBehavior};

use crate::ui::say;
use session::{Session, Stop};

const AGENT_ENV: &str = "KITE_AGENT";

/// An agent harness that can babysit a pull request. Supporting another one
/// takes a variant here, its arms in `program` and `args`, and its flag in
/// `AgentFlags`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Agent {
    Claude,
    Codex,
}

impl Agent {
    fn program(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    /// Arguments that open an interactive session with `prompt` as its first message.
    fn args(self, prompt: &str) -> Vec<String> {
        match self {
            Agent::Claude | Agent::Codex => vec![prompt.to_string()],
        }
    }
}

/// One flag per agent, for `kt ship --babysit --claude`.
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
        [(self.claude, Agent::Claude), (self.codex, Agent::Codex)]
            .into_iter()
            .find_map(|(set, agent)| set.then_some(agent))
    }
}

/// The agent chosen for `--babysit`, found on `PATH` before anything ships.
pub(crate) struct Harness {
    agent: Agent,
    program: PathBuf,
}

impl Harness {
    pub(crate) fn locate(flag: Option<Agent>) -> Result<Self> {
        let agent = choose_agent(flag, env::var(AGENT_ENV).ok().as_deref())?;
        let program = find_program(&launch_names(agent.program()), env::var_os("PATH"))
            .with_context(|| {
                format!(
                    "`{}` was not found on PATH. Install it, or choose another agent: {}.",
                    agent.program(),
                    agent_flags()
                )
            })?;
        Ok(Self { agent, program })
    }

    /// Runs the agent in this terminal until it exits, the pull request is
    /// merged or closed, or Kite is told to stop.
    pub(crate) async fn babysit(self, url: &str) -> Result<()> {
        let name = self.agent.program();
        say!(
            "{} Babysitting {url} with {name}. Kite closes it once the pull request is merged or closed.",
            "·".cyan()
        );
        // Registered before the agent starts, so no signal can end Kite
        // without it stopping the agent first.
        let mut stop = StopSignals::register()?;
        let args = self.agent.args(&babysit_prompt(url));
        match supervise(&self.program, &args, url, &Watch::github(), stop.recv()).await? {
            Ending::AgentExited {
                status,
                closed_leftovers,
            } => {
                // Said because nobody asked for it: the user quit the agent,
                // not the server it had started for them.
                let leftovers = if closed_leftovers {
                    " and closed what it left running"
                } else {
                    ""
                };
                if !status.success() {
                    anyhow::bail!(
                        "{name} failed ({status}), so Kite stopped babysitting {url}{leftovers}."
                    );
                }
                say!(
                    "{} {name} exited; stopped babysitting {url}{leftovers}",
                    "·".dimmed()
                );
                Ok(())
            }
            Ending::PullRequest(ending) => {
                say!("{} {url} {ending}. Closed {name}.", "✓".green());
                Ok(())
            }
            Ending::Interrupted => anyhow::bail!("Interrupted. Closed {name}."),
        }
    }
}

/// How Kite watches the pull request and stops the agent.
struct Watch {
    gh: OsString,
    interval: Duration,
    /// How long one `gh` lookup may take before it is killed and retried.
    lookup_timeout: Duration,
    /// How long the agent gets to restore the terminal and exit before it is killed.
    grace: Duration,
    /// Whether the agent is handed the terminal as the foreground job.
    terminal: bool,
}

impl Watch {
    fn github() -> Self {
        Self {
            gh: OsString::from("gh"),
            interval: Duration::from_secs(30),
            lookup_timeout: Duration::from_secs(20),
            grace: Duration::from_secs(5),
            terminal: true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Ending {
    /// The agent exited on its own.
    AgentExited {
        status: ExitStatus,
        /// Something it had started was still running, and Kite closed it.
        closed_leftovers: bool,
    },
    /// The pull request was merged or closed, and the agent was closed.
    PullRequest(&'static str),
    /// `stop` finished first, and the agent was closed.
    Interrupted,
}

/// Runs the agent until it exits, the pull request is merged or closed, or
/// `stop` finishes. The terminal is back in Kite's hands when this returns.
async fn supervise(
    program: &Path,
    args: &[String],
    url: &str,
    watch: &Watch,
    stop: impl Future<Output = ()>,
) -> Result<Ending> {
    let mut session = Session::start(program, args, watch.terminal)?;
    let mut ending = {
        let exited = session.wait();
        let closed = wait_until_closed(url, watch);
        tokio::pin!(exited, closed, stop);
        // A stop is heeded before anything else that happened with it:
        // following a suspended agent could otherwise stop Kite again.
        tokio::select! {
            biased;
            () = &mut stop => Ending::Interrupted,
            status = &mut exited => Ending::AgentExited {
                status: status?,
                closed_leftovers: false,
            },
            ending = &mut closed => Ending::PullRequest(ending),
        }
    };
    // Leaving the block above dropped any `gh` lookup still running, which
    // kills it. Whatever the agent left running when it quit is closed too,
    // as it would otherwise keep the terminal where no key reaches Kite.
    let stopped = session.stop(watch.grace).await;
    session.restore_terminal(stopped.as_ref().ok().copied());
    let stopped = stopped.context("Could not stop the agent")?;
    // The agent itself had exited, so whatever was stopped is what it left.
    if let Ending::AgentExited {
        closed_leftovers, ..
    } = &mut ending
    {
        *closed_leftovers = stopped != Stop::AlreadyGone;
    }
    Ok(ending)
}

fn choose_agent(flag: Option<Agent>, configured: Option<&str>) -> Result<Agent> {
    if let Some(agent) = flag {
        return Ok(agent);
    }
    let flags = agent_flags();
    match configured.map(str::trim).filter(|name| !name.is_empty()) {
        None => Err(anyhow!(
            "Choose the agent to babysit with: {flags}. To make one the default, set {AGENT_ENV} to its name."
        )),
        Some(name) => Agent::from_str(name, true).map_err(|_| {
            anyhow!(
                "{AGENT_ENV} is `{name}`, which is not a supported agent. Choose one of: {flags}."
            )
        }),
    }
}

fn agent_flags() -> String {
    Agent::value_variants()
        .iter()
        .map(|agent| format!("--{}", agent.program()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Extensions Windows can launch directly, in its default `PATHEXT` order.
/// npm installs agents such as Codex as `codex.cmd`.
const WINDOWS_EXTENSIONS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// The file names `name` can be launched as on this platform.
fn launch_names(name: &str) -> Vec<String> {
    if cfg!(windows) {
        with_extensions(name, &WINDOWS_EXTENSIONS)
    } else {
        vec![name.to_string()]
    }
}

fn with_extensions(name: &str, extensions: &[&str]) -> Vec<String> {
    extensions
        .iter()
        .map(|extension| format!("{name}{extension}"))
        .collect()
}

/// The first file on `path` named one of `names` that can be launched.
fn find_program(names: &[String], path: Option<OsString>) -> Option<PathBuf> {
    env::split_paths(&path?)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| launchable(candidate))
}

/// Whether the system would run the file: on Unix, only one marked
/// executable.
#[cfg(unix)]
pub(crate) fn launchable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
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
    /// Why babysitting ends, or `None` while the pull request is still open.
    fn ending(self) -> Option<&'static str> {
        match self {
            PrState::Open => None,
            PrState::Merged => Some("was merged"),
            PrState::Closed => Some("was closed without merging"),
        }
    }
}

/// Waits until GitHub reports the pull request merged or closed, and says which.
async fn wait_until_closed(url: &str, watch: &Watch) -> &'static str {
    let mut ticks = time::interval_at(Instant::now() + watch.interval, watch.interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        // A failed or stalled lookup is retried on the next tick. A network
        // blip must not end the session the user is working in.
        let lookup = pull_request_state(&watch.gh, url);
        if let Ok(Ok(state)) = time::timeout(watch.lookup_timeout, lookup).await
            && let Some(ending) = state.ending()
        {
            return ending;
        }
    }
}

/// Asks `gh` for the pull request's state. Dropping this future, on a
/// timeout or when babysitting ends, kills `gh`.
async fn pull_request_state(gh: &OsStr, url: &str) -> Result<PrState> {
    let output = Command::new(gh)
        .args(["pr", "view", url, "--json", "state"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("Could not run GitHub CLI")?;
    anyhow::ensure!(
        output.status.success(),
        "GitHub CLI error: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    parse_state(&String::from_utf8_lossy(&output.stdout))
}

fn parse_state(raw: &str) -> Result<PrState> {
    #[derive(Deserialize)]
    struct View {
        state: PrState,
    }
    let view: View = serde_json::from_str(raw)
        .context("Could not read the pull request state from GitHub CLI")?;
    Ok(view.state)
}

/// Interrupt, terminate, and hangup signals, which end babysitting early.
#[cfg(unix)]
struct StopSignals([tokio::signal::unix::Signal; 3]);

#[cfg(unix)]
impl StopSignals {
    fn register() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let watch = |kind| signal(kind).context("Could not watch for interrupts");
        Ok(Self([
            watch(SignalKind::interrupt())?,
            watch(SignalKind::terminate())?,
            watch(SignalKind::hangup())?,
        ]))
    }

    async fn recv(&mut self) {
        let [interrupt, terminate, hangup] = &mut self.0;
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
    }
}

#[cfg(windows)]
struct StopSignals(tokio::signal::windows::CtrlC);

#[cfg(windows)]
impl StopSignals {
    fn register() -> Result<Self> {
        Ok(Self(
            tokio::signal::windows::ctrl_c().context("Could not watch for interrupts")?,
        ))
    }

    async fn recv(&mut self) {
        self.0.recv().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::fs;

    #[test]
    fn every_agent_opens_an_interactive_session_with_the_babysit_prompt() {
        let prompt = babysit_prompt("https://github.com/o/r/pull/7");
        assert!(prompt.contains("`babysit-pr` skill"));
        assert!(prompt.contains("https://github.com/o/r/pull/7"));
        assert_eq!(Agent::Claude.program(), "claude");
        assert_eq!(Agent::Codex.program(), "codex");
        for agent in Agent::value_variants() {
            assert_eq!(agent.args(&prompt), vec![prompt.clone()]);
        }
    }

    #[test]
    fn each_agent_flag_chooses_its_agent() {
        let flags = |claude, codex| AgentFlags { claude, codex }.chosen();
        assert_eq!(flags(true, false), Some(Agent::Claude));
        assert_eq!(flags(false, true), Some(Agent::Codex));
        assert_eq!(flags(false, false), None);
    }

    #[test]
    fn flag_beats_the_configured_agent() {
        assert_eq!(
            choose_agent(Some(Agent::Codex), Some("claude")).unwrap(),
            Agent::Codex
        );
        assert_eq!(choose_agent(None, Some(" Codex ")).unwrap(), Agent::Codex);
    }

    #[test]
    fn without_a_flag_or_configured_agent_kite_asks_for_one() {
        for configured in [None, Some(""), Some("gpt")] {
            let error = choose_agent(None, configured).unwrap_err().to_string();
            assert!(error.contains("--claude, --codex"), "{error}");
            assert!(error.contains("KITE_AGENT"), "{error}");
        }
        let error = choose_agent(None, Some("gpt")).unwrap_err().to_string();
        assert!(error.contains("KITE_AGENT is `gpt`"), "{error}");
    }

    /// Writes a program that a test is about to run, through a child process.
    /// Written from here, the file would for a moment be open for writing in
    /// this process. A test on another thread that forks in that moment hands
    /// the open file to its child, and until that child runs its own program
    /// Linux refuses to run the file: "Text file busy".
    #[cfg(unix)]
    fn executable(path: &Path, script: &str) {
        let written = std::process::Command::new("sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(script)
            .arg(path)
            .status()
            .unwrap();
        assert!(written.success());
    }

    #[cfg(unix)]
    #[test]
    fn find_program_skips_what_it_cannot_launch() {
        let dirs: Vec<_> = (0..3).map(|_| TempDir::new("kite-babysit-path")).collect();
        fs::create_dir(dirs[0].path.join("codex")).unwrap();
        fs::write(dirs[1].path.join("codex"), "").unwrap();
        executable(&dirs[2].path.join("codex"), "#!/bin/sh\n");
        let path = env::join_paths(dirs.iter().map(|dir| &dir.path)).unwrap();

        let names = launch_names("codex");
        assert_eq!(
            find_program(&names, Some(path.clone())),
            Some(dirs[2].path.join("codex"))
        );
        assert_eq!(find_program(&launch_names("claude"), Some(path)), None);
        assert_eq!(find_program(&names, None), None);
    }

    #[test]
    fn windows_lookup_finds_npm_command_shims_in_path_order() {
        let first = TempDir::new("kite-babysit-npm");
        let second = TempDir::new("kite-babysit-native");
        let launchable_file = |path: PathBuf| {
            #[cfg(unix)]
            executable(&path, "");
            #[cfg(windows)]
            fs::write(&path, "").unwrap();
        };
        launchable_file(first.path.join("codex.cmd"));
        launchable_file(second.path.join("codex.exe"));
        let path = env::join_paths([&first.path, &second.path]).unwrap();
        let names = with_extensions("codex", &WINDOWS_EXTENSIONS);

        assert_eq!(
            find_program(&names, Some(path.clone())),
            Some(first.path.join("codex.cmd"))
        );
        launchable_file(first.path.join("codex.exe"));
        assert_eq!(
            find_program(&names, Some(path)),
            Some(first.path.join("codex.exe"))
        );
        if cfg!(windows) {
            assert_eq!(launch_names("codex"), names);
        }
    }

    #[test]
    fn only_a_merged_or_closed_pull_request_ends_babysitting() {
        let state = |raw| parse_state(raw).unwrap();
        assert_eq!(state(r#"{"state":"OPEN"}"#).ending(), None);
        assert_eq!(state(r#"{"state":"MERGED"}"#).ending(), Some("was merged"));
        assert_eq!(
            state(r#"{"state":"CLOSED"}"#).ending(),
            Some("was closed without merging")
        );
    }

    #[test]
    fn unreadable_state_is_an_error_not_an_ending() {
        assert!(parse_state(r#"{"state":"DRAFT"}"#).is_err());
        assert!(parse_state("").is_err());
    }

    /// Supervises fake agents and a fake `gh` on fast timings.
    #[cfg(unix)]
    mod supervision {
        use super::*;
        use std::time::Instant;

        const URL: &str = "https://example.invalid/pull/1";

        struct Fakes {
            dir: TempDir,
        }

        impl Fakes {
            fn new() -> Self {
                Self {
                    dir: TempDir::new("kite-babysit-fakes"),
                }
            }

            fn path(&self, name: &str) -> PathBuf {
                self.dir.path.join(name)
            }

            fn script(&self, name: &str, body: &str) -> PathBuf {
                let path = self.path(name);
                executable(&path, &format!("#!/bin/sh\n{body}\n"));
                path
            }

            /// A `gh` that hangs on its first `hanging` calls, recording the
            /// pid of each hung call, then reports `state`.
            fn gh(&self, hanging: usize, state: &str) -> Watch {
                let gh = self.script(
                    "gh",
                    &format!(
                        r#"dir=$(dirname "$0")
echo call >> "$dir/gh-calls"
if [ "$(wc -l < "$dir/gh-calls")" -le {hanging} ]; then
  echo $$ >> "$dir/gh-hung"
  exec sleep 600
fi
printf '{{"state":"{state}"}}\n'"#
                    ),
                );
                Watch {
                    gh: gh.into_os_string(),
                    interval: Duration::from_millis(100),
                    // Long enough for the fake `gh` to start and record
                    // itself on a machine busy with the rest of the suite.
                    lookup_timeout: Duration::from_secs(3),
                    grace: Duration::from_millis(500),
                    terminal: false,
                }
            }

            fn pids(&self, name: &str) -> Vec<i32> {
                fs::read_to_string(self.path(name))
                    .unwrap_or_default()
                    .lines()
                    .map(|line| line.trim().parse().unwrap())
                    .collect()
            }

            fn read(&self, name: &str) -> String {
                fs::read_to_string(self.path(name)).unwrap_or_default()
            }
        }

        /// Whether `pid` is still running, counting an unreaped zombie as gone.
        fn running(pid: i32) -> bool {
            let output = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            !state.trim().is_empty() && !state.trim().starts_with('Z')
        }

        async fn gone(pid: i32) -> bool {
            for _ in 0..40 {
                if !running(pid) {
                    return true;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
            false
        }

        async fn after(delay: Duration) {
            time::sleep(delay).await;
        }

        async fn until_file(path: PathBuf) {
            while !path.exists() {
                time::sleep(Duration::from_millis(20)).await;
            }
        }

        /// Until a `gh` lookup has stalled and recorded its pid.
        async fn until_a_lookup_hangs(fakes: &Fakes) {
            while fakes.pids("gh-hung").is_empty() {
                time::sleep(Duration::from_millis(20)).await;
            }
        }

        #[tokio::test]
        async fn a_stalled_lookup_never_holds_up_shutdown() {
            let fakes = Fakes::new();
            let watch = fakes.gh(1000, "OPEN");
            let agent = fakes.script("agent", "exec sleep 600");
            let started = Instant::now();

            // Stopped once a lookup is known to have stalled. A fixed delay
            // can run out before the fake `gh` has started on a busy machine.
            let stalled = until_a_lookup_hangs(&fakes);
            let ending = supervise(&agent, &[], URL, &watch, stalled).await.unwrap();

            assert_eq!(ending, Ending::Interrupted);
            // Far below the stalled lookup's ten minutes, and far above what
            // stopping takes even when the machine is busy with other tests.
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{:?}",
                started.elapsed()
            );
            let hung = fakes.pids("gh-hung");
            assert_eq!(hung.len(), 1, "{hung:?}");
            assert!(gone(hung[0]).await, "the stalled gh is still running");
        }

        #[tokio::test]
        async fn a_lookup_that_times_out_is_killed_and_retried() {
            let fakes = Fakes::new();
            let watch = fakes.gh(1, "MERGED");
            let agent = fakes.script("agent", "exec sleep 600");

            let ending = supervise(&agent, &[], URL, &watch, std::future::pending())
                .await
                .unwrap();

            assert_eq!(ending, Ending::PullRequest("was merged"));
            assert_eq!(fakes.read("gh-calls").lines().count(), 2);
            let hung = fakes.pids("gh-hung");
            assert!(gone(hung[0]).await, "the timed out gh is still running");
        }

        #[tokio::test]
        async fn stopping_reaches_an_agent_behind_its_launcher() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            // The launcher exits on SIGTERM; the agent it started ignores it.
            let launcher = fakes.script(
                "launcher",
                r#"sh -c 'trap "" TERM; echo $$ > "$1"; while :; do sleep 1; done' agent "$1" &
wait"#,
            );
            let pid_file = fakes.path("agent-pid");
            let args = [pid_file.display().to_string()];
            let started = Instant::now();

            let stop = async {
                until_file(pid_file.clone()).await;
                after(Duration::from_millis(50)).await;
            };
            let ending = supervise(&launcher, &args, URL, &watch, stop)
                .await
                .unwrap();

            assert_eq!(ending, Ending::Interrupted);
            assert!(
                started.elapsed() >= watch.grace,
                "the agent was not given its grace period"
            );
            let agent = fakes.pids("agent-pid")[0];
            assert!(
                !running(agent),
                "the agent behind the launcher is still running"
            );
        }

        #[tokio::test]
        async fn quitting_the_agent_closes_what_it_left_running() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            let pid_file = fakes.path("server-pid");
            // Like a dev server the agent started in the background, and
            // one that ignores SIGTERM.
            let agent = fakes.script(
                "agent",
                r#"sh -c 'trap "" TERM; echo $$ > "$1"; while :; do sleep 1; done' server "$1" &
while [ ! -s "$1" ]; do sleep 0.05; done
exit 0"#,
            );
            let args = [pid_file.display().to_string()];

            let ending = time::timeout(
                Duration::from_secs(20),
                supervise(&agent, &args, URL, &watch, std::future::pending()),
            )
            .await
            .expect("babysitting outlived the agent")
            .unwrap();

            assert!(matches!(
                ending,
                Ending::AgentExited { status, closed_leftovers: true } if status.success()
            ));
            let server = fakes.pids("server-pid")[0];
            assert!(gone(server).await, "the agent's server is still running");
        }

        /// A stop that arrives with another event always wins. Kite resumed
        /// in the background by `kill %1` would otherwise follow the agent's
        /// next suspension and stop itself again, with the signal unheeded.
        #[tokio::test]
        async fn a_stop_wins_over_the_agent_exiting_at_the_same_time() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            let marker = fakes.path("exiting");
            let agent = fakes.script("agent", r#"touch "$1""#);
            let args = [marker.display().to_string()];
            for _ in 0..20 {
                let _ = fs::remove_file(&marker);
                // Ready once the agent is exiting, and woken only by the
                // agent's own exit, so both are ready when next polled.
                let stop = std::future::poll_fn(|_| {
                    if marker.exists() {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                });
                let ending = supervise(&agent, &args, URL, &watch, stop).await.unwrap();
                assert_eq!(ending, Ending::Interrupted);
            }
        }

        /// Puts a zombie in `group`, as an init that never reaps orphans
        /// would: a child of this test joins the group, exits, and stays
        /// unreaped until `reap`.
        fn zombie_in(group: i32) -> i32 {
            // SAFETY: the forked child makes only async-signal-safe calls.
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                unsafe {
                    libc::setpgid(0, group);
                    libc::_exit(0);
                }
            }
            // SAFETY: waits, without reaping, for the child forked above.
            unsafe {
                let mut info = std::mem::zeroed::<libc::siginfo_t>();
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                );
            }
            pid
        }

        fn reap(pid: i32) {
            // SAFETY: reaps the zombie `zombie_in` left.
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        }

        async fn group_of(fakes: &Fakes) -> i32 {
            until_file(fakes.path("launcher.pid")).await;
            time::sleep(Duration::from_millis(50)).await;
            fakes.pids("launcher.pid")[0]
        }

        #[tokio::test]
        async fn an_unreaped_zombie_does_not_keep_babysitting_open() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            let launcher = fakes.script(
                "launcher",
                r#"echo $$ > "$1.pid"
while [ ! -e "$1.go" ]; do sleep 0.05; done"#,
            );
            let args = [fakes.path("launcher").display().to_string()];
            let release = async {
                let zombie = zombie_in(group_of(&fakes).await);
                fs::write(fakes.path("launcher.go"), "").unwrap();
                zombie
            };

            let supervised = time::timeout(
                Duration::from_secs(5),
                supervise(&launcher, &args, URL, &watch, std::future::pending()),
            );
            let (ending, zombie) = tokio::join!(supervised, release);
            reap(zombie);

            let ending = ending.expect("babysitting waited on a zombie").unwrap();
            assert!(matches!(
                ending,
                Ending::AgentExited { status, closed_leftovers: false } if status.success()
            ));
        }

        #[tokio::test]
        async fn an_unreaped_zombie_does_not_hold_up_shutdown() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            let launcher = fakes.script(
                "launcher",
                r#"echo $$ > "$1.pid"
while :; do sleep 0.05; done"#,
            );
            let args = [fakes.path("launcher").display().to_string()];
            let zombie = std::cell::Cell::new(0);
            let stop = async {
                zombie.set(zombie_in(group_of(&fakes).await));
            };

            let ending = time::timeout(
                Duration::from_secs(5),
                supervise(&launcher, &args, URL, &watch, stop),
            )
            .await;
            reap(zombie.get());

            let ending = ending.expect("shutdown waited on a zombie").unwrap();
            assert_eq!(ending, Ending::Interrupted);
            assert!(!running(fakes.pids("launcher.pid")[0]));
        }

        #[tokio::test]
        async fn an_agent_failure_is_reported_with_its_status() {
            let fakes = Fakes::new();
            let watch = fakes.gh(0, "OPEN");
            let agent = fakes.script("agent", "exit 42");

            let ending = supervise(&agent, &[], URL, &watch, std::future::pending())
                .await
                .unwrap();

            assert!(matches!(
                ending,
                Ending::AgentExited { status, closed_leftovers: false } if status.code() == Some(42)
            ));
        }
    }
}
