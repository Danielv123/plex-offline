//! OS integration: single instance, autostart, logging, free disk space. STUB.
use std::path::Path;

/// Free bytes on the volume containing `path`.
pub fn free_space(_path: &Path) -> Option<u64> {
    None
}
/// Enable/disable start with Windows (HKCU Run key).
pub fn set_autostart(_enabled: bool) -> anyhow::Result<()> {
    Ok(())
}
