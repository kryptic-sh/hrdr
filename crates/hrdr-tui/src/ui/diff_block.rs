//! Middle truncation of an `edit`/`replace` diff block to the transcript
//! viewport: the top and bottom halves with a marker row between them naming
//! how much is hidden. A diff that already fits renders in full and is left
//! with no click target.

use super::*;
use crate::ui::assembly::BlockKey;

/// The fewest rows a truncated block may occupy: one row of each half around
/// the marker row. `Constraint::Min(3)` in `ui::draw` is not a floor — the
/// layout solver can shrink the transcript below it on a one- or two-row
/// terminal — so this is used as a minimum only when the block is taller than
/// it, and never grows a block that fits.
pub(super) const MIN_TRUNCATED_ROWS: usize = 3;

/// How a diff block's rows are split around the marker row: the rows kept on
/// each side, and the rows the marker stands in for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct DiffSplit {
    /// Rows kept from the top of the block (its header and first diff lines).
    pub(super) top: usize,
    /// Rows kept from the bottom of the block (its last diff lines).
    pub(super) bottom: usize,
    /// Rows hidden between the two halves.
    pub(super) hidden: usize,
}

/// Split a diff block of `rows` screen rows into its top and bottom halves
/// around one marker row, so the block occupies `viewport.max(MIN_TRUNCATED_ROWS)`
/// rows — always fewer than the block itself. `None` when the block already
/// fits that height, which renders it in full: the floor keeps a row of each
/// half around the marker, so a block no taller than the floor is left alone
/// rather than grown or cut into overlapping halves.
pub(super) fn split_diff_rows(rows: usize, viewport: usize) -> Option<DiffSplit> {
    let cap = viewport.max(MIN_TRUNCATED_ROWS);
    if rows <= cap {
        return None;
    }
    let halves = cap - 1;
    let top = halves / 2;
    let bottom = halves - top;
    Some(DiffSplit {
        top,
        bottom,
        hidden: rows - top - bottom,
    })
}

/// The marker row's text: a muted `⋮` naming how many rows are hidden and what
/// opens the full diff. The count is screen rows (a long diff line that wraps
/// counts once per row it takes). A split keeps a row of each half and drops
/// the rows neither keeps, so the count is at least two and stays plural.
pub(super) fn marker_text(hidden: usize) -> String {
    format!("⋮ {hidden} lines hidden — click to open the full diff")
}

/// One diff block's rows for this viewport, and whether it was truncated —
/// which is what makes the block a click and hover target.
pub(super) struct CappedRows {
    pub(super) rows: Rows,
    pub(super) truncated: bool,
}

/// How the marker row a capped diff carries is dressed: the block's own
/// surface, left edge and render width, plus the color its text wears.
#[derive(Clone, Copy)]
pub(super) struct CapStyle {
    pub(super) width: usize,
    pub(super) bg: Color,
    pub(super) border: Option<Color>,
    pub(super) muted: Color,
}

impl CapStyle {
    /// The marker style for a block on `bg` with `border` down its left edge,
    /// `width` columns wide and `muted` as its text color.
    pub(super) fn new(width: usize, bg: Color, border: Option<Color>, muted: Color) -> Self {
        Self {
            width,
            bg,
            border,
            muted,
        }
    }
}

/// The click target a finished tool call's block opts into: an `edit`/`replace`
/// diff that succeeded, keyed by its transcript index and entry id. `flush`
/// drops the target again when the diff fits the viewport in full.
pub(super) fn diff_hit_target(
    idx: usize,
    id: hrdr_transcript::EntryId,
    name: &str,
    ok: bool,
    done: bool,
) -> Option<ChunkTarget> {
    (ok && done && hrdr_transcript::is_always_full_tool(name)).then_some(ChunkTarget::Diff(idx, id))
}

/// Cap the block `hit_target` points at to `viewport` rows: a block that was
/// truncated stays the click target for the full-diff popup, and one that fits
/// renders in full with no target. Any other target passes through untouched.
pub(super) fn cap_hit_target(
    hit_target: &mut Option<ChunkTarget>,
    cache_id: u64,
    slot: usize,
    key: BlockKey,
    rows: Rows,
    viewport: usize,
    style: CapStyle,
) -> Rows {
    let Some(ChunkTarget::Diff(..)) = *hit_target else {
        return rows;
    };
    let marker = |hidden: usize| {
        pad_line(
            truncate_spans(
                vec![Span::styled(
                    marker_text(hidden),
                    Style::default().fg(style.muted).bg(style.bg),
                )],
                inner_width(style.width) as usize,
            ),
            style.width,
            style.bg,
            style.border,
        )
    };
    let capped = cap_block_rows(cache_id, slot, key, rows, viewport, marker);
    if !capped.truncated {
        *hit_target = None;
    }
    capped.rows
}

/// One slot's capped result, kept so an unchanged block hands back the same
/// rows every frame instead of re-slicing them.
struct CappedEntry {
    key: BlockKey,
    viewport: usize,
    truncated: bool,
    rows: Rows,
}

thread_local! {
    // One slot per transcript entry, like the block cache it sits on: an
    // unchanged entry is a lookup, and a resize replaces the slot's rows for
    // the new viewport. `clear_cap_cache` drops it with the other caches.
    static CAP_CACHE: RefCell<HashMap<(u64, usize), CappedEntry>> = RefCell::new(HashMap::new());
}

/// Drop the capped-diff cache, with the transcript caches it is keyed against.
pub(super) fn clear_cap_cache() {
    CAP_CACHE.with(|c| c.borrow_mut().clear());
}

/// Cap one diff block's laid-out `full` rows to `viewport` rows: the top and
/// bottom halves with `marker`'s row between them when it does not fit, or the
/// rows unchanged when it does. `marker` builds the marker row for the number
/// of hidden rows.
pub(super) fn cap_block_rows(
    cache_id: u64,
    slot: usize,
    key: BlockKey,
    full: Rows,
    viewport: usize,
    marker: impl FnOnce(usize) -> Line<'static>,
) -> CappedRows {
    let hit = CAP_CACHE.with(|c| {
        c.borrow()
            .get(&(cache_id, slot))
            .filter(|entry| entry.key == key && entry.viewport == viewport)
            .map(|entry| (Rc::clone(&entry.rows), entry.truncated))
    });
    if let Some((rows, truncated)) = hit {
        return CappedRows { rows, truncated };
    }
    let (rows, truncated) = match split_diff_rows(full.len(), viewport) {
        None => (full, false),
        Some(split) => {
            let mut rows: Vec<Line<'static>> = Vec::with_capacity(split.top + 1 + split.bottom);
            rows.extend(full[..split.top].iter().cloned());
            rows.push(marker(split.hidden));
            rows.extend(full[full.len() - split.bottom..].iter().cloned());
            (Rc::new(rows), true)
        }
    };
    CAP_CACHE.with(|c| {
        c.borrow_mut().insert(
            (cache_id, slot),
            CappedEntry {
                key,
                viewport,
                truncated,
                rows: Rc::clone(&rows),
            },
        );
    });
    CappedRows { rows, truncated }
}

#[cfg(test)]
mod tests;
