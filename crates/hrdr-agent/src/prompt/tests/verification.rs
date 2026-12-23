//! Guidance on verifying work: tests, checks, gate lists and reports.

use super::*;

/// Graphical tests must not take over the user's desktop: the prompt steers
/// to windowless tests first, then a private display, and asks before
/// running anything on the user's own screen.
#[test]
fn the_prompt_keeps_graphical_tests_off_the_users_desktop() {
    let tools = ToolRegistry::with_defaults();
    let write = render_system(&tools, false).unwrap();
    for rule in [
        "KEEP GRAPHICAL TESTS OFF THE USER'S DESKTOP",
        "without a window at all",
        "xvfb-run -a <command>",
        "WLR_BACKENDS=headless",
        "WLR_LIBINPUT_NO_DEVICES=1",
        "WLR_RENDERER=pixman",
        "framework's own headless mode",
        "Windows and macOS have no general headless display",
        "ask before running it",
    ] {
        assert!(says(&write, rule), "missing {rule:?}");
    }

    let mut ro = ToolRegistry::with_defaults();
    let names = ro.read_only_names();
    ro.retain_only(&names);
    let read = render_system(&ro, false).unwrap();
    assert!(!says(&read, "KEEP GRAPHICAL TESTS OFF THE USER'S DESKTOP"));
}

/// The prompt forbids the cheapest way to make a red test green: changing the
/// test.
///
/// "Verify your work: run the build/tests" is an instruction with an obvious
/// exploit — a failing assertion is one edit away from passing. A weakened
/// test still fails, silently, for the user, in production, which is strictly
/// worse than the failure it replaced.
#[test]
fn the_prompt_forbids_making_the_test_pass_the_code() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(says(&p, "Make the code pass the test"));
    assert!(says(&p, "Never make the test pass the code"));
    // Name the moves, or the one left out is the one that gets used.
    for cheat in [
        "weaken an\n  assertion",
        "widen a tolerance",
        "skip or ignore a case",
        "catch and swallow the error",
        "delete the test",
    ] {
        assert!(says(&p, cheat), "the prompt must rule out `{cheat}`");
    }
    // A test the model thinks is wrong is the user's call, not the model's.
    assert!(says(&p, "do not quietly change it"));
    // New behaviour — not just bug fixes — must ship with its test.
    assert!(says(&p, "New behaviour ships with its test"));
}

/// A shell-capable agent gets the verify loop, and is told to let the
/// formatter/linter auto-fix (write mode) rather than run them check-only.
#[test]
fn the_prompt_closes_the_verify_loop_in_fix_mode() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    // Discover the project's own commands, then loop to green.
    assert!(says(&p, "Learn the project's own commands"), "{p}");
    assert!(says(&p, "Close the loop before you call it done"), "{p}");
    // Fix mode, not check mode — the tool corrects the file.
    assert!(says(&p, "write/fix mode, not check mode"), "{p}");
    assert!(says(&p, "not\n  `--check`"), "{p}");
    assert!(says(&p, "--allow-dirty"), "{p}");
    assert!(says(&p, "prettier --write"), "{p}");
    // Scoped to changed files, not a whole-tree reformat.
    assert!(says(&p, "Scope the fix to the files you touched"), "{p}");
    assert!(
        says(
            &p,
            "Only hand-edit what the tool reports but can't auto-fix"
        ),
        "{p}"
    );
    // A pre-existing failure is reported, not folded in or silenced.
    assert!(
        says(&p, "already failing before you touched anything"),
        "{p}"
    );
    // The WHOLE gate set, from the CI config — not the handful of commands the
    // model runs by habit. A real session ran build/test/fmt/lint and shipped a
    // state that failed the docs gate and the frozen-lockfile gate, both of
    // which CI ran and it never did.
    assert!(
        says(&p, "WHOLE gate set") && says(&p, "enumerate every job"),
        "the prompt sends the model to the CI config for the full list: {p}"
    );
    // And the frozen-lockfile trap: a manifest change whose regenerated
    // lockfile sits uncommitted passes locally and fails on what was pushed.
    assert!(
        says(&p, "commit it in the same commit as\n  the manifest"),
        "a regenerated lockfile ships with the manifest change: {p}"
    );
}

