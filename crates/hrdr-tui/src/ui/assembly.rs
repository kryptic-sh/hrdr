use super::*;

use std::borrow::Cow;
use std::collections::HashMap;

use hrdr_agent::{
    ERROR_NOTICE_MARKER,
    EntryId,
    Origin,
    PendingMessage,
};

use hrdr_app::error_display_text;
use hrdr_transcript::{
    ActivitySectionState,
    activity_section_at,
    activity_section_head,
    is_activity_member,
};

use super::section::{
    FinalizedBlock,
    finalize_block,
    member_body_block,
};
use super::tool_group::{
    activity_list_separator_block,
    activity_member_row_block,
    activity_summary_block,
};
use super::tool_render::{
    ToolState,
    diff_line_color,
    tool_lines,
};

/// Cache key for an entry's rendered *body* — the markdown/tool render, before
/// the block chrome around it.
/// Fields: (content_fingerprint, render_width, verbose, full_reasoning,
/// entry_open).
pub(super) type BodyKey = (u64, u16, bool, bool, bool);

/// Cache key for a finished *block* — the body plus the chrome that frames it,
/// which the body key can't see: the block kind, the role that pairs a summary
/// line with the model text below it, the timestamp/stats rows lent to it by a
/// following entry, and which vertical pad rows it keeps around the body.
pub(super) type BlockKey = (BodyKey, ChromeKey);

/// Render-cache slots reserved for blocks that would otherwise share a
/// transcript index with another block: the high bits no transcript index
/// reaches name a listed section's member row, the blank separator after it,
/// and both the rows and the body of an activity section's summary line. Each
/// shares its member's (or section head's) transcript index with that entry's
/// own block, and without a slot of its own the two would evict each other's
/// cached rows every frame.
const LIST_ROW_SLOT_BIT: usize = 1 << (usize::BITS - 2);
const LIST_SEPARATOR_SLOT_BIT: usize = 1 << (usize::BITS - 1);
const SUMMARY_BODY_SLOT_BIT: usize = 1 << (usize::BITS - 3);
const SUMMARY_BLOCK_SLOT_BIT: usize = 1 << (usize::BITS - 4);

/// The cache slot of a listed activity member's row (see [`LIST_ROW_SLOT_BIT`]).
pub(super) fn list_row_slot(idx: usize) -> usize {
    idx | LIST_ROW_SLOT_BIT
}

/// The render-cache slot of an activity section summary's body. The summary is
/// keyed by its section's head entry, whose own body takes that entry's plain
/// slot: without a slot of its own the two would evict each other's cached
/// body rows every frame a head member's body is open. Its block rows take
/// [`summary_block_slot`].
pub(super) fn summary_body_slot(idx: usize) -> usize {
    idx | SUMMARY_BODY_SLOT_BIT
}

/// The render-cache slot of an activity section summary's block rows: the
/// summary's counterpart to [`summary_body_slot`], since the head member's own
/// block keeps that entry's plain slot.
pub(super) fn summary_block_slot(idx: usize) -> usize {
    idx | SUMMARY_BLOCK_SLOT_BIT
}

/// The cache slot a block's rendered rows live in: its transcript index, except
/// a listed section's member row and separator and a section's summary line,
/// which take the namespaces above.
fn block_slot(block: &PendingBlock) -> usize {
    match (block.role, block.kind) {
        (BlockRole::ListRow, _) => list_row_slot(block.idx),
        (BlockRole::ListSeparator, _) => block.idx | LIST_SEPARATOR_SLOT_BIT,
        // The one assistant summary is an activity section's line; a folded
        // thought is a summary too, but it is a reasoning block of its own.
        (BlockRole::Summary, BlockKind::Assistant) => summary_block_slot(block.idx),
        _ => block.idx,
    }
}

/// A render cache: one slot per transcript entry, holding the key it was rendered
/// under and the rows it produced.
type SlotCache<K> = RefCell<HashMap<(u64, usize), (K, Rows)>>;

