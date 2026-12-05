use anyhow::Result;
use colored::*;
use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Prints a line to stdout like `println!`, but ignores a failed write.
/// `println!` panics once the reader has gone away (`kt land | head`), and
/// that panic would end a command partway through its work: after history was
/// rewritten, or before stashed work was restored. Finishing the work matters
/// more than the message. `clippy::print_stdout` keeps `println!` out.
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::ui::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// `say!` without the line ending, for text that brings its own.
macro_rules! say_raw {
    ($($arg:tt)*) => {
        $crate::ui::write_stdout(format_args!($($arg)*))
    };
}

pub(crate) use {say, say_raw};

#[cfg(not(test))]
pub(crate) fn write_stdout(text: std::fmt::Arguments<'_>) {
    let _ = io::stdout().write_fmt(text);
}

/// Unit tests run commands in-process, and libtest captures `print!` but not
/// direct writes to stdout, which would otherwise land in the test log.
#[cfg(test)]
#[allow(clippy::print_stdout)]
pub(crate) fn write_stdout(text: std::fmt::Arguments<'_>) {
    print!("{text}");
}

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_TICK: Duration = Duration::from_millis(80);

/// Terminal-only activity indicator. Dropping it stops the animation and
/// clears its line, including on early returns through `?`.
pub(crate) struct Spinner {
    message: Arc<Mutex<String>>,
    line: Line,
}

/// What the spinner has put on the terminal.
enum Line {
    /// Stdout is not a terminal, so nothing is drawn.
    Hidden,
    Still,
    Animated(Sender<()>, JoinHandle<()>),
}

impl Spinner {
    pub(crate) fn start(message: impl Into<String>) -> Self {
        let message = Arc::new(Mutex::new(message.into()));
        if !io::stdout().is_terminal() {
            return Self {
                message,
                line: Line::Hidden,
            };
        }

        let shown = Arc::clone(&message);
        // Dropping the sender wakes the animation thread immediately.
        let (stop, stopped) = mpsc::channel();
        let animation = std::thread::spawn(move || {
            for frame in SPINNER_FRAMES.iter().cycle() {
                let text = shown.lock().map(|text| text.clone()).unwrap_or_default();
                draw(frame, &text);
                match stopped.recv_timeout(SPINNER_TICK) {
                    Err(RecvTimeoutError::Timeout) => continue,
                    _ => break,
                }
            }
        });

        Self {
            message,
            line: Line::Animated(stop, animation),
        }
    }

    /// For a step that runs git against a remote. Git and ssh ask for
    /// credentials, passphrases and host keys on the terminal, on the line
    /// the spinner owns, and an animation redraws over the question within a
    /// tick, leaving the command looking hung. This draws the line once and
    /// leaves it alone, so the question stays readable after it.
    pub(crate) fn still(message: impl Into<String>) -> Self {
        let message = message.into();
        let line = if io::stdout().is_terminal() {
            draw(SPINNER_FRAMES[0], &message);
            Line::Still
        } else {
            Line::Hidden
        };
        Self {
            message: Arc::new(Mutex::new(message)),
            line,
        }
    }

    pub(crate) fn set_message(&self, message: impl Into<String>) {
        if let Ok(mut text) = self.message.lock() {
            *text = message.into();
        }
    }

    pub(crate) fn stop(self) {
        drop(self);
    }
}

/// Counts the finished parts of a long task. A terminal shows the count on
/// the spinner line; other output gets a line for each tenth of the work, so
/// logs show it moving without one line per part.
pub(crate) struct Progress {
    spinner: Spinner,
    label: String,
    total: usize,
    done: usize,
    interactive: bool,
}

impl Progress {
    pub(crate) fn start(label: impl Into<String>, total: usize) -> Self {
        let label = label.into();
        Self {
            spinner: Spinner::start(format!("{label} 0/{total}")),
            label,
            total,
            done: 0,
            interactive: io::stdout().is_terminal(),
        }
    }

