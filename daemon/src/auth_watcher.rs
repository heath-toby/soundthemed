//! Watch the system journal for authentication events.
//!
//! Each match emits a distinct SoundEvent so the user hears a tone they
//! can distinguish without seeing a visual indicator. Signatures verified
//! against live journal lines:
//!
//!   * swaylock wrong password:
//!     `swaylock[PID]: pam_unix(swaylock:auth): authentication failure; ...`
//!     → ScreenLockAuthFailed (double 500 ms beep by default)
//!
//!   * polkit wrong password (via the agent-helper PAM stack, per attempt):
//!     `polkit-agent-helper-1[PID]: pam_unix(polkit-1:auth): authentication
//!     failure; ...`
//!     → AuthFailed
//!
//!   * polkit successful authentication (one-shot per agent dialog):
//!     `pkexec[PID]: pam_unix(polkit-1:session): session opened for user
//!     root(uid=0) by Toby(uid=1000)`
//!     → AuthSucceeded
//!     (polkitd 128 removed the earlier "successfully authenticated as
//!     unix-user:" line. The PAM session-opened message is the only
//!     journal-visible success signal left; it fires once per pkexec-
//!     driven polkit elevation. GUI polkit actions that don't spawn a
//!     child (e.g. a NetworkManager setting toggled via a daemon) won't
//!     log a session-opened and are therefore silent — upstream polkitd
//!     no longer exposes those successes to the journal at all.)
//!
//! Implementation: spawn `journalctl -b -f -o cat --since now` as a child
//! process and scan its stdout line by line. This avoids pulling in a
//! journal-API crate.

use soundthemed_shared::sound_ids::SoundEvent;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

const SWAYLOCK_FAIL: &str = "pam_unix(swaylock:auth): authentication failure";
const POLKIT_FAIL: &str = "pam_unix(polkit-1:auth): authentication failure";
const POLKIT_OK: &str = "pam_unix(polkit-1:session): session opened";

/// Start watching the journal for auth events.
pub async fn watch(tx: mpsc::Sender<SoundEvent>) {
    if let Err(e) = watch_inner(tx).await {
        log::error!("auth-watcher error: {e}");
    }
}

async fn watch_inner(tx: mpsc::Sender<SoundEvent>) -> std::io::Result<()> {
    log::info!("auth-watcher: tailing journal for auth events");

    let mut child = Command::new("journalctl")
        .args(["-b", "-f", "-o", "cat", "--since", "now"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let stdout = child.stdout.take().expect("journalctl stdout piped");
    let mut lines = BufReader::new(stdout).lines();

    while let Some(line) = lines.next_line().await? {
        let event = if line.contains(SWAYLOCK_FAIL) {
            log::info!("auth-watcher: swaylock password failure");
            SoundEvent::ScreenLockAuthFailed
        } else if line.contains(POLKIT_FAIL) {
            log::info!("auth-watcher: polkit auth failure");
            SoundEvent::AuthFailed
        } else if line.contains(POLKIT_OK) {
            log::info!("auth-watcher: polkit auth success");
            SoundEvent::AuthSucceeded
        } else {
            continue;
        };
        if tx.send(event).await.is_err() {
            break;
        }
    }

    // journalctl exited (shouldn't under normal use); let the task end so
    // main gets notified and the watcher can be respawned if desired.
    let _ = child.kill().await;
    Ok(())
}
