//! The `gh` command runner seam: a trait tests fake, and the sandboxed real
//! runner that resolves `gh`, quotes every argument for the session shell and
//! spawns through [`hrdr_tools::sandbox::sandboxed_shell_command`].
//!
//! `gh api -i` prints the HTTP status line, headers and body; its exit status
//! is non-zero for any non-2xx, so the exit code alone is never the verdict.
//! [`parse_http_response`] and [`classify`] turn that output into a verdict,
//! distinguishing a 304 (unchanged), rate limits, transient failures and fatal
//! authentication/scope/config errors.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{
    Context,
    Result,
    bail,
};
use async_trait::async_trait;

use hrdr_tools::ToolContext;

/// Per-request timeout for one `gh` invocation, in seconds.
pub(crate) const GH_TIMEOUT_SECS: u64 = 60;

/// One `gh api -i` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GhRequest {
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
}

impl GhRequest {
    /// A GET request for an API endpoint (path plus any query string).
    pub(crate) fn get(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            headers: Vec::new(),
        }
    }

    /// Add an `If-None-Match` header when `etag` is known.
    pub(crate) fn if_none_match(mut self, etag: Option<&str>) -> Self {
        if let Some(etag) = etag {
            self.headers
                .push(("If-None-Match".to_string(), etag.to_string()));
        }
        self
    }

    /// The arguments `gh` is invoked with, after the program name.
    pub(crate) fn args(&self) -> Vec<String> {
        let mut args = vec!["api".to_string(), "-i".to_string()];
        for (name, value) in &self.headers {
            args.push("-H".to_string());
            args.push(format!("{name}: {value}"));
        }
        args.push(self.endpoint.clone());
        args
    }
}

/// The result of one `gh` process: exit status, stdout and stderr. A non-zero
/// exit is data for [`classify`], not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GhOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs one `gh` request. The real implementation is [`SandboxedGhRunner`];
/// tests supply a fake that scripts responses without a network or `PATH`
/// changes.
#[async_trait]
pub(crate) trait GhRunner: Send + Sync {
    async fn run(&self, request: &GhRequest, ctx: &ToolContext) -> Result<GhOutput>;
}

/// A runner could not launch `gh` at all: the program or a shell is missing,
/// or the spawn itself failed. Distinct from a per-request timeout or wait
/// error, which is transient.
#[derive(Debug)]
pub(crate) struct GhUnavailable {
    message: String,
}

impl GhUnavailable {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GhUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GhUnavailable {}

/// The real runner: `gh` resolved with `find_program` (path resolution only),
/// quoted with the session shell, and spawned through the active
/// `SandboxPolicy`.
pub(crate) struct SandboxedGhRunner {
    program: String,
}

impl Default for SandboxedGhRunner {
    fn default() -> Self {
        Self::with_program("gh")
    }
}

impl SandboxedGhRunner {
    /// A runner that invokes `program` (a name resolved on `PATH` or an
    /// explicit path, which tests use instead of mutating `PATH`).
    pub(crate) fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
        }
    }
}

