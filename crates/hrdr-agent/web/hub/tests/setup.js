import "@testing-library/jest-dom/vitest";
import { cleanup } from "@testing-library/svelte";
import { afterEach, vi } from "vitest";

afterEach(() => {
  if (typeof window !== "undefined") {
    cleanup();
    window.sessionStorage.clear();
    window.localStorage.clear();
  }
  vi.unstubAllGlobals();
});