thread_local! {
    // Both caches are keyed by *transcript index*, holding one slot per entry —
    // not by content, with the whole map dropped when it outgrows a cap. A cap is
    // what made a long session lurch: past it, every frame evicted the entries the
    // next frame needed, so a 2000-entry transcript re-rendered itself from scratch
    // ~8 times a second. One slot per entry can't thrash (the working set *is* the
    // transcript), and it can't grow without bound either. `clear_transcript_cache`
    // drops both when the indices themselves move (prune, resume, /clear).
    static BODY_CACHE: SlotCache<BodyKey> = RefCell::new(HashMap::new());
    static BLOCK_CACHE: SlotCache<BlockKey> = RefCell::new(HashMap::new());
    // The complete entry scan, keyed by every state input that determines its
    // owned descriptors. Dynamic clock and spinner values materialize later.
    static ASSEMBLY_CACHE: RefCell<Option<CachedAssembly>> = const { RefCell::new(None) };
    // Heights of the blocks that are rebuilt rather than cached (the header). Keyed
    // by the same block key, so a header whose *shape* changed — a model with a
    // longer name, an effort row appearing — is measured again rather than trusted.
    static LAZY_HEIGHTS: RefCell<HashMap<(u64, BlockKey), usize>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
thread_local! {
    // Counts each source transcript entry reached by `assemble_transcript`'s outer
    // scan, including entries it then skips because a recognized tool group owns
    // them. It measures entry-scan work, not rendered blocks.
    static ASSEMBLY_ENTRY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Counts `PendingBlock` clones: the materialise walk reads every assembled
    // block on every frame, and a block it only lays out from the cache needs
    // no copy of its own.
    static BLOCK_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_assembly_entry_visits() {
    ASSEMBLY_ENTRY_VISITS.with(|visits| visits.set(0));
}

#[cfg(test)]
fn assembly_entry_visits() -> usize {
    ASSEMBLY_ENTRY_VISITS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_block_clones() {
    BLOCK_CLONES.with(|clones| clones.set(0));
}

#[cfg(test)]
fn block_clones() -> usize {
    BLOCK_CLONES.with(std::cell::Cell::get)
}

/// Compute a stable fingerprint for the content-dependent parts of a transcript
/// entry. Only the parts that affect the visual output are hashed; the
/// timestamp meta line (which changes on /timestamps) is rendered separately and
/// is intentionally excluded so timestamp-only frames still get cache hits.
///
/// Uses the precomputed [`Entry::content_hash`] for most entry types; a Tool
/// entry's body is the same whether it is grouped or expanded (the group's
/// `expand_all` flag decides whether the call is hidden behind the summary, not
/// how its own block renders), so the plain content hash suffices.
fn entry_content_hash(entry: &Entry) -> u64 {
    match &entry.kind {
        // The header animates and reads live session state; it is never cached.
        EntryKind::Header => 0,
        _ => entry.content_hash,
    }
}

/// Clear the thread-local transcript render caches. Call after mutating the
/// transcript vector (prune, clear, truncate) so stale entry indices — which are
/// what both caches are keyed by — don't serve one entry's rows for another.
pub(crate) fn clear_transcript_cache() {
    BODY_CACHE.with(|c| c.borrow_mut().clear());
    BLOCK_CACHE.with(|c| c.borrow_mut().clear());
    ASSEMBLY_CACHE.with(|c| *c.borrow_mut() = None);
    LAZY_HEIGHTS.with(|c| c.borrow_mut().clear());
    diff_block::clear_cap_cache();
}

/// What the session header *shows* — everything but the animation, which changes
/// every frame and changes nothing about the header's shape.
fn header_hash(app: &App) -> u64 {
    let mut h = DefaultHasher::new();
    let pane = app.panes.active_pane();
    pane.model().hash(&mut h);
    pane.provider().hash(&mut h);
    pane.effort.hash(&mut h);
    app.dir.hash(&mut h);
    app.logo.hash(&mut h);
    h.finish()
}

/// The rows cached in `cache` for entry `idx` when `key` still matches the
/// slot, otherwise `render()`'s, stored under `key` for the next frame.
fn cached<K: PartialEq>(
    cache: &'static std::thread::LocalKey<SlotCache<K>>,
    cache_id: u64,
    idx: usize,
    key: K,
    render: impl FnOnce() -> Rows,
) -> Rows {
    let slot = (cache_id, idx);
    if let Some(hit) = cache.with(|c| {
        c.borrow()
            .get(&slot)
            .filter(|(k, _)| *k == key)
            .map(|(_, rows)| Rc::clone(rows))
    }) {
        return hit;
    }
    let rows = render();
    cache.with(|c| c.borrow_mut().insert(slot, (key, Rc::clone(&rows))));
    rows
}

/// The rendered body of entry `idx`, from [`BODY_CACHE`] when `key` still
/// matches the slot, otherwise from `render()`.
///
/// Shared by [`Rc`]: an unchanged entry costs a refcount bump per frame, not a
/// copy of every [`Span`] in it.
pub(super) fn cached_body<F>(cache_id: u64, idx: usize, key: BodyKey, render: F) -> Rows
where
    F: FnOnce() -> Vec<Line<'static>>,
{
    cached(&BODY_CACHE, cache_id, idx, key, || Rc::new(render()))
}

/// The finished rows of entry `idx`'s block, from [`BLOCK_CACHE`] when `key`
/// still matches, otherwise from `render()`.
fn cached_block<F>(cache_id: u64, idx: usize, key: BlockKey, render: F) -> Rows
where
    F: FnOnce() -> Rows,
{
    cached(&BLOCK_CACHE, cache_id, idx, key, render)
}

/// How tall the block under `key` came out the last time it was built, for the
/// blocks whose *rows* can't be cached but whose height doesn't change: the
/// animated header. Knowing the height is enough to place the viewport, and a
/// viewport that doesn't reach the block never builds it.
fn lazy_height(cache_id: u64, key: BlockKey) -> Option<usize> {
    LAZY_HEIGHTS.with(|c| c.borrow().get(&(cache_id, key)).copied())
}

fn remember_lazy_height(cache_id: u64, key: BlockKey, height: usize) {
    LAZY_HEIGHTS.with(|c| c.borrow_mut().insert((cache_id, key), height));
}

/// The identity of the rows cached for entry `idx`, or `None` if it has no slot.
/// A frame that reuses a block returns the same pointer; a frame that re-rendered
/// it returns a different one. Used by
/// `an_unchanged_block_is_reused_not_rerendered` to hold the invariant that keeps
/// a long transcript's frame cost flat.
#[cfg(test)]
pub(crate) fn block_cache_ptr(cache_id: u64, idx: usize) -> Option<usize> {
    BLOCK_CACHE.with(|c| {
        c.borrow()
            .get(&(cache_id, idx))
            .map(|(_, rows)| Rc::as_ptr(rows) as usize)
    })
}

/// The parts of a block's chrome that its body key can't see: the kind (which
/// picks the background and border), the role (which pairs a summary line with
/// the model text below it), the rows lent to it by a following entry (a stats
/// line), and which vertical pad rows it keeps.
///
/// Compared field by field rather than fingerprinted: it is built for every
/// block on every frame and only ever compared, never used as a map key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct ChromeKey {
    kind: BlockKind,
    role: BlockRole,
    pad: VerticalPad,
    /// The layout style decides the pad rows and the separators; the compact
    /// style is the only one that differs, and it must rebuild a block even
    /// where the pad rows happen to match.
    compact: bool,
    /// How many rows a following entry lent, and a fingerprint of their body
    /// keys. A block with nothing lent — every block but the one closing a
    /// turn with its stats line — carries none and is fingerprinted by nothing.
    lent_len: usize,
    lent: u64,
}

/// The chrome key of a block: its kind, role, pad rows, layout style and
/// whatever a following entry lent it.
pub(super) fn chrome_key(
    kind: BlockKind,
    role: BlockRole,
    lent: &[Lent],
    pad: VerticalPad,
    style: LayoutStyle,
) -> ChromeKey {
    // Scalars only — never the rendered text. This runs for every block on
    // every frame, and hashing the rows would put the transcript's *bytes* back
    // in the frame's path, which is the cost this design exists to avoid.
    let lent_hash = if lent.is_empty() {
        0
    } else {
        let mut h = DefaultHasher::new();
        for l in lent {
            let Lent::Stats(key, _) = l;
            key.hash(&mut h);
        }
        h.finish()
    };
    ChromeKey {
        kind,
        role,
        pad,
        compact: style == LayoutStyle::Compact,
        lent_len: lent.len(),
        lent: lent_hash,
    }
}

/// Rows a *following* entry lends to the block above it, because it has no block
/// of its own: the stats line that closes the turn.
#[derive(Clone)]
pub(super) enum Lent {
    /// Already rendered and cached under its own entry's body key — which is what
    /// the block hashes, rather than walking the rows.
    Stats(BodyKey, Rows),
}

/// A block whose parts are gathered but which is not yet rendered. Held for one
/// iteration so the block after it can say whether the two need a separator
/// between them.
pub(super) struct PendingBlock {
    /// Transcript index — the cache slot this block owns.
    pub(super) idx: usize,
    pub(super) kind: BlockKind,
    /// What the body is, for the vertical-pad rule shared with its neighbours
    /// (a summary line owns the gap row below it).
    pub(super) role: BlockRole,
    /// The entry's own content.
    pub(super) body: BodySource,
    /// What a following entry lent this block. Sits below the body.
    pub(super) lent: Vec<Lent>,
    /// The body's cache key, extended with the chrome hash to key the block.
    pub(super) body_key: BodyKey,
    /// The chunk's click/pin identity, when clicking it has an action. It is
    /// also what makes the chunk a hover target: `tool_hits` feeds both click
    /// dispatch and hover, so a block with no click/expand action leaves this
    /// `None` (a full-fit `edit`/`replace` diff, a verbose-expanded section),
    /// and a future clickable panel such as a middle-truncated diff opts in by
    /// publishing its target here.
    pub(super) hit_target: Option<ChunkTarget>,
    /// How many numbered messages start at this block. Usually 1 (or 0 for blocks
    /// that aren't messages); a block carrying a lent assistant label counts that
    /// message too.
    pub(super) msgs: usize,
}

/// A dynamic body resolved from the active transcript when the frame paints it.
#[derive(Clone)]
pub(super) enum DynamicBody {
    Header {
        entry_idx: usize,
        entry_id: EntryId,
    },
    Reasoning {
        entry_idx: usize,
        entry_id: EntryId,
        open: bool,
        /// The thought is opened under a listed activity section's row, so its
        /// body wears the section's surface ([`Theme::activity_bg`]) rather
        /// than the page.
        section: bool,
    },
}

impl DynamicBody {
    fn matches(&self, app: &App) -> bool {
        let transcript = app.panes.active_transcript();
        match self {
            Self::Header {
                entry_idx,
                entry_id,
            } => matches!(
                transcript.get(*entry_idx),
                Some(entry)
                    if entry.id() == *entry_id && matches!(entry.kind, EntryKind::Header)
            ),
            Self::Reasoning {
                entry_idx,
                entry_id,
                ..
            } => matches!(
                transcript.get(*entry_idx),
                Some(entry)
                    if entry.id() == *entry_id
                        && matches!(entry.kind, EntryKind::Reasoning { .. })
            ),
        }
    }
}

/// Where a block's body comes from.
#[derive(Clone)]
pub(super) enum BodySource {
    /// Rendered and shared with [`BODY_CACHE`] — every entry but the header.
    Cached(Rows),
    /// A running tool's cached static rows; materialization supplies its spinner.
    CachedAnimated { rows: Rows },
    /// Rebuilt on demand from an owned descriptor. Nothing here borrows the app
    /// or transcript, so assembly can outlive this frame.
    Dynamic(DynamicBody),
}

impl PendingBlock {
    /// Take what a following entry lends.
    fn lend(&mut self, rows: Lent) {
        self.lent.push(rows);
    }
}

/// A copy of the block, for the frames that need to own one: the on-demand
/// builder of an animated block. Counted in tests, where an unchanged frame
/// that copies a block it only reads from the cache is a regression.
impl Clone for PendingBlock {
    fn clone(&self) -> Self {
        #[cfg(test)]
        BLOCK_CLONES.with(|clones| clones.set(clones.get() + 1));
        Self {
            idx: self.idx,
            kind: self.kind,
            role: self.role,
            body: self.body.clone(),
            lent: self.lent.clone(),
            body_key: self.body_key,
            hit_target: self.hit_target,
            msgs: self.msgs,
        }
    }
}

/// The owned result of scanning transcript entries before frame-local rendering.
pub(super) struct TranscriptAssembly {
    blocks: Vec<FinalizedBlock>,
    /// Empty assistant messages that had no pending block attach to the chunk
    /// position before this finalized block.
    leading_msgs: Vec<(usize, usize)>,
    panel_above: Option<Color>,
    /// The user's own messages, in order: their 1-based message number and the
    /// entry holding the text. The sticky excerpt picks from these, so it never
    /// re-scans the transcript to find them.
    pub(super) user_msgs: Vec<UserMsg>,
}

/// One user message: the 1-based number `/goto` takes for it, and the
/// transcript index of the entry holding its text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct UserMsg {
    pub(super) number: usize,
    pub(super) entry: usize,
}

struct CachedAssembly {
    key: AssemblyKey,
    observed_revision: u64,
    assembly: Rc<TranscriptAssembly>,
}

type AssemblyPrefix = (
    usize,
    Vec<FinalizedBlock>,
    Vec<(usize, usize)>,
    Vec<UserMsg>,
);

/// Inputs that determine an assembled transcript before dynamic frame state is
/// materialized. Theme changes clear the cache globally.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AssemblyKey {
    render_cache_id: u64,
    pane_id: hrdr_app::PaneId,
    transcript_view_revision: u64,
    header_hash: u64,
    tool_groups_len: usize,
    open_entries_len: usize,
    width: u16,
    verbose: bool,
    thinking: bool,
    queued: bool,
}

