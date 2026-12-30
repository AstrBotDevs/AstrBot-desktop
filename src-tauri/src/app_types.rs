use serde::Deserialize;
#[cfg(target_os = "windows")]
use std::sync::{atomic::AtomicU64, Condvar};
use std::{
    env,
    path::PathBuf,
    process::Child,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
};
use tauri::menu::{CheckMenuItem, MenuItem};

use crate::{
    backend, desktop_auth::DesktopSessionSecret, exit_state, process_control, DEFAULT_BACKEND_URL,
};

#[derive(Clone)]
pub(crate) struct TrayMenuState {
    pub(crate) toggle_item: MenuItem<tauri::Wry>,
    pub(crate) reload_item: MenuItem<tauri::Wry>,
    pub(crate) restart_backend_item: MenuItem<tauri::Wry>,
    pub(crate) launch_at_login_item: CheckMenuItem<tauri::Wry>,
    pub(crate) silent_launch_item: CheckMenuItem<tauri::Wry>,
    #[cfg(not(windows))]
    pub(crate) close_behavior_item: CheckMenuItem<tauri::Wry>,
    #[cfg(windows)]
    pub(crate) close_behavior_item: MenuItem<tauri::Wry>,
    pub(crate) plugin_ui_extensions_item: CheckMenuItem<tauri::Wry>,
    pub(crate) clear_plugin_ui_extension_grants_item: MenuItem<tauri::Wry>,
    pub(crate) quit_item: MenuItem<tauri::Wry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeManifest {
    pub(crate) python: Option<String>,
    pub(crate) entrypoint: Option<String>,
    pub(crate) desktop_version: Option<String>,
    pub(crate) core_version: Option<String>,
    pub(crate) webui: Option<RuntimeWebuiAttestation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeWebuiAttestation {
    pub(crate) version: String,
    pub(crate) index_sha256: String,
    pub(crate) entry_assets: Vec<RuntimeWebuiEntryDigest>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct RuntimeWebuiEntryDigest {
    pub(crate) path: String,
    pub(crate) sha256: String,
}

#[derive(Debug)]
pub(crate) struct LaunchPlan {
    pub(crate) cmd: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) root_dir: Option<PathBuf>,
    pub(crate) webui_dir: Option<PathBuf>,
    pub(crate) webui_cache_version: Option<String>,
    pub(crate) packaged_core_version: Option<String>,
    pub(crate) packaged_webui_index_sha256: Option<String>,
    pub(crate) packaged_webui_entry_digests: Option<Vec<RuntimeWebuiEntryDigest>>,
    pub(crate) startup_heartbeat_path: Option<PathBuf>,
    pub(crate) packaged_mode: bool,
}

#[derive(Debug)]
pub(crate) struct BackendState {
    pub(crate) child: Mutex<Option<Child>>,
    /// Session-local Win32 shutdown event bound to the currently tracked packaged child PID.
    #[cfg(target_os = "windows")]
    pub(crate) shutdown_event: Mutex<Option<(u32, process_control::WindowsShutdownEvent)>>,
    /// Win32 Job Object owning the currently tracked backend process tree for kernel-level
    /// descendant tracking and termination without PID-reuse races.
    #[cfg(target_os = "windows")]
    pub(crate) process_job: Mutex<Option<(u32, Arc<process_control::WindowsProcessJob>)>>,
    /// Monotonic ownership token assigned to each in-flight `ActiveBackendStop` so a
    /// finishing stop guard can never clear a newer concurrent stop's registration.
    #[cfg(target_os = "windows")]
    pub(crate) next_stop_id: AtomicU64,
    /// Coordinates an in-flight Windows backend stop without holding `child` across waits,
    /// so `WM_QUERYENDSESSION` never blocks behind a multi-second graceful stop.
    #[cfg(target_os = "windows")]
    pub(crate) active_stop: Mutex<Option<process_control::ActiveBackendStop>>,
    #[cfg(target_os = "windows")]
    pub(crate) active_stop_cv: Condvar,
    /// Retains the reaped launcher handle and tracked descendants when post-exit descendant
    /// cleanup fails so retries re-run descendant termination before reporting stopped.
    #[cfg(target_os = "windows")]
    pub(crate) pending_descendant_cleanup: Mutex<Option<process_control::PendingDescendantCleanup>>,
    /// Identity of the last process this shell spawned, captured while it was still
    /// running. Kept separately from `child` because the `Child` handle is consumed or
    /// dropped while the OS may still be tearing the process down.
    pub(crate) last_spawned_identity: Mutex<Option<process_control::ProcessIdentity>>,
    pub(crate) backend_url: String,
    /// Keep a timed-out DNS worker reserved until it finishes, so retries stay bounded.
    pub(crate) endpoint_resolver: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) restart_auth_token: Mutex<Option<String>>,
    pub(crate) desktop_session_secret: DesktopSessionSecret,
    pub(crate) startup_loading_mode: Mutex<Option<&'static str>>,
    pub(crate) log_rotator_stop: Mutex<Option<Arc<AtomicBool>>>,
    pub(crate) exit_state: Mutex<exit_state::ExitStateMachine>,
    pub(crate) is_spawning: AtomicBool,
    pub(crate) is_restarting: AtomicBool,
    /// PID the current restart flow stopped, or 0 when nothing was stopped. Set before
    /// the stop so the flow can confirm that exact process left the OS before respawning.
    pub(crate) restart_stop_pid: AtomicU32,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BackendBridgeState {
    pub(crate) running: bool,
    pub(crate) spawning: bool,
    pub(crate) restarting: bool,
    pub(crate) can_manage: bool,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct BackendBridgeResult {
    pub(crate) ok: bool,
    pub(crate) reason: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DesktopAuthBridgeResult {
    pub(crate) ok: bool,
    pub(crate) token: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) reason: Option<String>,
}

pub(crate) struct AtomicFlagGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> AtomicFlagGuard<'a> {
    pub(crate) fn try_set(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self { flag })
    }
}

impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Relaxed);
    }
}

