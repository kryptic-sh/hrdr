use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{
    Result,
    anyhow,
};

use super::*;

/// Whole directories that only ever hold key material or secrets. One helper
/// shared by [`secret_file_reason`] (every path) and `@dir` (directories only,
/// so an ordinary file or folder named `identity` or ending in `.key` is not
/// refused).
pub(crate) fn secret_dir_reason(path: &std::path::Path) -> Option<&'static str> {
    let has_component = |name: &str| {
        path.components().any(|component| {
            matches!(component, std::path::Component::Normal(part)
                if part.as_encoded_bytes().eq_ignore_ascii_case(name.as_bytes()))
        })
    };
    if has_component(".ssh") {
        return Some("SSH directory (~/.ssh)");
    }
    if has_component(".gnupg") {
        return Some("GnuPG keyring (~/.gnupg)");
    }
    if has_component(".password-store") {
        return Some("pass password store (~/.password-store)");
    }
    None
}

fn ascii_lower(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(u8::to_ascii_lowercase).collect()
}

fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Credential/secret file patterns the content-reading tools (`read`, `grep`)
/// refuse to return. Prompt-injected content (a README, a fetched page) can
/// instruct the agent to read the credential store and smuggle the keys out via
/// a `fetch` URL; this deny-list is the mechanical guardrail that turns that
/// class of attack into a corrective tool error rather than an exfiltration.
///
/// Matching is **structural** (path components / file suffixes), not
/// home-relative, and expects an already-resolved path (see
/// `guard_secret_reason`, which the read seam calls with the canonical path)
/// so a `..`-escape or an absolute spelling is caught the same way as a tilde
/// path. Returns `Some(reason)` naming the matched category, else `None`.
///
/// This is the single, well-documented pattern set — extend the arms here to
/// broaden coverage; every content-reading tool routes through it.
pub fn secret_file_reason(path: &std::path::Path) -> Option<&'static str> {
    // An atomic write's temporary file holds what its target does, and stays
    // behind if the process dies before the rename: judge it by that name too.
    // A loop, as the names can nest as deep as a path is long.
    let name = path.file_name().and_then(|name| name.to_str());
    let name = name.map(str::to_ascii_lowercase);
    let mut name = name.as_deref();
    while let Some(target) = name.and_then(hrdr_llm::temp_target_name) {
        if let Some(reason) = reason_by_name(&path.with_file_name(target)) {
            return Some(reason);
        }
        name = Some(target);
    }
    reason_by_name(path)
}

