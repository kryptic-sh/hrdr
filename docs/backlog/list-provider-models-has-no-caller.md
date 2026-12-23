# `list_provider_models` has no caller in the workspace

Raised 2026-12-22.

**Open:** `list_provider_models` (`provider_catalog.rs`) is `pub`, re-exported
from `lib.rs`, and has no caller in the workspace; it largely repeats the
private `list_models` there.

**What it takes:** delete it and its re-export (or merge the two if an outside
user of `hrdr-agent` needs it).
