// A session that changes state moves to another group of the list, where its
// row is a new element; this hands the keyboard focus on to it. Call before the
// list updates and run the result after.
export function holdRowFocus(list) {
  const id = list?.contains(document.activeElement)
    ? document.activeElement.dataset.sessionId
    : undefined;
  return () => {
    // Focus that went somewhere else in the meantime stays there.
    if (!id || document.activeElement !== document.body) return;
    [...list.querySelectorAll("[data-session-id]")]
      .find((row) => row.dataset.sessionId === id)
      ?.focus({ preventScroll: true });
  };
}
