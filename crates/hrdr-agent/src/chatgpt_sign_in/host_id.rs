//! This machine's `ext_agent_host_id`, minted once and kept.

use std::path::Path;

use anyhow::{
    Context,
    Result,
    anyhow,
};
use rand::RngExt;
use serde::{
    Deserialize,
    Serialize,
};

use crate::store_lock::{
    StoreKind,
    StoreLock,
};

#[derive(Serialize, Deserialize)]
struct HostFile {
    ext_agent_host_id: String,
}

/// The id stored at `path`, minting and saving one if there is none.
///
/// A file that is there but holds no id is an error and is left alone.
pub(super) fn load_or_mint(path: &Path) -> Result<String> {
    let parent = path.parent().context("the host id path has no directory")?;
    crate::auth::create_dir_owner_only(parent).context("creating the host id directory")?;
    let _lock = StoreLock::acquire(path, StoreKind::SmallFileRewrite, false)?;
    let unusable = || {
        anyhow!(
            "{} does not hold a host id; move it away to mint a new one",
            path.display()
        )
    };
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let file: HostFile = serde_json::from_str(&text).map_err(|_| unusable())?;
            if !file.ext_agent_host_id.starts_with("urn:uuid:") {
                return Err(unusable());
            }
            Ok(file.ext_agent_host_id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let file = HostFile {
                ext_agent_host_id: format!("urn:uuid:{}", uuid_v4()),
            };
            let json = serde_json::to_vec_pretty(&file).context("serializing the host id")?;
            crate::write_atomic(path, &json).context("saving the host id")?;
            Ok(file.ext_agent_host_id)
        }
        Err(e) => Err(e).context("reading the host id"),
    }
}

/// A random (version 4) UUID in its hyphenated form.
fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}
