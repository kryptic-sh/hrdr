import { describe, expect, it } from "vitest";
import {
  SESSION_QUERY_PARAM,
  normalizeSessionId,
  sessionIdFromSearch,
  sessionUrl,
} from "../src/lib/session-url.js";

const HUB = "https://hub.example/";

describe("hub session URL helpers", () => {
  it("reads the session id from a query string", () => {
    expect(SESSION_QUERY_PARAM).toBe("session");
    expect(sessionIdFromSearch("?session=hs_a")).toBe("hs_a");
    expect(sessionIdFromSearch("session=hs_a")).toBe("hs_a");
    expect(sessionIdFromSearch("?other=1&session=hs_b&z=2")).toBe("hs_b");
    // The shapes the hub issues, a 64-hex one included.
    expect(sessionIdFromSearch("?session=hc_" + "0123456789abcdef".repeat(4))).toBe(
      "hc_" + "0123456789abcdef".repeat(4),
    );
    expect(sessionIdFromSearch("?session=new-abc123")).toBe("new-abc123");
  });

  it("decodes a percent-encoded session id", () => {
    expect(sessionIdFromSearch("?session=hs%3A2027-01-01_00.1")).toBe(
      "hs:2027-01-01_00.1",
    );
    expect(sessionIdFromSearch("?session=hs_a%2Db")).toBe("hs_a-b");
  });

  it("treats a missing, empty or malformed session param as no session", () => {
    expect(sessionIdFromSearch("")).toBe("");
    expect(sessionIdFromSearch("?")).toBe("");
    expect(sessionIdFromSearch("?other=1")).toBe("");
    expect(sessionIdFromSearch("?session=")).toBe("");
    expect(sessionIdFromSearch("?session")).toBe("");
    expect(sessionIdFromSearch("?session=%E0%A4%A")).toBe("");
    expect(sessionIdFromSearch("?session=hs%20a")).toBe("");
    expect(sessionIdFromSearch("?session=hs_a%0Abs")).toBe("");
    expect(sessionIdFromSearch("?session=hs_a&session=hs_b")).toBe("hs_a");
    expect(sessionIdFromSearch(undefined)).toBe("");
    expect(sessionIdFromSearch(null)).toBe("");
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

  it("writes the session param and keeps other params and the hash", () => {
    expect(sessionUrl(HUB, "hs_a")).toBe(HUB + "?session=hs_a");
    expect(sessionUrl(HUB + "?foo=1", "hs_a")).toBe(HUB + "?foo=1&session=hs_a");
    expect(sessionUrl(HUB + "?foo=1#chat", "hs_a")).toBe(
      HUB + "?foo=1&session=hs_a#chat",
    );
    expect(sessionUrl(HUB + "#chat", "hs_a")).toBe(HUB + "?session=hs_a#chat");
    expect(sessionUrl(HUB + "?session=hs_a&foo=1#chat", "hs_b")).toBe(
      HUB + "?session=hs_b&foo=1#chat",
    );
  });

  it("percent-encodes an id with characters a query string has to escape", () => {
    expect(sessionUrl(HUB, "hs:2027-01-01")).toBe(HUB + "?session=hs%3A2027-01-01");
    expect(sessionIdFromSearch(new URL(sessionUrl(HUB, "hs:2027-01-01")).search)).toBe(
      "hs:2027-01-01",
    );
  });

  it("removes the session param when nothing is selected or the id is invalid", () => {
    expect(sessionUrl(HUB + "?session=hs_a", null)).toBe(HUB);
    expect(sessionUrl(HUB + "?session=hs_a", "")).toBe(HUB);
    expect(sessionUrl(HUB + "?session=hs_a", "hs a")).toBe(HUB);
    expect(sessionUrl(HUB + "?session=hs_a&foo=1#chat", null)).toBe(HUB + "?foo=1#chat");
    expect(sessionUrl(HUB, null)).toBe(HUB);
  });

  it("leaves an already-matching URL unchanged", () => {
    const href = HUB + "?foo=1&session=hs_a#chat";
    expect(sessionUrl(href, "hs_a")).toBe(href);
    expect(sessionUrl(HUB + "?foo=1", null)).toBe(HUB + "?foo=1");
  });

  it("keeps other query params' values when re-serialising the query string", () => {
    // URLSearchParams re-serialises the whole query: a bare `flag` gains its
    // `=` and `%7e` becomes `~`. The values are what must survive.
    const href = sessionUrl(HUB + "?flag&q=a%7eb&session=hs_a", "hs_a");
    const url = new URL(href);
    expect(url.searchParams.has("flag")).toBe(true);
    expect(url.searchParams.get("flag")).toBe("");
    expect(url.searchParams.get("q")).toBe("a~b");
    expect(url.searchParams.get("session")).toBe("hs_a");
  });
});
