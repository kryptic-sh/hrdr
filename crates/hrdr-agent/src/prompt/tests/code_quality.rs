//! Guidance on scope, comments, markdown, file size, moves, lint and unsafe
//! code.

use super::*;

/// Scope keeps the agent from spraying files and from leaving stub/half-done
/// code behind.
#[test]
fn scope_forbids_stray_files_and_unfinished_code() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(
        says(
            &p,
            "never add a README, a docs page, or a summary/notes file"
        ),
        "{p}"
    );
    assert!(says(&p, "Finish what you write"), "{p}");
    assert!(says(&p, "never swallow an error to make code run"), "{p}");
}

/// A comment must point at a value rather than restate it.
///
/// Prompted by a real cleanup: removing a frontend left "Four `CommandHost`
/// impls" when there were three, "nine-crate workspace" in two comments after
/// the workspace shrank, and a CI note claiming a publish count the list no
/// longer had. None of them broke anything, and every one read as verified.
///
/// Both halves have to arrive together. Told only "drop the number", a model
/// deletes a genuinely useful cap from a doc; told only "name the constant",
/// it invents a `const` to hold a count of source elements. So the rule
/// separates a count of code (drop it) from a value something already owns
/// (name the owner), and sends an unnamed literal to a `const` first.
#[test]
fn the_prompt_forbids_restating_values_in_comments() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(
        says(&p, "A COMMENT POINTS AT A VALUE, IT NEVER REPEATS IT"),
        "{p}"
    );
    // Counting code elements: the number goes, the sentence stays.
    assert!(
        says(&p, "loses the number entirely"),
        "a count of code elements must be dropped, not renamed: {p}"
    );
    // A value with an owner: name the owner instead of its digits.
    assert!(says(&p, "rather than\n  restating its digits"), "{p}");
    // The "doing something wrong" case — an unnamed literal.
    assert!(
        says(&p, "hoist it to a named\n  constant"),
        "an unnamed literal is the defect the rule is really about: {p}"
    );
    // A derived total belongs in a check that can go red.
    assert!(
        says(&p, "put it in an assertion rather than a\n  sentence"),
        "{p}"
    );
    // Without the carve-out the model strips spec and API constants too.
    assert!(
        says(&p, "Numbers fixed outside your code are exempt"),
        "{p}"
    );
}

/// Markdown gets formatted, and a test broken by the reflow gets fixed.
///
/// Both halves are load-bearing. Told only "run prettier", a model hits a
/// wrap-pinned assertion and reaches for the escape hatch — an ignore file, a
/// hand-formatted exception — which is exactly what happened here before the
/// owner rejected it. So the prompt has to name the escape hatch and forbid
/// it, then say what to do instead: compare with soft wraps collapsed, which
/// keeps the assertion able to fail on a real wording change.
#[test]
fn the_prompt_formats_markdown_and_fixes_the_tests_that_break() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(
        says(&p, "RUN PRETTIER ON EVERY MARKDOWN FILE YOU TOUCH"),
        "{p}"
    );
    // A reflow touching untouched lines is expected, not damage to undo.
    assert!(
        says(&p, "that is the formatter doing its job, not damage"),
        "{p}"
    );
    // The half that matters: the test yields, never the formatter.
    assert!(says(&p, "FIX THE TEST"), "{p}");
    assert!(
        says(&p, "never carve the file out of the formatter"),
        "the escape hatch has to be named to be refused: {p}"
    );
    // And the actual repair, or "fix the test" invites weakening it.
    assert!(says(&p, "compare with soft wraps collapsed"), "{p}");
    assert!(
        says(&p, "it still fails on a real wording change"),
        "the repair must not cost the assertion its teeth: {p}"
    );
}

/// Unchecked file growth is treated as a defect, with the split scoped to the
/// work in hand so it can't become an unrequested reorganisation.
///
/// The two halves have to arrive together, because they pull opposite ways: the
/// same prompt forbids drive-by refactors. So the rule is "split what you are
/// already touching, and report the rest".
#[test]
fn the_prompt_treats_a_growing_file_as_a_defect() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(says(&p, "A FILE THAT KEEPS GROWING IS A DEFECT"), "{p}");
    assert!(says(&p, "standing threat to the codebase"), "{p}");
    // Split along seams, not by line count — an arbitrary shear is not a fix.
    assert!(
        says(&p, "Split along the seams the code already has"),
        "{p}"
    );
    assert!(
        says(&p, "cannot name the piece you are extracting"),
        "the test for whether a seam was actually found: {p}"
    );
    // A move stays reviewable as a move.
    assert!(
        says(
            &p,
            "move code in one step and change behaviour\n  in another"
        ),
        "{p}"
    );
    // And it does not license wandering into unrelated files.
    assert!(
        says(
            &p,
            "Scope still applies: split what your task is already touching"
        ),
        "{p}"
    );
}

