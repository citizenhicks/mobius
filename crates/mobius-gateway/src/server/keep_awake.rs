//! Prevents macOS idle system sleep while this gateway has active work (running turns,
//! sleeping turns, or background commands). On non-macOS hosts this is a no-op.

use crate::host::GatewayHost;

#[cfg(target_os = "macos")]
const RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct KeepAwake {
    child: Option<std::process::Child>,
}

#[cfg(target_os = "macos")]
impl KeepAwake {
    fn set_active(&mut self, active: bool) {
        if !active {
            self.release();
            return;
        }
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(_)) | Err(_) => self.child = None,
            }
        }
        let pid = std::process::id().to_string();
        match std::process::Command::new("/usr/bin/caffeinate")
            .args(["-i", "-w", &pid])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => self.child = Some(child),
            Err(error) => {
                tracing::debug!(%error, "could not start macOS idle-sleep assertion");
            }
        }
    }

    fn release(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.kill());
            drop(child.wait());
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.release();
    }
}

/// Holds a macOS idle-sleep assertion whenever `host` reports non-idle runtime activity,
/// releasing it immediately on idle or when this future is dropped.
#[cfg(target_os = "macos")]
pub(super) async fn monitor(host: &GatewayHost) {
    let mut guard = KeepAwake::default();
    let mut changes = host.activity_changes();
    loop {
        let active = host
            .runtime_activity()
            .await
            .is_ok_and(|activity| !activity.idle);
        guard.set_active(active);
        tokio::select! {
            result = changes.changed() => {
                if result.is_err() {
                    guard.set_active(false);
                    std::future::pending::<()>().await;
                }
            }
            () = tokio::time::sleep(RECHECK_INTERVAL) => {}
        }
    }
}

/// No-op on non-macOS hosts.
#[cfg(not(target_os = "macos"))]
pub(super) async fn monitor(_host: &GatewayHost) {
    std::future::pending::<()>().await;
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::KeepAwake;

    #[test]
    fn keep_awake_starts_and_releases_cleanly() {
        let mut guard = KeepAwake::default();
        guard.set_active(true);
        assert!(guard.child.is_some());
        let pid = guard.child.as_ref().expect("caffeinate child").id();
        guard.set_active(true);
        assert_eq!(guard.child.as_ref().expect("same child").id(), pid);
        guard.set_active(false);
        assert!(guard.child.is_none());
    }
}
