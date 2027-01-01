import { describe, expect, it } from "vitest";
import {
  normalizeSessionId,
  sessionIdFromPathname,
  sessionUrl,
} from "../src/lib/session-url.js";

const HUB = "https://hub.example/";

describe("hub session URL helpers", () => {
  it("reads the session id from a single root path segment", () => {
    expect(sessionIdFromPathname("/hs_a")).toBe("hs_a");
    expect(sessionIdFromPathname("/new-abc123")).toBe("new-abc123");
    // The shapes the hub issues, a 64-hex one included.
    const long = "hc_" + "0123456789abcdef".repeat(4);
    expect(sessionIdFromPathname("/" + long)).toBe(long);
  });

  it("decodes a percent-encoded session id in the path", () => {
    expect(sessionIdFromPathname("/hs%3A2027-01-01_00.1")).toBe(
      "hs:2027-01-01_00.1",
    );
    expect(sessionIdFromPathname("/hs_a%2Db")).toBe("hs_a-b");
  });

  it("treats the root, deeper paths and malformed segments as no session", () => {
    expect(sessionIdFromPathname("")).toBe("");
    expect(sessionIdFromPathname("/")).toBe("");
    expect(sessionIdFromPathname("hs_a")).toBe("");
    expect(sessionIdFromPathname("/hs_a/")).toBe("");
    expect(sessionIdFromPathname("/hs_a/extra")).toBe("");
    expect(sessionIdFromPathname("//hs_a")).toBe("");
    expect(sessionIdFromPathname("/hs_a?foo=1")).toBe("");
    expect(sessionIdFromPathname("/hs_a#chat")).toBe("");
    expect(sessionIdFromPathname("/hs_a%2Fb")).toBe("");
    expect(sessionIdFromPathname("/hs%20a")).toBe("");
    expect(sessionIdFromPathname("/hs_a%0Abs")).toBe("");
    expect(sessionIdFromPathname("/%E0%A4%A")).toBe("");
    expect(sessionIdFromPathname(undefined)).toBe("");
    expect(sessionIdFromPathname(null)).toBe("");
  });

  it("refuses ids that are not a bounded hub session id", () => {
    expect(normalizeSessionId("hs_a")).toBe("hs_a");
    expect(normalizeSessionId("hs_a/b")).toBe("");
    expect(normalizeSessionId("hs_a b")).toBe("");
    expect(normalizeSessionId("../hs_a")).toBe("");
    expect(normalizeSessionId("hs_a&token=x")).toBe("");
    expect(normalizeSessionId("")).toBe("");
    expect(normalizeSessionId("a".repeat(128))).toBe("a".repeat(128));
    expect(normalizeSessionId("a".repeat(129))).toBe("");
    expect(normalizeSessionId(42)).toBe("");
    expect(normalizeSessionId(null)).toBe("");
  });

  it("refuses dot segments and the app's own root paths as ids", () => {
    for (const reserved of [
      ".",
      "..",
      "api",
      "assets",
      "sw.js",
      "manifest.webmanifest",
      "index.html",
      "icon-180.png",
      "icon-192.png",
      "icon-512.png",
    ]) {
      expect(normalizeSessionId(reserved), reserved).toBe("");
      expect(sessionIdFromPathname("/" + reserved), reserved).toBe("");
    }
  });

  it("writes the session path and keeps the query string and the hash", () => {
    expect(sessionUrl(HUB, "hs_a")).toBe(HUB + "hs_a");
    expect(sessionUrl(HUB + "?foo=1", "hs_a")).toBe(HUB + "hs_a?foo=1");
    expect(sessionUrl(HUB + "?foo=1#chat", "hs_a")).toBe(
      HUB + "hs_a?foo=1#chat",
    );
    expect(sessionUrl(HUB + "#chat", "hs_a")).toBe(HUB + "hs_a#chat");
    expect(sessionUrl(HUB + "hs_a?foo=1#chat", "hs_b")).toBe(
      HUB + "hs_b?foo=1#chat",
    );
  });

  it("round-trips an id carrying characters a URL has to escape", () => {
    expect(sessionUrl(HUB, "hs:2027-01-01")).toBe(HUB + "hs:2027-01-01");
    expect(
      sessionIdFromPathname(new URL(sessionUrl(HUB, "hs:2027-01-01")).pathname),
    ).toBe("hs:2027-01-01");
  });

  it("returns to the root path when nothing is selected or the id is invalid", () => {
    expect(sessionUrl(HUB + "hs_a", null)).toBe(HUB);
    expect(sessionUrl(HUB + "hs_a", "")).toBe(HUB);
    expect(sessionUrl(HUB + "hs_a", "hs a")).toBe(HUB);
    expect(sessionUrl(HUB + "hs_a?foo=1#chat", null)).toBe(HUB + "?foo=1#chat");
    expect(sessionUrl(HUB, null)).toBe(HUB);
  });

  it("leaves an already-matching URL unchanged", () => {
    const href = HUB + "hs_a?foo=1#chat";
    expect(sessionUrl(href, "hs_a")).toBe(href);
    expect(sessionUrl(HUB + "?foo=1#chat", null)).toBe(HUB + "?foo=1#chat");
    expect(sessionUrl(HUB + "?foo=1", "hs_a")).toBe(HUB + "hs_a?foo=1");
  });

  it("keeps the other query params byte for byte", () => {
    // The path is the only thing rewritten: the query string is copied, not
    // re-serialised, so a bare `flag` stays bare and `%7e` stays `%7e`.
    expect(sessionUrl(HUB + "?flag&q=a%7eb", "hs_a")).toBe(
      HUB + "hs_a?flag&q=a%7eb",
    );
    expect(sessionUrl(HUB + "hs_a?flag&q=a%7eb", null)).toBe(
      HUB + "?flag&q=a%7eb",
    );
  });
});
