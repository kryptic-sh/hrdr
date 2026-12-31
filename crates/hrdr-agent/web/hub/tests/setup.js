import "@testing-library/jest-dom/vitest";
import { cleanup } from "@testing-library/svelte";
import { afterEach, vi } from "vitest";
import {
  buildClearAuthCookie,
  cookieSecureForProtocol,
} from "../src/lib/auth-cookie.js";

afterEach(() => {
  if (typeof window !== "undefined") {
    cleanup();
    window.sessionStorage.clear();
    window.localStorage.clear();
    // The app keeps the selected session in the URL, so a test's selection
    // must not leak into the next one.
    window.history.replaceState(null, "", "/");
    document.cookie = buildClearAuthCookie({
      secure: cookieSecureForProtocol(window.location.protocol),
    });
  }
  vi.unstubAllGlobals();
});
