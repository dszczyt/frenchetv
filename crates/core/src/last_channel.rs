//! The channel last played fullscreen, reopened at the next launch.
//!
//! One small file per operator, next to the config rather than inside it: this
//! is written on every channel change, and a write cut short — a TV stick
//! unplugged — must not be able to take the account settings with it. Per
//! operator because channel ids mean nothing to another one.

use std::path::PathBuf;

fn path(operator: &str) -> Option<PathBuf> {
    crate::paths::config_dir().map(|d| d.join(format!("last_channel_{operator}")))
}

/// Id of the channel last saved for `operator` (an `OperatorKind::config_str`).
pub fn load(operator: &str) -> Option<String> {
    let id = std::fs::read_to_string(path(operator)?).ok()?;
    (!id.is_empty()).then_some(id)
}

/// Best-effort: failing to remember a channel must never disturb playback.
pub fn save(operator: &str, channel_id: &str) {
    let Some(path) = path(operator) else {
        tracing::warn!("last channel: cannot determine file path");
        return;
    };
    let written = match path.parent() {
        Some(dir) => std::fs::create_dir_all(dir),
        None => Ok(()),
    }
    .and_then(|()| std::fs::write(&path, channel_id));
    if let Err(e) = written {
        tracing::warn!("last channel: failed to write {}: {}", path.display(), e);
    }
}
