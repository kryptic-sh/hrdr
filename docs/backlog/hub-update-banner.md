# The hub PWA does not notice a new hub version

2027-01-01.

**Open:** an open hub PWA tab keeps the JS/assets it loaded and has no
indication that the hub binary was updated (we update the hub on every new hrdr
version). Hub HTTP responses carry no version/build identity, so the frontend
cannot detect a newer hub and offer a reload.

**What it takes:** include a build/version identity in hub HTTP response headers
(e.g. `X-Hrdr-Version` with semver plus the build commit, so non-release
rebuilds are detectable too); have the PWA capture the first version it sees and
compare it on later API/SSE/poll responses, showing an update banner with a
Reload button when it changes; make reload pick up the new PWA assets/service
worker; add server and PWA tests, docs and a CHANGELOG entry.

**Evidence:** `crates/hrdr-agent/src/hub/server/http_util.rs` response writers
and `http.rs` responses; `crates/hrdr-agent/web/hub/src/App.svelte`
auth/poll/SSE fetch paths and service-worker registration;
`apps/hrdr/src/hub_cli.rs` has the build info to pass into the server.