/// A move is checked in both directions, keeps string literal bytes, and keeps
/// module nesting as it was.
#[test]
fn a_move_is_checked_both_ways_and_keeps_literals_and_nesting() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(
            &p,
            "Compare old and new both ways: every old line accounted for, every new line either moved or a line the move needs (e.g. a `mod`, `use`, re-export or adjusted path), and name those lines in your report"
        ),
        "a move is compared in both directions: {p}"
    );
    assert!(
        says(&p, "Keep string literals byte for byte")
            && says(
                &p,
                "Keep module nesting: no flattening a moved module and, in Rust, no new `mod tests` wrapper adding a level"
            )
            && says(&p, "a formatter will not restore them"),
        "a move preserves literal bytes and module nesting: {p}"
    );
    assert!(
        says(
            &p,
            "dedenting must not re-indent a multi-line literal's continuation lines"
        ),
        "a move keeps a multi-line literal's continuation lines: {p}"
    );
}

/// The API-docs build runs with warnings as errors, so broken links fail
/// instead of only warning.
#[test]
fn the_docs_build_treats_warnings_as_errors() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(
            &p,
            "run the API-docs build with warnings as errors (in Rust, `cargo doc --document-private-items` with `RUSTDOCFLAGS` set to `-Dwarnings`)"
        ),
        "the docs build fails on broken links instead of only warning: {p}"
    );
}

/// A lint warning is fixed at its cause; an existing bad pattern is not
/// permission to copy it, and a needed suppression covers one item and carries
/// a comment saying why.
#[test]
fn a_lint_warning_is_fixed_at_its_cause() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(
            &p,
            "Fix the cause instead (in Rust, `#[cfg(test)]` on a re-export only tests use, not `#[allow(unused_imports)]`); a needed suppression covers one item and carries a comment saying why"
        ),
        "lint warnings are fixed at the cause, with narrow justified suppressions: {p}"
    );
    assert!(
        says(
            &p,
            "An existing instance of a bad pattern is not permission to copy it."
        ),
        "an existing bad pattern is not permission to copy it: {p}"
    );
}

/// Prose describing removed behaviour is grepped for and fixed in the same
/// change as the behaviour.
#[test]
fn stale_prose_is_fixed_with_the_behaviour() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(
        says(
            &p,
            "grep for the removed name and the plain words prose uses for it (`pull_request` and \"pull request\") in comments, docs and test names, and fix them in the same change: a comment calling a job \"the check to require on a pull request\" outlives the trigger it was written for"
        ),
        "stale prose is grepped for and fixed with the behaviour: {p}"
    );
}

/// Reaching past the language's checks obliges you to make misuse impossible,
/// not to write down a rule callers are trusted to follow — and the ecosystem's
/// UB/sanitizer tooling runs before the commit, not after the audit.
///
/// From a real review, one round after the "check that cannot fail" findings:
/// a `hash_state` over an unconstrained generic read `size_of::<T>() * len`
/// raw bytes, with a SAFETY note assigning the duty to "the caller" — while
/// every call arrived through a `dyn` boundary that bounds nothing, so no
/// caller could comply. Miri found it reading uninitialized padding in
/// minutes; the same bytes hashed pointers for heap components, so identical
/// logical states hashed differently. Inside a determinism harness.
#[test]
fn the_prompt_makes_unsafe_contracts_enforceable() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();

    assert!(says(&p, "ENFORCE A CONTRACT, DON'T DOCUMENT ONE"), "{p}");
    assert!(
        says(&p, "no caller who _can_ comply"),
        "a duty nothing can discharge is the specific trap: {p}"
    );
    // Not Rust-only: the escape hatches of several languages, as a class.
    for hatch in ["unsafe", "transmute", "FFI", "reflection", "`any`-typed"] {
        assert!(says(&p, hatch), "missing {hatch}: {p}");
    }
    // Run the tool that finds it, before committing — examples, not a list.
    assert!(
        says(&p, "BEFORE you commit it") && says(&p, "(Miri,\n  ASan/UBSan/TSan"),
        "{p}"
    );
    assert!(
        says(&p, "already runs one anywhere in its history or CI"),
        "the project's own usage is the signal it's expected: {p}"
    );
    // Value identity is logical, never the bytes an object occupies.
    assert!(
        says(
            &p,
            "Don't derive a value's identity from its memory representation"
        ),
        "{p}"
    );
    for trap in ["padding", "pointers and handles", "signed zero"] {
        assert!(says(&p, trap), "missing the {trap} trap: {p}");
    }

    // Write-gated with the rest of the block.
    let read_only = render_flags(false, false, false, None, false);
    assert!(!says(&read_only, "ENFORCE A CONTRACT"), "{read_only}");
}
