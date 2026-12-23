//! The `attachments` argument of a delegated message: its schema and the
//! reading and checking of the files it names.

use super::*;

/// The JSON schema entry both `task` and `session_message` publish for their
/// `attachments` argument — one spelling, so a model that learned it on one has
/// learned it on the other.
pub(super) fn attachments_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Optional image/PDF files to hand the sub-agent, by path (relative to your working directory, or absolute). It SEES them, exactly as you see an image you were sent — so pass the screenshot of the failure, the design mock, the scanned spec, instead of describing it. Only real PNG/JPEG/GIF/WebP images and PDFs qualify, decided by the file's bytes and never its extension; anything else is text the sub-agent can `read` itself. A path that is missing, unreadable, of another type, too large, or that the sub-agent's model cannot see fails this call and starts nothing — fix it and call again."
    })
}

/// The `attachments` argument, read off disk into the images/PDFs a delegated
/// message will carry.
///
/// The model can only name paths — it has no way to hand over bytes — so the
/// reading happens here on its behalf, and therefore under the same guards its
/// own `read` tool passes:
///
/// * [`hrdr_tools::ToolContext::resolve_read`] answers the sandbox, so a jailed
///   agent can attach only what it may read. Without it this would be a second,
///   unguarded way to get a file's contents in front of a model.
/// * [`hrdr_tools::read_attach_media`] refuses secret/credential files and
///   decides the type by leading bytes rather than extension. It is the same
///   function an `@shot.png` mention goes through, which is what makes a file
///   attached by the model and the same file attached by the user the same
///   [`Attachment`](hrdr_llm::media::Attachment) — one reader, no second
///   spelling of what "attachable" means.
///
/// The whole set then goes through the REAL request gate
/// ([`hrdr_llm::media::check_attachments`]), called with what the receiving
/// sub-agent's own client will call it with: its model, that model's input
/// modalities, and the configured per-attachment ceiling. So an oversized PDF or
/// an image bound for a text-only sub-agent is refused HERE, in a tool result the
/// model reads and can act on, instead of several rounds later when the
/// sub-agent's first request is built and the run dies with nothing done. No
/// limit is restated: the check is a call to the gate that would have judged it.
///
/// All-or-nothing, and before anything is spawned: a sub-agent briefed to look at
/// a screenshot it was never handed does the wrong work confidently, and this
/// error is the last place that can still say so.
pub(super) fn attachments_arg(
    args: &serde_json::Value,
    ctx: &hrdr_tools::ToolContext,
    model: &str,
    max_attachment_bytes: Option<usize>,
) -> Result<Vec<hrdr_llm::media::Attachment>> {
    // Cache-only, provider-agnostic: the same lookup
    // `hrdr_llm::Client::check_attachments` makes when it builds the sub-agent's
    // first request, so this refuses exactly what that would refuse and no more
    // — a model the catalog has never heard of is allowed through on both paths.
    let accepts = hrdr_llm::catalog::input_modalities_cached(None, model);
    attachments_arg_against(args, ctx, model, accepts.as_deref(), max_attachment_bytes)
}

/// [`attachments_arg`] with the receiving model's input modalities already in
/// hand.
///
/// Split out for the tests, which have no other way in: the catalog those
/// modalities come from is pinned by a process-global env var
/// (`HRDR_MODELS_PATH`), so a test that seeded one would change what every other
/// test in the binary reads from it.
pub(super) fn attachments_arg_against(
    args: &serde_json::Value,
    ctx: &hrdr_tools::ToolContext,
    model: &str,
    accepts: Option<&[String]>,
    max_attachment_bytes: Option<usize>,
) -> Result<Vec<hrdr_llm::media::Attachment>> {
    let Some(value) = args.get("attachments").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "`attachments` takes an array of file paths, e.g. [\"docs/shot.png\"] — got {value}"
        )
    })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let path = item
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "every `attachments` entry is one file path, e.g. [\"docs/shot.png\"] — got {item}"
                )
            })?;
        // The sandbox first: this must not reach a file the `read` tool would
        // refuse this agent.
        ctx.resolve_read(path)?;
        let label = hrdr_tools::display_path(std::path::Path::new(path), ctx.unix_style_paths);
        match hrdr_tools::read_attach_media(path, &ctx.cwd, ctx.unix_style_paths) {
            Ok(Some(attachment)) => out.push(attachment),
            Ok(None) => bail!(
                "can't attach {label}: its leading bytes are not PNG, JPEG, GIF, WebP or PDF (the \
                 extension is never consulted). Only those five can be attached — put anything \
                 else in the message text (`prompt` for `agent`, `message` for `session_message`), or \
                 name the path there and let the sub-agent `read` it."
            ),
            Err(e) => bail!("can't attach {label}: {e:#}"),
        }
    }
    if !out.is_empty() {
        let mut probe = hrdr_llm::ChatMessage::user("");
        probe.attachments = out.clone();
        hrdr_llm::media::check_attachments(
            model,
            accepts,
            std::slice::from_ref(&probe),
            max_attachment_bytes,
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "can't attach that to a sub-agent on {model}: {e}. Nothing was queued or started — \
                 drop that file from `attachments` (describe it in the message text instead), or \
                 run the sub-agent on a model that takes it."
            )
        })?;
    }
    Ok(out)
}
