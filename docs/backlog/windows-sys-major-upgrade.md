# Dependency majors waiting for their own change: `windows-sys` 0.61 → 0.101

Raised 2026-12-12.

**Open:** own crates (`apps/hrdr`, `hrdr-tools`, `hrdr-tui`) pin `windows-sys`
0.61 and move first; transitive pins follow upstream
(`cargo tree -i windows-sys@0.61` lists them). Not part of a cut; needs its own
update and gate once upstream crates move.

**What it takes:** one dependency-major update slice after upstream crates move.
