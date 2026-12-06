use anyhow::Result;
use colored::Colorize;
use std::{
    borrow::Cow,
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::Duration,
};

macro_rules! say {
    (ok $($a:tt)*) => { $crate::ui::line(colored::Colorize::green("✓"), format_args!($($a)*)) };
    (info $($a:tt)*) => { $crate::ui::line(colored::Colorize::cyan("·"), format_args!($($a)*)) };
    (warn $($a:tt)*) => { $crate::ui::line(colored::Colorize::yellow("!"), format_args!($($a)*)) };
    (note $($a:tt)*) => { $crate::ui::line(colored::Colorize::yellow("·"), format_args!($($a)*)) };
    (dim $($a:tt)*) => { $crate::ui::line(colored::Colorize::dimmed("·"), format_args!($($a)*)) };
    (err $($a:tt)*) => { $crate::ui::line(colored::Colorize::red("·"), format_args!($($a)*)) };
    ($($a:tt)*) => { $crate::ui::write_stdout(format_args!("{}\n", format_args!($($a)*))) };
}
macro_rules! say_raw {
    ($($a:tt)*) => { $crate::ui::write_stdout(format_args!($($a)*)) };
}
pub(crate) use {say, say_raw};

pub(crate) fn line(icon: colored::ColoredString, text: std::fmt::Arguments<'_>) {
    write_stdout(format_args!("{icon} {text}\n"));
}
#[cfg(not(test))]
pub(crate) fn write_stdout(text: std::fmt::Arguments<'_>) {
    let _ = io::stdout().write_fmt(text);
}
#[cfg(test)]
#[allow(clippy::print_stdout)]
pub(crate) fn write_stdout(text: std::fmt::Arguments<'_>) {
    print!("{text}");
}

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(crate) struct Spinner(
    Arc<Mutex<String>>,
    bool,
    Option<(mpsc::Sender<()>, JoinHandle<()>)>,
);

impl Spinner {
    pub(crate) fn start(message: impl Into<String>) -> Self {
        let (tty, msg) = (
            io::stdout().is_terminal(),
            Arc::new(Mutex::new(message.into())),
        );
        let worker = tty.then(|| {
            let (shown, (stop, rx)) = (Arc::clone(&msg), mpsc::channel());
            let h = std::thread::spawn(move || {
                let d = Duration::from_millis(80);
                for f in FRAMES.iter().cycle() {
                    draw(f, &shown.lock().map(|t| t.clone()).unwrap_or_default());
                    if rx.recv_timeout(d) != Err(mpsc::RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            });
            (stop, h)
        });
        Self(msg, tty, worker)
    }
    pub(crate) fn set_message(&self, m: impl Into<String>) {
        if let Ok(mut t) = self.0.lock() {
            *t = m.into();
        }
    }
    pub(crate) fn stop(self) {}
}
impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some((stop, h)) = self.2.take() {
            drop(stop);
            let _ = h.join();
        }
        if self.1 {
            say_raw!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
    }
}
pub(crate) fn still<T>(message: impl Into<String>, f: impl FnOnce() -> T) -> T {
    let (msg, tty) = (message.into(), io::stdout().is_terminal());
    if tty {
        draw(FRAMES[0], &msg);
    }
    let _guard = Spinner(Arc::new(Mutex::new(msg)), tty, None);
    f()
}
fn draw(frame: &str, message: &str) {
    say_raw!("\r{} {}... \x1b[K", frame.cyan(), message);
    let _ = io::stdout().flush();
}
pub(crate) struct Progress(Spinner, String, usize, usize);
impl Progress {
    pub(crate) fn start(label: impl Into<String>, total: usize) -> Self {
        let l = label.into();
        Self(Spinner::start(format!("{l} 0/{total}")), l, total, 0)
    }
    pub(crate) fn advance(&mut self, by: usize) {
        let step = |n: usize| (n * 10).checked_div(self.2).unwrap_or(10);
        let before = step(self.3);
        self.3 += by;
        let text = format!("{} {}/{}", self.1, self.3, self.2);
        if self.0.1 {
            self.0.set_message(text);
        } else if step(self.3) > before {
            say!(dim "{}", text.dimmed());
        }
    }
}
fn read_prompt(q: std::fmt::Arguments<'_>) -> Result<String> {
    let mut o = io::stdout();
    o.write_fmt(q)?;
    o.flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(s)
}
pub(crate) fn confirm(q: &str) -> Result<bool> {
    let ans = read_prompt(format_args!("{} {q} [y/N]: ", "·".cyan()))?;
    Ok(matches!(
        ans.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
pub(crate) fn prompt_line(q: &str) -> Result<Option<String>> {
    let s = read_prompt(format_args!("{} {q}: ", "·".cyan()))?;
    let t = s.trim();
    Ok((!t.is_empty()).then(|| t.into()))
}
pub(crate) fn flatten_error(e: &str) -> String {
    let ls: Vec<_> = e.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    ls.join(" | ")
}
pub(crate) fn print_ai_unavailable(e: &anyhow::Error) {
    say!(note "AI unavailable");
    say!("  {}", flatten_error(&format!("{e:#}")).dimmed());
}
pub(crate) fn visible(text: &str) -> Cow<'_, str> {
    let bad = |c: char| {
        (c.is_control() && c != '\t')
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.chars().any(bad) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if bad(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}
pub(crate) fn overflow_note(total: usize, shown: usize) -> Option<String> {
    (total > shown).then(|| format!("… and {} more", total - shown))
}
pub(crate) fn pluralize(n: usize, s: &str) -> String {
    let suf = if n == 1 { "" } else { "s" };
    format!("{n} {s}{suf}")
}
pub(crate) fn and_more(extra: usize, noun: &str) -> String {
    if extra == 0 {
        return String::new();
    }
    format!(" and {}", pluralize(extra, noun))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers_handle_overflow_escapes_and_plurals() {
        assert!(overflow_note(3, 3).is_none() && overflow_note(2, 3).is_none());
        assert_eq!(overflow_note(4, 3).as_deref(), Some("… and 1 more"));
        assert_eq!(visible("src/naïve file\t.rs"), "src/naïve file\t.rs");
        let esc = visible("docs: fix typo\u{1b}[2K\rfeat: add backdoor");
        assert_eq!(esc, "docs: fix typo\\u{1b}[2K\\rfeat: add backdoor");
        assert_eq!(visible("a\u{202e}gpj.exe"), "a\\u{202e}gpj.exe");
        assert!(pluralize(1, "save") == "1 save" && pluralize(3, "file") == "3 files");
        assert_eq!(pluralize(0, "commit"), "0 commits");
    }
}
