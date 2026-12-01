//! Hand a shipped pull request to an agent harness, and close that harness
//! once the pull request is merged or closed.

use anyhow::{Context, Result, anyhow};
use clap::{Args, ValueEnum};
use colored::*;
use serde::Deserialize;
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::{self, Instant, MissedTickBehavior};

use crate::pr::gh;

const AGENT_ENV: &str = "KITE_AGENT";
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How long an agent gets to restore the terminal and exit before it is killed.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(5);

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
        let program = find_program(agent.program(), env::var_os("PATH")).with_context(|| {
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
        println!(
            "{} Babysitting {url} with {name}. Kite closes it once the pull request is merged or closed.",
            "·".cyan()
        );
        // Registered before the agent starts, so no signal can end Kite
        // without it stopping the agent first.
        let mut stop = StopSignals::register()?;
        let terminal = TerminalModes::save();
        let mut child = Command::new(&self.program)
            .args(self.agent.args(&babysit_prompt(url)))
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Could not start {}", self.program.display()))?;

        let mut poll = time::interval_at(Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let ending = loop {
            tokio::select! {
                status = child.wait() => {
                    let status = status.with_context(|| format!("Could not wait for {name}"))?;
                    terminal.restore();
                    let exit = if status.success() { String::new() } else { format!(" ({status})") };
                    println!("{} {name} exited{exit}; stopped babysitting {url}", "·".dimmed());
                    return Ok(());
                }
                () = stop.recv() => break None,
                _ = poll.tick() => {
                    // A failed lookup is retried on the next tick. A network
                    // blip must not end the session the user is working in.
                    if let Ok(state) = pull_request_state(url)
                        && let Some(ending) = state.ending()
                    {
                        break Some(format!("{url} {ending}"));
                    }
                }
            }
        };

        stop_agent(&mut child)
            .await
            .with_context(|| format!("Could not stop {name}"))?;
        terminal.restore();
        let Some(ending) = ending else {
            anyhow::bail!("Interrupted. Closed {name}.");
        };
        println!("{} {ending}. Closed {name}.", "✓".green());
        Ok(())
    }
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

/// The executable `Command` would run for `name`, searched the same way.
fn find_program(name: &str, path: Option<OsString>) -> Option<PathBuf> {
    let file = format!("{name}{}", env::consts::EXE_SUFFIX);
    env::split_paths(&path?)
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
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

fn pull_request_state(url: &str) -> Result<PrState> {
    parse_state(&gh(&["pr", "view", url, "--json", "state"])?)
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

/// Asks the agent to exit, so a terminal UI can restore the screen, and
/// kills it if it is still running after the grace period.
async fn stop_agent(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        // SAFETY: `kill` only sends a signal. The child has not been reaped,
        // because `id` returns `None` after that, so the pid is still ours.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if time::timeout(STOP_GRACE, child.wait()).await.is_ok() {
            return Ok(());
        }
    }
    Ok(child.kill().await?)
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

/// The terminal's modes from before the agent started. An agent stopped
/// before it restores them itself would otherwise leave the terminal raw.
#[cfg(unix)]
struct TerminalModes(Option<libc::termios>);

#[cfg(unix)]
impl TerminalModes {
    fn save() -> Self {
        let mut modes = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `tcgetattr` only writes to `modes`, which is read only
        // after it reports success.
        let saved = unsafe { libc::tcgetattr(libc::STDIN_FILENO, modes.as_mut_ptr()) == 0 }
            .then(|| unsafe { modes.assume_init() });
        Self(saved)
    }

    fn restore(&self) {
        if let Some(modes) = &self.0 {
            // SAFETY: `modes` was read from this terminal by `tcgetattr`.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, modes) };
        }
    }
}

#[cfg(windows)]
struct TerminalModes;

#[cfg(windows)]
impl TerminalModes {
    fn save() -> Self {
        Self
    }

    fn restore(&self) {}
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

    #[test]
    fn find_program_searches_path_in_order() {
        let first = TempDir::new("kite-babysit-first");
        let second = TempDir::new("kite-babysit-second");
        let file = format!("codex{}", env::consts::EXE_SUFFIX);
        fs::create_dir(first.path.join(&file)).unwrap();
        fs::write(second.path.join(&file), "").unwrap();
        let path = env::join_paths([&first.path, &second.path]).unwrap();

        assert_eq!(
            find_program("codex", Some(path.clone())),
            Some(second.path.join(&file))
        );
        assert_eq!(find_program("claude", Some(path)), None);
        assert_eq!(find_program("codex", None), None);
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
}