#[async_trait]
impl GhRunner for SandboxedGhRunner {
    async fn run(&self, request: &GhRequest, ctx: &ToolContext) -> Result<GhOutput> {
        let program = hrdr_tools::find_program(&self.program, None).ok_or_else(|| {
            GhUnavailable::new(format!(
                "`{}` was not found on PATH; install the GitHub CLI and run `gh auth login`",
                self.program
            ))
        })?;
        let shell = hrdr_tools::Shell::detect()
            .ok_or_else(|| GhUnavailable::new("no supported shell is available to run `gh`"))?;
        let args = request.args();
        let line = shell_command_line(shell, &program, &args);
        let mut cmd = hrdr_tools::sandbox::sandboxed_shell_command(
            shell,
            &line,
            &ctx.sandbox,
            &ctx.sandbox_notices,
            ctx.unix_style_paths,
        );
        cmd.current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1");
        let (child, mut group) = hrdr_tools::spawn_group(&mut cmd)
            .map_err(|err| GhUnavailable::new(format!("could not launch `gh`: {err}")))?;
        let output = match tokio::time::timeout(
            Duration::from_secs(GH_TIMEOUT_SECS),
            child.wait_with_output(),
        )
        .await
        {
            Ok(result) => {
                let output = result.context("waiting for `gh`")?;
                group.release();
                output
            }
            Err(_) => bail!("`gh` request timed out after {GH_TIMEOUT_SECS}s"),
        };
        Ok(GhOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The command line handed to the shell: the program and every argument quoted
/// with [`hrdr_tools::Shell::quote`], joined by spaces.
pub(super) fn shell_command_line(
    shell: hrdr_tools::Shell,
    program: &OsStr,
    args: &[String],
) -> String {
    std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|word| shell.quote(&word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The HTTP response parsed from `gh api -i` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl HttpResponse {
    /// First header with `name` (matched case-insensitively).
    pub(crate) fn header_str(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// A header parsed as a whole number.
    pub(crate) fn header_u64(&self, name: &str) -> Option<u64> {
        self.header_str(name)
            .and_then(|raw| raw.trim().parse().ok())
    }

    /// The HTTP `Date` response header (RFC 2822/HTTP-date) as Unix seconds.
    pub(crate) fn date_seconds(&self) -> Option<u64> {
        let parsed = jiff::fmt::rfc2822::parse(self.header_str("date")?).ok()?;
        u64::try_from(parsed.timestamp().as_second()).ok()
    }
}

/// Parse the status line, headers and body from `gh api -i` stdout.
///
/// Returns `None` when no HTTP status line is present (for example `gh` failed
/// before a response). Header names are lowercased; the body is preserved.
pub(crate) fn parse_http_response(stdout: &str) -> Option<HttpResponse> {
    let mut lines = stdout.split_inclusive('\n');
    let mut consumed = 0usize;
    let mut status_line = None;
    for line in lines.by_ref() {
        consumed += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        status_line = Some(trimmed);
        break;
    }
    let status_line = status_line?;
    if !status_line.starts_with("HTTP/") {
        return None;
    }
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = BTreeMap::new();
    let mut body_start = consumed;
    let mut found_blank = false;
    for line in lines {
        body_start += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            found_blank = true;
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let body = if found_blank {
        stdout[body_start..].to_string()
    } else {
        String::new()
    };
    Some(HttpResponse {
        status,
        headers,
        body,
    })
}

/// What one `gh` response means for a poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GhVerdict {
    /// A 2xx response with a JSON body to parse.
    Ok,
    /// 304 Not Modified — the stored representation is still current.
    NotModified,
    /// A rate limit (429, or 403 with rate-limit markers); pause and go quiet.
    RateLimited(String),
    /// A transient failure (5xx, network, timeout, no HTTP response); stay
    /// quiet and back off.
    Transient(String),
    /// An authentication, scope or request/config error; stop clearly.
    Fatal(String),
}

/// Classify one `gh` run from its parsed HTTP response (if any) and process
/// output. The exit code alone is never the verdict.
pub(crate) fn classify(output: &GhOutput, response: Option<&HttpResponse>) -> GhVerdict {
    if let Some(response) = response {
        return match response.status {
            200..=299 => GhVerdict::Ok,
            304 => GhVerdict::NotModified,
            401 => GhVerdict::Fatal(format!(
                "GitHub authentication failed (HTTP 401){}; run `gh auth login`",
                body_snippet(&response.body)
            )),
            403 => {
                let lower = response.body.to_ascii_lowercase();
                let rate_limited = response.header_u64("x-ratelimit-remaining") == Some(0)
                    || response.header_str("retry-after").is_some()
                    || lower.contains("rate limit");
                if rate_limited {
                    GhVerdict::RateLimited(format!(
                        "GitHub rate limit exceeded (HTTP 403){}",
                        body_snippet(&response.body)
                    ))
                } else {
                    GhVerdict::Fatal(format!(
                        "GitHub denied the request (HTTP 403 — check `gh auth status` and its \
                         token scopes){}",
                        body_snippet(&response.body)
                    ))
                }
            }
            429 => GhVerdict::RateLimited(format!(
                "GitHub rate limited the request (HTTP 429){}",
                body_snippet(&response.body)
            )),
            404 => GhVerdict::Fatal(format!(
                "GitHub returned HTTP 404 (not found, or not visible to this `gh` login){}",
                body_snippet(&response.body)
            )),
            400..=499 => GhVerdict::Fatal(format!(
                "GitHub refused the request (HTTP {}){}",
                response.status,
                body_snippet(&response.body)
            )),
            500..=599 => GhVerdict::Transient(format!(
                "GitHub returned HTTP {} (transient){}",
                response.status,
                body_snippet(&response.body)
            )),
            other => GhVerdict::Transient(format!("GitHub returned unexpected HTTP {other}")),
        };
    }
    let stderr = output.stderr.trim();
    let stdout = output.stdout.trim();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    let lower = detail.to_ascii_lowercase();
    if lower.contains("auth login")
        || lower.contains("not logged")
        || lower.contains("authentication")
        || lower.contains("not authenticated")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
    {
        return GhVerdict::Fatal(format!("`gh` is not authenticated: {detail}"));
    }
    if lower.contains("permission") || lower.contains("scope") || lower.contains("forbidden") {
        return GhVerdict::Fatal(format!("`gh` lacks permission for the request: {detail}"));
    }
    let exit = output
        .exit_code
        .map_or_else(|| "signal".to_string(), |code| code.to_string());
    GhVerdict::Transient(format!(
        "`gh` exited {exit} without an HTTP response{}",
        body_snippet(detail)
    ))
}

fn body_snippet(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return String::new();
    }
    let snippet: String = flat.chars().take(200).collect();
    if flat.chars().count() > 200 {
        format!(": {snippet}…")
    } else {
        format!(": {snippet}")
    }
}
