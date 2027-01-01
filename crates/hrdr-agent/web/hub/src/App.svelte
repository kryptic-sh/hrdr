<script>
  import { onMount, tick } from "svelte";
  import TranscriptRow from "./lib/TranscriptRow.svelte";
  import {
    STREAM_STABLE_LIVE_MS,
    applyAskReplyResult,
    applySessionEvent,
    applyStreamControl,
    applyStreamEnvelope,
    askOutcomeLabel,
    authFailureMessage,
    authUiState,
    buildAuthHeaders,
    buildStreamHeaders,
    clearStreamCursor,
    createSessionRefreshController,
    createSseParser,
    failedTurnNote,
    isSessionOnline,
    nextRetryState,
    parseAuthMode,
    planSelection,
    sentBearerAuth,
    settleAskCards,
    streamHttpAction,
  } from "./lib/stream-core.js";
  import {
    AUTH_COOKIE_NAME,
    buildAuthCookie,
    buildClearAuthCookie,
    cookieSecureForProtocol,
    readAuthCookie,
  } from "./lib/auth-cookie.js";
  import { sessionIdFromPathname, sessionUrl } from "./lib/session-url.js";
  import { createDraftStore } from "./lib/drafts.js";
  import {
    hasDesktopKeyboard,
    promptKeydownAction,
  } from "./lib/composer-keys.js";
  import { fitComposer } from "./lib/composer-autosize.js";
  import {
    hubUpdateMessage,
    initialHubVersionState,
    observeHubVersion,
    readHubVersion,
    reloadForHubUpdate,
  } from "./lib/hub-version.js";
  import {
    clearCommandNoteForTurn,
    clearCommandNotes,
    commandNoteFor,
  } from "./lib/command-note.js";
  import NewMessagesButton from "./lib/NewMessagesButton.svelte";
  import { createNewBelowState } from "./lib/new-below.svelte.js";
  import { transcriptCoreStatus } from "./lib/transcript-core-status.svelte.js";
  import { markTranscriptCoreFailed } from "./lib/transcript-core-status.svelte.js";
  import { CoreTranscript } from "./lib/transcript-core-view.js";
  import { createTranscriptItems } from "./lib/transcript-items.js";
  import { queuedPromptsFrom } from "./lib/queued-prompts.js";
  import { openAsksFrom } from "./lib/ask-queue.js";
  import AskQueue from "./lib/AskQueue.svelte";
  import { createPendingCoreEvents } from "./lib/pending-core-events.js";
  import { holdRowFocus } from "./lib/row-focus.js";
  import {
    createHeldCorrection,
    createMicrotaskBatcher,
    correctionFor,
    heldCorrectionFor,
  } from "./lib/scroll-correction.js";
  import {
    applyWaitingTitle,
    formatModel,
    groupSessions,
    isChildSession,
    machineGroupLabel,
    mergeSessionOrder,
    sessionChildren,
    sessionLabel,
    sessionMeta,
    statusClass,
    subagentTabs,
    waitingAnnouncement,
    waitingSessionCount,
  } from "./lib/presentation.js";
  import {
    WINDOW_ESTIMATE_HEIGHT,
    WINDOW_FALLBACK_VIEWPORT,
    anchoredScrollTop,
    captureAnchor,
    computeWindow,
    scrollTopForAnchor,
    trimmedItemCount,
  } from "./lib/window.js";

  const POLL_MS = 4000;
  // The transcript notice for a browser with no connection: the composer's hint
  // is hidden on a phone, so this announced line carries the fact too.
  const BROWSER_OFFLINE_NOTICE =
    "This browser is offline, so sending is off until the connection returns. The transcript is preserved and the stream will resume when it does.";

  function authCookieSecure() {
    return cookieSecureForProtocol(window.location.protocol);
  }

  function writeStoredToken(tok) {
    try {
      document.cookie = buildAuthCookie(tok, { secure: authCookieSecure() });
    } catch {
      // Cookies can be unavailable in restricted browser contexts.
    }
  }

  // Removes the token from both stores. sessionStorage held the token before it
  // moved to a cookie, under the same key.
  function clearStoredToken() {
    try {
      sessionStorage.removeItem(AUTH_COOKIE_NAME);
    } catch {
      // Storage can be unavailable in restricted browser contexts.
    }
    try {
      document.cookie = buildClearAuthCookie({ secure: authCookieSecure() });
    } catch {
      // Cookies can be unavailable in restricted browser contexts.
    }
  }

  function readStoredToken() {
    let stored = "";
    try {
      stored = readAuthCookie(document.cookie);
    } catch {
      // Cookies can be unavailable in restricted browser contexts.
    }
    let legacy = "";
    try {
      legacy = sessionStorage.getItem(AUTH_COOKIE_NAME) || "";
      if (legacy) {
        sessionStorage.removeItem(AUTH_COOKIE_NAME);
      }
    } catch {
      // Storage can be unavailable in restricted browser contexts.
    }
    if (legacy && !stored) {
      writeStoredToken(legacy);
      return legacy;
    }
    return stored;
  }

  let authMode = $state("unknown");
  let token = $state(readStoredToken());
  let sessions = $state([]);
  // A deep link's `/<hub_session_id>` path is the first choice on boot;
  // `planSelection` keeps it when the session exists and falls back when not.
  let selectedHubSessionId = $state(
    sessionIdFromPathname(window.location.pathname) || null,
  );
  let drawerOpen = $state(false);
  let prompt = $state("");
  // Whether the composer shows the TUI's desktop key bindings (Enter sends,
  // Shift/Alt+Enter or `\`+Enter inserts a newline); a touch keyboard keeps
  // Enter as a newline. Checked again on every keydown so a pointer change
  // takes effect without a reload; this initial value picks the hint text.
  let desktopKeyboard = $state(hasDesktopKeyboard());
  // Draft composer text per session id, kept in memory only; `prompt` is the
  // selected session's draft and is swapped on every selection change.
  const draftStore = createDraftStore();
  // Monotonic edit revision, bumped on every user edit of the composer. A send
  // clears the draft only while its revision still matches the one it sent, so
  // re-typing the same text while a send is in flight is kept rather than
  // mistaken for the sent draft.
  let draftRevision = 0;
  let promptRevision = 0;
  const draftRevisions = new Map();
  // Whether the browser itself has a connection: `navigator.onLine` at boot,
  // then the window's `online`/`offline` events. A send while the browser is
  // offline can only fail, so Send is off and the composer says why.
  let browserOnline = $state(navigatorOnline());
  let sending = $state(false);
  let canceling = $state(false);
  let failedTurn = $state("");
  // The session's latest usage readout, drawn in the status strip under the
  // composer (the TUI's bottom status row) instead of one item per model round.
  let usageText = $state("");
  let transcriptItems = $state([]);
  let showPlaceholder = $state(true);
  let toastMessage = $state("");
  // What raised the toast, so a successful session refresh clears the load
  // failure it reported without wiping a send, reply or stream error the reader
  // may still be looking at.
  let toastCause = "";
  let authVisible = $state(false);
  let authError = $state("");
  let authTokenInput = $state("");
  let streamBadgeText = $state("Disconnected");
  let streamBadgeLive = $state(false);
  let sessionsLoaded = $state(false);
  // Build identity the hub stamps on its responses: the first one the hub
  // reports to this tab is the baseline, and a later different one raises the
  // update banner.
  let hubVersion = $state(initialHubVersionState());
  let serviceWorkerRegistration = null;

  let transcriptEl = $state(null);
  let promptInputEl = $state(null);
  let topbarEl = $state(null);
  let menuBtnEl = $state(null);
  let drawerCloseBtnEl = $state(null);
  let authTokenInputEl = $state(null);
  let authRetryBtnEl = $state(null);
  let scrollTop = $state(0);
  let viewportHeight = $state(WINDOW_FALLBACK_VIEWPORT);
  let measuredHeights = $state({});

  let authModePromise = null;
  let authModeSeq = 0;
  let pollTimer = null;
  let disposed = false;
  let stickToBottom = $state(true);
  const newBelow = createNewBelowState();
  let transcriptResizeObserver = null;
  let topbarResizeObserver = null;
  let detachTranscriptGestures = null;
  let streamAbort = null;
  let streamGeneration = 0;
  let haltedHubSessionId = null;
  let transcriptNoticeId = null;
  let itemCounter = 0;
  // Prompts sent from this page, each drawn once as its own `user` item: by the
  // send (`sendPrompt`) or by the core's `user` entry for the `user_message`
  // echo, whichever arrives first.
  let sentPrompts = [];
  // The render items of the prompts queued behind the running turn, as the last
  // status reported them: the transcript's tail, each drawn with its badge
  // (`setQueuedPrompts`). `sent` is the page-sent prompt the item stands in for,
  // when the page is what sent it.
  let queuedItems = [];
  // The session's open ask queue, as the last `ask_queue` event stated it:
  // null until one arrives, since an unknown queue says nothing about a card.
  // The queue view above the composer draws it, and the ask cards settle
  // against it (`settleAskCards`).
  let openAsks = $state(null);
  // Ask request ids this page has answered, or is answering, while the question
  // is still in the queue. The queue view's buttons stay disabled for them
  // until the node's next `ask_queue` drops the entry, so a second click cannot
  // post a duplicate reply the node would refuse; `setOpenAsks` clears the mark
  // with the entry, and a failed reply clears it so the question can be tried
  // again.
  let repliedRequests = $state({});
  let measureEpoch = $state(0);
  let measuredViewportWidth = 0;
  let lastObservedScrollTop = 0;
  let userGestureActive = false;
  let userGestureTimer = null;
  let pointerSafetyTimer = null;
  let gestureDirection = "unknown";
  let touchGestureActive = false;
  // A swipe keeps scrolling after the finger lifts: the browser runs it on
  // momentum and reports it only as scroll events. That scroll is still the
  // reader's, so a correction waits for it as it waits for a finger.
  let touchMomentum = false;
  let touchMomentumTimer = null;
  // A fling reports itself only as scroll events, and one janky frame can leave
  // a gap longer than the quiet window mid-fling: a scroll event this soon
  // after the touch that started it re-arms the hold.
  let touchRecently = false;
  let recentTouchTimer = null;
  let pendingAnchor = null;
  let pendingAnchorTimer = null;
  let programmaticScrollTop = null;
  const activePointers = new Set();
  // Whether this turn's error is already on the page as a card, so a
  // `turn_end` — or its replay after a reconnect — adds no second one.
  let turnErrorShown = false;
  // Turns started since the page opened, counted so a send that races its own
  // `turn_start` (the event arriving before the POST response) can tell.
  let turnStartCount = 0;
  const streamCursor = { streamEpoch: "", lastSeq: 0, lastEventId: null };
  // The shared transcript core: `coreTranscript` folds every hub transcript
  // event into the wasm state, and `coreView` is the PWA's copy of what the
  // core reported (its entries and activity sections). Nothing in the PWA
  // folds, groups or times the transcript itself; the render items below are
  // built from what the core pushes and patches.
  let coreTranscript = null;
  const coreView = { entries: [], sections: [] };
  // The render item each core entry owns (`{ itemId, sectionHead }`, with
  // `sectionHead` null for a row of its own), and the activity section item
  // each section head owns. Ids only: the items the template draws are the
  // reactive proxies read back through `transcriptItems`.
  const entryItems = new Map();
  const sectionItems = new Map();
  // The render item whose markdown is still streaming, and the transcript
  // events that arrived before the core finished loading (the core is the only
  // folder of the transcript, so they wait rather than being dropped).
  let streamingItem = null;
  const pendingCoreEvents = createPendingCoreEvents();
  // The core's patches become the page's items here: one place decides an
  // entry's item and section home, re-decided from the core's view after every
  // patch.
  const coreItems = createTranscriptItems({
    addItem,
    dropItem,
    nextItemId,
    coreView,
    entryItems,
    sectionItems,
    findItem,
    addUserEntryItem,
    onTurnError: () => {
      turnErrorShown = true;
    },
    onStreaming: setStreamingItem,
  });
  // One correction per microtask batch of measurements, and the layout
  // measurements are corrected against while a swipe holds them back.
  let measureBatchBefore = null;
  const measureBatcher = createMicrotaskBatcher(flushMeasuredBatch);
  const heldCorrection = createHeldCorrection();

  let selectedSession = $derived(
    sessions.find((s) => s.hub_session_id === selectedHubSessionId) || null,
  );
  let authUi = $derived(authUiState(authMode, Boolean(token)));
  let isOffline = $derived(!isSessionOnline(selectedSession));
  let isRunning = $derived(!isOffline && selectedSession?.run_state === "running");
  let isWaitingAsk = $derived(
    !isOffline && selectedSession?.run_state === "waiting_ask",
  );
  // A sub-agent's transcript is view only: the hub refuses every command route
  // for it, so the composer and Cancel are off and the sub-agent selector is
  // the way back to the parent.
  let selectedIsChild = $derived(isChildSession(selectedSession));
  let promptDisabled = $derived(!selectedSession || isOffline || selectedIsChild);
  // The browser itself is offline, so a send can only fail: the button goes off
  // and the composer says why, while the draft stays editable.
  let sendOffline = $derived(browserOffline());
  let sendDisabled = $derived(promptDisabled || sending || sendOffline);
  // The open ask queue the cards settle against: null while no `ask_queue` has
  // said what is open, which leaves every card as it is.
  let openAskIds = $derived(
    openAsks === null ? null : openAsks.map((ask) => ask.requestId),
  );
  // Why the queue view cannot take an answer here, or "" when it can: a
  // sub-agent's session is view only and the hub refuses its commands, and an
  // offline session has no node to carry the reply to.
  let askQueueBlocked = $derived(
    selectedIsChild
      ? "Sub-agent transcripts are view only; this question cannot be answered here."
      : isOffline
        ? "This session is offline; this question cannot be answered here."
        : "",
  );
  let waitingTurn = $derived(
    !isOffline && !selectedIsChild && selectedSession?.run_state === "idle"
      ? failedTurn
      : "",
  );
  let cancelVisible = $derived(
    Boolean(selectedSession) &&
      !selectedIsChild &&
      (isRunning || isWaitingAsk || Boolean(waitingTurn)),
  );
  // The selector above the transcript: the session in view's main transcript
  // and its child sessions, null when it has neither.
  let subagentSelector = $derived(subagentTabs(selectedSession, sessions));
  let sessionGroups = $derived(groupSessions(sessions));
  let sessionListEl = $state(null);
  $effect.pre(() => {
    sessionGroups;
    void tick().then(holdRowFocus(sessionListEl));
  });
  let waitingCount = $derived(authVisible ? 0 : waitingSessionCount(sessions));

  // The tab title carries how many sessions wait: "(2) hrdr hub".
  $effect(() => {
    applyWaitingTitle(waitingCount);
  });
  // The selection lives in the URL so a reload or a deep link shows the same
  // session.
  $effect(() => {
    syncSessionUrl(selectedHubSessionId);
  });
  // The composer grows with its draft: on typing, on a send clearing the box
  // and on a session swap restoring another draft.
  $effect(() => {
    prompt;
    if (promptInputEl) fitComposer(promptInputEl);
  });
  // The phone drawer starts below the topbar, which the update banner pushes
  // down, so its top follows the topbar's measured bottom, not a constant.
  $effect(() => {
    topbarEl;
    hubVersion.updateAvailable;
    void tick().then(syncDrawerTop);
  });
  let itemHeights = $derived(
    transcriptItems.map(
      (item) => measuredHeights[item.id] ?? WINDOW_ESTIMATE_HEIGHT,
    ),
  );
  let visibleWindow = $derived(computeWindow(itemHeights, scrollTop, viewportHeight));
  let visibleItems = $derived(
    transcriptItems.slice(visibleWindow.start, visibleWindow.end),
  );
  let authTitle = $derived(
    authUi.kind === "tailscale"
      ? "Tailscale authentication required"
      : "Sign in to hrdr hub",
  );
  let authDescription = $derived(
    authUi.kind === "bearer"
      ? "Enter the hub bearer token printed by hrdr hub (or configured via --token or --token-file)."
      : authUi.kind === "tailscale"
        ? "This hub uses Tailscale header auth through tailscale serve or a trusted local proxy. Sign in with the allowed Tailscale account; bearer tokens are not used. To switch accounts, sign out through Tailscale."
        : "Unable to determine this hub's authentication mode. Retry, or check the hub connection.",
  );

  // The core loads alongside the UI, so the transcript cannot fold before it
  // is ready: create the folder the moment it is, and hand it any event that
  // arrived first.
  $effect(() => {
    if (transcriptCoreStatus.state === "ready" && !coreTranscript) {
      coreTranscript = loadedCoreTranscript();
      flushPendingCoreEvents();
    }
  });

  function loadedCoreTranscript() {
    const loaded = transcriptCoreStatus.core;
    if (!loaded || typeof loaded.Transcript !== "function") {
      return null;
    }
    return new CoreTranscript(loaded.Transcript);
  }

  function showToast(msg, cause = "") {
    toastMessage = msg || "";
    toastCause = msg ? cause : "";
  }

  // Keep the URL's `/<hub_session_id>` path in step with the selection,
  // leaving the query string and the hash as they are, and replace rather than
  // push so switching sessions never grows the history. The token never goes
  // here.
  function syncSessionUrl(sessionId) {
    try {
      const next = sessionUrl(window.location.href, sessionId);
      if (next !== window.location.href) {
        window.history.replaceState(window.history.state, "", next);
      }
    } catch {
      // History and Location can be unavailable in restricted browser contexts.
    }
  }

  // Back and forward walk the session IDs in the URL. Whatever the URL names is
  // selected through the same plan a fresh load uses, so an id that has gone
  // falls back and the URL reconciles to what was picked.
  function handlePopState() {
    const urlSessionId = sessionIdFromPathname(window.location.pathname) || null;
    if (urlSessionId === selectedHubSessionId) {
      return;
    }
    selectSession(urlSessionId);
  }

  let hubUpdateText = $derived(hubUpdateMessage(hubVersion));

  // Every hub response carries the hub's build identity: the first one the hub
  // reports to this tab is the baseline, and a later different one means the
  // hub is now serving another build than the one first reported here.
  function noteHubVersion(resp) {
    const next = observeHubVersion(hubVersion, readHubVersion(resp && resp.headers));
    if (next !== hubVersion) {
      hubVersion = next;
    }
  }

  function handleHubReload() {
    void reloadForHubUpdate({
      location: window.location,
      registration: serviceWorkerRegistration,
    });
  }

  // Swap the composer draft with the target session's: the current text is
  // stored under the session it belongs to, then the new session's draft is
  // restored.
  function changeSelectedSession(newId) {
    if (selectedHubSessionId) {
      draftStore.store(selectedHubSessionId, prompt);
      draftRevisions.set(selectedHubSessionId, promptRevision);
    } else if (prompt) {
      // Nothing was selected yet: the text was typed for whatever session
      // came next, so it becomes that session's draft rather than being lost.
      draftStore.store(newId, prompt);
      draftRevisions.set(newId, promptRevision);
    }
    selectedHubSessionId = newId;
    prompt = draftStore.textFor(newId);
    promptRevision = draftRevisions.get(newId) ?? 0;
  }

  function handlePromptInput() {
    draftRevision += 1;
    promptRevision = draftRevision;
  }

  function draftRevisionFor(hubSessionId) {
    if (hubSessionId === selectedHubSessionId) {
      return promptRevision;
    }
    return draftRevisions.get(hubSessionId) ?? 0;
  }

  function openDrawer() {
    drawerOpen = true;
    void tick().then(() => {
      if (drawerOpen) drawerCloseBtnEl?.focus();
    });
  }

  // Focus returns to the button that opened the drawer, so keyboard users are
  // not left behind the closed panel.
  function closeDrawer() {
    if (!drawerOpen) return;
    drawerOpen = false;
    menuBtnEl?.focus();
  }

  function toggleDrawer() {
    if (drawerOpen) {
      closeDrawer();
    } else {
      openDrawer();
    }
  }

  function handleWindowKeydown(event) {
    if (event.key === "Escape" && drawerOpen) {
      closeDrawer();
    }
  }

  function isNearBottom(node) {
    if (!node) return true;
    return node.scrollHeight - node.scrollTop - node.clientHeight < 96;
  }

  function setTranscriptScrollTop(value) {
    if (!transcriptEl) return 0;
    const before = transcriptEl.scrollTop;
    transcriptEl.scrollTop = value;
    const actual = transcriptEl.scrollTop;
    scrollTop = actual;
    lastObservedScrollTop = actual;
    if (Math.abs(actual - before) > 0.5) {
      programmaticScrollTop = actual;
    }
    return actual;
  }

  function clearPendingAnchor() {
    if (pendingAnchorTimer !== null) {
      clearTimeout(pendingAnchorTimer);
      pendingAnchorTimer = null;
    }
    pendingAnchor = null;
  }

  function schedulePendingAnchorClear(delay = 300) {
    if (pendingAnchorTimer !== null) {
      clearTimeout(pendingAnchorTimer);
    }
    pendingAnchorTimer = setTimeout(() => {
      pendingAnchorTimer = null;
      pendingAnchor = null;
    }, delay);
  }

  function scheduleStickToBottom() {
    if (!stickToBottom) return;
    void tick().then(() => {
      if (!transcriptEl || !stickToBottom) return;
      setTranscriptScrollTop(transcriptEl.scrollHeight);
      updateTranscriptMetrics();
    });
  }

  // Bring the reader back to the bottom; the button goes away with them.
  function jumpToLatest() {
    stickToBottom = true;
    newBelow.jump();
    scheduleStickToBottom();
  }

  function currentItemHeights() {
    return transcriptItems.map(
      (item) => measuredHeights[item.id] ?? WINDOW_ESTIMATE_HEIGHT,
    );
  }

  function syncViewportWidth(element) {
    if (!element) return;
    const width = element.clientWidth;
    if (!(width > 0)) return;
    if (
      measuredViewportWidth > 0 &&
      Math.abs(width - measuredViewportWidth) > 0.5
    ) {
      const anchor = !stickToBottom
        ? captureAnchor(currentItemHeights(), element.scrollTop)
        : null;
      measuredHeights = {};
      measureEpoch += 1;
      // The width change invalidates any frame of measurements still waiting
      // to correct against the old heights, and the layout a swipe's
      // correction is held against: it describes the heights that are now gone.
      measureBatcher.cancel();
      measureBatchBefore = null;
      heldCorrection.drop();
      if (anchor && anchor.index >= 0 && anchor.index < transcriptItems.length) {
        pendingAnchor = {
          id: transcriptItems[anchor.index].id,
          offset: anchor.offset,
        };
        schedulePendingAnchorClear();
      }
      if (stickToBottom) {
        scheduleStickToBottom();
      }
    }
    measuredViewportWidth = width;
  }

  function applyPendingAnchor() {
    if (!pendingAnchor || !transcriptEl) return;
    const index = transcriptItems.findIndex(
      (item) => item.id === pendingAnchor.id,
    );
    if (index < 0) {
      clearPendingAnchor();
      return;
    }
    const target = scrollTopForAnchor(
      currentItemHeights(),
      index,
      pendingAnchor.offset,
    );
    if (Math.abs(transcriptEl.scrollTop - target) > 0.5) {
      setTranscriptScrollTop(target);
    }
  }

  function clearUserGesture() {
    if (userGestureTimer !== null) {
      clearTimeout(userGestureTimer);
      userGestureTimer = null;
    }
    if (pointerSafetyTimer !== null) {
      clearTimeout(pointerSafetyTimer);
      pointerSafetyTimer = null;
    }
    activePointers.clear();
    touchGestureActive = false;
    userGestureActive = false;
    // A reset transcript has nothing left to hold a correction against.
    stopTouchMomentum();
    clearRecentTouch();
    heldCorrection.drop();
  }

  function clearPointerSafetyTimer() {
    if (pointerSafetyTimer !== null) {
      clearTimeout(pointerSafetyTimer);
      pointerSafetyTimer = null;
    }
  }

  function refreshPointerSafetyTimer(delay = 1000) {
    if (pointerSafetyTimer !== null) {
      clearTimeout(pointerSafetyTimer);
    }
    pointerSafetyTimer = setTimeout(() => {
      pointerSafetyTimer = null;
      activePointers.clear();
      touchGestureActive = false;
      userGestureActive = false;
      applyHeldCorrection();
    }, delay);
  }

  // A swipe's momentum is reported only as scroll events, so the hold it puts
  // on corrections lasts until those stop for TOUCH_MOMENTUM_QUIET_MS. A finger
  // coming down ends it: touching the scroller halts the fling.
  const TOUCH_MOMENTUM_QUIET_MS = 150;
  // How long after a touch its fling may still be reporting itself, for the
  // frame that janked past the quiet window.
  const TOUCH_MOMENTUM_RECENT_MS = 1000;

  function stopTouchMomentum() {
    if (touchMomentumTimer !== null) {
      clearTimeout(touchMomentumTimer);
      touchMomentumTimer = null;
    }
    touchMomentum = false;
  }

  function clearRecentTouch() {
    if (recentTouchTimer !== null) {
      clearTimeout(recentTouchTimer);
      recentTouchTimer = null;
    }
    touchRecently = false;
  }

  function noteTouch() {
    touchRecently = true;
    if (recentTouchTimer !== null) {
      clearTimeout(recentTouchTimer);
    }
    recentTouchTimer = setTimeout(() => {
      recentTouchTimer = null;
      touchRecently = false;
    }, TOUCH_MOMENTUM_RECENT_MS);
  }

  function holdForTouchMomentum() {
    touchMomentum = true;
    if (touchMomentumTimer !== null) {
      clearTimeout(touchMomentumTimer);
    }
    touchMomentumTimer = setTimeout(() => {
      touchMomentumTimer = null;
      touchMomentum = false;
      applyHeldCorrection();
    }, TOUCH_MOMENTUM_QUIET_MS);
  }

  function pointerKey(event) {
    const pointerId = event ? event.pointerId : undefined;
    return pointerId === undefined || pointerId === null
      ? "default"
      : pointerId;
  }

  function beginUserGesture(direction = "unknown") {
    userGestureActive = true;
    gestureDirection = direction;
    clearPendingAnchor();
    if (userGestureTimer !== null) {
      clearTimeout(userGestureTimer);
      userGestureTimer = null;
    }
  }

  function endUserGestureSoon(delay = 160) {
    if (userGestureTimer !== null) {
      clearTimeout(userGestureTimer);
    }
    userGestureTimer = setTimeout(() => {
      userGestureTimer = null;
      if (activePointers.size === 0) {
        userGestureActive = false;
      }
    }, delay);
  }

  function updateTranscriptMetrics() {
    if (!transcriptEl) return;
    scrollTop = transcriptEl.scrollTop;
    lastObservedScrollTop = scrollTop;
    if (transcriptEl.clientHeight > 0) {
      viewportHeight = transcriptEl.clientHeight;
    }
    syncViewportWidth(transcriptEl);
  }

  function handleTranscriptPointerDown(event) {
    if (event.target !== transcriptEl) {
      return;
    }
    const key = pointerKey(event);
    const wasEmpty = activePointers.size === 0;
    activePointers.add(key);
    if (wasEmpty) {
      beginUserGesture("unknown");
    }
    refreshPointerSafetyTimer();
  }

  function handleTranscriptPointerUp(event) {
    const key = pointerKey(event);
    const removed = activePointers.delete(key);
    if (removed && activePointers.size === 0) {
      clearPointerSafetyTimer();
      if (event.pointerType === "touch") {
        // A touch pointer's lift leaves the swipe running on momentum.
        noteTouch();
        holdForTouchMomentum();
      } else {
        applyHeldCorrection();
      }
      if (userGestureActive) {
        endUserGestureSoon(150);
      }
    }
  }

  // A cancelled pointer ends the gesture with no momentum behind it.
  function handleTranscriptPointerCancel(event) {
    const key = pointerKey(event);
    const removed = activePointers.delete(key);
    if (removed && activePointers.size === 0) {
      clearPointerSafetyTimer();
      if (event.pointerType === "touch") {
        noteTouch();
      }
      applyHeldCorrection();
      if (userGestureActive) {
        endUserGestureSoon(150);
      }
    }
  }

  function handleTranscriptPointerMove(event) {
    if (!userGestureActive || activePointers.size === 0) {
      return;
    }
    if (!activePointers.has(pointerKey(event))) {
      return;
    }
    refreshPointerSafetyTimer();
  }

  function handleTranscriptWheel(event) {
    const direction =
      event.deltaY < 0 ? "up" : event.deltaY > 0 ? "down" : "unknown";
    beginUserGesture(direction);
    endUserGestureSoon(180);
  }

  function handleTranscriptTouchStart() {
    stopTouchMomentum();
    touchGestureActive = true;
    beginUserGesture("unknown");
  }

  function handleTranscriptTouchMove() {
    if (!userGestureActive) {
      beginUserGesture("unknown");
    } else if (userGestureTimer !== null) {
      clearTimeout(userGestureTimer);
      userGestureTimer = null;
    }
    endUserGestureSoon(180);
  }

  function handleTranscriptTouchEnd() {
    touchGestureActive = false;
    noteTouch();
    holdForTouchMomentum();
    if (userGestureActive) {
      endUserGestureSoon(120);
    }
  }

  // A cancelled touch ends the gesture with no momentum behind it.
  function handleTranscriptTouchCancel() {
    touchGestureActive = false;
    noteTouch();
    applyHeldCorrection();
    if (userGestureActive) {
      endUserGestureSoon(120);
    }
  }

  const SCROLL_UP_KEYS = new Set(["ArrowUp", "PageUp", "Home"]);
  const SCROLL_DOWN_KEYS = new Set(["ArrowDown", "PageDown", "End", " "]);

  function handleTranscriptKeydown(event) {
    if (SCROLL_UP_KEYS.has(event.key)) {
      beginUserGesture("up");
      endUserGestureSoon(250);
    } else if (SCROLL_DOWN_KEYS.has(event.key)) {
      beginUserGesture("down");
      endUserGestureSoon(250);
    }
  }

  function handleTranscriptKeyup(event) {
    if (
      userGestureActive &&
      (SCROLL_UP_KEYS.has(event.key) || SCROLL_DOWN_KEYS.has(event.key))
    ) {
      endUserGestureSoon(100);
    }
  }

  function handleTranscriptScroll(event) {
    const el = event.currentTarget;
    const nextTop = el.scrollTop;
    const previousTop = lastObservedScrollTop;
    const isProgrammatic =
      programmaticScrollTop !== null &&
      Math.abs(nextTop - programmaticScrollTop) <= 1;
    programmaticScrollTop = null;
    scrollTop = nextTop;
    lastObservedScrollTop = nextTop;
    if (el.clientHeight > 0) {
      viewportHeight = el.clientHeight;
    }
    syncViewportWidth(el);
    if (isProgrammatic) {
      return;
    }
    if (touchMomentum || touchRecently) {
      // The swipe is still running: this is the browser reporting momentum,
      // possibly after a frame long enough for the quiet window to pass.
      holdForTouchMomentum();
    }
    if (userGestureActive && activePointers.size > 0) {
      refreshPointerSafetyTimer();
    }
    const movedUp = nextTop < previousTop - 0.5;
    const movedDown = nextTop > previousTop + 0.5;
    if (movedDown) {
      newBelow.scrolledDown();
    }
    const nearBottom = isNearBottom(el);
    const atBottom = el.scrollHeight - nextTop - el.clientHeight <= 1;
    if (userGestureActive) {
      if (movedDown) {
        gestureDirection = "down";
      }
      if (atBottom && !(gestureDirection === "up" && !stickToBottom)) {
        stickToBottom = true;
      } else if (movedUp) {
        stickToBottom = false;
        gestureDirection = "up";
      } else if (!nearBottom) {
        stickToBottom = false;
      } else if (gestureDirection !== "up") {
        stickToBottom = true;
      }
    } else if (atBottom) {
      stickToBottom = true;
    } else if (movedUp) {
      stickToBottom = false;
    }
  }

  function attachTranscriptGestures() {
    if (!transcriptEl) return () => {};
    transcriptEl.tabIndex = 0;
    const listeners = [
      ["scroll", handleTranscriptScroll],
      ["wheel", handleTranscriptWheel],
      ["touchstart", handleTranscriptTouchStart],
      ["touchmove", handleTranscriptTouchMove],
      ["touchend", handleTranscriptTouchEnd],
      ["touchcancel", handleTranscriptTouchCancel],
      ["keydown", handleTranscriptKeydown],
      ["keyup", handleTranscriptKeyup],
      ["pointerdown", handleTranscriptPointerDown],
    ];
    for (const [type, handler] of listeners) {
      transcriptEl.addEventListener(type, handler, { passive: true });
    }
    const windowListeners = [
      ["pointermove", handleTranscriptPointerMove],
      ["pointerup", handleTranscriptPointerUp],
      ["pointercancel", handleTranscriptPointerCancel],
    ];
    for (const [type, handler] of windowListeners) {
      window.addEventListener(type, handler, { passive: true });
    }
    return () => {
      for (const [type, handler] of listeners) {
        transcriptEl.removeEventListener(type, handler);
      }
      for (const [type, handler] of windowListeners) {
        window.removeEventListener(type, handler);
      }
    };
  }

  function syncDrawerTop() {
    if (!topbarEl) return;
    const bottom = topbarEl.getBoundingClientRect().bottom;
    document.documentElement.style.setProperty("--drawer-top", bottom + "px");
  }

  // The visual viewport is the part of the screen the soft keyboard leaves
  // visible: `--vvh` sizes the app to it and `--vv-top` follows a pan, so the
  // composer stays above the keyboard. `interactive-widget=resizes-content` in
  // `index.html` already shrinks the layout viewport where Chromium honours it.
  function syncVisualViewport() {
    const viewport = window.visualViewport;
    const root = document.documentElement.style;
    const height = (viewport ? viewport.height : window.innerHeight) + "px";
    const offsetTop = (viewport ? viewport.offsetTop : 0) + "px";
    if (root.getPropertyValue("--vvh") !== height) {
      root.setProperty("--vvh", height);
    }
    if (root.getPropertyValue("--vv-top") !== offsetTop) {
      root.setProperty("--vv-top", offsetTop);
    }
  }

  function handleViewportResize() {
    syncVisualViewport();
    // The draft wraps differently at another width, so the composer refits too.
    if (promptInputEl) fitComposer(promptInputEl);
    syncDrawerTop();
    updateTranscriptMetrics();
    if (stickToBottom) {
      scheduleStickToBottom();
    }
  }

  // A visual viewport pan only moves the app: its size and the composer width
  // did not change, so skip the refit and transcript metric pass.
  function handleVisualViewportScroll() {
    syncVisualViewport();
    syncDrawerTop();
  }

  // True while a finger, or the momentum a swipe left behind, owns the scroll:
  // a correction then fights it, so it is held instead of applied.
  function userScrollInFlight() {
    return activePointers.size > 0 || touchGestureActive || touchMomentum;
  }

  // Apply the correction a gesture held back, once the scroll has settled. The
  // anchor is the entry at the top of the viewport in the layout as it stands,
  // at the position the reader stopped at, and the delta is how much the
  // entries above it grew since the held layout: moving by it puts that entry
  // back where the held layout had it.
  function applyHeldCorrection() {
    if (userScrollInFlight() || !transcriptEl) {
      return;
    }
    if (stickToBottom) {
      heldCorrection.drop();
      return;
    }
    const before = heldCorrection.take();
    if (!before) {
      return;
    }
    const correction = heldCorrectionFor(
      before,
      currentItemHeights(),
      transcriptEl.scrollTop,
      transcriptItems,
    );
    if (correction) {
      setTranscriptScrollTop(transcriptEl.scrollTop + correction.delta);
    }
  }

  function handleItemMeasured(id, height) {
    if (!Number.isFinite(height) || height <= 0) return;
    const rounded = Math.round(height * 100) / 100;
    if (measuredHeights[id] === rounded) return;
    if (!measureBatcher.isPending()) {
      // One height snapshot per microtask batch of measurements, so the whole
      // batch corrects once instead of walking the height list per row.
      measureBatchBefore = stickToBottom ? null : currentItemHeights();
    }
    measureBatcher.schedule();
    measuredHeights[id] = rounded;
    if (stickToBottom) {
      scheduleStickToBottom();
    }
  }

  function flushMeasuredBatch() {
    const before = measureBatchBefore;
    measureBatchBefore = null;
    // While scrolled up, a height change above the first visible entry shifts
    // everything below it: move the scroll position by the same amount so the
    // text under the reader stays still, without touching stick-to-bottom.
    if (before && pendingAnchor === null) {
      if (userScrollInFlight()) {
        // A finger, or the momentum it left, owns the scroll: hold the layout
        // the measurements started from and correct once the scroll settles.
        heldCorrection.hold(before);
      } else {
        const correction = correctionFor(
          before,
          currentItemHeights(),
          scrollTop,
          transcriptItems,
        );
        if (correction) {
          pendingAnchor = {
            id: correction.itemId,
            offset: correction.offset,
          };
          // The spacer heights land on the next flush; re-apply after it so the
          // target is not clamped by the not-yet-grown scroll height.
          void tick().then(() => applyPendingAnchor());
        }
      }
    }
    applyPendingAnchor();
    if (pendingAnchor) {
      schedulePendingAnchorClear();
    }
  }

  let topSpacerEl = $state(null);
  let bottomSpacerEl = $state(null);

  $effect(() => {
    if (topSpacerEl) {
      topSpacerEl.style.height = visibleWindow.topSpacer + "px";
    }
  });

  $effect(() => {
    if (bottomSpacerEl) {
      bottomSpacerEl.style.height = visibleWindow.bottomSpacer + "px";
    }
  });

  $effect(() => {
    visibleWindow.start;
    visibleWindow.end;
    visibleWindow.topSpacer;
    visibleWindow.bottomSpacer;
    if (!transcriptEl || !stickToBottom) return;
    scheduleStickToBottom();
  });

  $effect(() => {
    if (stickToBottom) newBelow.atBottom();
  });

  function trimTranscript() {
    const overflow = trimmedItemCount(transcriptItems.length);
    if (overflow <= 0) {
      return;
    }
    const removed = transcriptItems.splice(0, overflow);
    // A held layout indexes the entries that were spliced away, and the anchor
    // written below has already accounted for the height they carried.
    heldCorrection.drop();
    const removedIds = new Set();
    let removedHeight = 0;
    for (const item of removed) {
      removedIds.add(item.id);
      if (item.entryIndex !== undefined) {
        entryItems.delete(item.entryIndex);
      }
      if (item.type === "activity") {
        sectionItems.delete(item.sectionHead);
        for (const member of item.members) {
          if (member.entryIndex !== undefined) {
            entryItems.delete(member.entryIndex);
          }
        }
      }
      const height = measuredHeights[item.id];
      removedHeight +=
        Number.isFinite(height) && height > 0
          ? height
          : WINDOW_ESTIMATE_HEIGHT;
      delete measuredHeights[item.id];
    }
    if (streamingItem && removedIds.has(streamingItem.id)) {
      streamingItem = null;
    }
    if (transcriptNoticeId && removedIds.has(transcriptNoticeId)) {
      transcriptNoticeId = null;
    }
    if (transcriptEl && !stickToBottom) {
      const nextTop = anchoredScrollTop(
        transcriptEl.scrollTop,
        removedHeight,
        stickToBottom,
      );
      setTranscriptScrollTop(nextTop);
    }
  }

  function nextItemId() {
    return "item-" + ++itemCounter;
  }

  function addItem(fields) {
    const item = { id: nextItemId(), ...fields };
    transcriptItems.push(item);
    if (item.type !== "transcript-notice") newBelow.note(stickToBottom);
    trimTranscript();
    return transcriptItems[transcriptItems.length - 1];
  }

  // A `user` item, appended — or put ahead of a trailing `turn-divider` when
  // `aheadOfDivider` says that divider opened this prompt's own turn: the
  // session uploads `turn_start` before the opener's `user_message`, so a
  // replayed opener would otherwise land under its divider. A steer echoes
  // after output and a prompt sent into a turn already under way belongs under
  // that turn's divider, so both append.
  function addUserItem(fields, aheadOfDivider) {
    const last = transcriptItems[transcriptItems.length - 1];
    if (!aheadOfDivider || !last || last.type !== "turn-divider") {
      return addItem({ type: "user", ...fields });
    }
    const item = { id: nextItemId(), type: "user", ...fields };
    transcriptItems.splice(transcriptItems.length - 1, 0, item);
    newBelow.note(stickToBottom);
    trimTranscript();
    return item;
  }

  // Draw the `user` item of a prompt this page sent, once: the send draws it
  // when the POST answers, or the core's `user` entry for the `user_message`
  // echo draws it when that lands first (and the send then finds it already
  // drawn). A core entry for an already-drawn prompt binds to that one item.
  // While the session's status reports the prompt queued, its queued item is
  // the one row on the page: the POST's answer draws nothing, and the echo
  // replaces the queued item with the prompt's own `user` item.
  function drawSentPrompt(sent, entryIndex) {
    if (sent.drawn) {
      bindEntryItem(entryIndex, sent.itemId);
      return;
    }
    if (sent.queuedItemId !== undefined) {
      if (entryIndex === undefined) {
        return;
      }
      const queued = queuedItems.findIndex(
        (entry) => entry.item.id === sent.queuedItemId,
      );
      if (queued !== -1) {
        dropQueuedEntry(queued);
      }
    }
    sent.drawn = true;
    clearCommandNotes(transcriptItems);
    const fields = {
      text: sent.text,
      commandNote:
        turnStartCount === sent.turnStartsBefore ? commandNoteFor(sent.text) : "",
    };
    if (entryIndex !== undefined) {
      fields.entryIndex = entryIndex;
    }
    const item = addUserItem(
      fields,
      // Only a turn that began after this send can be the one this prompt
      // opened; an earlier turn's divider is not this prompt's to go above.
      turnStartCount > sent.turnStartsBefore,
    );
    sent.itemId = item.id;
    if (entryIndex !== undefined) {
      entryItems.set(entryIndex, { itemId: item.id, sectionHead: null });
    }
  }

  function clearTranscriptNotice() {
    if (transcriptNoticeId) {
      const index = transcriptItems.findIndex((item) => item.id === transcriptNoticeId);
      if (index !== -1) {
        transcriptItems.splice(index, 1);
      }
      transcriptNoticeId = null;
    }
  }

  function setTranscriptNotice(kind, message) {
    if (transcriptNoticeId) {
      const existing = transcriptItems.find((item) => item.id === transcriptNoticeId);
      if (existing && existing.noticeKind === kind && existing.text === message) {
        return;
      }
    }
    clearTranscriptNotice();
    const item = addItem({
      type: "transcript-notice",
      noticeKind: kind,
      text: message,
    });
    transcriptNoticeId = item.id;
  }

  function hideTranscriptNotice() {
    clearTranscriptNotice();
  }

  // The page-sent prompt a queued entry reports, if the page sent it: the same
  // claim `addUserEntryItem` makes on the echo, so one prompt is drawn once.
  function queuedSentFor(prompt) {
    if (!prompt.user) {
      return null;
    }
    return (
      sentPrompts.find(
        (entry) =>
          !entry.echoed &&
          entry.text === prompt.text &&
          entry.hubSessionId === selectedHubSessionId,
      ) || null
    );
  }

  // Take a queued item off the page, releasing the send whose row it stood in
  // for: that send's own `user` item waits for its echo again. A send whose
  // prompt the queue lost without an echo — a cancel discarded it — is no
  // prompt of the page's any more, so its claim goes too: the same text sent
  // later is a prompt of its own. An echoed send's `user` item is the one its
  // claim drew, and `addUserEntryItem` marks the echo before it lands here, so
  // that claim stays to bind the item.
  function dropQueuedEntry(index) {
    const entry = queuedItems[index];
    queuedItems.splice(index, 1);
    dropItem(entry.item);
    if (entry.sent && entry.sent.queuedItemId === entry.item.id) {
      entry.sent.queuedItemId = undefined;
      if (!entry.sent.echoed) {
        sentPrompts = sentPrompts.filter((sent) => sent !== entry.sent);
      }
    }
  }

  // The prompt a queued item stands in for is drawn as the queued item instead
  // of the row the send put up optimistically: one prompt, one row.
  function withdrawSentPrompt(sent, queuedItem) {
    if (sent.drawn) {
      const item = findItem(sent.itemId);
      if (item) {
        dropItem(item);
      }
    }
    sent.drawn = false;
    sent.itemId = undefined;
    sent.queuedItemId = queuedItem.id;
  }

  // The queued prompts as the status just reported them: the tail of the
  // transcript, one `queued` item each. The node states the whole queue every
  // time, so a prompt it no longer lists is gone — its turn started, or a cancel
  // discarded it — and the ones it still lists keep their items. A prompt this
  // page sent and the status reports queued is drawn as its queued item alone.
  function setQueuedPrompts(prompts) {
    let keep = 0;
    while (
      keep < queuedItems.length &&
      keep < prompts.length &&
      queuedItems[keep].item.text === prompts[keep].text &&
      queuedItems[keep].item.badge === prompts[keep].badge &&
      queuedItems[keep].item.user === prompts[keep].user
    ) {
      keep += 1;
    }
    while (queuedItems.length > keep) {
      dropQueuedEntry(queuedItems.length - 1);
    }
    for (let index = keep; index < prompts.length; index += 1) {
      const prompt = prompts[index];
      const sent = queuedSentFor(prompt);
      const item = addItem({ type: "queued", ...prompt });
      queuedItems.push({ item, sent });
      if (sent) {
        withdrawSentPrompt(sent, item);
      }
    }
  }

  // The open ask queue as an `ask_queue` event states it: the queue view draws
  // it, and the request ids it returns are what the ask cards settle against.
  //
  // A request whose question left the queue drops its reply mark with it, so
  // the mark lives exactly as long as the entry does — a question the node has
  // not yet dropped stays marked and cannot be answered twice.
  function setOpenAsks(ev) {
    openAsks = openAsksFrom(ev);
    const open = new Set(openAsks.map((ask) => ask.requestId));
    for (const requestId of Object.keys(repliedRequests)) {
      if (!open.has(requestId)) {
        delete repliedRequests[requestId];
      }
    }
    return [...open];
  }

  // The transcript boundary: the render items, the shared core's state and view
  // and the page's maps over them go, so the stream that follows is folded into
  // an empty transcript. The stream cursor is the caller's — a session switch
  // clears it, a stream `Reset` keeps the epoch the control frame named.
  function resetTranscriptState() {
    failedTurn = "";
    usageText = "";
    clearTranscriptNotice();
    transcriptItems = [];
    queuedItems = [];
    // The queue is the session's, so another session's stream states its own.
    openAsks = null;
    repliedRequests = {};
    showPlaceholder = false;
    turnErrorShown = false;
    stickToBottom = true;
    newBelow.reset();
    measuredHeights = {};
    measureEpoch += 1;
    measureBatcher.cancel();
    measureBatchBefore = null;
    clearPendingAnchor();
    clearUserGesture();
    scrollTop = 0;
    lastObservedScrollTop = 0;
    programmaticScrollTop = null;
    // The core's state holds the stream it was folding; another session's or
    // another epoch's stream starts a fresh one, and an event that beats the
    // core waits for it.
    if (coreTranscript) {
      coreTranscript.reset();
    }
    coreView.entries.length = 0;
    coreView.sections.length = 0;
    entryItems.clear();
    sectionItems.clear();
    streamingItem = null;
    pendingCoreEvents.clear();
    // A prompt already drawn is gone with the transcript; its echo, replayed
    // into the fresh stream, draws it again. A send still in flight keeps its
    // claim — its answer or its echo draws it again — and the item it drew went
    // with the transcript, so its claim starts undrawn and unclaimed by an echo
    // the replay states again.
    sentPrompts = sentPrompts.filter((sent) => sent.inFlight || !sent.drawn);
    for (const sent of sentPrompts) {
      sent.drawn = false;
      sent.itemId = undefined;
      sent.echoed = false;
      // The queued items went with the transcript too.
      sent.queuedItemId = undefined;
    }
  }

  // The transcript and the cursor both: what a session switch starts from.
  function resetTranscript() {
    resetTranscriptState();
    clearStreamCursor(streamCursor);
  }

  function navigatorOnline() {
    return typeof navigator === "undefined" || navigator.onLine !== false;
  }

  function browserOffline() {
    return !browserOnline;
  }

  function getSelectedSession() {
    return sessions.find((s) => s.hub_session_id === selectedHubSessionId) || null;
  }

  function setStreamBadge(text, live) {
    streamBadgeText = text;
    streamBadgeLive = Boolean(live);
  }

  function stopStream() {
    streamGeneration += 1;
    if (streamAbort) {
      streamAbort.abort();
      streamAbort = null;
    }
    setStreamBadge("Disconnected", false);
  }

  function clearStreamHalt() {
    haltedHubSessionId = null;
  }

  function haltStream(hubSessionId) {
    haltedHubSessionId = hubSessionId;
    stopStream();
  }

  function applyAuthMode(mode) {
    authMode = mode === "bearer" || mode === "tailscale" ? mode : "unknown";
    const ui = authUiState(authMode, Boolean(token));
    if (ui.clearStoredToken) {
      token = "";
      clearStoredToken();
    }
  }

  async function fetchAuthMode(force) {
    if (authModePromise && !force) {
      return authModePromise;
    }
    const seq = ++authModeSeq;
    const run = (async () => {
      let mode = "unknown";
      try {
        const resp = await fetch("/api/auth", { cache: "no-store" });
        noteHubVersion(resp);
        if (resp.ok) {
          const raw = await resp.text();
          mode = parseAuthMode(raw) || "unknown";
        }
      } catch {
        mode = "unknown";
      }
      if (seq === authModeSeq) {
        applyAuthMode(mode);
      }
      return mode;
    })();
    authModePromise = run;
    run.then(
      () => {
        if (authModePromise === run) {
          authModePromise = null;
        }
      },
      () => {
        if (authModePromise === run) {
          authModePromise = null;
        }
      },
    );
    return run;
  }

  async function showAuthModal(errorMsg) {
    authError = errorMsg || "";
    authVisible = true;
    await tick();
    const ui = authUiState(authMode, Boolean(token));
    if (ui.tokenForm) {
      authTokenInputEl?.focus();
    } else {
      authRetryBtnEl?.focus();
    }
  }

  function hideAuthModal() {
    authVisible = false;
    authError = "";
  }

  function authHeaders(extra) {
    return buildAuthHeaders(authMode, token, extra);
  }

  async function ensureAuthMode() {
    if (authMode === "unknown") {
      await fetchAuthMode();
    }
  }

  async function handleUnauthorized(sentBearer) {
    stopStream();
    const mode = await fetchAuthMode(true);
    const message = authFailureMessage(mode, token, Boolean(sentBearer));
    if (mode === "bearer" && sentBearer) {
      // The hub rejected this token: drop it so the next tab or reload asks
      // for a new one instead of replaying a stale cookie.
      token = "";
      clearStoredToken();
    }
    void showAuthModal(message);
  }

  function discardResponseBody(resp) {
    try {
      if (resp && resp.body && typeof resp.body.cancel === "function") {
        return Promise.resolve(resp.body.cancel()).catch(() => {});
      }
    } catch {
      // Ignore cleanup failures on an already-unusable response body.
    }
    return Promise.resolve();
  }

  async function apiFetch(path, options) {
    const opts = Object.assign({}, options || {});
    opts.headers = authHeaders(opts.headers);
    const sentBearer = sentBearerAuth(authMode, token);
    const resp = await fetch(path, opts);
    noteHubVersion(resp);
    if (resp.status === 401) {
      await discardResponseBody(resp);
      await handleUnauthorized(sentBearer);
      throw new Error("unauthorized");
    }
    return resp;
  }

  const refreshController = createSessionRefreshController(
    async () => {
      const resp = await apiFetch("/api/sessions");
      if (!resp.ok) {
        throw new Error("HTTP " + resp.status);
      }
      const list = await resp.json();
      return Array.isArray(list) ? list : [];
    },
    (list) => {
      hideAuthModal();
      sessionsLoaded = true;
      // The hub answers again, so the load failure the outage reported is no
      // longer true: only that toast goes, never one about a send or reply.
      if (toastCause === "sessions") {
        showToast("");
      }
      // The server sorts by last-seen, which moves with every event; keep the
      // order already shown so a refresh alone never reorders the sidebar.
      sessions = mergeSessionOrder(sessions, list);
      syncSelectedSession();
    },
    (err) => {
      if (err.message !== "unauthorized" && !browserOffline()) {
        showToast("Failed to load sessions: " + err.message, "sessions");
      }
    },
  );

  async function refreshSessions() {
    await ensureAuthMode();
    await refreshController.refresh();
  }

  async function pollSessions() {
    if (browserOffline()) {
      return;
    }
    if (authVisible) {
      return;
    }
    await refreshSessions();
  }

  function sleepAbortable(ms, signal) {
    return new Promise((resolve) => {
      if (signal.aborted) {
        resolve();
        return;
      }
      let timer = null;
      const onAbort = () => {
        if (timer !== null) {
          clearTimeout(timer);
        }
        resolve();
      };
      timer = setTimeout(() => {
        signal.removeEventListener("abort", onAbort);
        resolve();
      }, ms);
      signal.addEventListener("abort", onAbort, { once: true });
    });
  }

  function renderAskCard(ev) {
    addItem({
      type: "ask",
      requestId: ev.request_id,
      question: ev.question || "",
      options: Array.isArray(ev.options) ? ev.options : [],
      status: "",
      pending: false,
      outcome: null,
    });
  }

  // The ask card a question is drawn by, if it has one: the card names the
  // request id it was opened for, and the queue view answers by that same id.
  function askCardFor(requestId, itemId) {
    if (itemId) {
      return transcriptItems.find((candidate) => candidate.id === itemId);
    }
    return transcriptItems.find(
      (candidate) =>
        candidate.type === "ask" && candidate.requestId === requestId,
    );
  }

  async function submitAskReply(requestId, optionIdx, chatAboutIt, itemId) {
    const hubSessionId = selectedHubSessionId;
    if (!hubSessionId) return;
    if (isChildSession(getSelectedSession())) {
      showToast("Sub-agent transcripts are view only; reply not sent.");
      return;
    }
    // One reply per question from this page: while the first is on its way, and
    // after it landed but before the node's next `ask_queue` drops the entry, a
    // second click would post a duplicate the node refuses.
    if (repliedRequests[requestId] === true) {
      return;
    }
    let item = askCardFor(requestId, itemId);
    // The queue view draws a question that may have no card on the page, so a
    // reply marks the request itself as well as its card. The mark stays until
    // the entry leaves the queue (`setOpenAsks`) or the reply fails.
    repliedRequests[requestId] = true;
    if (item) {
      item.pending = true;
      item.status = "Sending reply…";
    }
    try {
      const resp = await apiFetch(
        "/api/sessions/" + encodeURIComponent(hubSessionId) + "/ask/" + encodeURIComponent(requestId),
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ option: optionIdx, chat_about_it: chatAboutIt }),
        },
      );
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok || data.ok === false) {
        throw new Error(data.error || "HTTP " + resp.status);
      }
      item = askCardFor(requestId, itemId);
      if (item) {
        const dismissed = optionIdx === null && !chatAboutIt;
        const optionText =
          !dismissed && !chatAboutIt && Number.isInteger(optionIdx)
            ? String(item.options?.[optionIdx] ?? "")
            : "Chat about it";
        item.outcome = "here";
        item.status = dismissed ? "Dismissed" : askOutcomeLabel("here", optionText);
        item.pending = false;
      }
      applyAskReplyResult(sessions, hubSessionId, true);
    } catch (err) {
      // The question is still open: a failed reply releases the mark so the
      // user can try again.
      delete repliedRequests[requestId];
      if (err.message !== "unauthorized") {
        item = askCardFor(requestId, itemId);
        if (item) {
          // A failed reply opens the card again: the question was never
          // answered, whatever the state said while the reply was in flight.
          item.outcome = null;
          item.status = "Failed: " + err.message;
          item.pending = false;
        } else {
          // A question drawn only by the queue view has no card to say so.
          showToast("Failed: " + err.message);
        }
        // Settle again: the question the reply named is still in the queue, so
        // its card stays open, and any that left closes. Only while this page
        // still shows the session the reply went to — after a switch the cards
        // belong to another session, whose own stream settles them.
        if (selectedHubSessionId === hubSessionId) {
          const sess = getSelectedSession();
          if (sess) {
            settleAskCards(transcriptItems, openAskIds, sess.run_state);
          }
        }
      }
    }
  }

  // A render item by its id: a row of its own, or a member of an activity
  // section. Read back through `transcriptItems` so it is the reactive proxy
  // the template draws, never the plain object a patch carried.
  function findItem(itemId) {
    if (!itemId) return null;
    for (let index = transcriptItems.length - 1; index >= 0; index -= 1) {
      const item = transcriptItems[index];
      if (item.id === itemId) {
        return item;
      }
      if (item.type === "activity") {
        const member = item.members.find((candidate) => candidate.id === itemId);
        if (member) {
          return member;
        }
      }
    }
    return null;
  }

  // Take a render item out of the transcript by id.
  function dropItem(item) {
    const at = transcriptItems.findIndex((candidate) => candidate.id === item.id);
    if (at !== -1) {
      transcriptItems.splice(at, 1);
    }
  }

  // The page's streaming item: the render item whose markdown is still growing,
  // or null. The core's patch names the entry; `createTranscriptItems` hands
  // over its item.
  function setStreamingItem(item) {
    if (streamingItem) {
      streamingItem.streaming = false;
    }
    streamingItem = item;
    if (item) {
      item.streaming = true;
    }
  }

  // A core entry for a prompt this page already drew: that drawn item is the
  // entry's item, so the send's command note and one item are kept.
  function bindEntryItem(index, itemId) {
    if (index === undefined) {
      return;
    }
    const item = findItem(itemId);
    if (!item) {
      return;
    }
    item.entryIndex = index;
    entryItems.set(index, { itemId, sectionHead: null });
  }

  function addUserEntryItem(index, text) {
    const sent = sentPrompts.find(
      (entry) =>
        !entry.echoed &&
        entry.text === text &&
        entry.hubSessionId === selectedHubSessionId,
    );
    if (sent) {
      sent.echoed = true;
      drawSentPrompt(sent, index);
      return;
    }
    const item = addUserItem({ text, entryIndex: index }, true);
    entryItems.set(index, { itemId: item.id, sectionHead: null });
  }

  // The core's activity section item is the reader's to fold: the section's
  // members and its summary are the core's, whether it is listed is this page's.
  function toggleActivitySection(head) {
    const item = coreItems.sectionItem(head);
    if (item) {
      item.listed = !item.listed;
    }
  }

  // One transcript event, folded by the shared core: what the core pushed and
  // patched becomes (or updates) the render items its entries own.
  function applyTranscriptEvent(ev, envelope) {
    if (transcriptCoreStatus.state === "failed") {
      // No core, no transcript: the banner says why.
      return;
    }
    if (!coreTranscript) {
      pendingCoreEvents.push({ event: ev, envelope });
      return;
    }
    let patch;
    try {
      patch = coreTranscript.applyHubEvent(ev, envelope);
    } catch (err) {
      // The core refused the event, so the transcript cannot be folded. That is
      // shown, never papered over with a partial transcript.
      markTranscriptCoreFailed(
        "The shared transcript core refused a stream event: " +
          (err && err.message ? err.message : String(err)),
      );
      console.error("hrdr hub: shared transcript core refused an event", err);
      return;
    }
    if (!patch) {
      return;
    }
    applyTranscriptPatch(patch);
  }

  function flushPendingCoreEvents() {
    const pending = pendingCoreEvents.take();
    for (const item of pending) {
      applyTranscriptEvent(item.event, item.envelope);
    }
  }

  function applyTranscriptPatch(patch) {
    const ops = patch.entry_ops || [];
    coreItems.apply(patch);
    if (ops.some((op) => op.op !== "push")) {
      newBelow.note(stickToBottom);
    }
  }

  function renderHubEvent(ev, envelope) {
    if (!ev || typeof ev !== "object") return;

    switch (ev.kind) {
      case "turn_start": {
        turnStartCount += 1;
        // This turn's output streams here, so a note under the prompt it
        // belongs to would now be false.
        clearCommandNoteForTurn(transcriptItems);
        coreItems.setStreamingEntry(null);
        failedTurn = "";
        turnErrorShown = false;
        addItem({ type: "turn-divider", text: "Turn started" });
        const sess = getSelectedSession();
        // Every list response requested before this event may already be on
        // its way with a stale run state; drop it whether the state moved or
        // not.
        refreshController.invalidate();
        if (sess && applySessionEvent(sess, ev)) {
          syncSelectedSession();
        }
        if (sess) {
          settleAskCards(transcriptItems, openAskIds, sess.run_state);
        }
        break;
      }
      case "status_update": {
        const sess = getSelectedSession();
        const changed = sess ? applySessionEvent(sess, ev) : false;
        refreshController.invalidate();
        if (changed) {
          syncSelectedSession();
        }
        if (sess) {
          settleAskCards(transcriptItems, openAskIds, sess.run_state);
        }
        failedTurn = failedTurnNote(ev);
        // The queue the session states: what is drawn under the transcript
        // until its turn drains it, or a cancel discards it.
        setQueuedPrompts(queuedPromptsFrom(ev));
        if (ev.detail && !failedTurn) {
          addItem({
            type: "notice",
            text: "Status (" + String(ev.run_state || "") + "): " + String(ev.detail),
          });
        }
        void refreshSessions();
        break;
      }
      case "ask_prompt": {
        coreItems.setStreamingEntry(null);
        const sess = getSelectedSession();
        refreshController.invalidate();
        if (sess && applySessionEvent(sess, ev)) {
          syncSelectedSession();
        }
        renderAskCard(ev);
        if (sess) {
          settleAskCards(transcriptItems, openAskIds, sess.run_state);
        }
        break;
      }
      case "ask_queue": {
        // The session's open queue, stated whole: the queue view draws it and
        // the cards settle against its request ids, so a question whose turn
        // has ended is still open and answerable.
        const open = setOpenAsks(ev);
        const sess = getSelectedSession();
        if (sess) {
          settleAskCards(transcriptItems, open, sess.run_state);
        }
        break;
      }
      case "turn_end": {
        coreItems.setStreamingEntry(null);
        // A prompt sent before this turn began had its echo before the
        // TurnEnd if it had one at all, so a drawn claim still open is a send
        // whose prompt never echoed (`!cmd`, `/name`, a blocked hook, a
        // cancelled queue): the same text sent later is a prompt of its own.
        sentPrompts = sentPrompts.filter(
          (sent) => !sent.drawn || sent.turnStartsBefore >= turnStartCount,
        );
        if (ev.error && !turnErrorShown) {
          // No notice showed this turn's error, so the turn_end is its only
          // report; a replay of it after a reconnect finds the memory set.
          addItem({ type: "error", text: "Turn error: " + String(ev.error) });
          turnErrorShown = true;
        }
        const sess = getSelectedSession();
        refreshController.invalidate();
        if (sess && applySessionEvent(sess, ev)) {
          syncSelectedSession();
        }
        if (sess) {
          settleAskCards(transcriptItems, openAskIds, sess.run_state);
        }
        break;
      }
      case "usage": {
        // One readout for the whole session, kept current: the status strip
        // replaces its text instead of the transcript gaining an item a round.
        const parts = [
          "in: " + String(ev.prompt_tokens || 0),
          "out: " + String(ev.completion_tokens || 0),
        ];
        if (typeof ev.cost_usd === "number") {
          parts.push("turn: $" + ev.cost_usd.toFixed(4));
        }
        if (typeof ev.session_cost_usd === "number") {
          parts.push("session: $" + ev.session_cost_usd.toFixed(4));
        }
        usageText = parts.join(" · ");
        break;
      }
      default: {
        // Every other hub event is a canonical transcript record: the shared
        // core folds it.
        applyTranscriptEvent(ev, envelope);
        break;
      }
    }

    scheduleStickToBottom();
  }

  async function readSseStream(body, isCurrent, onData) {
    const reader = body.getReader();
    const parser = createSseParser((sse) => {
      if (!isCurrent()) {
        return;
      }
      if (sse.event === "hrdr-control") {
        const control = applyStreamControl(sse.data, streamCursor);
        if (control) {
          if (control.type === "reset") {
            // A `Reset` is a transcript boundary, the one a session switch draws
            // (docs/hub.md#stream-replay): the cursor no longer applies and the
            // hub replays its whole ring, so the transcript folded from the old
            // stream goes and the replay is folded again from the core — a
            // replayed question, answer or error card is then drawn once. The
            // notices already on the page went with it, and the replayed status
            // states the failed-turn note and the queue again.
            resetTranscriptState();
          }
          addItem({ type: "notice", text: control.message });
          scheduleStickToBottom();
          if (onData) {
            onData();
          }
        }
        return;
      }
      if (sse.event !== "message") {
        return;
      }
      if (applyStreamEnvelope(sse.data, streamCursor, renderHubEvent, sse.id)) {
        if (onData) {
          onData();
        }
      }
    });
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (!isCurrent()) {
          try {
            await reader.cancel();
          } catch {
            // Reader cancellation is best-effort after an abort.
          }
          break;
        }
        if (done) {
          parser.finish();
          break;
        }
        parser.push(value);
      }
    } finally {
      try {
        await reader.cancel();
      } catch {
        // Reader cancellation is best-effort.
      }
      try {
        reader.releaseLock();
      } catch {
        // The reader may already be released.
      }
      try {
        if (body && typeof body.cancel === "function") {
          await body.cancel();
        }
      } catch {
        // Stream cancellation is best-effort.
      }
    }
  }

  async function runStreamLoop(hubSessionId, generation, controller) {
    const isCurrent = () =>
      generation === streamGeneration &&
      streamAbort === controller &&
      !controller.signal.aborted;
    let retryAttempt = 0;

    try {
      while (isCurrent()) {
        setStreamBadge(retryAttempt > 0 ? "Reconnecting…" : "Connecting…", false);
        let liveStartedAt = 0;
        let receivedData = false;
        try {
          const sentBearer = sentBearerAuth(authMode, token);
          const resp = await fetch(
            "/api/sessions/" + encodeURIComponent(hubSessionId) + "/stream",
            {
              method: "GET",
              headers: buildStreamHeaders(
                authHeaders({ Accept: "text/event-stream" }),
                streamCursor.lastEventId,
              ),
              signal: controller.signal,
              cache: "no-store",
            },
          );
          noteHubVersion(resp);
          if (!isCurrent()) {
            await discardResponseBody(resp);
            return;
          }
          if (!resp.ok || !resp.body) {
            await discardResponseBody(resp);
            const action = streamHttpAction(resp.status);
            if (action === "unauthorized") {
              await handleUnauthorized(sentBearer);
              return;
            }
            if (action === "gone") {
              haltStream(hubSessionId);
              showToast("Session no longer exists on the hub.");
              await refreshSessions();
              return;
            }
            if (action === "fatal") {
              haltStream(hubSessionId);
              showToast("Stream failed: HTTP " + resp.status);
              return;
            }
            throw new Error("HTTP " + resp.status);
          }
          liveStartedAt = Date.now();
          setStreamBadge("Live", true);
          await readSseStream(resp.body, isCurrent, () => {
            receivedData = true;
          });
          if (!isCurrent()) {
            return;
          }
          setStreamBadge("Reconnecting…", false);
        } catch (err) {
          if (!isCurrent()) {
            return;
          }
          if (err && err.name === "AbortError") {
            return;
          }
          setStreamBadge("Reconnecting…", false);
        }
        if (!isCurrent()) {
          return;
        }
        const stable =
          receivedData ||
          (liveStartedAt > 0 && Date.now() - liveStartedAt >= STREAM_STABLE_LIVE_MS);
        const retry = nextRetryState(retryAttempt, stable);
        retryAttempt = retry.next_attempt;
        await sleepAbortable(retry.delay_ms, controller.signal);
      }
    } finally {
      if (streamAbort === controller) {
        streamAbort = null;
      }
    }
  }

  function startStream(hubSessionId) {
    stopStream();
    const generation = streamGeneration;
    const controller = new AbortController();
    streamAbort = controller;
    void runStreamLoop(hubSessionId, generation, controller);
  }

  function syncSelectedSession() {
    const plan = planSelection(
      sessions,
      selectedHubSessionId,
      Boolean(streamAbort),
      haltedHubSessionId,
    );
    if (plan.changed) {
      stopStream();
      clearStreamHalt();
      changeSelectedSession(plan.selectedId);
      resetTranscript();
    }
    if (plan.action === "clear") {
      stopStream();
      clearStreamHalt();
      setStreamBadge("Disconnected", false);
      selectedHubSessionId = null;
      resetTranscript();
      showToast("");
      setTranscriptNotice(
        "no-session",
        "No session selected. Pick one under Sessions, or run /remote-control on in an hrdr session to connect one.",
      );
    } else if (plan.action === "offline") {
      stopStream();
      setStreamBadge("Offline", false);
      setTranscriptNotice(
        "offline",
        "Session is offline. The transcript is preserved and the stream will resume when the session reconnects.",
      );
    } else if (plan.action === "halted") {
      stopStream();
      setStreamBadge("Disconnected", false);
      setTranscriptNotice(
        "halted",
        "Stream stopped after a non-recoverable error. Select the session or refresh to reconnect.",
      );
    } else if (plan.action === "start") {
      hideTranscriptNotice();
      if (browserOffline()) {
        stopStream();
        setStreamBadge("Offline", false);
        setTranscriptNotice("offline", BROWSER_OFFLINE_NOTICE);
      } else {
        startStream(plan.selectedId);
      }
    } else if (plan.action === "keep") {
      hideTranscriptNotice();
    }
    // The list says nothing about the open queue — the stream states that — so
    // this settles against the queue already known and only words a close with
    // the run state the list reports. An offline or halted stream knows nothing
    // about the session's state, so an empty one leaves a close as "No longer
    // open".
    const settleState =
      plan.action === "offline" || plan.action === "halted"
        ? ""
        : plan.session
          ? plan.session.run_state
          : "";
    settleAskCards(transcriptItems, openAskIds, settleState);
  }

  function selectSession(hubSessionId) {
    clearStreamHalt();
    if (selectedHubSessionId === hubSessionId) {
      syncSelectedSession();
      return;
    }
    stopStream();
    changeSelectedSession(hubSessionId);
    // A claim on an undrawn send belongs to the session it was sent to: the
    // session being left can never replay its echo onto this stream.
    sentPrompts = sentPrompts.filter((sent) => sent.hubSessionId === hubSessionId);
    showToast("");
    resetTranscript();
    syncSelectedSession();
  }

  function handleSelectSession(hubSessionId) {
    selectSession(hubSessionId);
    closeDrawer();
  }

  async function sendPrompt() {
    // Only the Send button is disabled while a send is in flight; Ctrl+Enter
    // goes straight here, so a second press during one send must not send again.
    if (sending) return;
    const hubSessionId = selectedHubSessionId;
    // The box's text as it is now, untrimmed: what is sent is its trim, but
    // what the box must keep if the user types on while the send is in flight.
    const rawPrompt = prompt;
    const sentRevision = promptRevision;
    const text = rawPrompt.trim();
    if (!hubSessionId || !text) return;
    const sess = getSelectedSession();
    if (isChildSession(sess)) {
      showToast("Sub-agent transcripts are view only; prompt not sent.");
      return;
    }
    if (!sess || !isSessionOnline(sess)) {
      showToast("Session is offline; prompt not sent.");
      return;
    }
    // Ctrl+Enter reaches here with Send off, so an offline browser is refused
    // here too rather than as a failed POST.
    if (browserOffline()) {
      showToast("This browser is offline; prompt not sent.");
      return;
    }

    showToast("");
    sending = true;
    // This prompt's own `user` item, drawn the moment it is sent rather than
    // when the hub answers: the core's `user` entry for its `user_message` echo
    // binds to this item, and a prompt the session queues behind its running
    // turn is drawn as its queued item instead (`setQueuedPrompts`).
    const sent = {
      text,
      hubSessionId,
      turnStartsBefore: turnStartCount,
      inFlight: true,
      drawn: false,
      queuedItemId: undefined,
    };
    sentPrompts.push(sent);
    // Sending a prompt goes to the bottom, so the mark below never fires for it.
    stickToBottom = true;
    drawSentPrompt(sent);
    scheduleStickToBottom();

    try {
      const resp = await apiFetch(
        "/api/sessions/" + encodeURIComponent(hubSessionId) + "/prompt",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ text }),
        },
      );
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok || data.ok === false) {
        throw new Error(data.error || "HTTP " + resp.status);
      }
      // The sent session's draft is cleared only while its revision is the
      // one that was sent: the user may have typed on — even the same text
      // again — or switched away with newer text while this send was in flight.
      if (draftRevisionFor(hubSessionId) === sentRevision) {
        draftStore.clear(hubSessionId);
        draftRevisions.delete(hubSessionId);
      }
      if (selectedHubSessionId === hubSessionId) {
        // Clear the box only when the user has not edited since the send
        // started; text typed while the send was in flight stays, including
        // the same text re-typed.
        if (promptRevision === sentRevision) {
          prompt = "";
        }
        // The transcript belongs to the session that was sent to; a switch
        // mid-send must not drop the text into another conversation. The item
        // is already on the page from the send, so this draws only a prompt a
        // queued item still stands in for; a command's note belongs to the
        // newest prompt alone, and only while no turn has started for it.
        drawSentPrompt(sent);
        scheduleStickToBottom();
      }
      void refreshSessions();
    } catch (err) {
      // Refused, so no echo of it will come: the row the send drew goes with
      // its claim — and the queued item standing in for it — and the text is a
      // prompt of its own again if it is sent later. An echoed prompt is the
      // transcript's already and stays.
      if (sent.queuedItemId !== undefined) {
        const queued = queuedItems.findIndex(
          (entry) => entry.item.id === sent.queuedItemId,
        );
        if (queued !== -1) {
          dropQueuedEntry(queued);
        }
      }
      if (sent.drawn && !sent.echoed) {
        const item = findItem(sent.itemId);
        if (item) {
          dropItem(item);
        }
      }
      sentPrompts = sentPrompts.filter((entry) => entry !== sent);
      if (err.message !== "unauthorized") {
        showToast("Send failed: " + err.message);
      }
    } finally {
      sent.inFlight = false;
      sending = false;
    }
  }

  async function cancelTurn() {
    const hubSessionId = selectedHubSessionId;
    if (!hubSessionId) return;
    const sess = getSelectedSession();
    if (!sess || !isSessionOnline(sess)) {
      showToast("Session is offline; cancel not sent.");
      return;
    }
    showToast("");
    canceling = true;
    try {
      const resp = await apiFetch(
        "/api/sessions/" + encodeURIComponent(hubSessionId) + "/cancel",
        { method: "POST" },
      );
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok || data.ok === false) {
        throw new Error(data.error || "HTTP " + resp.status);
      }
      void refreshSessions();
    } catch (err) {
      if (err.message !== "unauthorized") {
        showToast("Cancel failed: " + err.message);
      }
    } finally {
      canceling = false;
    }
  }

  function handleComposerSubmit(event) {
    event.preventDefault();
    void sendPrompt();
  }

  function handlePromptKeydown(event) {
    const input = promptInputEl;
    const action = promptKeydownAction(event, {
      desktop: hasDesktopKeyboard(),
      value: prompt,
      selectionStart: input ? input.selectionStart : prompt.length,
      selectionEnd: input ? input.selectionEnd : prompt.length,
    });
    if (action.action === "submit") {
      event.preventDefault();
      void sendPrompt();
      return;
    }
    if (action.action === "newline") {
      // The browser cannot produce these newlines itself: Alt+Enter inserts
      // nothing, and the `\`+Enter escape has a backslash to strip. Write the
      // draft and caret here, bumping the edit revision like a typed edit.
      event.preventDefault();
      prompt = action.value;
      draftRevision += 1;
      promptRevision = draftRevision;
      const caret = action.caret;
      void tick().then(() => {
        if (input && promptInputEl === input) {
          input.setSelectionRange(caret, caret);
        }
      });
    }
  }

  function handleRefresh() {
    clearStreamHalt();
    void refreshSessions();
  }

  function handleSignout() {
    const ui = authUiState(authMode, Boolean(token));
    if (ui.kind !== "bearer") return;
    token = "";
    clearStoredToken();
    clearStreamHalt();
    stopStream();
    selectedHubSessionId = null;
    draftStore.reset();
    draftRevisions.clear();
    prompt = "";
    promptRevision = 0;
    refreshController.invalidate();
    sessions = [];
    sessionsLoaded = true;
    resetTranscript();
    void refreshSessions();
  }

  async function handleAuthRetry() {
    await fetchAuthMode(true);
    if (authMode === "bearer") {
      await showAuthModal("");
      return;
    }
    await refreshSessions();
  }

  async function handleAuthSubmit(event) {
    event.preventDefault();
    if (authMode !== "bearer") return;
    const tok = authTokenInput.trim();
    if (!tok) return;
    token = tok;
    writeStoredToken(tok);
    clearStreamHalt();
    authTokenInput = "";
    await refreshSessions();
    // A deep link can name an offline session, which `refreshSessions` already
    // left without a stream; only an online one is started here.
    const selected = getSelectedSession();
    if (selected && isSessionOnline(selected) && !streamAbort) {
      startStream(selected.hub_session_id);
    }
  }

  function handleOffline() {
    browserOnline = false;
    stopStream();
    setStreamBadge("Offline", false);
    setTranscriptNotice("offline", BROWSER_OFFLINE_NOTICE);
  }

  function handleOnline() {
    browserOnline = true;
    void refreshSessions();
  }

  async function boot() {
    await fetchAuthMode();
    if (disposed) return;
    pollTimer = window.setInterval(() => {
      void pollSessions();
    }, POLL_MS);
    await refreshSessions();
  }

  onMount(() => {
    disposed = false;
    if ("serviceWorker" in navigator) {
      navigator.serviceWorker
        .register("/sw.js", { scope: "/", updateViaCache: "none" })
        .then((registration) => {
          serviceWorkerRegistration = registration;
        })
        .catch((err) => {
          console.warn("hrdr hub service worker registration failed", err);
        });
    }
    void boot();
    syncVisualViewport();
    updateTranscriptMetrics();
    detachTranscriptGestures = attachTranscriptGestures();
    window.addEventListener("popstate", handlePopState);
    const visualViewport = window.visualViewport;
    if (visualViewport) {
      visualViewport.addEventListener("resize", handleViewportResize);
      visualViewport.addEventListener("scroll", handleVisualViewportScroll);
    }
    if (typeof ResizeObserver === "function" && transcriptEl) {
      transcriptResizeObserver = new ResizeObserver(() => {
        handleViewportResize();
      });
      transcriptResizeObserver.observe(transcriptEl);
    }
    if (typeof ResizeObserver === "function" && topbarEl) {
      topbarResizeObserver = new ResizeObserver(() => {
        syncDrawerTop();
      });
      topbarResizeObserver.observe(topbarEl);
    }
    return () => {
      disposed = true;
      stopStream();
      if (coreTranscript) {
        coreTranscript.free();
        coreTranscript = null;
      }
      clearUserGesture();
      clearPendingAnchor();
      programmaticScrollTop = null;
      if (detachTranscriptGestures) {
        detachTranscriptGestures();
        detachTranscriptGestures = null;
      }
      window.removeEventListener("popstate", handlePopState);
      if (visualViewport) {
        visualViewport.removeEventListener("resize", handleViewportResize);
        visualViewport.removeEventListener("scroll", handleVisualViewportScroll);
      }
      if (transcriptResizeObserver) {
        transcriptResizeObserver.disconnect();
        transcriptResizeObserver = null;
      }
      if (topbarResizeObserver) {
        topbarResizeObserver.disconnect();
        topbarResizeObserver = null;
      }
      if (pollTimer !== null) {
        window.clearInterval(pollTimer);
        pollTimer = null;
      }
    };
  });
