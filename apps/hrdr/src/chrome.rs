//! Stderr output: the headless chrome, coloured only where colour is wanted, and
//! the plain error line.

use std::io::Write;

/// Print an error on stderr the way `main`'s `Result` used to, so scripts and
/// tests see the same diagnostic.
pub(super) fn print_error(error: &(impl std::fmt::Debug + ?Sized)) {
    eprintln!("Error: {error:?}");
}

/// Whether a headless run colours its stderr chrome.
///
/// Decided once, from three things, and all three have to agree:
///
/// * **stderr is a terminal.** `hrdr run … 2>build.log` should leave a log a
///   person can read, not one with escape codes wrapped round every line. This
///   is the case that actually bites — a headless run is the thing people pipe.
/// * **`NO_COLOR` is unset or empty**, per <https://no-color.org>. hrdr already
///   sets this on every subprocess it spawns (`hrdr_tools`'s shell), so honouring
///   it for hrdr's own output is consistency, not a new convention.
/// * **`TERM` is not `dumb`.**
///
/// Colour itself goes out through crossterm rather than as bytes written by
/// hand: on a Windows console that cannot enable VT processing, crossterm sets
/// the attribute through the WinAPI instead, where a literal escape sequence
/// would have printed as garbage.
pub(super) fn colour_stderr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        use std::io::IsTerminal;
        colour_wanted(
            std::io::stderr().is_terminal(),
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("TERM").as_deref(),
        )
    })
}

/// [`colour_stderr`]'s decision, apart from where its inputs come from.
fn colour_wanted(
    stderr_is_terminal: bool,
    no_color: Option<&std::ffi::OsStr>,
    term: Option<&std::ffi::OsStr>,
) -> bool {
    stderr_is_terminal && no_color.is_none_or(|v| v.is_empty()) && term.is_none_or(|t| t != "dumb")
}

/// One line of headless chrome on stderr: `styled` in `colour`, then `rest`
/// unstyled, then a newline. Uncoloured, it is the same text with nothing
/// around it — the layout never depends on the colour being there.
pub(super) fn chrome_line(colour: crossterm::style::Color, styled: &str, rest: &str) {
    use crossterm::style::{
        Print,
        ResetColor,
        SetForegroundColor,
    };
    let mut err = std::io::stderr();
    if colour_stderr() {
        let _ = crossterm::execute!(
            err,
            SetForegroundColor(colour),
            Print(styled),
            ResetColor,
            Print(rest),
            Print("\n"),
        );
    } else {
        let _ = writeln!(err, "{styled}{rest}");
    }
}

#[cfg(test)]
mod colour_tests {
    use super::colour_wanted;
    use std::ffi::OsStr;

    /// hrdr's own `NO_COLOR` check, which the pty test cannot isolate:
    /// crossterm honours the variable too, so that test stays green without it.
    #[test]
    fn no_color_set_and_non_empty_turns_colour_off() {
        assert!(!colour_wanted(true, Some(OsStr::new("1")), None));
        assert!(colour_wanted(true, Some(OsStr::new("")), None));
        assert!(colour_wanted(true, None, None));
    }

    #[test]
    fn a_dumb_terminal_or_a_redirect_turns_colour_off() {
        assert!(!colour_wanted(true, None, Some(OsStr::new("dumb"))));
        assert!(colour_wanted(
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!colour_wanted(false, None, None));
    }
}
