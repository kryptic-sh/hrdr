//! Watch targets and the shapes their `targets: []` objects take.
//!
//! Every target is parsed from the model's JSON with strict field checks, so a
//! typo in a target name is refused before a watch spec is saved. `issue`, `pr`
//! and `repo` targets are polled by the one-shot poll; `mine_prs` and `org`
//! targets are parsed, stored and reported, but are not polled yet.

use anyhow::{
    Result,
    anyhow,
    bail,
};
use serde::{
    Deserialize,
    Deserializer,
    Serialize,
    Serializer,
};
use serde_json::{
    Map,
    Value,
    json,
};

/// Default cap on repositories an `org` target may expand to.
pub(crate) const DEFAULT_ORG_MAX_REPOS: usize = 25;

/// Whether a repository-name component (`owner` or `name`) is a GitHub slug.
fn is_slug_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Whether `repo` is an `owner/name` slug.
pub(crate) fn is_repo_name(repo: &str) -> bool {
    repo.split_once('/').is_some_and(|(owner, name)| {
        !name.contains('/') && is_slug_component(owner) && is_slug_component(name)
    })
}

/// Whether `org` is a single GitHub owner slug.
pub(crate) fn is_org_name(org: &str) -> bool {
    is_slug_component(org)
}

/// The item state filter on a `repo` target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemState {
    Open,
    Closed,
    All,
}

impl ItemState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// One watched GitHub target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NurtureTarget {
    Issue {
        repo: String,
        number: u64,
    },
    Pr {
        repo: String,
        number: u64,
    },
    MinePrs {
        repo: String,
    },
    Repo {
        repo: String,
        include_issues: bool,
        include_prs: bool,
        authors: Vec<String>,
        labels: Vec<String>,
        state: ItemState,
    },
    Org {
        org: String,
        include_repos: Vec<String>,
        exclude_repos: Vec<String>,
        include_archived: bool,
        include_forks: bool,
        max_repos: usize,
    },
}