/// Resolve an owned dynamic descriptor against the current transcript. An index
/// reused for another entry must not paint that entry's content.
fn materialize_dynamic_body(
    body: &DynamicBody,
    app: &App,
    width: u16,
    inner: u16,
    now: jiff::Timestamp,
    frame: &'static str,
) -> Vec<Line<'static>> {
    if !body.matches(app) {
        return Vec::new();
    }
    let transcript = app.panes.active_transcript();
    match body {
        DynamicBody::Header {
            entry_idx,
            entry_id,
        } if matches!(transcript.get(*entry_idx), Some(entry) if entry.id() == *entry_id && matches!(entry.kind, EntryKind::Header)) => {
            header_lines(app, app.header_anchor, width)
        }
        DynamicBody::Reasoning {
            entry_idx,
            entry_id,
            open,
            section,
        } => {
            let Some(entry) = transcript.get(*entry_idx) else {
                return Vec::new();
            };
            if entry.id() != *entry_id {
                return Vec::new();
            }
            let DisplayEntry::Reasoning { text, took_ms } = entry.display() else {
                return Vec::new();
            };
            if *open {
                // A thought opened in its own block sits on the page; one
                // opened under a listed section's row sits on the section's
                // surface, so its code and code spans follow the region.
                let bg = if *section {
                    app.theme.activity_bg
                } else {
                    BlockKind::Reasoning.bg(&app.theme)
                };
                markdown_lines(&text, &app.theme.reasoning_md, bg, inner)
            } else {
                let streaming =
                    took_ms.is_none() && *entry_idx == transcript.len().saturating_sub(1);
                thinking_summary_lines(entry, took_ms, streaming, now, frame, &app.theme, inner)
            }
        }
        DynamicBody::Header { .. } => Vec::new(),
    }
}

/// Frame-local inputs needed to materialize an owned dynamic body.
#[derive(Clone, Copy)]
struct DynamicFrame<'a> {
    app: Option<&'a App>,
    now: jiff::Timestamp,
    spinner: &'static str,
}

/// What every block is framed against: the colour theme its surfaces come from,
/// the layout style that picks its vertical chrome, and the diff viewport height.
#[derive(Clone, Copy)]
struct BlockChrome<'a> {
    theme: &'a Theme,
    style: LayoutStyle,
    viewport_rows: usize,
}