</script>

<svelte:window
  onoffline={handleOffline}
  ononline={handleOnline}
  onresize={handleViewportResize}
  onkeydown={handleWindowKeydown}
/>

<div class="app" data-transcript-core={transcriptCoreStatus.state}>
  <div
    id="drawer-backdrop"
    class={["drawer-backdrop", { open: drawerOpen }]}
    role="presentation"
    onclick={closeDrawer}
  ></div>

  <aside id="sidebar" class={["sidebar", { open: drawerOpen }]} aria-label="Sessions">
    <div class="sidebar-header">
      <div class="brand">
        <span class="brand-dot" aria-hidden="true"></span>
        <span>hrdr hub</span>
      </div>
      <div class="sidebar-actions">
        <button
          id="refresh-btn"
          class="icon-btn"
          type="button"
          title="Refresh sessions"
          onclick={handleRefresh}
        >Refresh</button>
        <button
          id="signout-btn"
          class="icon-btn"
          type="button"
          title="Clear token"
          hidden={!authUi.signout}
          onclick={handleSignout}
        >Sign out</button>
        <button
          id="drawer-close-btn"
          class="icon-btn drawer-close"
          type="button"
          title="Close sessions"
          aria-label="Close sessions"
          bind:this={drawerCloseBtnEl}
          onclick={closeDrawer}
        >Close</button>
      </div>
    </div>
    <div id="session-list" class="session-list" bind:this={sessionListEl}>
      {#if !sessionsLoaded}
        <div class="empty-state">Loading sessions…</div>
      {:else if sessions.length === 0}
        <div class="empty-state">
          No sessions connected yet. Run /remote-control on in any hrdr session.
        </div>
      {:else}
        {#each sessionGroups as group (group.key)}
          <div class="machine-group">
            <div class="machine-header">
              <span title={group.title}>{group.label}</span>
              <span class="machine-badge">{group.sessions.length}</span>
            </div>
            {#each group.sessions as sess (sess.hub_session_id)}
              <button
                type="button"
                data-session-id={sess.hub_session_id}
                class={["session-item", { active: sess.hub_session_id === selectedHubSessionId }]}
                onclick={() => handleSelectSession(sess.hub_session_id)}
              >
                <div class="session-row-top">
                  <span class={"status-dot " + statusClass(sess.run_state)}></span>
                  <span class="session-name">{sessionLabel(sess)}</span>
                  <span class="session-state-pill">{sess.run_state}</span>
                </div>
                <div class="session-meta">{sessionMeta(sess, sessions, group)}</div>
                <div class="session-cwd">{sess.cwd || ""}</div>
              </button>
              {#each sessionChildren(sessions, sess.hub_session_id) as child (child.hub_session_id)}
                <button
                  type="button"
                  data-session-id={child.hub_session_id}
                  class={[
                    "session-item",
                    "session-child",
                    {
                      active: child.hub_session_id === selectedHubSessionId,
                    },
                  ]}
                  onclick={() => handleSelectSession(child.hub_session_id)}
                >
                  <div class="session-row-top">
                    <span class={"status-dot " + statusClass(child.run_state)}></span>
                    <span class="session-name">{sessionLabel(child)}</span>
                    <span class="session-state-pill">{child.run_state}</span>
                  </div>
                  <div class="session-meta">{formatModel(child)}</div>
                </button>
              {/each}
            {/each}
          </div>
        {/each}
      {/if}
    </div>
  </aside>

  <main class="main">
    {#if hubVersion.updateAvailable}
      <div id="hub-update-banner" class="hub-update-banner" role="status">
        <span class="hub-update-text">{hubUpdateText}</span>
        <button
          id="hub-update-reload"
          class="btn btn-primary"
          type="button"
          onclick={handleHubReload}>Reload</button
        >
      </div>
    {/if}
    <header class="topbar" bind:this={topbarEl}>
      <div class="topbar-left">
        <button
          id="menu-btn"
          class="menu-btn"
          type="button"
          aria-controls="sidebar"
          aria-expanded={drawerOpen}
          aria-label={waitingCount > 0
            ? "Toggle sessions, " + waitingAnnouncement(waitingCount)
            : "Toggle sessions"}
          bind:this={menuBtnEl}
          onclick={toggleDrawer}
        >Sessions
          {#if waitingCount > 0}
            <span class="wait-badge" aria-hidden="true">{waitingCount}</span>
          {/if}
        </button>
        <div class="active-info">
          <div class="active-title-row">
            <span
              id="active-dot"
              class={"status-dot " + statusClass(selectedSession?.run_state)}
              hidden={!selectedSession}
            ></span>
            <span
              id="active-title"
              class="active-title"
              title={selectedSession?.node_fingerprint || ""}
            >{selectedSession
                ? sessionLabel(selectedSession) +
                  (selectedIsChild ? " · sub-agent" : "") +
                  " · " +
                  machineGroupLabel(selectedSession, sessions)
                : "Select a session"}</span>
          </div>
          <div id="active-sub" class="active-sub">{selectedSession
              ? formatModel(selectedSession) +
                " · " +
                (selectedSession.cwd || "") +
                " · " +
                selectedSession.run_state
              : "No session selected"}</div>
          <!-- Stays in the page: a live region added with its text may not be read. -->
          <div id="failed-turn" class="failed-turn" role="status">{waitingTurn}</div>
        </div>
      </div>
      <div class="topbar-right">
        <span id="stream-badge" class={["stream-badge", { live: streamBadgeLive }]}
          >{streamBadgeText}</span
        >
        <button
          id="cancel-btn"
          class="btn btn-danger"
          type="button"
          hidden={!cancelVisible}
          disabled={canceling}
          title={waitingTurn
            ? "Neither the timer nor a later switch of the model starts the failed turn. Also stops a running !command."
            : undefined}
          onclick={cancelTurn}
        >{waitingTurn ? "Don't retry" : "Cancel"}</button>
      </div>
    </header>

    {#if transcriptCoreStatus.state === "failed"}
      <div id="transcript-core-error" class="transcript-core-error" role="alert">
        {transcriptCoreStatus.error}
      </div>
    {/if}

    {#if subagentSelector}
      <div
        id="subagent-bar"
        class="subagent-bar"
        role="tablist"
        aria-label="Sub-agent transcripts"
      >
        <button
          type="button"
          role="tab"
          data-subagent-id={subagentSelector.main.hub_session_id}
          aria-selected={subagentSelector.main.hub_session_id ===
            selectedHubSessionId}
          class={[
            "subagent-tab",
            {
              active:
                subagentSelector.main.hub_session_id === selectedHubSessionId,
            },
          ]}
          onclick={() => handleSelectSession(subagentSelector.main.hub_session_id)}
        >Main</button>
        {#each subagentSelector.children as child (child.hub_session_id)}
          <button
            type="button"
            role="tab"
            data-subagent-id={child.hub_session_id}
            aria-selected={child.hub_session_id === selectedHubSessionId}
            class={[
              "subagent-tab",
              { active: child.hub_session_id === selectedHubSessionId },
            ]}
            onclick={() => handleSelectSession(child.hub_session_id)}
          >
            <span class={"status-dot " + statusClass(child.run_state)}></span>
            <span class="subagent-tab-label">{sessionLabel(child)}</span>
          </button>
        {/each}
      </div>
    {/if}

    <section
      id="transcript"
      class="transcript"
      role="log"
      aria-live="polite"
      bind:this={transcriptEl}
    >
      {#if showPlaceholder}
        <div class="placeholder">
          <h2>hrdr hub</h2>
          <p>
            Select a connected session from the sidebar to stream live turns, send prompts and answer
            questions.
          </p>
        </div>
      {/if}
      <div
        class="transcript-spacer transcript-spacer-top"
        aria-hidden="true"
        bind:this={topSpacerEl}
      ></div>
      {#each visibleItems as item (item.id)}
        <TranscriptRow
          {item}
          onAskReply={submitAskReply}
          onToggleActivity={toggleActivitySection}
          streaming={item.streaming === true}
          onMeasure={handleItemMeasured}
          {measureEpoch}
        />
      {/each}
      <div
        class="transcript-spacer transcript-spacer-bottom"
        aria-hidden="true"
        bind:this={bottomSpacerEl}
      ></div>
    </section>

    <footer class="composer-wrap">
      <NewMessagesButton visible={newBelow.isVisible()} onJump={jumpToLatest} transcript={transcriptEl} />
      <div id="toast" class={["toast", { visible: toastMessage !== "" }]} role="alert">
        {toastMessage}
      </div>

      <!-- The session's open ask queue: every question still waiting, the way
           the TUI's ask page shows the front of its queue and counts the rest. -->
      <AskQueue
        asks={openAsks ?? []}
        answerable={askQueueBlocked === ""}
        cannotAnswer={askQueueBlocked}
        replied={repliedRequests}
        onAskReply={submitAskReply}
      />

      <form id="composer-form" class="composer" onsubmit={handleComposerSubmit}>
        <textarea
          id="prompt-input"
          placeholder={selectedIsChild
            ? "Sub-agent transcripts are view only."
            : "Send a prompt to this session…"}
          disabled={promptDisabled}
          bind:value={prompt}
          bind:this={promptInputEl}
          oninput={handlePromptInput}
          onkeydown={handlePromptKeydown}
        ></textarea>
        <div class="composer-footer">
          <div class="composer-left">
            <!-- Stays in the page: a live region added with its text may not be read. -->
            <span
              id="composer-hint"
              class={sendOffline ? "offline-hint" : "shortcut-hint"}
              role="status">{sendOffline
                ? "Offline — sending is off until the connection returns."
                : desktopKeyboard
                  ? "Enter to send · Shift/Alt+Enter or \\+Enter for newline"
                  : "Ctrl/Cmd+Enter to send"}</span
            >
          </div>
          <div class="composer-right">
            <button
              id="send-btn"
              class="btn btn-primary"
              type="submit"
              disabled={sendDisabled}
              title={sendOffline
                ? "This browser is offline; reconnect to send."
                : undefined}>Send</button
            >
          </div>
        </div>
      </form>
      <!-- The TUI's bottom status row: the session's usage readout, one strip
           kept current rather than one transcript item per model round. -->
      {#if usageText !== ""}
        <div id="usage-status" class="usage-status">{usageText}</div>
      {/if}
    </footer>
  </main>
</div>

<div
  id="auth-overlay"
  class={["auth-overlay", { visible: authVisible }]}
  role="dialog"
  aria-modal="true"
  aria-labelledby="auth-title"
>
  <form id="auth-form" class="auth-card" onsubmit={handleAuthSubmit}>
    <h1 id="auth-title">{authTitle}</h1>
    <p id="auth-description">{authDescription}</p>
    <div id="auth-token-fields" hidden={!authUi.tokenForm}>
      <input
        id="auth-token-input"
        class="auth-input"
        type="password"
        autocomplete="current-password"
        placeholder="Bearer token"
        required={authUi.tokenForm}
        bind:value={authTokenInput}
        bind:this={authTokenInputEl}
      />
    </div>
    <div id="auth-error" class="auth-error">{authError}</div>
    <button
      id="auth-connect-btn"
      class="btn btn-primary"
      type="submit"
      hidden={!authUi.tokenForm}
    >Connect</button>
    <button
      id="auth-retry-btn"
      class="btn"
      type="button"
      hidden={!authUi.retry}
      onclick={handleAuthRetry}
      bind:this={authRetryBtnEl}
    >Retry</button>
  </form>
</div>
