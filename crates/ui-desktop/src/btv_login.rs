//! Spawn the `btv-login` helper and wait for it to capture a subscriber KS.
//!
//! The helper is a separate process (see the `btv-login` crate) because its
//! WebView needs a GTK main loop that cannot share this app's winit/wgpu one —
//! the same reason the mpv subprocess exists. It writes the KS to the store
//! `BouyguesOperator` reads, so after this returns `Ok` the operator picks it up
//! on rebuild or `reload_subscriber_ks`.

use frenchetv_core::operator::bouygues;
use std::path::PathBuf;
use std::process::Command;

/// The helper binary, looked for next to this executable first (how it ships,
/// and where `cargo build -p btv-login` puts it alongside `ui-desktop` in the
/// target dir), then on `PATH` as a last resort. Note `cargo run -p ui-desktop`
/// does NOT build the helper — build it too, or use `cargo build --workspace`.
fn binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("btv-login");
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from("btv-login")
}

/// Run the B.tv login window and block until it exits. `Ok` means a fresh
/// subscriber KS was written to the store; `Err` carries a user-facing message.
/// `refresh` rejects the currently-stored (stale) KS, for the re-login path.
pub fn run(refresh: bool) -> Result<(), String> {
    let ks = bouygues::subscriber_ks_path()
        .ok_or("Impossible de déterminer le dossier de configuration.")?;
    let profile = bouygues::webview_profile_dir()
        .ok_or("Impossible de déterminer le dossier de configuration.")?;
    if let Some(parent) = ks.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Impossible de créer le dossier B.tv : {e}"))?;
    }

    let bin = binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--ks-out").arg(&ks).arg("--profile").arg(&profile);
    if refresh {
        cmd.arg("--refresh");
    }
    let status = cmd.status().map_err(|e| {
        format!(
            "Impossible de lancer la connexion B.tv ({}) : {e}",
            bin.display()
        )
    })?;

    match status.code() {
        Some(0) => Ok(()),
        Some(1) => Err("Connexion B.tv annulée.".into()),
        Some(2) => Err("Délai de connexion B.tv dépassé.".into()),
        _ => Err("La connexion B.tv a échoué.".into()),
    }
}
