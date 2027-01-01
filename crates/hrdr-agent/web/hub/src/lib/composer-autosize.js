// The composer textarea grows with its text so a long prompt never scrolls
// inside the box: its height follows `scrollHeight`, kept between the
// `min-height` and `max-height` that `app.css` gives it.

// The border-box height for content `scrollHeight` pixels tall. `scrollHeight`
// covers content and padding, so the borders come back in before the clamp that
// the border-box `min-height` and `max-height` apply.
export function composerHeight(
  scrollHeight,
  borderHeight,
  { minHeight = 0, maxHeight = Infinity } = {},
) {
  return Math.min(Math.max(scrollHeight + borderHeight, minHeight), maxHeight);
}

// Fit `el` to its content, reading the min and max from its computed style so
// the stylesheet stays the one place they are set. Clearing the inline height
// first lets the box shrink again when text is deleted.
export function fitComposer(el) {
  if (!el) return;
  const style = getComputedStyle(el);
  const minHeight = parseFloat(style.minHeight);
  const maxHeight = parseFloat(style.maxHeight);
  const borderHeight =
    (parseFloat(style.borderTopWidth) || 0) +
    (parseFloat(style.borderBottomWidth) || 0);
  el.style.height = "auto";
  el.style.height =
    composerHeight(el.scrollHeight, borderHeight, {
      minHeight: Number.isFinite(minHeight) ? minHeight : 0,
      maxHeight: Number.isFinite(maxHeight) ? maxHeight : Infinity,
    }) + "px";
}
