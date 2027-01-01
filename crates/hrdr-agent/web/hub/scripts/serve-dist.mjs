import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { sessionIdFromPathname } from "../src/lib/session-url.js";

const HUB_DIR = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const DIST_DIR = path.join(HUB_DIR, "dist");
const SHELL_INDEX = path.join(DIST_DIR, "index.html");
const PORT = Number(process.env.PORT || 4173);
const HOST = process.env.HOST || "127.0.0.1";
const PWA_CSP =
  "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

const CONTENT_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".json": "application/json; charset=utf-8",
  ".webmanifest": "application/manifest+json; charset=utf-8",
  ".png": "image/png",
};

function resolveRequestPath(urlPath) {
  let decoded;
  try {
    decoded = decodeURIComponent(urlPath);
  } catch {
    return null;
  }
  if (decoded.includes("\0") || decoded.includes("\\")) return null;
  const relative = decoded === "/" ? "/index.html" : decoded;
  const resolved = path.resolve(DIST_DIR, "." + relative);
  if (resolved !== DIST_DIR && !resolved.startsWith(DIST_DIR + path.sep)) return null;
  return resolved;
}

const server = http.createServer((req, res) => {
  if (req.method !== "GET" && req.method !== "HEAD") {
    res.writeHead(405, { "Content-Type": "application/json" });
    res.end('{"error":"method not allowed"}');
    return;
  }
  const url = new URL(req.url || "/", "http://127.0.0.1");
  // A session deep link — `/<hub_session_id>` — is the app shell, the page
  // the hub server serves for it; the page reads the id from its own path.
  const target = sessionIdFromPathname(url.pathname)
    ? SHELL_INDEX
    : resolveRequestPath(url.pathname);
  if (!target) {
    res.writeHead(404, { "Content-Type": "application/json" });
    res.end('{"error":"not found"}');
    return;
  }
  let stat;
  try {
    stat = fs.statSync(target);
  } catch {
    res.writeHead(404, { "Content-Type": "application/json" });
    res.end('{"error":"not found"}');
    return;
  }
  if (!stat.isFile()) {
    res.writeHead(404, { "Content-Type": "application/json" });
    res.end('{"error":"not found"}');
    return;
  }
  const isAsset = url.pathname.startsWith("/assets/");
  const headers = {
    "Content-Type": CONTENT_TYPES[path.extname(target)] || "application/octet-stream",
    "Content-Length": stat.size,
    "Content-Security-Policy": PWA_CSP,
    "X-Content-Type-Options": "nosniff",
    "Cache-Control": isAsset ? "public, max-age=31536000, immutable" : "no-cache",
  };
  if (url.pathname === "/sw.js") {
    headers["Service-Worker-Allowed"] = "/";
  }
  res.writeHead(200, headers);
  if (req.method === "HEAD") {
    res.end();
    return;
  }
  fs.createReadStream(target).pipe(res);
});

server.listen(PORT, HOST, () => {
  console.log(`Serving hrdr hub PWA dist at http://${HOST}:${PORT}`);
});

function shutdown() {
  server.close(() => process.exit(0));
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
