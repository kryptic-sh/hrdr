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
    document.cookie = buildClearAuthCookie({
      secure: cookieSecureForProtocol(window.location.protocol),
    });
  }
  vi.unstubAllGlobals();
});
