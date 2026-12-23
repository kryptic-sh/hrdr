//! The `hrdr models` command.

use anyhow::Result;
use hrdr_agent::AgentConfig;

/// Print available model ids, one per line.
/// `hrdr models` — every model this machine can actually reach, one
/// `provider://model` identity per line, ready to paste into `--model`.
///
/// It lists ALL providers, not the one in effect: which provider you happen to be
/// on has nothing to do with which ones you are set up for, and the whole point of
/// the listing is to find the identity to switch to. The refresh is awaited here
/// (unlike the session's background one) because it IS the command — with fresh
/// per-provider caches it costs nothing, and on a cold one it is the difference
/// between a real answer and an empty list.
pub(super) async fn list_models(config: AgentConfig) -> Result<()> {
    hrdr_agent::refresh_models(config.clone()).await;
    let active = config.model.provider().as_str().to_string();
    for m in hrdr_agent::available_models(&config, Some(&active)) {
        println!("{}://{}", m.provider, m.model);
    }
    Ok(())
}
