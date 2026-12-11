//! Reading a key from a file.

use std::path::Path;

use alloy_primitives::B256;
use anyhow::Context;

/// Reads a 32-byte key from a file that holds it in hex. Keys are never
/// taken from the command line or the environment, where other processes
/// can see them, and a file others can read is refused.
pub fn read(path: &Path) -> anyhow::Result<B256> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .permissions()
            .mode();
        anyhow::ensure!(
            mode & 0o077 == 0,
            "{} can be read by others; set its mode to 600",
            path.display()
        );
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.trim()
        .parse::<B256>()
        .map_err(|_| anyhow::anyhow!("{} does not hold 32 bytes in hex", path.display()))
}