/// [`secret_file_reason`] for the name `path` has.
fn reason_by_name(path: &std::path::Path) -> Option<&'static str> {
    use std::path::Component;
    let comps: Vec<Vec<u8>> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(ascii_lower(s.as_encoded_bytes())),
            _ => None,
        })
        .collect();
    let n = comps.len();
    let file: &[u8] = comps.last().map(Vec::as_slice).unwrap_or(&[]);
    let parent: &[u8] = if n >= 2 { comps[n - 2].as_slice() } else { &[] };
    let has_component = |name: &str| comps.iter().any(|c| c == name.as_bytes());
    let is = |p: &str, f: &str| parent == p.as_bytes() && file == f.as_bytes();
    let file_is = |f: &str| file == f.as_bytes();

    // hrdr credential stores in `<config>/hrdr` (XDG or ~/.config), holding raw
    // API keys / OAuth tokens. `oauth.json` and `auth.toml` are no longer
    // written, but versions up to 0.6.2 did and the files stay on disk.
    if ["auth.json", "oauth.json", "auth.toml"]
        .iter()
        .any(|name| is("hrdr", name))
    {
        return Some("hrdr credential store");
    }

    // --- Whole directories that only ever hold key material / secrets. ---
    if let Some(reason) = secret_dir_reason(path) {
        return Some(reason);
    }

    // --- Cloud / tool credential files by (parent dir, filename). ---
    if is(".aws", "credentials") {
        return Some("AWS credentials file");
    }
    if is("gh", "hosts.yml") || is("gh", "hosts.yaml") {
        return Some("GitHub CLI host tokens (gh/hosts.yml)");
    }
    if is(".docker", "config.json") {
        return Some("Docker registry auth (.docker/config.json)");
    }
    if is(".kube", "config") {
        return Some("Kubernetes config (~/.kube/config)");
    }
    if (parent == b".config" || parent == b"containers") && file_is("auth.json") {
        return Some("container registry auth (auth.json)");
    }
    // Google Cloud stores tokens/ADC under a `gcloud` config dir.
    if has_component("gcloud")
        && (file.ends_with(b".json")
            || file.ends_with(b".db")
            || contains_bytes(file, b"credential")
            || contains_bytes(file, b"token"))
    {
        return Some("gcloud credentials/tokens (~/.config/gcloud)");
    }

    // --- Exact filenames, wherever they appear. ---
    // SSH/other private keys frequently live outside ~/.ssh; the matching
    // `.pub` public keys are safe and excluded by using exact names (no suffix).
    if [
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "id_ecdsa_sk",
        "id_ed25519_sk",
        "identity",
    ]
    .iter()
    .any(|name| file_is(name))
    {
        return Some("SSH private key");
    }
    if [
        ".netrc",
        "_netrc",  // Windows netrc spelling
        ".npmrc",  // may hold _authToken
        ".pypirc", // PyPI upload credentials
        ".pgpass", // PostgreSQL passwords
        ".my.cnf", // MySQL client password
        ".git-credentials",
        ".terraformrc", // Terraform Cloud token
        ".htpasswd",
        ".s3cfg", // s3cmd
        ".boto",  // boto/gsutil
        "kubeconfig",
        "credentials.json", // common service-account / OAuth dump
        "application_default_credentials.json", // gcloud ADC
    ]
    .iter()
    .any(|name| file_is(name))
    {
        return Some("credential/token file");
    }
    // Rails encrypted secrets + master key.
    if file_is("master.key") || file.ends_with(b".key.enc") || file_is("credentials.yml.enc") {
        return Some("encrypted secrets / master key");
    }
    // System password databases.
    if (file_is("shadow") || file_is("gshadow")) && has_component("etc") {
        return Some("system password database (/etc/shadow)");
    }

    // dotenv files (.env, .env.local, .env.production, …) — but NOT the
    // non-secret template variants (.env.example/.sample/.template/.dist) that
    // coding agents legitimately read to learn which vars a project expects.
    if file_is(".env")
        || (file.starts_with(b".env.")
            && ![".env.example", ".env.sample", ".env.template", ".env.dist"]
                .iter()
                .any(|name| file_is(name)))
    {
        return Some("environment/secrets file (.env)");
    }

    // --- Private key / keystore material by extension. ---
    if file.ends_with(b".pem")
        || file.ends_with(b".key")
        || file.ends_with(b".p12")
        || file.ends_with(b".pfx")
        || file.ends_with(b".jks")
        || file.ends_with(b".keystore")
        || file.ends_with(b".ppk")
    {
        return Some("private key / keystore file");
    }
    None
}

/// Guard a content read by canonicalizing `path` first, then rejecting it with
/// a corrective error when it names a credential/secret file per
/// [`secret_file_reason`]. Test helper for the guard against a raw path; the
/// read seam calls [`guard_secret_reason`] with its already-canonical path.
#[cfg(test)]
pub(crate) fn guard_secret_read(path: &std::path::Path, unix_style_paths: bool) -> Result<()> {
    let resolved = canonicalize_nearest(path);
    guard_secret_reason(&resolved, path, unix_style_paths)
}

/// [`guard_secret_read`] against a canonical path the caller already resolved
/// under the sandbox guard, rejecting a credential/secret target.
pub(crate) fn guard_secret_reason(
    canon: &std::path::Path,
    shown: &std::path::Path,
    unix_style_paths: bool,
) -> Result<()> {
    if let Some(reason) = secret_file_reason(canon) {
        return Err(secret_refusal(reason, shown, unix_style_paths));
    }
    Ok(())
}

/// [`guard_secret_reason`] for a directory listing: only the whole-directory
/// rules (`secret_dir_reason`), so `@dir src/identity` or a folder ending in
/// `.key`/`.pem` is listed while `.ssh` is refused.
pub(crate) fn guard_secret_dir_reason(
    canon: &std::path::Path,
    shown: &std::path::Path,
    unix_style_paths: bool,
) -> Result<()> {
    if let Some(reason) = secret_dir_reason(canon) {
        return Err(secret_refusal(reason, shown, unix_style_paths));
    }
    Ok(())
}