/// The discipline that catches "it's green" when the green light is wired to
/// nothing: a check must be shown to fail before it is trusted, a placeholder
/// must say what it really does, and figures written into docs come from a
/// command that was actually run.
///
/// Every one of these was a finding in a real review of delegated work: a state
/// hash that ignored the state, an unimplemented function whose only tests
/// asserted the empty value it returned, a doc comment describing behaviour
/// that did not exist, and a hand-incremented test count in a plan document.
#[test]
fn the_prompt_demands_a_check_that_can_fail() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(says(&p, "A CHECK THAT CANNOT FAIL IS NOT A CHECK"), "{p}");
    assert!(
        says(&p, "confirm it\n  fails, then restore"),
        "break it, watch it go red, restore: {p}"
    );
    // The specific shapes, since the general rule alone didn't catch them.
    assert!(
        says(&p, "asserts the value the unfinished code already returns"),
        "a test that passes against a stub: {p}"
    );
    assert!(
        says(&p, "covers less than it claims"),
        "a hash/snapshot that folds in counts but not values: {p}"
    );
    assert!(
        says(&p, "silently matches nothing"),
        "a guard whose scope is empty: {p}"
    );
    // An honest placeholder, and figures that came from a real command.
    assert!(
        says(&p, "never what it is meant to do one day"),
        "a stub's doc describes what it actually does: {p}"
    );
    assert!(
        says(&p, "must come\n  from a command you just ran"),
        "no estimated or carried-forward numbers in docs: {p}"
    );
}

/// The verify loop lives inside the `can_write` block's shell tail: it needs a
/// shell to build/lint, and a shell only exists on a write-capable agent
/// (`has_shell ⇒ can_write` — the shell tools are themselves mutating). So the
/// loop renders exactly when `has_shell` is set, and a read-only agent (no
/// shell, no write) never sees it.
#[test]
fn the_verify_loop_needs_a_shell() {
    // A write agent with/without a shell: the loop follows shell presence.
    let write = |has_shell: bool| {
        render_flags(
            true,
            false,
            false,
            has_shell.then_some(hrdr_tools::Shell::Bash),
            false,
        )
    };
    assert!(says(&write(true), "Close the loop before you call it done"));
    assert!(!says(
        &write(false),
        "Close the loop before you call it done"
    ));

    // A read-only agent has neither write tools nor a shell, so no verify loop.
    let read_only = render_flags(false, false, false, None, false);
    assert!(!says(&read_only, "Close the loop before you call it done"));
}

/// The prompt tells the agent to report what happened, not what it meant to
/// happen.
///
/// The user cannot see the tool calls — the summary is the whole artifact. A
/// run that says "tests pass" when they were never run costs them the review
/// they would otherwise have done, which makes a confident false summary worse
/// than no summary at all.
#[test]
fn the_prompt_requires_an_honest_report() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(says(&p, "Report what happened, not what you intended"));
    assert!(says(&p, "Never claim a check you did not run"));
    assert!(
        says(&p, "show the output"),
        "a failing run must be reported with its failure"
    );
    assert!(
        says(&p, "A partial job reported honestly is useful"),
        "an unfinished task is to be named, not rounded up to done"
    );
}

