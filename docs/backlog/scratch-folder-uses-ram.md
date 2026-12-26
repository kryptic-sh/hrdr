# A read-only run's scratch folder can fill RAM

Raised 2026-12-26, found while dogfooding.

**Open:** a read-only `hrdr run` keeps its private scratch folder under the
system temp folder, which is RAM on many Linux machines. A reviewer that built
the project there used 8 GB of memory (measured; hrdr removed the folder when
the run ended).

**Options:** a folder under the cache directory, a size limit, or a sentence in
the prompt.

**Evidence:** `crates/hrdr-tools/src/sandbox/scratch.rs`, `docs/sandbox.md` (the
read mode's private scratch root).
