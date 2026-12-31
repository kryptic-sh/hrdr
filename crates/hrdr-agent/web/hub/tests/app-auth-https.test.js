// @vitest-environment jsdom
// @vitest-environment-options {"url":"https://hub.test/"}
import { fireEvent, render, waitFor } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import App from "../src/App.svelte";
import { readAuthCookie } from "../src/lib/auth-cookie.js";
import {
  authResponse,
  errorResponse,
  hangingStreamResponse,
  installFetch,
  jsonResponse,
  makeSession,
  storedAuthToken,
} from "./helpers.js";

describe("hub PWA auth cookie on an HTTPS page", () => {
  it("stores the login token with Secure and keeps it readable", async () => {
    const writes = [];
    const original = Object.getOwnPropertyDescriptor(Document.prototype, "cookie");
    Object.defineProperty(document, "cookie", {
      configurable: true,
      get() {
        return original.get.call(document);
      },
      set(value) {
        writes.push(value);
        original.set.call(document, value);
      },
    });
    try {
      expect(window.location.protocol).toBe("https:");
      installFetch((path, init) => {
        if (path === "/api/auth") return authResponse("bearer");
        if (path === "/api/sessions") {
          if ((init.headers || {}).Authorization !== "Bearer good-token") {
            return errorResponse(401);
          }
          return jsonResponse([makeSession()]);
        }
        if (path.endsWith("/stream")) return hangingStreamResponse();
        throw new Error("unexpected fetch " + path);
      });

      render(App);
      await waitFor(() =>
        expect(document.querySelector("#auth-overlay")).toHaveClass("visible"),
      );
      await fireEvent.input(document.querySelector("#auth-token-input"), {
        target: { value: "good-token" },
      });
      await fireEvent.click(document.querySelector("#auth-connect-btn"));
      await waitFor(() => expect(storedAuthToken()).toBe("good-token"));

      const stored = writes.filter((value) =>
        value.startsWith("hrdr_hub_token=good-token;"),
      );
      expect(stored).toHaveLength(1);
      expect(stored[0]).toContain("; Secure");
      expect(document.cookie).toContain("hrdr_hub_token=good-token");
      expect(readAuthCookie(document.cookie)).toBe("good-token");
    } finally {
      Object.defineProperty(document, "cookie", original);
    }
  });
});
