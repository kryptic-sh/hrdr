import { describe, expect, it } from "vitest";
import {
  HUB_VERSION_HEADER,
  hubUpdateMessage,
  initialHubVersionState,
  normalizeHubVersion,
  observeHubVersion,
  readHubVersion,
  reloadForHubUpdate,
  shortBuildVersion,
} from "../src/lib/hub-version.js";

function headersWith(value) {
  return {
    get(name) {
      return name.toLowerCase() === HUB_VERSION_HEADER.toLowerCase() ? value : null;
    },
  };
}

function makeWorker(state = "installing") {
  const listeners = new Set();
  return {
    state,
    addEventListener(type, handler) {
      if (type === "statechange") {
        listeners.add(handler);
      }
    },
    removeEventListener(type, handler) {
      if (type === "statechange") {
        listeners.delete(handler);
      }
    },
    activate() {
      this.state = "activated";
      for (const handler of Array.from(listeners)) {
        handler();
      }
    },
    listenerCount() {
      return listeners.size;
    },
  };
}

describe("hub build version tracking", () => {
  it("reads a trimmed header value and treats a missing or blank header as absent", () => {
    expect(normalizeHubVersion(" 0.39.0+abc1234 ")).toBe("0.39.0+abc1234");
    expect(normalizeHubVersion("")).toBeNull();
    expect(normalizeHubVersion("   ")).toBeNull();
    expect(normalizeHubVersion(null)).toBeNull();
    expect(normalizeHubVersion(undefined)).toBeNull();

    expect(readHubVersion(headersWith("0.39.0+abc1234"))).toBe("0.39.0+abc1234");
    expect(readHubVersion(headersWith(null))).toBeNull();
    expect(readHubVersion({})).toBeNull();
    expect(readHubVersion(null)).toBeNull();
    expect(readHubVersion(undefined)).toBeNull();
  });

  it("takes the first reported build as the baseline and keeps it stable", () => {
    let state = initialHubVersionState();
    expect(hubUpdateMessage(state)).toBe("");

    state = observeHubVersion(state, "0.39.0+aaaaaaa");
    expect(state).toEqual({
      baseline: "0.39.0+aaaaaaa",
      latest: "0.39.0+aaaaaaa",
      updateAvailable: false,
    });
    expect(hubUpdateMessage(state)).toBe("");

    // The same build on later responses changes nothing.
    const same = observeHubVersion(state, " 0.39.0+aaaaaaa ");
    expect(same).toEqual(state);
    expect(same.updateAvailable).toBe(false);
    expect(hubUpdateMessage(same)).toBe("");
  });

  it("raises the banner when a later response reports a different build, and keeps it raised", () => {
    let state = observeHubVersion(initialHubVersionState(), "0.39.0+aaaaaaa");
    state = observeHubVersion(state, "0.40.0+bbbbbbb");
    expect(state).toEqual({
      baseline: "0.39.0+aaaaaaa",
      latest: "0.40.0+bbbbbbb",
      updateAvailable: true,
    });
    expect(hubUpdateMessage(state)).toBe(
      "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );

    // A rebuild of the same version is still a different build.
    const rebuilt = observeHubVersion(
      observeHubVersion(initialHubVersionState(), "0.39.0+aaaaaaa"),
      "0.39.0+ccccccc",
    );
    expect(rebuilt.updateAvailable).toBe(true);
    expect(rebuilt.latest).toBe("0.39.0+ccccccc");

    // Responses without the header leave the state alone.
    expect(observeHubVersion(state, null)).toEqual(state);
    expect(observeHubVersion(state, "")).toEqual(state);

    // A later answer from the baseline build does not lower a raised banner or
    // replace the newer build it names: this tab still runs what it loaded.
    const backToBaseline = observeHubVersion(state, "0.39.0+aaaaaaa");
    expect(backToBaseline).toBe(state);
    expect(backToBaseline.updateAvailable).toBe(true);
    expect(backToBaseline.latest).toBe("0.40.0+bbbbbbb");
    expect(hubUpdateMessage(backToBaseline)).toBe(
      "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );

    // A still newer build moves `latest` along.
    const moved = observeHubVersion(backToBaseline, "0.41.0+ddddddd");
    expect(moved).toEqual({
      baseline: "0.39.0+aaaaaaa",
      latest: "0.41.0+ddddddd",
      updateAvailable: true,
    });
    expect(hubUpdateMessage(moved)).toBe(
      "A new hrdr hub is available (0.39.0+aaaaaaa \u2192 0.41.0+ddddddd). Reload to load the new app.",
    );
  });

  it("shortens a build commit to the banner's short form and keeps a bare version", () => {
    expect(shortBuildVersion("0.40.0+" + "a".repeat(40))).toBe("0.40.0+aaaaaaa");
    expect(shortBuildVersion("0.40.0+abc1234")).toBe("0.40.0+abc1234");
    expect(shortBuildVersion("0.40.0+unknown")).toBe("0.40.0+unknown");
    expect(shortBuildVersion("0.40.0+abc")).toBe("0.40.0+abc");
    // A build identity with no commit suffix is the version alone.
    expect(shortBuildVersion("0.40.0")).toBe("0.40.0");
  });

  it("prints both builds in the banner cut to their short commits, comparison still exact", () => {
    const baseline = "0.40.0+" + "a".repeat(40);
    const latest = "0.40.0+" + "b".repeat(40);
    const state = observeHubVersion(
      observeHubVersion(initialHubVersionState(), baseline),
      latest,
    );
    // The tracked identities stay whole so the comparison stays exact.
    expect(state).toEqual({ baseline, latest, updateAvailable: true });
    // One version, two builds: the banner still names both short identities.
    expect(hubUpdateMessage(state)).toBe(
      "A new hrdr hub is available (0.40.0+aaaaaaa \u2192 0.40.0+bbbbbbb). Reload to load the new app.",
    );
  });

  it("reports no update while every response lacks the header", () => {
    let state = initialHubVersionState();
    state = observeHubVersion(state, null);
    state = observeHubVersion(state, undefined);
    state = observeHubVersion(state, "   ");
    expect(state).toEqual({ baseline: null, latest: null, updateAvailable: false });
    expect(hubUpdateMessage(state)).toBe("");
  });

  it("updates the worker, waits for its activation and then reloads", async () => {
    const calls = [];
    const worker = makeWorker("installing");
    const registration = {
      installing: worker,
      waiting: null,
      async update() {
        calls.push("update");
      },
    };
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    const pending = reloadForHubUpdate({ location, registration, timeoutMs: 1000 });
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(calls).toEqual(["update"]);

    worker.activate();
    await pending;
    expect(calls).toEqual(["update", "reload"]);
    expect(worker.listenerCount()).toBe(0);
  });

  it("reloads when the installing worker never activates", async () => {
    const calls = [];
    const worker = makeWorker("installing");
    const registration = {
      installing: worker,
      waiting: null,
      async update() {
        calls.push("update");
      },
    };
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    await reloadForHubUpdate({ location, registration, timeoutMs: 10 });
    expect(calls).toEqual(["update", "reload"]);
    expect(worker.listenerCount()).toBe(0);
  });

  it("reloads when the worker update check never settles", async () => {
    const calls = [];
    let updateCalls = 0;
    const registration = {
      installing: null,
      waiting: null,
      update() {
        updateCalls += 1;
        return new Promise(() => {});
      },
    };
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    await reloadForHubUpdate({ location, registration, timeoutMs: 10 });
    expect(updateCalls).toBe(1);
    expect(calls).toEqual(["reload"]);
  });

  it("bounds a stalled update check and the activation wait together", async () => {
    const calls = [];
    const worker = makeWorker("installing");
    const registration = {
      installing: worker,
      waiting: null,
      update() {
        return new Promise(() => {});
      },
    };
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    const startedAt = Date.now();
    await reloadForHubUpdate({ location, registration, timeoutMs: 20 });
    expect(calls).toEqual(["reload"]);
    expect(worker.listenerCount()).toBe(0);
    expect(Date.now() - startedAt).toBeLessThan(1000);
  });

  it("reloads even when the worker cannot update, or there is none", async () => {
    const calls = [];
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    await reloadForHubUpdate({
      location,
      registration: {
        installing: null,
        waiting: null,
        async update() {
          throw new Error("network down");
        },
      },
    });
    expect(calls).toEqual(["reload"]);

    calls.length = 0;
    await reloadForHubUpdate({ location, registration: null });
    expect(calls).toEqual(["reload"]);
  });

  it("reloads without waiting when no worker is installing", async () => {
    const calls = [];
    const location = {
      reload() {
        calls.push("reload");
      },
    };

    await reloadForHubUpdate({
      location,
      registration: {
        installing: null,
        waiting: null,
        async update() {
          calls.push("update");
        },
      },
      timeoutMs: 1000,
    });
    expect(calls).toEqual(["update", "reload"]);
  });
});