/// What sits next to a block: the block above it, when that one owns the blank
/// gap row below it (an untinted summary line or a listed section's gap row),
/// the background of the block below it, if any, and whether that block is a
/// listed section's gap row. Together they pick the block's vertical pad rows
/// and whether a separator follows it.
#[derive(Clone, Copy)]
struct Neighbours {
    /// The block above owns the gap row below it: an untinted block here drops
    /// its top pad for it.
    prev_gap_row: bool,
    /// The block below is a listed section's gap row: this block drops its
    /// bottom pad for it and gets no separator row of its own.
    next_list_gap: bool,
    next_bg: Option<Color>,
}

/// Lay a block out: the body, then whatever a following entry lent it — all
/// through the one `render_block_padded` call, so no entry paints its own
/// chrome.
fn block_rows(
    block: &PendingBlock,
    width: usize,
    bg: Color,
    border: Option<Color>,
    pad: VerticalPad,
    compact: bool,
    frame_context: DynamicFrame<'_>,
) -> Rows {
    let mut body: Vec<Line<'static>> = Vec::with_capacity(8);
    match &block.body {
        BodySource::Cached(rows) | BodySource::CachedAnimated { rows, .. } => {
            body.extend(rows.iter().cloned())
        }
        BodySource::Dynamic(dynamic) => {
            if let Some(app) = frame_context.app {
                body.extend(materialize_dynamic_body(
                    dynamic,
                    app,
                    width as u16,
                    inner_width(width),
                    frame_context.now,
                    frame_context.spinner,
                ));
            }
        }
    }
    for lent in &block.lent {
        // The stats line sits a blank row below the turn it closes — the
        // compact style closes the gap, like every other blank pad row.
        let Lent::Stats(_, rows) = lent;
        if !compact {
            body.push(Line::raw(""));
        }
        body.extend(rows.iter().cloned());
    }
    Rc::new(render_block_padded(body, width, bg, border, pad))
}

/// Paint a held block, recording where its messages start and (for a tool call)
/// the row span a click can hit.
///
/// `neighbours` carries the background of the block that follows, if any, and
/// whether the block before this one owns the gap row below it (an untinted
/// summary line, or a listed section's gap row) — an untinted block here drops
/// its top pad for it, and drops its bottom pad for a gap row that follows it.
/// Every block carries a blank padded row above and below in the comfy layout
/// style, so the gap between two blocks is tuned by what sits on either side:
///
/// * **tinted → tinted** — those pads carry their backgrounds, so a prompt and
///   the tool call it triggered (or two tool calls) would merge into one slab.
///   A separator row is added between them.
/// * **untinted → untinted** — both pads are plain blank rows, and two of them
///   is one too many between the model's thought and its output. One is dropped:
///   the follower's top pad, unless the block above is a summary line, which
///   keeps its own bottom pad instead (so a hover over the summary covers pad +
///   text + pad).
/// * **mixed** — the two pads already read as a single gap. Left alone.
/// * **anything → nothing** — the last block gets no separator of its own; the
///   layout keeps a blank row between the transcript and the input pane below.
///
/// A listed section's gap row is its own blank separation: the block above it
/// (a member row or an open body) drops its bottom pad for it and gets no
/// separator row of its own, whatever the two surfaces are. The compact style
/// has none of those blank rows: every block is its body alone, no separator
/// follows a tinted one, and the summary's hover rect is its text row because
/// there is no pad row left to cover.
///
/// Returns whether the block emitted any rows: a zero-row block (a stale
/// descriptor that no longer matches the transcript) is transparent to the gap
/// state the block after it sees.
fn flush<'a>(
    chunks: &mut Vec<Chunk<'a>>,
    msg_at: &mut Vec<usize>,
    pending: Option<&PendingBlock>,
    neighbours: Neighbours,
    width: usize,
    chrome: BlockChrome,
    frame_context: DynamicFrame<'a>,
) -> bool {
    let Neighbours {
        prev_gap_row,
        next_list_gap,
        next_bg,
    } = neighbours;
    let BlockChrome {
        theme,
        style,
        viewport_rows,
    } = chrome;
    let Some(block) = pending else { return false };
    let (msgs, mut hit_target, slot) = (block.msgs, block.hit_target, block_slot(block));
    let animated = matches!(&block.body, BodySource::Dynamic(_));
    let dynamic_valid = match (&block.body, frame_context.app) {
        (BodySource::Dynamic(dynamic), Some(app)) => dynamic.matches(app),
        (BodySource::Dynamic(_), None) => false,
        (BodySource::Cached(_) | BodySource::CachedAnimated { .. }, _) => true,
    };
    let animated_mark = match &block.body {
        BodySource::CachedAnimated { .. } => Some(frame_context.spinner),
        BodySource::Cached(_) | BodySource::Dynamic(_) => None,
    };
    let bg = block.kind.bg(theme);
    let border = block.kind.border(theme);
    let untinted = bg == Color::Reset;
    let next_untinted = next_bg.map(|n| n == Color::Reset);
    let summary = block.role == BlockRole::Summary;
    let compact = style == LayoutStyle::Compact;
    // A listed section's member rows and separators carry no vertical pad rows
    // of their own: a list of members reads one row each, apart from the
    // separator rows between them. The compact style likewise has no pad rows
    // to share, so every other block is its body alone.
    let listed_row = block.role.is_list_decoration();
    let pad = if compact || listed_row {
        VerticalPad::NONE
    } else {
        VerticalPad {
            top: !(untinted && prev_gap_row),
            bottom: !(next_list_gap || (untinted && next_untinted == Some(true) && !summary)),
        }
    };
    // Two tinted blocks would merge into one slab; give them a separator row.
    // In the compact style they sit flush, as every pair does; a listed row or
    // a listed gap row is its own separator.
    let separate =
        !compact && !listed_row && !next_list_gap && !untinted && next_untinted == Some(false);

    let key = (
        block.body_key,
        chrome_key(block.kind, block.role, &block.lent, pad, style),
    );
    let cache_id = frame_context.app.map_or(0, |app| app.render_cache_id);
    let rows = if animated {
        // The rows are rebuilt on demand and the closure that builds them
        // outlives this call, so it owns the block it renders from.
        if !dynamic_valid {
            // A stale descriptor cannot use the old measured height: its empty
            // fail-safe rows must remain consistent with the height reported to
            // viewport and hit-test calculations.
            ChunkRows::Ready(block_rows(
                block,
                width,
                bg,
                border,
                pad,
                compact,
                frame_context,
            ))
        } else {
            // The header: its rows animate, its height does not. Once we know how
            // tall it is, a frame that doesn't show it doesn't build it.
            match lazy_height(cache_id, key) {
                Some(height) => {
                    let block = block.clone();
                    ChunkRows::Lazy {
                        height,
                        build: Box::new(move || {
                            block_rows(&block, width, bg, border, pad, compact, frame_context)
                        }),
                    }
                }
                None => {
                    let rows = block_rows(block, width, bg, border, pad, compact, frame_context);
                    remember_lazy_height(cache_id, key, rows.len());
                    ChunkRows::Ready(rows)
                }
            }
        }
    } else {
        // A cached block's rows come out of the cache on every unchanged
        // frame, so the closure only runs on a miss and borrows the block.
        let rows = cached_block(cache_id, slot, key, || {
            block_rows(block, width, bg, border, pad, compact, frame_context)
        });
        let rows = diff_block::cap_hit_target(
            &mut hit_target,
            cache_id,
            slot,
            key,
            rows,
            viewport_rows,
            diff_block::CapStyle::new(width, bg, border, theme.muted),
        );
        match animated_mark {
            Some(mark) => ChunkRows::AnimatedChrome { rows, mark },
            None => ChunkRows::Ready(rows),
        }
    };

    for _ in 0..msgs {
        msg_at.push(chunks.len());
    }
    let emitted = rows.height() > 0;
    chunks.push(Chunk {
        rows,
        logo: block.kind == BlockKind::Header && dynamic_valid,
        hit_target,
        row_hits: Vec::new(),
        panel: None,
    });
    if separate {
        chunks.push(separator());
    }
    emitted
}

