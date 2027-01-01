// Detecting a newer hub build from the `X-Hrdr-Version` response header, and
// reloading the page onto it. The hub stamps its build identity (semver plus
// build commit) on every HTTP response, so the PWA can compare the identity
// the hub reports against the first one it saw and offer a reload when they
// differ.

// Response header the hub stamps with its build identity.
export const HUB_VERSION_HEADER = "X-Hrdr-Version";

// Longest time the reload waits for the worker refresh — the update check plus
// a new worker's activation — before navigating anyway.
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

// The build identity a response's `Headers` reports, or null when it carries
// none.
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
// the baseline: the first build the hub reported to this tab, which is the
// build it loaded unless the tab booted from the service worker's offline
// shell cache. A later value that differs from the baseline raises
// `updateAvailable`, which stays raised: the tab keeps running the shell it
// loaded until it reloads, and `latest` stays on the last build that differed
// from the baseline so the banner keeps naming it even if a later response
// reports the baseline build again (another hub instance, a reverted deploy).
// Responses without the header, and responses reporting the baseline build,
// leave the state untouched.
export function observeHubVersion(state, raw) {
  const version = normalizeHubVersion(raw);
  if (version === null) {
    return state;
  }
  if (state.baseline === null) {
    return { baseline: version, latest: version, updateAvailable: false };
  }
  if (version === state.baseline) {
    return state;
  }
  return {
    baseline: state.baseline,
    latest: version,
    updateAvailable: true,
  };
}

// Characters of the build commit the banner prints. The header carries the
// whole commit so the build comparison stays exact; the banner shows only this
// many characters so the sentence fits a phone screen.
export const HUB_BANNER_COMMIT_CHARS = 7;

// A build identity as the banner prints it: `<version>+<commit>` with the
// commit cut to its first characters, and a value with no commit suffix left
// exactly as it is.
export function shortBuildVersion(value) {
  const plus = value.indexOf("+");
  if (plus < 0) {
    return value;
  }
  return value.slice(0, plus + 1 + HUB_BANNER_COMMIT_CHARS);
}

// Banner sentence naming the baseline the hub first reported to this tab and
// the newer build it now reports, or "" when no update is available. Both
// builds print short: the version stays whole, only the commit is cut, so two
// builds of one version still read as two different identities.
export function hubUpdateMessage(state) {
  if (!state.updateAvailable) {
    return "";
  }
  return (
    "A new hrdr hub is available (" +
    shortBuildVersion(state.baseline || "unknown") +
    " \u2192 " +
    shortBuildVersion(state.latest || "unknown") +
    "). Reload to load the new app."
  );
}

// Wait until `worker` reaches `activated`, until it turns redundant, or until
// `deadline` passes. Resolves either way: a worker that never activates must
// not keep the tab on the old build.
function waitForActivation(worker, deadline) {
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
    const timer = setTimeout(finish, Math.max(0, deadline - Date.now()));
    worker.addEventListener("statechange", onChange);
  });
}

// Resolve with `promise`, or when `deadline` passes if it has not settled by
// then.
function bounded(promise, deadline) {
  return Promise.race([
    promise,
    new Promise((resolve) => setTimeout(resolve, Math.max(0, deadline - Date.now()))),
  ]);
}

// Ask the service worker to check for a new script and let it activate, both
// bounded by `deadline` so a stalled update check cannot keep the tab waiting.
// The static-shell worker fetches the shell network-first and skips waiting, so
// a reload under the new worker loads the new build's shell and its
// content-hashed assets instead of the ones it precached.
async function refreshServiceWorker(registration, deadline) {
  if (!registration || typeof registration.update !== "function") {
    return;
  }
  await bounded(registration.update(), deadline);
  await waitForActivation(registration.installing, deadline);
}

// Load the hub's new build: refresh the service worker, then navigate to the
// page again. The whole refresh is bounded by `timeoutMs`, and a failed or
// stalled worker refresh still reloads, because the shell fetch revalidates
// against the hub.
export async function reloadForHubUpdate(options = {}) {
  const {
    location = globalThis.location,
    registration = null,
    timeoutMs = HUB_RELOAD_SW_TIMEOUT_MS,
  } = options;
  const deadline = Date.now() + timeoutMs;
  try {
    await refreshServiceWorker(registration, deadline);
  } catch {
    // A worker that cannot update must not block the reload.
  }
  location.reload();
}
