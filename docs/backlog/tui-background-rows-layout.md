# Background/watch rows read badly: long command labels fight the log line

2027-01-01

Owner report (2027-01-01) — the live background-task panel rows look like this:

```
┃ ⣆ #267 watch: python3 /home/mxaddict/.cache/hrdr-issue-watch/watch_issue.p … — {"id": "8268341239", "author": "roehnan", …
┃ ⣆ #302 watch: python3 /home/mxaddict/.cache/hrdr-pr-watch/watch_prs.py — {"event": "pr_head_changed", "number": 238, …  █
```

`background_lines` (`crates/hrdr-tui/src/ui/panels.rs`) renders one truncated
line: `{spinner} #{id} [owner] {label} — {last log line}`. The label is the
command type plus the whole command (`watch: python3 /home/…/watch_issue.py …`),
so the label is cut mid-word, then `—` and the raw last output line (often a
JSON object) run together in the same warn-coloured text. Neither half is
readable.

## What it would take

- **Compact the label for display**: for a watch, the watch id + the script's
  basename (or the command's first words) rather than the absolute command line;
  shorten `$HOME` to `~` in paths everywhere here; keep the full command in the
  hover/`/background` detail and the opened pane.
- **Give the output its own room**: either a fixed share of the row (label cut
  to its column, the preview in a muted suffix with collapsed whitespace and its
  own truncation) or a second indented row under the label, with one hit rect
  spanning both so the row is still one click target.
- A stable leading column (spinner + `#id`, muted) so the eye can scan ids and
  previews line up.
- Same treatment for the `/background` list rows
  (`crates/hrdr-app/src/background.rs`) and for a watch run report's own line,
  so the panel and the list read alike.
- Tests for the rendered row at a fixed width (label and preview each truncated
  in their columns, JSON preview muted, `~`-shortened path, click target still
  the whole row).