/// A one-row gap between two blocks. Its `Rc` is cloned, not rebuilt: the row is
/// the same blank line every time.
pub(super) fn separator<'a>() -> Chunk<'a> {
    thread_local! {
        static SEP: Rc<Vec<Line<'static>>> = Rc::new(vec![Line::raw("")]);
    }
    Chunk::plain(ChunkRows::Ready(SEP.with(Rc::clone)), None)
}

/// What an activity section draws for one member this frame.
enum MemberPlan {
    /// Folded away behind the section summary.
    Hidden,
    /// A listed section's one-line member row, with the member's body under it
    /// when `body_open`.
    ListedRow { body_open: bool },
    /// The member's own block — `/verbose`'s fan-out, or a thought `/thinking`
    /// holds open in a folded section.
    Block,
}

/// Returns the transcript as a list of rendered blocks, plus the chunk each
/// 1-based user/assistant message starts at (for `/goto`), and the background
/// of the last chunk — what the blocks trailing the transcript (the working
/// status row, the queued prompts, the live panels) sit off (see [`Above`]).
///
/// Nothing here is laid out against the viewport: a chunk's rows are already
/// wrapped and padded, so the caller places the viewport by counting them. Blocks
/// whose entry has not changed come straight out of [`BLOCK_CACHE`] as an `Rc`,
/// which is what keeps a frame's cost proportional to what *changed* rather than
/// to the length of the session.
fn assemble_transcript(
    app: &App,
    width: u16,
    queued: bool,
    start: usize,
    mut blocks: Vec<FinalizedBlock>,
    mut leading_msgs: Vec<(usize, usize)>,
    mut user_msgs: Vec<UserMsg>,
) -> TranscriptAssembly {
    let theme = &app.theme;
    let md_theme = theme.md_theme();
    // Block width and the width its content is laid out at (minus padding).
    let w = width as usize;
    let inner = inner_width(w);
    let mut pending: Option<PendingBlock> = None;
    let transcript = app.panes.active_transcript();
    // Messages are numbered as `/find` and `/goto` number them: every entry
    // holding a message takes the next 1-based number, whether or not it renders
    // a block of its own (`message_text` is the one predicate for that).
    // Counting from the entries before `start` gives a suffix restart the
    // numbers a whole-transcript assembly would have handed out.
    let mut msg_num = transcript
        .iter()
        .take(start)
        .filter(|entry| entry.message_text().is_some())
        .count();
    // One activity section covers its members (thoughts and groupable tool
    // calls) and the invisible entries between them; `section_end` is one past
    // the section while its members are skipped.
    let mut section_end: Option<usize> = None;
    for (i, entry) in transcript.iter().enumerate().skip(start) {
        #[cfg(test)]
        ASSEMBLY_ENTRY_VISITS.with(|visits| visits.set(visits.get() + 1));
        let number = entry.message_text().map(|_| {
            msg_num += 1;
            msg_num
        });
        if section_end.is_some_and(|end| i >= end) {
            section_end = None;
        }
        if section_end.is_some_and(|end| i < end) {
            continue;
        }
        // Unified activity sections: consecutive thinking blocks and groupable
        // tool calls between chat outputs collapse behind one summary line,
        // even for a section of one. The summary renders as its own block on
        // the page, like a thought or the model's output, and clicking it walks
        // the section through its three states (`ActivitySectionState`):
        // collapsed, listed as one one-line row per member, or listed with a
        // member's body open under its row. A row opens only its own member; a
        // folded section shows nothing but the thoughts `/thinking` holds open,
        // even while a call runs (the live preview is `/verbose` territory). An
        // `edit`/`replace` call or a visible entry (a user prompt, rendered
        // text, stats, a notice) breaks the section.
        if is_activity_member(entry) {
            let Some(section) = activity_section_at(transcript, i) else {
                continue;
            };
            if section.head != i {
                // A valid suffix restart always begins at a section head or
                // before it; skip a mid-section member rather than emit a
                // second summary for the same section.
                section_end = Some(section.end);
                continue;
            }
            let listed = app.active_tool_group_is_open(entry.id());
            let open_member = section
                .members
                .iter()
                .any(|&j| app.open_entries.contains(&transcript[j].id()));
            let state = ActivitySectionState::of(listed, open_member);
            let absorbed = section.absorbed_assistants;
            // What each member shows this frame. `hidden` records any member the
            // section still folds away, which needs the summary line above it.
            let mut plans: Vec<(usize, MemberPlan)> = Vec::with_capacity(section.members.len());
            let mut hidden = false;
            for &j in &section.members {
                let member = &transcript[j];
                let tool = matches!(member.kind, EntryKind::Tool { .. });
                let entry_open = app.open_entries.contains(&member.id());
                let plan = if app.verbose {
                    MemberPlan::Block
                } else if state.is_listed() {
                    MemberPlan::ListedRow {
                        body_open: if tool {
                            entry_open
                        } else {
                            app.thinking || entry_open
                        },
                    }
                } else if !tool && app.thinking {
                    MemberPlan::Block
                } else {
                    hidden = true;
                    MemberPlan::Hidden
                };
                plans.push((j, plan));
            }
            let summary_needed = state.is_listed() || section.has_tools || hidden;
            let section_bg = BlockKind::ActivityBody.bg(theme);
            if summary_needed {
                finalize_block(
                    &mut blocks,
                    pending.take(),
                    Some(Color::Reset), // the summary reads on the page
                    false,
                );
                let mut summary = activity_summary_block(app, transcript, &section, w);
                summary.msgs = absorbed;
                pending = Some(summary);
            }
            // A listed section draws one blank row after each member row: the
            // gap between two rows closes the list when clicked, the trailing
            // one only spaces the section from the block below. The compact
            // layout style has no blank rows.
            let separated = app.layout == LayoutStyle::Comfy;
            let last_plan = plans.len().saturating_sub(1);
            let mut first_visible = true;
            let mut shown = false;
            for (position, (member_idx, plan)) in plans.into_iter().enumerate() {
                let member = &transcript[member_idx];
                let child_bg = entry_block_kind(&member.kind).bg(theme);
                match plan {
                    MemberPlan::Hidden => {}
                    MemberPlan::ListedRow { body_open } => {
                        shown = true;
                        first_visible = false;
                        // Under `/thinking` a thought's body is open because the
                        // mode says so, not because the reader opened it: its
                        // row has nothing to toggle.
                        let clickable =
                            !(app.thinking && matches!(member.kind, EntryKind::Reasoning { .. }));
                        finalize_block(&mut blocks, pending.take(), Some(section_bg), false);
                        pending = Some(activity_member_row_block(
                            app, member, member_idx, w, body_open, clickable,
                        ));
                        if body_open {
                            finalize_block(&mut blocks, pending.take(), Some(section_bg), false);
                            pending = Some(member_body_block(
                                app,
                                member,
                                member_idx,
                                width,
                                inner,
                                Some(section_bg),
                            ));
                        }
                        if separated {
                            let close = (position < last_plan).then_some(section.head);
                            finalize_block(&mut blocks, pending.take(), Some(section_bg), true);
                            pending = Some(activity_list_separator_block(member_idx, w, close));
                        }
                    }
                    MemberPlan::Block => {
                        shown = true;
                        finalize_block(&mut blocks, pending.take(), Some(child_bg), false);
                        let mut block =
                            member_body_block(app, member, member_idx, width, inner, None);
                        if first_visible && !summary_needed {
                            // No summary block to carry the section's absorbed
                            // message labels; the first visible block takes them.
                            block.msgs += absorbed;
                        }
                        first_visible = false;
                        pending = Some(block);
                    }
                }
            }
            if summary_needed && !shown {
                // Nothing visible under the summary: flush it so absorbed
                // turns have a chunk to land on and its follower decides the
                // bottom padding (the follower's block background), so a
                // tinted follower keeps the plain blank above it.
                let follower_bg = transcript
                    .get(section.end)
                    .map(|e| entry_block_kind(&e.kind).bg(theme));
                finalize_block(&mut blocks, pending.take(), follower_bg, false);
            }
            section_end = Some(section.end);
            continue;
        }
        // Body cache key shared by all arms. The header has no content of its
        // own to hash — it reads live session state — so it hashes what it
        // *displays*. Its rows are never cached, but its height is, and a
        // header that grew a row (an effort field appearing, a longer model
        // name wrapping) has to be measured again.
        let base_hash = match entry.kind {
            EntryKind::Header => header_hash(app),
            _ => entry_content_hash(entry),
        };
        let ck: BodyKey = (base_hash, width, app.verbose, app.thinking, false);
        // Every arm produces (kind, role, body) and is then funneled through
        // the one `render_block_padded` call below — no entry paints its own
        // chrome.
        // Numbered messages starting at the block this entry produces.
        let mut msg_here = 0usize;
        // The click target a block opts into; `flush` drops it when it does not apply.
        let mut hit_target = None;
        let (kind, role, body) = match entry.display() {
            // Rebuilt every frame it is *seen*: the logo animation advances with
            // the wall clock, and the details mirror the live model/provider. A
            // frame that has scrolled past it doesn't build it at all.
            DisplayEntry::Header => (
                BlockKind::Header,
                BlockRole::Other,
                BodySource::Dynamic(DynamicBody::Header {
                    entry_idx: i,
                    entry_id: entry.id(),
                }),
            ),
            // An assistant turn that only called tools has no text, so it gets no
            // block of its own; it still counts as a message for `/find` jumps.
            // Emptiness is judged on the display-cleaned text, so a turn holding
            // only wrapper framing (an empty `<session_lists>` block) is empty.
            DisplayEntry::Assistant(text) if text.trim().is_empty() => {
                if let Some(block) = pending.as_mut() {
                    block.msgs += 1;
                } else {
                    // Nothing to append to (it opens the transcript): the
                    // message keeps no jump point.
                    leading_msgs.push((blocks.len(), 1));
                }
                continue;
            }
            // Reasoning entries are activity members or absorbed empties,
            // handled by the section branch above.
            DisplayEntry::Reasoning { .. } => continue,
            // A prompt is the user's own text, so it is drawn literally:
            // every character, blank line and leading space stays — markdown
            // markers, angle brackets and asterisks included. Only tabs and
            // control characters are rewritten, as on every other plain-text
            // surface (`text_lines` → `expand_tabs`); `render_block` wraps
            // the lines to the width. The model's own reply stays markdown.
            DisplayEntry::User(text) => {
                msg_here += 1;
                if let Some(number) = number {
                    user_msgs.push(UserMsg { number, entry: i });
                }
                let body = cached_body(app.render_cache_id, i, ck, || {
                    text_lines(&text, Style::default().fg(md_theme.text))
                });
                (BlockKind::User, BlockRole::Other, BodySource::Cached(body))
            }
            // Assistant text is rendered as markdown (headings, lists, emphasis,
            // inline/code spans) via hjkl-markdown; fenced code blocks are pulled
            // out and syntax-highlighted with syntect.
            DisplayEntry::Assistant(text) => {
                msg_here += 1;
                let body = cached_body(app.render_cache_id, i, ck, || {
                    markdown_lines(&text, &md_theme, BlockKind::Assistant.bg(theme), inner)
                });
                (
                    BlockKind::Assistant,
                    BlockRole::ModelText,
                    BodySource::Cached(body),
                )
            }
            // `edit`/`replace` are always-full breakers: they render here in
            // full and never join an activity section.
            DisplayEntry::Tool {
                name,
                args,
                result,
                ok,
                done,
                ..
            } => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    tool_lines(
                        theme,
                        app.unix_style_paths(),
                        name,
                        &args,
                        &result,
                        ToolState {
                            ok,
                            done,
                            frame: SPINNER[0],
                        },
                        inner as usize,
                    )
                });
                let body = if done {
                    BodySource::Cached(body)
                } else {
                    BodySource::CachedAnimated { rows: body }
                };
                hit_target = diff_block::diff_hit_target(i, entry.id(), name, ok, done);
                (BlockKind::Tool, BlockRole::Other, body)
            }
            // Slash-command output and status notices read like assistant output
            // — same markdown, same colors, no dimming — on their own background.
            // A failed turn's notice is the exception: its marker picks the
            // error colour and the bar, and the provider's JSON body is drawn
            // as the message it carries (`error_display_text`); `/verbose`
            // draws the whole stored text instead.
            DisplayEntry::System(text) | DisplayEntry::Notice(text) => {
                let error = text.starts_with(ERROR_NOTICE_MARKER);
                let kind = if error {
                    BlockKind::Error
                } else {
                    BlockKind::Command
                };
                let body = cached_body(app.render_cache_id, i, ck, || {
                    let Some(rest) = text.strip_prefix(ERROR_NOTICE_MARKER) else {
                        return markdown_lines(&text, &md_theme, kind.bg(theme), inner);
                    };
                    let shown = if app.verbose {
                        Cow::Borrowed(rest)
                    } else {
                        error_display_text(rest)
                    };
                    text_lines(&shown, Style::default().fg(theme.error_text))
                });
                (kind, BlockRole::Other, BodySource::Cached(body))
            }
            // A message exchanged with a peer reads as a message, not as a
            // notice: its own surface and left bar, and a single summary line
            // naming the direction and the message's first content line.
            // Clicking it opens the full message in place (`open_entries`,
            // keyed by the entry's stable id, so the state survives redraws and
            // appends above it and drops when the entry is pruned): a header
            // naming the direction and endpoints, and the peer's body with the
            // model-facing verified provenance header and wrapper framing
            // stripped. The stored entry keeps both for the model and saved
            // sessions.
            DisplayEntry::PeerReceived { sender, text } => {
                let bg = BlockKind::PeerReceived.bg(theme);
                let open = app.open_entries.contains(&entry.id());
                let ck: BodyKey = (base_hash, width, app.verbose, app.thinking, open);
                let body = cached_body(app.render_cache_id, i, ck, || {
                    if open {
                        super::peer::received_lines(sender, &text, theme, &md_theme, bg, inner)
                    } else {
                        super::peer::received_summary(sender, &text, theme, inner)
                    }
                });
                hit_target = Some(ChunkTarget::Entry(i));
                (
                    BlockKind::PeerReceived,
                    BlockRole::Other,
                    BodySource::Cached(body),
                )
            }
            DisplayEntry::PeerRelayed { from, to, text } => {
                let bg = BlockKind::PeerSent.bg(theme);
                let open = app.open_entries.contains(&entry.id());
                let ck: BodyKey = (base_hash, width, app.verbose, app.thinking, open);
                let body = cached_body(app.render_cache_id, i, ck, || {
                    if open {
                        super::peer::relayed_lines(from, to, &text, theme, &md_theme, bg, inner)
                    } else {
                        super::peer::relayed_summary(to, &text, theme, inner)
                    }
                });
                hit_target = Some(ChunkTarget::Entry(i));
                (
                    BlockKind::PeerSent,
                    BlockRole::Other,
                    BodySource::Cached(body),
                )
            }
            // The per-turn stats line belongs to the turn that just ended, so it
            // closes that turn's block rather than opening one of its own.
            DisplayEntry::Stats(text) => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    text_lines(&text, Style::default().fg(theme.muted))
                });
                match pending.as_mut() {
                    Some(block) => {
                        block.lend(Lent::Stats(ck, body));
                        continue;
                    }
                    // Nothing to attach to (it opens the transcript): fall back
                    // to a block of its own.
                    None => (BlockKind::Stats, BlockRole::Other, BodySource::Cached(body)),
                }
            }
            // `/diff` is slash-command output too, but with diff coloring
            // instead of markdown.
            DisplayEntry::Diff(text) => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    text.lines()
                        .map(|line| {
                            Line::from(Span::styled(
                                line.to_string(),
                                Style::default().fg(diff_line_color(line, theme)),
                            ))
                        })
                        .collect()
                });
                (
                    BlockKind::Command,
                    BlockRole::Other,
                    BodySource::Cached(body),
                )
            }
        };
        // Flush the previous block, then hold this one: a text-less assistant
        // turn that follows appends its label to whatever is pending.
        finalize_block(&mut blocks, pending.take(), Some(kind.bg(theme)), false);
        pending = Some(PendingBlock {
            idx: i,
            kind,
            role,
            body,
            lent: Vec::new(),
            body_key: ck,
            // Always-full blocks (an `edit`/`replace` diff) and other plain
            // entries have nothing to collapse or expand; a diff that fits the
            // viewport publishes no target either.
            hit_target,
            msgs: msg_here,
        });
    }
    let queued_bg = queued.then(|| BlockKind::Queued.bg(theme));
    // The surface the block that follows the transcript sits off: the last
    // rendered block's background — or nothing when the transcript rendered no
    // blocks. A queued prompt takes the boundary — the separator row between
    // the last block and it is what the working row and the queued prompts
    // themselves sit off (Reset) — but only when there is a block above it to
    // bound. A listed section's trailing gap row is reported as untinted
    // whatever its surface: it is the region's own blank separation, so nothing
    // stacks a separator row on top.
    let last_bg = pending.as_ref().map(|b| match b.role {
        BlockRole::ListSeparator => Color::Reset,
        _ => b.kind.bg(theme),
    });
    let panel_above = match (queued, last_bg) {
        (true, Some(_)) => Some(Color::Reset),
        _ => last_bg,
    };
    finalize_block(&mut blocks, pending.take(), queued_bg, false);

    TranscriptAssembly {
        blocks,
        leading_msgs,
        panel_above,
        user_msgs,
    }
}