    pub(crate) fn advance(&mut self, by: usize) {
        let before = self.tenths();
        self.done += by;
        let progress = format!("{} {}/{}", self.label, self.done, self.total);
        if self.interactive {
            self.spinner.set_message(progress);
        } else if self.tenths() > before {
            say!("{} {}", "·".dimmed(), progress.dimmed());
        }
    }

    fn tenths(&self) -> usize {
        (self.done * 10).checked_div(self.total).unwrap_or(10)
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.line, Line::Hidden) {
            Line::Hidden => return,
            Line::Still => {}
            Line::Animated(stop, animation) => {
                drop(stop);
                let _ = animation.join();
            }
        }
        say_raw!("\r\x1b[2K");
        let _ = io::stdout().flush();
    }
}

fn draw(frame: &str, message: &str) {
    // Clear the rest of the line in case the text got shorter.
    say_raw!("\r{} {}... \x1b[K", frame.cyan(), message);
    let _ = io::stdout().flush();
}

/// Unlike other output, a question that cannot be shown is an error: the
/// answer would be to something the user never saw.
fn show_question(question: std::fmt::Arguments<'_>) -> io::Result<()> {
    let mut stdout = io::stdout();
    stdout.write_fmt(question)?;
    stdout.flush()
}

/// Asks a yes/no question and defaults to "no", so destructive steps always
/// require an explicit yes.
pub(crate) fn confirm(question: &str) -> Result<bool> {
    show_question(format_args!("{} {} [y/N]: ", "·".cyan(), question))?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;

    Ok(matches!(
        response.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Asks for one line of input; returns `None` when the answer is blank.
pub(crate) fn prompt_line(question: &str) -> Result<Option<String>> {
    show_question(format_args!("{} {}: ", "·".cyan(), question))?;

    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;

    let answer = answer.trim();
    Ok((!answer.is_empty()).then(|| answer.to_string()))
}

pub(crate) fn flatten_error(error: &str) -> String {
    error
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

pub(crate) fn print_ai_unavailable(error: &anyhow::Error) {
    say!("{} AI unavailable", "·".yellow());
    say!("  {}", flatten_error(&format!("{error:#}")).dimmed());
}

/// Text from a repository, a remote or a model, made safe to show. A control
/// character or a bidirectional override in a file name or commit subject
/// could redraw or reorder the very line a preview asks the user to judge, so
/// each one is shown as its escape, such as `\u{1b}`. Tabs are kept.
pub(crate) fn visible(text: &str) -> Cow<'_, str> {
    fn redraws(character: char) -> bool {
        (character.is_control() && character != '\t')
            || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }

    if !text.chars().any(redraws) {
        return Cow::Borrowed(text);
    }
    let mut shown = String::with_capacity(text.len());
    for character in text.chars() {
        if redraws(character) {
            shown.extend(character.escape_default());
        } else {
            shown.push(character);
        }
    }
    Cow::Owned(shown)
}

/// Shared wording for the hidden entries in a truncated list.
pub(crate) fn overflow_note(total: usize, shown: usize) -> Option<String> {
    if total <= shown {
        return None;
    }
    Some(format!("… and {} more", total - shown))
}

pub(crate) fn pluralize(count: usize, singular: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {singular}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_note_appears_only_once_something_is_hidden() {
        assert_eq!(overflow_note(3, 3), None);
        assert_eq!(overflow_note(2, 3), None);
        assert_eq!(overflow_note(4, 3), Some("… and 1 more".to_string()));
    }

    #[test]
    fn visible_escapes_what_would_redraw_or_reorder_a_line() {
        assert_eq!(visible("src/naïve file\t.rs"), "src/naïve file\t.rs");
        assert_eq!(
            visible("docs: fix typo\u{1b}[2K\rfeat: add backdoor"),
            "docs: fix typo\\u{1b}[2K\\rfeat: add backdoor"
        );
        assert_eq!(visible("a\u{202e}gpj.exe"), "a\\u{202e}gpj.exe");
    }

    #[test]
    fn pluralize_handles_singular_and_plural_counts() {
        assert_eq!(pluralize(1, "save"), "1 save");
        assert_eq!(pluralize(3, "file"), "3 files");
        assert_eq!(pluralize(0, "commit"), "0 commits");
    }
}