fn secret_refusal(
    reason: &'static str,
    shown: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Error {
    anyhow!(
        "refusing to read {}: {reason} — secret/credential files are off-limits to \
         the read/grep tools; if the user genuinely needs this, they must provide it",
        display_path(shown, unix_style_paths)
    )
}

/// Whether a search-output line (`path:NN:…`, a match, or `path-NN-…`, `-C`
/// context) names a secret file, so it can be dropped before the model sees it.
/// `cwd` anchors a relative path token.
///
/// **Applied to `shell` output**, which is where searching actually happens now:
/// the `grep` tool filtered its own output while `shell` — which every non-jailed
/// agent uses, and which `rg -n token .` runs through — had no secret handling at
/// all. Lifting the filter here makes the protection strictly wider than it was.
///
/// This is a courtesy against the **accidental** case, and it is worth saying so:
/// it was never a boundary. `shell` permits `cat ~/.ssh/id_rsa` today and
/// guardrails do not stop it, so a determined caller walks around this in one step.
/// What it does stop is a broad search spilling credentials into the context — and
/// therefore to the model provider — with nobody intending it.
///
/// Context lines matter as much as match lines: with `-C`, a `.env` line adjacent
/// to a match is emitted as `path-NN-SECRET=value`, the `-`-delimited form, and a
/// filter that only recognised `path:NN:…` would let that straight through even
/// though the *match* line for the same file was dropped. [`line_path_tokens`]
/// recognises either delimiter.
///
/// Verdicts are memoized per path token for the run's lifetime: `rg -n`/`grep -n`
/// output names the same handful of paths on many lines, and each
/// `canonicalize_nearest` costs 2-6 syscalls, so an unmemoized filter pays N
/// identical canonicalizations for N match lines on the same file. The memo is
/// per-`SecretLineMemo`, created once per `shell` run beside the `DiffRedactor`;
/// a path token's verdict is a snapshot taken at first encounter (a file deleted
/// mid-run still counts as the secret it was when first seen).
#[derive(Default)]
pub(crate) struct SecretLineMemo {
    verdicts: HashMap<PathBuf, bool>,
}

impl SecretLineMemo {
    /// Whether `line` came from a secret file. Every path the line could be read
    /// as is checked, not only the first: a file named `notes-1-x` makes
    /// `notes-1-x-12-KEY=…` parse as `notes` first, and a crafted name could
    /// otherwise hide a secret line behind an innocent prefix. `--` group
    /// separators and lines of neither shape ride along.
    pub(crate) fn is_secret_line(&mut self, line: &str, cwd: &std::path::Path) -> bool {
        line_path_tokens(line)
            .into_iter()
            .filter(|tok| !tok.is_empty())
            .any(|tok| self.is_secret_path(cwd.join(tok)))
    }

    fn is_secret_path(&mut self, joined: PathBuf) -> bool {
        if let Some(&verdict) = self.verdicts.get(&joined) {
            return verdict;
        }
        let verdict = secret_file_reason(&canonicalize_nearest(&joined)).is_some();
        self.verdicts.insert(joined, verdict);
        verdict
    }
}

/// Every leading path token a ripgrep/POSIX-`grep` `-C`-style search-output
/// line could carry: `path:NN:content` (a match) or `path-NN-content`
/// (context), where `NN` is the line number. A path may itself contain such a
/// run, so each `sep<digits>sep` run of either separator yields a candidate —
/// the real path is one of them. Empty for a `--` group separator or a line of
/// neither shape (left alone rather than misparsed).
fn line_path_tokens(line: &str) -> Vec<&str> {
    if line == "--" {
        return Vec::new();
    }
    let mut tokens = Vec::new();
    for sep in [':', '-'] {
        let mut i = 0;
        while let Some(rel) = line[i..].find(sep) {
            let pos = i + rel;
            let after = pos + sep.len_utf8();
            let digits_end = line[after..]
                .find(|c: char| !c.is_ascii_digit())
                .map(|d| after + d)
                .unwrap_or(line.len());
            if digits_end > after && line[digits_end..].starts_with(sep) {
                tokens.push(&line[..pos]);
            }
            i = after;
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::guard_not_swapped_canon;
    use std::path::Path;

    #[test]
    fn secret_and_swap_refusal_labels_follow_path_style() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let subdir = dir.path().join("nested");
        #[cfg(not(windows))]
        let subdir = dir.path().join(r"nested\literal");
        std::fs::create_dir(&subdir).unwrap();
        let secret = subdir.join(".env");
        std::fs::write(&secret, "test fixture").unwrap();
        let path = subdir.join("notes.txt");
        std::fs::write(&path, "original").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        std::fs::rename(&path, subdir.join("original.txt")).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        for style in [true, false] {
            let reason = secret_file_reason(&canonicalize_nearest(&secret)).unwrap();
            let shown = display_path(&secret, style);
            assert_eq!(
                guard_secret_read(&secret, style).unwrap_err().to_string(),
                format!(
                    "refusing to read {shown}: {reason} — secret/credential files are off-limits to the read/grep tools; if the user genuinely needs this, they must provide it"
                )
            );
            assert!(guard_secret_read(&path, style).is_ok());
            let shown = display_path(&path, style);
            let canon = canonicalize_nearest(&path);
            assert_eq!(
                guard_not_swapped_canon(&file, &canon, &path, style)
                    .unwrap_err()
                    .to_string(),
                format!("{shown} changed while it was being validated — re-read the file")
            );
            let current = std::fs::File::open(&path).unwrap();
            let canon = canonicalize_nearest(&path);
            assert!(guard_not_swapped_canon(&current, &canon, &path, style).is_ok());
        }
        std::fs::remove_file(&path).unwrap();
        for style in [true, false] {
            let canon = canonicalize_nearest(&path);
            let err = guard_not_swapped_canon(&file, &canon, &path, style).unwrap_err();
            let shown = display_path(&canon, style);
            assert_eq!(
                err.to_string(),
                format!("identifying the canonical {shown}")
            );
            let source = err.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
    }

    // ---- secret-file deny-list ----

    #[test]
    fn secret_dir_reason_matches_only_the_whole_keyring_directories() {
        for path in [
            "/home/u/.ssh",
            "/home/u/.gnupg",
            "/home/u/.password-store",
            "/srv/app/.ssh/keys",
        ] {
            assert!(secret_dir_reason(Path::new(path)).is_some(), "{path}");
        }
        for path in [
            "/srv/src/identity",
            "/srv/app/certs.key",
            "/srv/app/bundle.pem",
            "/srv/app/src",
        ] {
            assert!(secret_dir_reason(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn secret_file_reason_matches_credential_patterns() {
        assert!(secret_file_reason(Path::new("/home/u/.config/hrdr/auth.json")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.config/hrdr/oauth.json")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.config/hrdr/auth.toml")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.ssh/id_ed25519")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.aws/credentials")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.config/gh/hosts.yml")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/server.pem")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/tls.key")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/.env")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/.env.production")).is_some());
    }

    #[test]
    fn secret_file_reason_matches_expanded_sensitive_files() {
        // Cloud / tool credential files.
        assert!(secret_file_reason(Path::new("/home/u/.docker/config.json")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.kube/config")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.config/gcloud/access_tokens.db")).is_some());
        assert!(
            secret_file_reason(Path::new(
                "/home/u/.config/gcloud/application_default_credentials.json"
            ))
            .is_some()
        );
        // Dotfile credential stores.
        assert!(secret_file_reason(Path::new("/home/u/.netrc")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.npmrc")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.pypirc")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.pgpass")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.git-credentials")).is_some());
        assert!(secret_file_reason(Path::new("/home/u/.terraformrc")).is_some());
        // Private keys outside ~/.ssh, and keystores by extension.
        assert!(secret_file_reason(Path::new("/tmp/backup/id_rsa")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/keystore.p12")).is_some());
        assert!(secret_file_reason(Path::new("/srv/app/cert.pfx")).is_some());
        // Whole keyring directories.
        assert!(secret_file_reason(Path::new("/home/u/.gnupg/secring.gpg")).is_some());
        // Rails encrypted secrets + system password DB.
        assert!(secret_file_reason(Path::new("/srv/app/config/master.key")).is_some());
        assert!(secret_file_reason(Path::new("/etc/shadow")).is_some());
    }

    /// An atomic write's temporary file holds what its target does.
    #[test]
    fn a_temporary_file_is_refused_as_its_target_is() {
        for path in [
            "/home/u/.config/hrdr/auth.json",
            "/home/u/.config/hrdr/oauth.json",
            "/home/u/.config/hrdr/auth.toml",
            "/home/u/.config/gh/hosts.yml",
            "/home/u/.aws/credentials",
            "/srv/app/.env",
            "/srv/app/server.pem",
        ] {
            let target = Path::new(path);
            let temporary = hrdr_llm::unique_sibling_path(target);
            assert!(secret_file_reason(target).is_some(), "{target:?}");
            assert_eq!(
                secret_file_reason(&temporary),
                secret_file_reason(target),
                "{temporary:?}"
            );
        }
        for path in ["/srv/app/.env.example", "/srv/app/main.rs"] {
            let temporary = hrdr_llm::unique_sibling_path(Path::new(path));
            assert_eq!(secret_file_reason(&temporary), None, "{temporary:?}");
        }
    }

    /// A name shaped like a temporary one is still judged as it stands.
    #[test]
    fn a_dotenv_file_named_like_a_temporary_one_is_refused() {
        assert!(secret_file_reason(Path::new("/srv/app/.env.hrdr-tmp-1-2")).is_some());
    }

    #[test]
    fn a_deeply_nested_temporary_name_is_judged_on_a_small_stack() {
        let mut name = ".env".to_string();
        for _ in 0..3000 {
            name = format!(".{name}.hrdr-tmp-1-2");
        }
        let path = Path::new("/srv").join(name);
        let reason = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || secret_file_reason(&path))
            .unwrap()
            .join()
            .unwrap();
        assert!(reason.is_some());
    }

    /// The read seam, on a file a write left behind.
    #[test]
    fn a_left_over_temporary_credential_file_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("hrdr");
        std::fs::create_dir(&store).unwrap();
        let temporary = hrdr_llm::unique_sibling_path(&store.join("auth.json"));
        std::fs::write(&temporary, "test fixture").unwrap();
        assert!(guard_secret_read(&temporary, true).is_err());
    }

    #[test]
    fn secret_file_reason_allows_normal_files() {
        assert!(secret_file_reason(Path::new("/srv/app/src/main.rs")).is_none());
        assert!(secret_file_reason(Path::new("/srv/app/README.md")).is_none());
        // An ordinary manifest is fine.
        assert!(secret_file_reason(Path::new("/srv/app/Cargo.toml")).is_none());
        // `environment` is not a dotenv file.
        assert!(secret_file_reason(Path::new("/srv/app/environment")).is_none());
        // Non-secret dotenv templates stay readable (agents read these often).
        assert!(secret_file_reason(Path::new("/srv/app/.env.example")).is_none());
        assert!(secret_file_reason(Path::new("/srv/app/.env.sample")).is_none());
        assert!(secret_file_reason(Path::new("/srv/app/.env.template")).is_none());
        // Public SSH keys are safe — only the private counterparts are blocked.
        assert!(secret_file_reason(Path::new("/home/u/.config/id_ed25519.pub")).is_none());
        // A plain `shadow` file outside /etc is not the system password DB.
        assert!(secret_file_reason(Path::new("/srv/app/shadow")).is_none());
    }

    // ---- grep secret-line filter ----

    #[test]
    fn secret_line_memo_catches_match_and_context_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "KEY=xyz\n").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let mut memo = SecretLineMemo::default();

        // The `:`-delimited match-line form.
        assert!(memo.is_secret_line(".env:1:KEY=xyz", dir.path()));
        // The `-`-delimited `-C` context-line form — the leak this guards.
        assert!(memo.is_secret_line(".env-1-KEY=xyz", dir.path()));
        // A non-secret file's lines pass through either way.
        assert!(!memo.is_secret_line("main.rs:1:fn main() {}", dir.path()));
        assert!(!memo.is_secret_line("main.rs-1-fn main() {}", dir.path()));
        // The `-C` group separator between disjoint windows isn't mistaken for
        // a path.
        assert!(!memo.is_secret_line("--", dir.path()));
    }

    /// A secret file whose own name holds a `-NN-` run is still recognised: its
    /// context line `notes-1-x.pem-3-…` first reads as the innocent `notes`, and
    /// stopping at that first reading would let the key through.
    #[test]
    fn a_secret_line_is_caught_past_an_innocent_leading_reading() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "plain\n").unwrap();
        std::fs::write(dir.path().join("notes-1-x.pem"), "PRIVATE KEY\n").unwrap();
        let mut memo = SecretLineMemo::default();
        assert!(memo.is_secret_line("notes-1-x.pem-3-PRIVATE KEY", dir.path()));
        assert!(!memo.is_secret_line("notes-3-plain", dir.path()));
    }

    /// The memo's contract: a path's verdict is a per-run snapshot taken at
    /// first encounter. A symlink retargeted mid-run still reads as the secret
    /// it pointed at when first seen — the point of the memo is to canonicalize
    /// each distinct path once, not to re-check the filesystem per line. On the
    /// unmemoized code this fails: the second line re-canonicalizes through the
    /// new target and the line passes.
    #[test]
    fn a_secret_line_memo_is_a_per_run_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "KEY=xyz\n").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let link = dir.path().join("resolved");
        if !hrdr_test_support::symlink_or_skip(std::path::Path::new(".env"), &link) {
            return;
        }
        let mut memo = SecretLineMemo::default();
        // First line resolves `resolved` through to `.env`: a secret.
        assert!(memo.is_secret_line("resolved:1:KEY=xyz", dir.path()));

        // Retarget the symlink at a non-secret file: the memo keeps the first
        // verdict for the run.
        std::fs::remove_file(&link).unwrap();
        assert!(hrdr_test_support::symlink_or_skip(
            std::path::Path::new("main.rs"),
            &link
        ));
        assert!(
            memo.is_secret_line("resolved:2:KEY=xyz", dir.path()),
            "the verdict is memoized for the run, not re-checked per line"
        );
    }
}
