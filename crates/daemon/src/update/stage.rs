//! Staging a verified bundle under the data directory.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::MAX_ASSET_BYTES;
use super::apply::make_executable;

/// Extract the bundle's daemon binary beside the manifest: one file,
/// `openbutlerd` (or `.exe`), the same ceiling as the download. An
/// archive without it cannot be applied, so staging refuses.
pub(super) fn extract_binary(bundle: &[u8], directory: &Path) -> Result<PathBuf, String> {
    let decoder = flate2::read::GzDecoder::new(bundle);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive
        .entries()
        .map_err(|error| format!("archive entries: {error}"))?
    {
        let mut entry = entry.map_err(|error| format!("archive entry: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("entry path: {error}"))?
            .into_owned();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name != "openbutlerd" && name != "openbutlerd.exe" {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| format!("entry read: {error}"))?;
        if bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err("extracted binary over the ceiling".to_owned());
        }
        let target = directory.join(name);
        std::fs::write(&target, &bytes).map_err(|error| format!("extract write: {error}"))?;
        make_executable(&target)?;
        return Ok(target);
    }
    Err("bundle carries no daemon binary".to_owned())
}

/// The staging home for a version: `<data>/updates/<version>/`.
pub(super) fn staging_dir(data_dir: &Path, version: &str) -> PathBuf {
    data_dir.join("updates").join(version)
}