/// Turn an owned transcript assembly into frame-local chunks and lazy renderers.
pub(super) fn materialize_transcript<'a>(
    assembly: &TranscriptAssembly,
    app: &'a App,
    width: u16,
) -> (Vec<Chunk<'a>>, Vec<usize>, Option<Color>) {
    let theme = &app.theme;
    let style = app.layout;
    let now = jiff::Timestamp::now();
    let frame_idx = (app.header_anchor.elapsed().as_millis() / SPINNER_FRAME_MS as u128) as u64;
    let frame = SPINNER[frame_idx as usize % SPINNER.len()];
    let frame_context = DynamicFrame {
        app: Some(app),
        now,
        spinner: frame,
    };
    let mut chunks = Vec::with_capacity(assembly.blocks.len());
    let mut msg_at = Vec::with_capacity(assembly.blocks.len());
    let mut leading = assembly.leading_msgs.iter().copied().peekable();
    let mut prev_gap_row = false;
    for (block_idx, finalized) in assembly.blocks.iter().enumerate() {
        while let Some(&(at, count)) = leading.peek()
            && at == block_idx
        {
            msg_at.extend(std::iter::repeat_n(chunks.len(), count));
            leading.next();
        }
        let block = &finalized.block;
        let owns_gap = block.role.owns_gap_row();
        let emitted = flush(
            &mut chunks,
            &mut msg_at,
            Some(block),
            Neighbours {
                prev_gap_row,
                next_list_gap: finalized.next_list_gap,
                next_bg: finalized.next_bg,
            },
            width as usize,
            BlockChrome {
                theme,
                style,
                viewport_rows: app.transcript_height as usize,
            },
            frame_context,
        );
        // A block that rendered no rows (a stale descriptor) passes the gap
        // state through untouched, so the page blocks either side keep their
        // one blank gap row.
        if emitted {
            prev_gap_row = owns_gap;
        }
    }
    for (_, count) in leading {
        msg_at.extend(std::iter::repeat_n(chunks.len(), count));
    }
    (chunks, msg_at, assembly.panel_above)
}

