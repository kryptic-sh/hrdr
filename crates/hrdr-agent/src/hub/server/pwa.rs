/// Embedded built Svelte Web / Mobile PWA shell served at `GET /` and `GET /index.html`.
pub(super) const HUB_PWA_HTML: &str = include_str!("../../../web/hub/dist/index.html");

/// Embedded PWA web app manifest served at `GET /manifest.webmanifest`.
pub(super) const HUB_WEBMANIFEST_JSON: &str =
    include_str!("../../../web/hub/dist/manifest.webmanifest");

/// Embedded 180x180 PWA `apple-touch-icon` served at `GET /icon-180.png`.
pub(super) const HUB_ICON_180_PNG: &[u8] = include_bytes!("../../../web/hub/dist/icon-180.png");

/// Embedded 192x192 PWA maskable icon served at `GET /icon-192.png`.
pub(super) const HUB_ICON_192_PNG: &[u8] = include_bytes!("../../../web/hub/dist/icon-192.png");

/// Embedded 512x512 PWA maskable icon served at `GET /icon-512.png`.
pub(super) const HUB_ICON_512_PNG: &[u8] = include_bytes!("../../../web/hub/dist/icon-512.png");

/// Embedded static-shell service worker served at `GET /sw.js`.
pub(super) const HUB_SW_JS: &str = include_str!("../../../web/hub/dist/sw.js");

/// Cache policy for content-hashed built JS/CSS/WASM assets embedded by `build.rs`.
pub(super) const HUB_PWA_ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Strict Content-Security-Policy for the embedded Svelte PWA (zero external
/// origins, no inline scripts or styles; `'wasm-unsafe-eval'` allows compiling
/// the shared transcript core's WebAssembly module and no JavaScript `eval`).
pub(super) const HUB_PWA_CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

include!(concat!(env!("OUT_DIR"), "/hub_pwa_assets.rs"));
