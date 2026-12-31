//! The `org` target: discover an organisation's repositories through its cached
//! repo list, select them with the include/exclude, archived/fork and
//! `max_repos` filters, then poll each selected repository like a `repo` target
//! (newly opened issues and PRs) under the shared request budget.

use std::path::Path;

use super::org_cache::{
    OrgRepo,
    OrgRepoCache,
    load_org_cache,
    save_org_cache,
};
use super::poll::{
    ApiError,
    PollCtx,
    fetch_pages_from,
};
use super::poll_expand::{
    ExpandedChild,
    poll_children,
};
use super::targets::NurtureTarget;

/// Poll an `org` target: refresh the cached repo list when stale, select the
/// repositories and poll each as a repository listing.
pub(super) async fn poll_org(
    p: &mut PollCtx<'_>,
    viewer: &str,
    target: &NurtureTarget,
) -> std::result::Result<(), ApiError> {
    let NurtureTarget::Org {
        org,
        include_repos,
        exclude_repos,
        include_archived,
        include_forks,
        max_repos,
    } = target
    else {
        unreachable!("poll_org is called only for an org target");
    };
    let key = target.id();
    let repos = org_repos(p, org).await?;
    // Say so when an include_repos entry names nothing in the org, so a typo or
    // a renamed repository is visible in `nurture_status` instead of silently
    // watching fewer repositories than asked.
    let unmatched: Vec<&str> = include_repos
        .iter()
        .map(String::as_str)
        .filter(|wanted| {
            !repos
                .iter()
                .any(|repo| repo_matches(&repo.full_name, wanted))
        })
        .collect();
    if !unmatched.is_empty() {
        p.state.notes.push(format!(
            "org {org}: include_repos matched no repository: {}",
            unmatched.join(", ")
        ));
    }
    let selected = select_repos(
        &repos,
        include_repos,
        exclude_repos,
        *include_archived,
        *include_forks,
        *max_repos,
    );
    if selected.is_empty() {
        p.state
            .notes
            .push(format!("org {org}: no repositories selected to poll"));
    }
    let children: Vec<ExpandedChild> = selected
        .into_iter()
        .map(|repo| ExpandedChild::Repo {
            full_name: repo.full_name.clone(),
        })
        .collect();
    let pass = poll_children(p, viewer, &key, &children).await;
    match pass.error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The org's repository list from the cache, refreshed when it is missing or
/// older than `nurture.org_repo_cache_refresh_secs`.
///
/// A refresh interrupted by the request budget saves its page and accumulated
/// repositories and resumes there next poll. A refresh that fails transiently,
/// on a rate limit or on a 5xx serves the last complete list with a status note
/// instead of failing the poll; an authentication, permission or not-found
/// failure is returned as it is. Cache reads and writes are small files but run
/// on the blocking pool so a slow disk cannot stall the async poll loop.
async fn org_repos(p: &mut PollCtx<'_>, org: &str) -> std::result::Result<Vec<OrgRepo>, ApiError> {
    let refresh_secs = p.ctx.nurture.org_repo_cache_refresh_secs.max(1);
    let load_dir = p.state_dir.to_path_buf();
    let load_org = org.to_string();
    let loaded = tokio::task::spawn_blocking(move || load_org_cache(&load_dir, &load_org))
        .await
        .ok()
        .flatten();
    let mut cache = loaded.unwrap_or_else(|| OrgRepoCache::new(org));
    let fresh = cache
        .fetched_at
        .is_some_and(|at| p.now < at.saturating_add(refresh_secs));
    if fresh && !cache.refresh_in_progress() {
        return Ok(cache.repos);
    }
    if !cache.refresh_in_progress() {
        cache.next_page = 1;
        cache.pending.clear();
    }
    let path = format!("orgs/{org}/repos");
    let query = [("type", "all"), ("sort", "full_name")];
    let batch = match fetch_pages_from(p, &path, &query, cache.next_page.max(1)).await {
        Ok(batch) => batch,
        Err(err @ (ApiError::Transient(_) | ApiError::RateLimited(_)))
            if cache.fetched_at.is_some() =>
        {
            // Serve the stale list rather than failing the poll; the next poll
            // retries the refresh. Any partial refresh already on disk is left
            // untouched so the retry resumes at its stored page.
            let detail = err.message().unwrap_or("transient failure");
            p.state.notes.push(format!(
                "org {org}: repo list refresh failed ({detail}); using the cached list"
            ));
            return Ok(cache.repos);
        }
        Err(err) => return Err(err),
    };
    for item in &batch.items {
        if let Some(repo) = OrgRepo::from_json(item) {
            cache.pending.push(repo);
        }
    }
    if !batch.complete {
        cache.next_page = batch.resume_page;
        save_cache(p.state_dir, cache).await?;
        return Err(ApiError::BudgetExhausted);
    }
    let repos = std::mem::take(&mut cache.pending);
    cache.next_page = 1;
    cache.fetched_at = Some(p.now);
    let to_save = OrgRepoCache {
        repos: repos.clone(),
        ..cache
    };
    save_cache(p.state_dir, to_save).await?;
    Ok(repos)
}

async fn save_cache(state_dir: &Path, cache: OrgRepoCache) -> std::result::Result<(), ApiError> {
    let dir = state_dir.to_path_buf();
    tokio::task::spawn_blocking(move || save_org_cache(&dir, &cache))
        .await
        .map_err(|err| ApiError::Fatal(format!("saving the org repo cache: {err}")))?
        .map_err(|err| ApiError::Fatal(format!("saving the org repo cache: {err:#}")))
}

/// Select the repositories of an org target: drop excluded ones, keep only
/// `include_repos` entries when that list is non-empty, and drop archived or
/// forked repositories unless the matching flag is set or the repository is
/// named explicitly in `include_repos`. The result is sorted by name and capped
/// at `max_repos`.
pub(super) fn select_repos<'a>(
    repos: &'a [OrgRepo],
    include_repos: &[String],
    exclude_repos: &[String],
    include_archived: bool,
    include_forks: bool,
    max_repos: usize,
) -> Vec<&'a OrgRepo> {
    let mut sorted: Vec<&OrgRepo> = repos.iter().collect();
    sorted.sort_by_key(|repo| repo.full_name.to_ascii_lowercase());
    sorted
        .into_iter()
        .filter(|repo| {
            if exclude_repos
                .iter()
                .any(|wanted| repo_matches(&repo.full_name, wanted))
            {
                return false;
            }
            let named = include_repos
                .iter()
                .any(|wanted| repo_matches(&repo.full_name, wanted));
            if !include_repos.is_empty() && !named {
                return false;
            }
            if repo.archived && !(include_archived || named) {
                return false;
            }
            if repo.fork && !(include_forks || named) {
                return false;
            }
            true
        })
        .take(max_repos)
        .collect()
}

/// Whether `full_name` matches an org repo filter entry, either `owner/name`
/// or a bare `name`, case-insensitively.
fn repo_matches(full_name: &str, wanted: &str) -> bool {
    full_name.eq_ignore_ascii_case(wanted)
        || full_name
            .split_once('/')
            .is_some_and(|(_, name)| name.eq_ignore_ascii_case(wanted))
}