fn suffix_restart(
    assembly: &TranscriptAssembly,
    transcript: &[Entry],
    dirty: usize,
) -> Option<AssemblyPrefix> {
    if dirty == 0 || dirty >= transcript.len() {
        return None;
    }

    let mut boundary = dirty;
    if let Some(section) = activity_section_at(transcript, dirty) {
        boundary = section.head;
    }

    let restart_block = assembly
        .blocks
        .iter()
        .rposition(|finalized| finalized.block.idx < boundary)?;
    let mut restart_idx = assembly.blocks[restart_block].block.idx;
    if let Some(head) = activity_section_head(transcript, restart_idx) {
        restart_idx = head;
    }
    // Drop every old block at or after the restart point: a section's summary
    // and its first child share the head index, so an index-only slice would
    // leave the old summary in the prefix while re-emitting another one.
    let mut keep_len = assembly
        .blocks
        .partition_point(|finalized| finalized.block.idx < restart_idx);
    if keep_len > 0 && activity_section_head(transcript, restart_idx) == Some(restart_idx) {
        // Rebuild the block before the section too, so its follower background
        // is recomputed if the section's first visible block changes color.
        restart_idx = assembly.blocks[keep_len - 1].block.idx;
        if let Some(head) = activity_section_head(transcript, restart_idx) {
            restart_idx = head;
        }
        keep_len = assembly
            .blocks
            .partition_point(|finalized| finalized.block.idx < restart_idx);
    }
    if assembly
        .leading_msgs
        .iter()
        .any(|&(block, _)| block >= keep_len)
    {
        return None;
    }
    Some((
        restart_idx,
        assembly.blocks[..keep_len].to_vec(),
        assembly.leading_msgs.clone(),
        assembly
            .user_msgs
            .iter()
            .filter(|msg| msg.entry < restart_idx)
            .copied()
            .collect(),
    ))
}

