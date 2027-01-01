// The PWA's render items, built from the shared core's view.
//
// `applyCorePatch` (`transcript-core-view.js`) keeps the page's cached entries
// and activity sections in step with the shared core; this module is the one
// place that decides what each core entry draws — a member row of its activity
// section, a row of its own, or nothing — and it decides again from the core's
// view after every patch. A core entry's role is not fixed when it is pushed:
// `activity_role` (crates/hrdr-transcript/src/activity.rs) judges an assistant
// or reasoning entry by its trimmed text, so an entry that arrives empty is
// absorbed (drawn nowhere) and becomes a section member, or a breaker with a
// row of its own, once its text arrives. Deciding once, at the push, dropped
// that text or left a bare row outside the section the core reports.

import {
  applyCorePatch,
  entryRenderFields,
  sectionMemberOf,
} from "./transcript-core-view.js";

/**
 * Whether the core draws `entry` as content of its own. An assistant or
 * reasoning entry holding only whitespace is `ActivityRole::Absorbed`
 * (`activity_role` in `crates/hrdr-transcript/src/activity.rs`); every other
 * kind is visible.
 */
export function entryVisible(entry) {
  switch (entry?.kind) {
    case "assistant":
      return String(entry.data ?? "").trim() !== "";
    case "reasoning":
      return String(entry.data?.text ?? "").trim() !== "";
    default:
      return true;
  }
}

/**
 * Builds and keeps the page's render items from the core's view.
 *
 * `coreView`, `entryItems` and `sectionItems` are the page's own state: the
 * cached entries and sections, the render item each core entry owns
 * (`{ itemId, sectionHead }`, with `sectionHead` null for a row of its own) and
 * the activity section item each section head owns. The callbacks are what
 * only the page can do: add an item to its windowed transcript, drop one from
 * it, mint an item id, read a reactive item back by id, draw a `user` entry
 * (which claims a prompt this page sent), remember that a turn's error card is
 * on screen, and hand the page its streaming item.
 */
export function createTranscriptItems({
  addItem,
  dropItem,
  nextItemId,
  coreView,
  entryItems,
  sectionItems,
  findItem,
  addUserEntryItem,
  onTurnError,
  onStreaming,
}) {
  // The render item a core entry owns, or null when the core draws nothing for
  // it or the reader's retention dropped it.
  function entryItem(index) {
    const ref = entryItems.get(index);
    return ref ? findItem(ref.itemId) : null;
  }

  function sectionItem(head) {
    return findItem(sectionItems.get(head));
  }

  // An entry's home decided from the core's view: the section item of the core
  // section that lists it, a row of its own, or nothing at all. Reconciled on
  // every patch that touches the entry (or the sections that could hold it), so
  // the role the core reports now is the one drawn.
  function reconcileEntry(index) {
    const entry = coreView.entries[index];
    if (!entry) {
      return null;
    }
    if (entry.kind === "user") {
      if (!entryItem(index)) {
        addUserEntryItem(index, String(entry.data ?? ""));
      }
      return entryItem(index);
    }
    const section = sectionMemberOf(coreView.sections, index);
    const item = entryItem(index);
    const ref = entryItems.get(index);
    if (!section && !entryVisible(entry)) {
      // Absorbed by the core: drawn nowhere, so a row left from while the core
      // had not settled its role goes with it.
      if (item) {
        detachItem(item, ref);
      }
      return null;
    }
    const fields = entryRenderFields(entry);
    if (!section) {
      if (item && ref?.sectionHead === null) {
        Object.assign(item, fields);
        return item;
      }
      if (item) {
        detachItem(item, ref);
      }
      return addRow(index, fields);
    }
    const group = ensureSectionItem(section);
    if (!group) {
      return null;
    }
    const member = item ?? { id: nextItemId() };
    Object.assign(member, fields, { entryIndex: index });
    if (item) {
      if (ref?.sectionHead === section.head) {
        // Already listed under this section; only its fields moved on.
        return item;
      }
      detachItem(item, ref);
    }
    group.members.push(member);
    entryItems.set(index, { itemId: member.id, sectionHead: section.head });
    return member;
  }

  // A core entry drawn as its own row (chat text, a tool call that breaks a
  // section, a system notice).
  function addRow(index, fields) {
    const item = addItem({ ...fields, entryIndex: index });
    if (fields.errorNotice) {
      onTurnError();
    }
    entryItems.set(index, { itemId: item.id, sectionHead: null });
    return item;
  }

  // Take an item out of the home the core no longer draws it in: a row leaves
  // the transcript, a section member leaves that section's member list.
  function detachItem(item, ref) {
    if (ref?.sectionHead === null) {
      dropItem(item);
      return;
    }
    const group = sectionItem(ref?.sectionHead);
    if (!group) {
      return;
    }
    const at = group.members.findIndex((member) => member.id === item.id);
    if (at !== -1) {
      group.members.splice(at, 1);
    }
  }

  // The activity section item for a core section, created when the core first
  // reports a member for it. It starts collapsed — the summary line alone, as
  // the TUI's `ActivitySectionState::Collapsed` does — and the reader lists its
  // members with a click on the summary; `listed` is the page's own state and no
  // patch writes it again, so a section the reader opened stays open.
  function ensureSectionItem(section) {
    const existing = sectionItem(section.head);
    if (existing) {
      return existing;
    }
    const item = addItem({
      type: "activity",
      sectionHead: section.head,
      summary: section.summary,
      summaryText: section.summary_text,
      members: [],
      listed: false,
    });
    sectionItems.set(section.head, item.id);
    return item;
  }

  // The core's sections are the summary's only source: refresh every section
  // item the patch could have changed. The core replaces its cached section list
  // from the patch's `sections_from` on and leaves the sections before it as
  // they were, so only the replaced tail's items are read back.
  function syncSectionItems(from) {
    for (const section of coreView.sections.slice(from)) {
      const item = sectionItem(section.head);
      if (!item) {
        continue;
      }
      item.summary = section.summary;
      item.summaryText = section.summary_text;
    }
  }

  // The entry the core's patch leaves streaming: the tail entry a text or
  // reasoning delta grew or opened. Any other change closes it.
  function streamingEntryAfter(ops) {
    let streaming = null;
    for (const op of ops) {
      if (op.op === "append_text") {
        streaming = op.index;
      } else if (op.op === "push") {
        const kind = op.entry?.kind;
        streaming = kind === "assistant" || kind === "reasoning" ? op.index : null;
      }
    }
    return streaming;
  }

  function setStreamingEntry(index) {
    onStreaming(index === null ? null : entryItem(index));
  }

  // One core patch becomes the page's items: the cached view first, then every
  // entry the patch or its sections could have re-homed, then the section
  // summaries and the streaming mark.
  function apply(patch) {
    const from = patch.sections_from;
    const previous = coreView.sections.slice(from);
    applyCorePatch(coreView, patch);
    const ops = patch.entry_ops || [];
    const touched = new Set();
    for (const op of ops) {
      touched.add(op.index);
    }
    for (const section of previous) {
      for (const index of section.members) {
        touched.add(index);
      }
    }
    for (const section of coreView.sections.slice(from)) {
      for (const index of section.members) {
        touched.add(index);
      }
    }
    // Entry order, so an item the core only now draws lands in its place.
    const indices = [...touched].sort((left, right) => left - right);
    for (const index of indices) {
      reconcileEntry(index);
    }
    syncSectionItems(from);
    setStreamingEntry(streamingEntryAfter(ops));
  }

  return { apply, sectionItem, setStreamingEntry };
}
