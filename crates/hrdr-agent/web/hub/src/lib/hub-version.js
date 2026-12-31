// Detecting a newer hub build from the `X-Hrdr-Version` response header, and
// reloading the page onto it. The hub stamps its build identity (semver plus
// build commit) on every HTTP response, so a tab that was loaded from one hub
// build sees the identity of the next one on its next API, stream or poll
// response.

// Response header the hub stamps with its build identity.
export const HUB_VERSION_HEADER = "X-Hrdr-Version";

// Longest time the reload waits for a newer service worker to activate before
// navigating anyway.
export const HUB_RELOAD_SW_TIMEOUT_MS = 3000;

// A header value trimmed, or null when the hub sent none (an older hub, a
// non-hub response, or a proxy that stripped it).
export function normalizeHubVersion(raw) {
  if (typeof raw !== "string") {
    return null;
  }
  const trimmed = raw.trim();
  return trimmed === "" ? null : trimmed;
}

// The build identity a fetch `Response` reports, or null when it carries none.
export function readHubVersion(headers) {
  if (!headers || typeof headers.get !== "function") {
    return null;
  }
  return normalizeHubVersion(headers.get(HUB_VERSION_HEADER));
}

// Before the first hub response arrives there is no baseline to compare with.
export function initialHubVersionState() {
  return { baseline: null, latest: null, updateAvailable: false };
}

// Fold one response's header value into the tracker state. The first value is
// the baseline: the build this tab loaded. A later value that differs from it
// raises `updateAvailable`, which stays raised — the tab still runs the
// baseline build until it reloads, and any hub answer other than that build
// means the hub changed underneath it. Responses without the header leave the
// state as it was.
export function observeHubVersion(state, raw) {
  const version = normalizeHubVersion(raw);
  if (version === null) {
    return state;
  }
  if (state.baseline === null) {
    return { baseline: version, latest: version, updateAvailable: false };
  }
  return {
    baseline: state.baseline,
    latest: version,
    updateAvailable: state.updateAvailable || version !== state.baseline,
  };
}

// Banner sentence naming the build this tab loaded and the one the hub now
// reports, or "" when no update is available.
export function hubUpdateMessage(state) {
  if (!state.updateAvailable) {
    return "";
  }
  return (
    "A new hrdr hub is available (" +
    (state.baseline || "unknown") +
    " \u2192 " +
    (state.latest || "unknown") +
    "). Reload to load the new app."
  );
}

// Wait until `worker` reaches `activated`, or until `timeoutMs` passes or the
// worker turns redundant. Resolves either way: a worker that never activates
// must not keep the tab on the old build.
function waitForActivation(worker, timeoutMs) {
  if (!worker || worker.state === "activated") {
    return Promise.resolve();
  }
  if (typeof worker.addEventListener !== "function") {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) {
        return;
      }
      settled = true;
      clearTimeout(timer);
      worker.removeEventListener("statechange", onChange);
      resolve();
    };
    const onChange = () => {
      if (worker.state === "activated" || worker.state === "redundant") {
        finish();
      }
    };
    const timer = setTimeout(finish, timeoutMs);
    worker.addEventListener("statechange", onChange);
  });
}

// Ask the service worker to check for a new script and let it activate. The
// static-shell worker fetches the shell network-first and skips waiting, so a
// reload under the new worker loads the new build's shell and its
// content-hashed assets instead of the ones it precached.
async function refreshServiceWorker(registration, timeoutMs) {
  if (!registration || typeof registration.update !== "function") {
    return;
  }
  await registration.update();
  await waitForActivation(registration.installing, timeoutMs);
}

// Load the hub's new build: refresh the service worker, then navigate to the
// page again. A failed or slow worker update still reloads, because the shell
// fetch revalidates against the hub.
export async function reloadForHubUpdate(options = {}) {
  const {
    location = globalThis.location,
    registration = null,
    timeoutMs = HUB_RELOAD_SW_TIMEOUT_MS,
  } = options;
  try {
    await refreshServiceWorker(registration, timeoutMs);
  } catch {
    // A worker that cannot update must not block the reload.
  }
  location.reload();
}