pub(super) fn cached_assembly(app: &mut App, width: u16, queued: bool) -> Rc<TranscriptAssembly> {
    let tool_groups_len = app
        .active_tool_groups()
        .map_or(0, std::collections::HashSet::len);
    let (pane_id, revision) = {
        let pane = app.panes.active_pane();
        (pane.id, pane.transcript_revision())
    };
    let key = AssemblyKey {
        render_cache_id: app.render_cache_id,
        pane_id,
        transcript_view_revision: app.transcript_view_revision,
        header_hash: header_hash(app),
        tool_groups_len,
        open_entries_len: app.open_entries.len(),
        width,
        verbose: app.verbose,
        thinking: app.thinking,
        queued,
    };
    let cached = ASSEMBLY_CACHE.with(|cache| {
        cache.borrow().as_ref().map(|cached| {
            (
                cached.key,
                cached.observed_revision,
                Rc::clone(&cached.assembly),
            )
        })
    });
    if let Some((cached_key, observed_revision, assembly)) = cached
        && cached_key == key
    {
        if app
            .panes
            .active_pane()
            .transcript_dirty_since(observed_revision)
            .is_none()
        {
            return assembly;
        }
        if let Some((current_revision, dirty_from)) = app
            .panes
            .active_pane()
            .transcript_dirty_since(observed_revision)
            && let Some((start, blocks, leading_msgs, user_msgs)) =
                suffix_restart(&assembly, app.panes.active_transcript(), dirty_from)
        {
            let assembly = Rc::new(assemble_transcript(
                app,
                width,
                queued,
                start,
                blocks,
                leading_msgs,
                user_msgs,
            ));
            ASSEMBLY_CACHE.with(|cache| {
                *cache.borrow_mut() = Some(CachedAssembly {
                    key,
                    observed_revision: current_revision,
                    assembly: Rc::clone(&assembly),
                });
            });
            app.panes
                .active_pane_mut()
                .acknowledge_transcript_revision(current_revision);
            return assembly;
        }
    }

    let assembly = Rc::new(assemble_transcript(
        app,
        width,
        queued,
        0,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    ASSEMBLY_CACHE.with(|cache| {
        *cache.borrow_mut() = Some(CachedAssembly {
            key,
            observed_revision: revision,
            assembly: Rc::clone(&assembly),
        });
    });
    app.panes
        .active_pane_mut()
        .acknowledge_transcript_revision(revision);
    assembly
}

/// The queued prompt blocks: the messages sent while the turn runs, drawn below
/// the working status row and above the live panels.
///
/// `above` is what precedes them. A queued block is tinted and wears its own
/// pad rows, so a tinted transcript block above it already leaves the separator
/// between the two surfaces (the assembly reports it as `queued`) and an
/// untinted one leaves the blank row in its bottom pad; only the working status
/// row, which has no pad of its own and now heads them, asks for a separator
/// before the first queued block. Each queued block is followed by a separator
/// row in the comfy style, which is what the live panels below them sit off.
pub(super) fn queued_chunks(
    app: &App,
    width: u16,
    queued: &[PendingMessage],
    above: Above,
) -> Vec<Chunk<'static>> {
    let theme = &app.theme;
    let badge = Style::default().fg(Color::Black).bg(theme.warn).bold();
    // The separator after a queued prompt is a tinted-tinted gap row: the
    // compact style does not draw it.
    let comfy = app.layout == LayoutStyle::Comfy;
    let mut chunks = Vec::new();
    for msg in queued {
        // A user's queued message is the same prompt, shown before its turn:
        // literal here too, so what is queued reads as what will be sent. A
        // special delivery is not the user speaking: it takes the notice
        // surface and never the user-prompt styling. Peer messages and tool
        // reports label their provenance, while orchestrator instructions
        // and harness notes use plain "Queued". These are the page's words
        // too minus the badge padding (`queuedBadgeLabel` in
        // `crates/hrdr-agent/web/hub/src/lib/queued-prompts.js`), and each
        // renderer's tests pin the words.
        let (kind, label) = if msg.from_user() {
            (BlockKind::Queued, " Queued ")
        } else {
            let label = match &msg.origin {
                Origin::Peer(..) => " Queued peer ",
                Origin::Tool(_) => " Queued tool result ",
                Origin::User | Origin::Orchestrator | Origin::System => " Queued ",
            };
            (BlockKind::Command, label)
        };
        if comfy && chunks.is_empty() && above == Above::WorkingRow {
            // The working status row has no bottom pad: the first queued block
            // below it needs the separator row, as the first panel does.
            chunks.push(separator());
        }
        let mut body = text_lines(&msg.text, Style::default().fg(theme.md_theme().text));
        body.push(Line::raw(""));
        body.push(Line::from(Span::styled(label, badge)));
        chunks.push(Chunk::plain(
            ChunkRows::Ready(Rc::new(render_block(
                body,
                width as usize,
                kind.bg(theme),
                kind.border(theme),
                app.layout,
            ))),
            None,
        ));
        if comfy {
            chunks.push(separator());
        }
    }
    chunks
}

#[cfg(test)]
mod tests;
