import { describe, expect, it } from "vitest";
import {
  AUTH_COOKIE_MAX_AGE_SECS,
  AUTH_COOKIE_NAME,
  buildAuthCookie,
  buildClearAuthCookie,
  cookieSecureForProtocol,
  decodeAuthCookieValue,
  encodeAuthCookieValue,
  readAuthCookie,
} from "../src/lib/auth-cookie.js";

describe("hub PWA auth cookie helpers", () => {
  it("builds a persistent SameSite=Strict cookie without Secure on HTTP", () => {
    expect(buildAuthCookie("good-token", { secure: false })).toBe(
      "hrdr_hub_token=good-token; Path=/; Max-Age=2592000; SameSite=Strict",
    );
    expect(AUTH_COOKIE_NAME).toBe("hrdr_hub_token");
    expect(AUTH_COOKIE_MAX_AGE_SECS).toBe(30 * 24 * 60 * 60);
    expect(buildAuthCookie("good-token")).not.toContain("Secure");
  });

  it("adds Secure when the page is HTTPS", () => {
    expect(buildAuthCookie("good-token", { secure: true })).toBe(
      "hrdr_hub_token=good-token; Path=/; Max-Age=2592000; SameSite=Strict; Secure",
    );
    expect(cookieSecureForProtocol("https:")).toBe(true);
    expect(cookieSecureForProtocol("http:")).toBe(false);
  });

  it("URL-encodes and decodes tokens with cookie-special characters", () => {
    const token = "a b;c=d&e%f/g+h";
    expect(encodeAuthCookieValue(token)).toBe("a%20b%3Bc%3Dd%26e%25f%2Fg%2Bh");
    expect(decodeAuthCookieValue("a%20b%3Bc%3Dd%26e%25f%2Fg%2Bh")).toBe(token);

    const cookie = buildAuthCookie(token);
    expect(cookie).toContain("hrdr_hub_token=a%20b%3Bc%3Dd%26e%25f%2Fg%2Bh;");
    expect(cookie).not.toContain(";c=");
    expect(readAuthCookie("other=1; " + cookie.split(";")[0].trim() + "; z=2")).toBe(
      token,
    );
  });

  it("round-trips a token through document.cookie", () => {
    const token = "token with spaces&semi;equals=percent%";
    document.cookie = buildAuthCookie(token, { secure: false });
    expect(readAuthCookie(document.cookie)).toBe(token);
  });

  it("clears the cookie with Max-Age=0, keeping Path and SameSite", () => {
    document.cookie = buildAuthCookie("token-with-special;chars", {
      secure: false,
    });
    expect(readAuthCookie(document.cookie)).toBe("token-with-special;chars");

    document.cookie = buildClearAuthCookie({ secure: false });
    expect(readAuthCookie(document.cookie)).toBe("");
    expect(buildClearAuthCookie({ secure: false })).toBe(
      "hrdr_hub_token=; Path=/; Max-Age=0; SameSite=Strict",
    );
    expect(buildClearAuthCookie({ secure: true })).toBe(
      "hrdr_hub_token=; Path=/; Max-Age=0; SameSite=Strict; Secure",
    );
  });

  it("returns an empty token for an absent, foreign or corrupt cookie", () => {
    expect(readAuthCookie("")).toBe("");
    expect(readAuthCookie("other_cookie=value")).toBe("");
    expect(readAuthCookie("hrdr_hub_token_is_not_it=value")).toBe("");
    expect(readAuthCookie("hrdr_hub_token")).toBe("");
    expect(readAuthCookie("hrdr_hub_token=%E0%A4%A")).toBe("");
    expect(readAuthCookie("other=1; hrdr_hub_token=abc%20def")).toBe("abc def");
  });
});