impl NurtureTarget {
    /// Parse one target object, refusing unknown keys, missing required fields
    /// and malformed `owner/name` / number values.
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("each nurture target must be an object"))?;
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("each nurture target needs a string `kind`"))?;
        match kind {
            "issue" | "pr" => {
                check_keys(obj, &["kind", "repo", "number"], kind)?;
                let repo = require_repo(obj)?;
                let number = require_number(obj)?;
                Ok(if kind == "issue" {
                    Self::Issue { repo, number }
                } else {
                    Self::Pr { repo, number }
                })
            }
            "mine_prs" => {
                check_keys(obj, &["kind", "repo"], kind)?;
                Ok(Self::MinePrs {
                    repo: require_repo(obj)?,
                })
            }
            "repo" => {
                check_keys(
                    obj,
                    &[
                        "kind",
                        "repo",
                        "include_issues",
                        "include_prs",
                        "authors",
                        "labels",
                        "state",
                    ],
                    kind,
                )?;
                let state_raw = obj
                    .get("state")
                    .map(|v| {
                        v.as_str()
                            .ok_or_else(|| anyhow!("repo target `state` must be a string"))
                    })
                    .transpose()?
                    .unwrap_or("open");
                let state = ItemState::parse(state_raw).ok_or_else(|| {
                    anyhow!(
                        "repo target `state` = {state_raw:?} is invalid; use \"open\", \"closed\" or \"all\""
                    )
                })?;
                Ok(Self::Repo {
                    repo: require_repo(obj)?,
                    include_issues: optional_bool(obj, "include_issues", true)?,
                    include_prs: optional_bool(obj, "include_prs", true)?,
                    authors: optional_string_list(obj, "authors")?,
                    labels: optional_string_list(obj, "labels")?,
                    state,
                })
            }
            "org" => {
                check_keys(
                    obj,
                    &[
                        "kind",
                        "org",
                        "include_repos",
                        "exclude_repos",
                        "include_archived",
                        "include_forks",
                        "max_repos",
                    ],
                    kind,
                )?;
                let org = require_string(obj, "org")?;
                if !is_org_name(&org) {
                    bail!("org target `org` = {org:?} is invalid; expected a GitHub org name");
                }
                let include_repos = optional_string_list(obj, "include_repos")?;
                let exclude_repos = optional_string_list(obj, "exclude_repos")?;
                for repo in include_repos.iter().chain(exclude_repos.iter()) {
                    if !is_org_name(repo) && !is_repo_name(repo) {
                        bail!(
                            "org target repo filter {repo:?} is invalid; expected \"name\" or \"owner/name\""
                        );
                    }
                }
                let max_repos = match obj.get("max_repos") {
                    None | Some(Value::Null) => DEFAULT_ORG_MAX_REPOS,
                    Some(v) => v
                        .as_u64()
                        .filter(|n| *n >= 1)
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            anyhow!("org target `max_repos` must be a whole number ≥ 1")
                        })?,
                };
                Ok(Self::Org {
                    org,
                    include_repos,
                    exclude_repos,
                    include_archived: optional_bool(obj, "include_archived", false)?,
                    include_forks: optional_bool(obj, "include_forks", false)?,
                    max_repos,
                })
            }
            other => bail!(
                "unknown nurture target kind {other:?}; expected issue, pr, mine_prs, repo or org"
            ),
        }
    }

    /// Canonical JSON form, as saved in the watch spec and shown by status.
    pub(crate) fn to_value(&self) -> Value {
        match self {
            Self::Issue { repo, number } => {
                json!({"kind": "issue", "repo": repo, "number": number})
            }
            Self::Pr { repo, number } => json!({"kind": "pr", "repo": repo, "number": number}),
            Self::MinePrs { repo } => json!({"kind": "mine_prs", "repo": repo}),
            Self::Repo {
                repo,
                include_issues,
                include_prs,
                authors,
                labels,
                state,
            } => json!({
                "kind": "repo",
                "repo": repo,
                "include_issues": include_issues,
                "include_prs": include_prs,
                "authors": authors,
                "labels": labels,
                "state": state.as_str(),
            }),
            Self::Org {
                org,
                include_repos,
                exclude_repos,
                include_archived,
                include_forks,
                max_repos,
            } => json!({
                "kind": "org",
                "org": org,
                "include_repos": include_repos,
                "exclude_repos": exclude_repos,
                "include_archived": include_archived,
                "include_forks": include_forks,
                "max_repos": max_repos,
            }),
        }
    }

    /// Whether this target kind is polled by the one-shot poll. `mine_prs` and
    /// `org` are accepted in a spec but reported as not polled yet.
    pub(crate) fn is_pollable(&self) -> bool {
        !matches!(self, Self::MinePrs { .. } | Self::Org { .. })
    }

    /// A status note when this target kind is accepted but not polled yet.
    pub(crate) fn unsupported_note(&self) -> Option<String> {
        match self {
            Self::MinePrs { repo } => Some(format!("mine_prs {repo} is not polled yet")),
            Self::Org { org, .. } => Some(format!(
                "org {org} is not polled yet (org discovery is not available yet)"
            )),
            _ => None,
        }
    }

    /// Stable identity of this target inside one watch: cursor state is keyed by
    /// it, and a filter change gets fresh state instead of a false event.
    ///
    /// List components are JSON-encoded so a value containing `,` or `=` cannot
    /// collide with a different list.
    pub(crate) fn id(&self) -> String {
        match self {
            Self::Issue { repo, number } => format!("issue:{repo}#{number}"),
            Self::Pr { repo, number } => format!("pr:{repo}#{number}"),
            Self::MinePrs { repo } => format!("mine_prs:{repo}"),
            Self::Repo {
                repo,
                include_issues,
                include_prs,
                authors,
                labels,
                state,
            } => format!(
                "repo:{repo}?include_issues={include_issues}&include_prs={include_prs}\
                 &authors={}&labels={}&state={}",
                canonical_list(authors),
                canonical_list(labels),
                state.as_str()
            ),
            Self::Org {
                org,
                include_repos,
                exclude_repos,
                include_archived,
                include_forks,
                max_repos,
            } => format!(
                "org:{org}?include_repos={}&exclude_repos={}&\
                 include_archived={include_archived}&include_forks={include_forks}\
                 &max_repos={max_repos}",
                canonical_list(include_repos),
                canonical_list(exclude_repos),
            ),
        }
    }

    /// A one-line label for status output and error messages.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Issue { repo, number } => format!("issue {repo}#{number}"),
            Self::Pr { repo, number } => format!("pr {repo}#{number}"),
            Self::MinePrs { repo } => format!("mine_prs {repo}"),
            Self::Repo { repo, .. } => format!("repo {repo}"),
            Self::Org { org, .. } => format!("org {org}"),
        }
    }
}

impl Serialize for NurtureTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NurtureTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

fn canonical_list(items: &[String]) -> String {
    let mut sorted: Vec<&str> = items.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    serde_json::to_string(&sorted).unwrap_or_default()
}

fn check_keys(obj: &Map<String, Value>, allowed: &[&str], kind: &str) -> Result<()> {
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    bail!(
        "unknown {kind} target field(s): {} (allowed: {})",
        unknown.join(", "),
        allowed.join(", ")
    );
}

fn require_string(obj: &Map<String, Value>, key: &str) -> Result<String> {
    let raw = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("target needs a string `{key}`"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("target `{key}` must be non-empty");
    }
    Ok(trimmed.to_string())
}

fn require_repo(obj: &Map<String, Value>) -> Result<String> {
    let repo = require_string(obj, "repo")?;
    if !is_repo_name(&repo) {
        bail!("target `repo` = {repo:?} is invalid; expected \"owner/name\"");
    }
    Ok(repo)
}

fn require_number(obj: &Map<String, Value>) -> Result<u64> {
    obj.get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1)
        .ok_or_else(|| anyhow!("target needs a whole `number` ≥ 1"))
}

fn optional_bool(obj: &Map<String, Value>, key: &str, default: bool) -> Result<bool> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => bail!("target `{key}` must be true or false"),
    }
}

fn optional_string_list(obj: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("target `{key}` entries must be non-empty strings"))?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => bail!("target `{key}` must be an array of strings"),
    }
}
