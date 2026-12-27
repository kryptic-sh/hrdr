// The "↓ New" button's own state: whether new content sits below a reader
// that is scrolled away from the bottom. The reader's stick-to-bottom flag
// stays in App.svelte and is passed to `note`; every transition that raises
// or dismisses the button lives here so it can be tested on its own.
export function createNewBelowState() {
  let visible = $state(false);
  // Jumping, scrolling down, reaching the bottom and a reset all dismiss the
  // button for the same reason: nothing new sits below any more.
  const dismiss = () => {
    visible = false;
  };
  return {
    // Content landed while the reader is scrolled up — that is what the
    // button offers to jump to. At the bottom there is nothing below to
    // mark, so a height change alone never raises the button.
    note(stickToBottom) {
      if (!stickToBottom) {
        visible = true;
      }
    },
    // The jump button brings the reader back to the bottom.
    jump: dismiss,
    // Scrolling down by hand dismisses it; only new content brings it back.
    scrolledDown: dismiss,
    // At the bottom there is nothing new below to offer.
    atBottom: dismiss,
    // A reset starts the view over.
    reset: dismiss,
    isVisible() {
      return visible;
    },
  };
}
