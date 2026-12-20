import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";

export const HUB_ROOT = path.dirname(fileURLToPath(import.meta.url));

export function pwaViteConfig(outDir = path.join(HUB_ROOT, "dist")) {
  return {
    root: HUB_ROOT,
    base: "/",
    plugins: [svelte()],
    build: {
      outDir,
      emptyOutDir: true,
      target: "es2022",
      sourcemap: false,
      cssCodeSplit: false,
      rollupOptions: {
        output: {
          entryFileNames: "assets/[name]-[hash].js",
          chunkFileNames: "assets/[name]-[hash].js",
          assetFileNames: "assets/[name]-[hash][extname]",
        },
      },
    },
  };
}

export default defineConfig(() => pwaViteConfig());