/// A test's stated claim has to equal what it asserts, and a test named for a
/// seam has to cross it.
///
/// Third review round on the same delegated work, after the CI failures and the
/// soundness bug were fixed. What was left: a replication test whose header
/// promised "survives loss/reorder with state equality" while asserting
/// `entity_count() > 0` — reorder never exercised, equality never checked, and
/// it would pass with one entity of four and every value wrong. Beside it, an
/// "integration" test that built its own `Server`/`Client` doubles, leaving the
/// real wired crates covered by nothing. Both properties did in fact hold: the
/// code deserved stronger assertions than it was given.
#[test]
fn the_prompt_requires_assertions_to_match_their_claims() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(says(&p, "ASSERT WHAT YOU CLAIMED"), "{p}");
    assert!(says(&p, "you have written a claim, not a\n  test"), "{p}");
    // The tell, named concretely — this is what makes it actionable.
    assert!(says(&p, "existence check standing in for the real"), "{p}");
    assert!(
        says(&p, "cut the claim"),
        "the escape hatch is a shorter header, not a weaker test: {p}"
    );
    // The mislabelled-seam half.
    assert!(
        says(&p, "A test named for a seam has to cross that seam"),
        "{p}"
    );
    assert!(says(&p, "builds its own stand-ins"), "{p}");
    // And a comment's factual claims are checkable in three lines.
    assert!(says(&p, "A factual claim in a comment is checkable"), "{p}");
    assert!(
        says(&p, "the\n  comment outlives the checking nobody did"),
        "{p}"
    );
}

/// A GitHub Actions workflow with jobs merged into one guards each independent
/// check's steps against an earlier failure, and a writer without a shell still
/// gets the rule.
#[test]
fn a_merged_github_actions_job_guards_each_check() {
    let no_shell = render_flags(true, false, false, None, false);

    assert!(
        says(
            &no_shell,
            "In GitHub Actions, an `if:` with no status function implies `success()`, so merging jobs into one job loses later checks' results unless each step of an independent check includes `!cancelled()` in its `if:`, keeping any condition it already has, and a step consuming an earlier step's output guards on the producing step's outcome (`if: ${{ !cancelled() && steps.<id>.outcome == 'success' }}`)"
        ),
        "a writer without a shell still gets the GitHub Actions step-condition rule: {no_shell}"
    );
}

/// Naming the gates — whether running them or writing the list — enumerates
/// every CI job, runs each command locally, and names what it leaves out and
/// why.
#[test]
fn a_gate_list_enumerates_every_job_and_names_what_it_leaves_out() {
    let no_shell = render_flags(true, false, false, None, false);
    let shell = render_flags(true, false, false, Some(hrdr_tools::Shell::Bash), false);

    assert!(
        says(
            &no_shell,
            "A gate list you write into a doc or summary enumerates every CI job and names what it leaves out and why."
        ),
        "a shell-less writer still gets the gate-list write-down rule: {no_shell}"
    );
    assert!(
        says(
            &shell,
            "enumerate every job, run each one's command locally, and name what you leave out and why, whether you run the gates or write them down"
        ),
        "a gate list names what it leaves out: {shell}"
    );
}

/// The summary's claims are checked against the diff: a constant reported as
/// moved whose old copy still sits in place is two copies that can drift, and
/// anything reported as untouched must show no change in the diff.
#[test]
fn a_report_is_checked_against_the_diff() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(
            &p,
            "Check claims against the diff: a constant reported as moved whose old copy still sits in place is two copies that can drift, and anything you report as untouched must show no change in the diff"
        ),
        "the summary's claims are checked against the diff: {p}"
    );
}

/// A hook whose default does nothing reports absence as success — the same
/// root as a check that cannot fail, one layer down. And a count comes from
/// the tool's own total, not from counting lines of its output.
///
/// Both observed: a `hash_state` defaulting to a no-op, so any system that
/// didn't override it contributed nothing to the determinism hash and nothing
/// said so; and a test count taken via `… | wc -l`, which moved by one
/// depending on whether stderr was merged, and landed wrong twice.
#[test]
fn the_prompt_catches_silent_abstention_and_line_counted_totals() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(&p, "An opt-in hook that defaults to doing nothing"),
        "{p}"
    );
    assert!(
        says(&p, "\"not implemented\" arrives as\n    \"passed\""),
        "{p}"
    );
    assert!(
        says(&p, "report WHAT it covered so an abstention is visible"),
        "{p}"
    );
    assert!(
        says(&p, "rather than counting lines of its output"),
        "totals come from the tool, not from wc -l: {p}"
    );
}