impl Default for BackendState {
    fn default() -> Self {
        Self {
            child: Mutex::new(None),
            #[cfg(target_os = "windows")]
            shutdown_event: Mutex::new(None),
            #[cfg(target_os = "windows")]
            process_job: Mutex::new(None),
            #[cfg(target_os = "windows")]
            next_stop_id: AtomicU64::new(1),
            #[cfg(target_os = "windows")]
            active_stop: Mutex::new(None),
            #[cfg(target_os = "windows")]
            active_stop_cv: Condvar::new(),
            #[cfg(target_os = "windows")]
            pending_descendant_cleanup: Mutex::new(None),
            last_spawned_identity: Mutex::new(None),
            backend_url: backend::config::normalize_backend_url(
                &env::var("ASTRBOT_BACKEND_URL")
                    .unwrap_or_else(|_| DEFAULT_BACKEND_URL.to_string()),
                DEFAULT_BACKEND_URL,
            ),
            endpoint_resolver: Mutex::new(None),
            restart_auth_token: Mutex::new(None),
            desktop_session_secret: DesktopSessionSecret::generate()
                .expect("failed to generate secure desktop session secret"),
            startup_loading_mode: Mutex::new(None),
            log_rotator_stop: Mutex::new(None),
            exit_state: Mutex::new(exit_state::ExitStateMachine::default()),
            is_spawning: AtomicBool::new(false),
            is_restarting: AtomicBool::new(false),
            restart_stop_pid: AtomicU32::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::AtomicFlagGuard;

    #[test]
    fn atomic_flag_guard_try_set_rejects_double_set_until_drop() {
        let flag = AtomicBool::new(false);

        let guard = AtomicFlagGuard::try_set(&flag).expect("first set should succeed");
        assert!(flag.load(Ordering::Relaxed));
        assert!(AtomicFlagGuard::try_set(&flag).is_none());

        drop(guard);
        assert!(!flag.load(Ordering::Relaxed));
        assert!(AtomicFlagGuard::try_set(&flag).is_some());
    }
}
