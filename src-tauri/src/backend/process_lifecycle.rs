#[cfg(target_os = "windows")]
use std::time::Instant;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use tauri::{AppHandle, Manager};

use crate::{
    append_desktop_log, append_restart_log, logging, process_control, BackendState,
    BACKEND_EXIT_CONFIRM_POLL_INTERVAL_MS, BACKEND_EXIT_CONFIRM_TIMEOUT_MS, BACKEND_LOG_MAX_BYTES,
    BACKEND_LOG_ROTATION_CHECK_INTERVAL, GRACEFUL_STOP_TIMEOUT_MS, LOG_BACKUP_COUNT,
};

#[cfg(target_os = "windows")]
struct ClaimedChildStop<'a> {
    child: std::process::Child,
    abort_flag: Arc<AtomicBool>,
    stop_guard: ActiveStopGuard<'a>,
}

#[cfg(target_os = "windows")]
struct ActiveStopGuard<'a> {
    state: &'a BackendState,
    released: bool,
}

#[cfg(target_os = "windows")]
impl<'a> ActiveStopGuard<'a> {
    fn register(
        state: &'a BackendState,
        pid: u32,
        root_created_at: Option<u64>,
        abort_graceful_wait: Arc<AtomicBool>,
    ) -> Self {
        match state.active_stop.lock() {
            Ok(mut guard) => {
                *guard = Some(process_control::ActiveBackendStop {
                    pid,
                    root_created_at,
                    abort_graceful_wait,
                });
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend active-stop lock poisoned on register: pid={pid}, error={error}"
                ));
                *error.into_inner() = Some(process_control::ActiveBackendStop {
                    pid,
                    root_created_at,
                    abort_graceful_wait,
                });
            }
        }
        Self {
            state,
            released: false,
        }
    }

    fn finish(mut self) {
        self.clear();
        self.released = true;
    }

    fn clear(&self) {
        match self.state.active_stop.lock() {
            Ok(mut guard) => {
                *guard = None;
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend active-stop lock poisoned on clear: {error}"
                ));
                *error.into_inner() = None;
            }
        }
        self.state.active_stop_cv.notify_all();
    }
}

#[cfg(target_os = "windows")]
impl Drop for ActiveStopGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.clear();
        }
    }
}

/// Confirm the recorded process identity independently without signalling a reused PID.
fn confirm_process_identity_exit<F>(
    identity: process_control::ProcessIdentity,
    timeout: Duration,
    log: F,
) -> Result<(), String>
where
    F: FnOnce(&str),
{
    let outcome = process_control::wait_for_process_identity_exit(
        identity,
        timeout,
        Duration::from_millis(BACKEND_EXIT_CONFIRM_POLL_INTERVAL_MS),
    );
    if outcome == process_control::ProcessExitOutcome::StillRunning {
        let error = format!(
            "Backend exit could not be confirmed after the stop request: pid={}, waited {}ms. The process may still be running or its identity may be unavailable. Wait and retry; stop it manually only after verifying it is the backend.",
            identity.pid, timeout.as_millis()
        );
        log(&error);
        return Err(error);
    }
    Ok(())
}

impl BackendState {
    pub(crate) fn stop_backend(&self) -> Result<(), String> {
        self.stop_backend_with_timeout(Duration::from_millis(GRACEFUL_STOP_TIMEOUT_MS))
    }

    /// Stop and verify both the process and endpoint before a Windows installation.
    pub(crate) fn stop_backend_before_update_install(&self) -> Result<(), String> {
        self.stop_backend().map_err(|error| {
            format!("Failed to stop backend before Windows update install: {error}")
        })?;
        self.confirm_previous_backend_exited().map_err(|error| {
            format!("Failed to confirm backend exit before Windows update install: {error}")
        })
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn has_active_stop_or_pending_descendant_cleanup(&self) -> bool {
        let active = match self.active_stop.lock() {
            Ok(guard) => guard.is_some(),
            Err(error) => error.into_inner().is_some(),
        };
        if active {
            return true;
        }
        match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard.is_some(),
            Err(error) => error.into_inner().is_some(),
        }
    }

    #[cfg(target_os = "windows")]
    fn store_pending_descendant_cleanup(&self, pending: process_control::PendingDescendantCleanup) {
        match self.pending_descendant_cleanup.lock() {
            Ok(mut guard) => *guard = Some(pending),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on store: {error}"
                ));
                *error.into_inner() = Some(pending);
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn take_pending_descendant_cleanup(&self) -> Option<process_control::PendingDescendantCleanup> {
        match self.pending_descendant_cleanup.lock() {
            Ok(mut guard) => guard.take(),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on take: {error}"
                ));
                error.into_inner().take()
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn take_pending_descendant_cleanup_for_pid(
        &self,
        pid: u32,
    ) -> Option<process_control::PendingDescendantCleanup> {
        match self.pending_descendant_cleanup.lock() {
            Ok(mut guard) => {
                if guard
                    .as_ref()
                    .is_some_and(|pending| pending.root_pid == pid)
                {
                    guard.take()
                } else {
                    None
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on take_for_pid: {error}"
                ));
                let mut inner = error.into_inner();
                if inner
                    .as_ref()
                    .is_some_and(|pending| pending.root_pid == pid)
                {
                    inner.take()
                } else {
                    None
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn restore_child_if_empty(&self, child: std::process::Child) {
        match self.child.lock() {
            Ok(mut guard) => {
                if guard.is_none() {
                    *guard = Some(child);
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend child lock poisoned when restoring child handle: {error}"
                ));
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn wait_for_active_stop_to_clear(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        let mut guard = match self.active_stop.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        while guard.is_some() {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return false;
            }
            let (next_guard, wait_result) = match self.active_stop_cv.wait_timeout(guard, remaining)
            {
                Ok(result) => result,
                Err(error) => error.into_inner(),
            };
            guard = next_guard;
            if wait_result.timed_out() && guard.is_some() {
                return false;
            }
        }
        true
    }

    #[cfg(target_os = "windows")]
    fn claim_child_for_stop(&self) -> Result<Option<ClaimedChildStop<'_>>, String> {
        let mut guard = self
            .child
            .lock()
            .map_err(|_| "Backend process lock poisoned.".to_string())?;
        let Some(child) = guard.take() else {
            return Ok(None);
        };
        let pid = child.id();
        let root_created_at = process_control::capture_child_creation_time(&child);
        let abort_flag = Arc::new(AtomicBool::new(false));
        // Register active_stop before releasing self.child (lock order: child -> active_stop)
        // so WM_QUERYENDSESSION, concurrent stops, and spawn never observe an empty gap.
        let stop_guard = ActiveStopGuard::register(self, pid, root_created_at, abort_flag.clone());
        drop(guard);
        Ok(Some(ClaimedChildStop {
            child,
            abort_flag,
            stop_guard,
        }))
    }

    #[cfg(target_os = "windows")]
    fn claim_pending_descendant_cleanup_for_stop(
        &self,
    ) -> Option<(
        process_control::PendingDescendantCleanup,
        ActiveStopGuard<'_>,
    )> {
        // Acquire active_stop before pending_descendant_cleanup (lock order: active_stop -> pending)
        // so ownership transfers atomically with zero gap where both slots are None.
        let mut active_guard = match self.active_stop.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        if active_guard.is_some() {
            return None;
        }
        let mut pending_guard = match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        let pending = pending_guard.take()?;
        *active_guard = Some(process_control::ActiveBackendStop {
            pid: pending.root_pid,
            root_created_at: pending.root_created_at,
            abort_graceful_wait: Arc::new(AtomicBool::new(false)),
        });
        drop(pending_guard);
        drop(active_guard);
        Some((
            pending,
            ActiveStopGuard {
                state: self,
                released: false,
            },
        ))
    }

    #[cfg(target_os = "windows")]
    fn retry_pending_descendant_cleanup(
        &self,
        mut pending: process_control::PendingDescendantCleanup,
        stop_guard: ActiveStopGuard<'_>,
        timeout: Duration,
    ) -> Result<(), String> {
        let pid = pending.root_pid;
        self.restart_stop_pid.store(pid, Ordering::Release);
        let identity = self.stop_identity(pid);

        let cleaned = process_control::cleanup_windows_descendants_after_exit(
            pending.root_pid,
            pending.root_created_at,
            &mut pending.descendants,
            timeout,
            &append_desktop_log,
        );
        if cleaned {
            self.clear_shutdown_event_for_pid(pid);
            drop(pending);
            stop_guard.finish();
            confirm_process_identity_exit(
                identity,
                Duration::from_millis(BACKEND_EXIT_CONFIRM_TIMEOUT_MS),
                append_restart_log,
            )?;
            return Ok(());
        }

        // Retain the launcher handle and tracked descendants before clearing active_stop.
        self.store_pending_descendant_cleanup(pending);
        stop_guard.finish();
        Err(format!(
            "Backend descendant cleanup did not complete after {}ms stop timeout.",
            timeout.as_millis()
        ))
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn stop_backend_with_timeout(&self, timeout: Duration) -> Result<(), String> {
        self.stop_backend_log_rotation_worker();

        // Atomically claim the Child and register active_stop before releasing self.child
        // so the mutex is never held across waits and no handoff gap exists.
        let mut claimed = self.claim_child_for_stop()?;

        if claimed.is_none() {
            if !self.wait_for_active_stop_to_clear(timeout) {
                return Err(format!(
                    "Another backend stop did not complete within {}ms.",
                    timeout.as_millis()
                ));
            }
            claimed = self.claim_child_for_stop()?;
        }

        let Some(ClaimedChildStop {
            mut child,
            abort_flag,
            stop_guard,
            ..
        }) = claimed
        else {
            if let Some((pending, pending_stop_guard)) =
                self.claim_pending_descendant_cleanup_for_stop()
            {
                return self.retry_pending_descendant_cleanup(pending, pending_stop_guard, timeout);
            }
            if let Some(pid) = self.last_recorded_pid() {
                let _ = self.restart_stop_pid.compare_exchange(
                    0,
                    pid,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            return Ok(());
        };

        let pid = child.id();
        // Keep the stop target even when this handle has already exited, so update
        // recovery and retries run the same process confirmation as a restart.
        self.restart_stop_pid.store(pid, Ordering::Release);

        let already_exited = match child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(error) => {
                append_desktop_log(&format!(
                    "failed to poll backend process status before stop: pid={pid}, error={error}"
                ));
                None
            }
        };

        if let Some(status) = already_exited {
            if let Some(mut pending) = self.take_pending_descendant_cleanup() {
                if pending.root_pid == pid && pending.launcher_handle.is_none() {
                    pending.launcher_handle = Some(child);
                }
                return self.retry_pending_descendant_cleanup(pending, stop_guard, timeout);
            }
            append_desktop_log(&format!(
                "backend process already exited before stop, drop stale handle: pid={pid}, status={status}"
            ));
            self.clear_shutdown_event_for_pid(pid);
            drop(child);
            stop_guard.finish();
            return Ok(());
        }

        // Prefer the identity captured while the process was certainly alive. Re-reading it
        // here could describe a recycled PID instead of the backend this shell spawned.
        let identity = self.stop_identity(pid);
        let shutdown_event = self.take_shutdown_event(pid);
        let initial_descendants = self
            .take_pending_descendant_cleanup_for_pid(pid)
            .map(|pending| pending.descendants)
            .unwrap_or_default();

        let outcome = process_control::stop_child_process_gracefully(
            &mut child,
            shutdown_event.as_ref(),
            &initial_descendants,
            timeout,
            Some(&abort_flag),
            append_desktop_log,
        );

        match outcome {
            process_control::WindowsStopOutcome::Stopped => {
                drop(child);
                stop_guard.finish();
                confirm_process_identity_exit(
                    identity,
                    Duration::from_millis(BACKEND_EXIT_CONFIRM_TIMEOUT_MS),
                    append_restart_log,
                )?;
                Ok(())
            }
            process_control::WindowsStopOutcome::LauncherStillRunning {
                root_created_at,
                descendants,
            } => {
                self.restore_child_if_empty(child);
                if !descendants.is_empty() {
                    self.store_pending_descendant_cleanup(
                        process_control::PendingDescendantCleanup {
                            launcher_handle: None,
                            root_pid: pid,
                            root_created_at,
                            descendants,
                        },
                    );
                }
                stop_guard.finish();
                Err(format!(
                    "Backend process did not exit after {}ms graceful stop timeout.",
                    timeout.as_millis()
                ))
            }
            process_control::WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                root_created_at,
                descendants,
            } => {
                // Keep the reaped launcher handle pinned inside PendingDescendantCleanup so
                // root_pid cannot be recycled while retries finish descendant cleanup.
                self.store_pending_descendant_cleanup(process_control::PendingDescendantCleanup {
                    launcher_handle: Some(child),
                    root_pid: pid,
                    root_created_at,
                    descendants,
                });
                stop_guard.finish();
                Err(format!(
                    "Backend launcher exited, but descendant cleanup did not complete after {}ms graceful stop timeout.",
                    timeout.as_millis()
                ))
            }
            process_control::WindowsStopOutcome::PreemptedForSystemShutdown {
                launcher_exited,
                root_created_at,
                descendants,
            } => {
                if launcher_exited {
                    self.store_pending_descendant_cleanup(
                        process_control::PendingDescendantCleanup {
                            launcher_handle: Some(child),
                            root_pid: pid,
                            root_created_at,
                            descendants,
                        },
                    );
                } else {
                    self.record_shutdown_event(pid, shutdown_event);
                    self.restore_child_if_empty(child);
                    if !descendants.is_empty() {
                        self.store_pending_descendant_cleanup(
                            process_control::PendingDescendantCleanup {
                                launcher_handle: None,
                                root_pid: pid,
                                root_created_at,
                                descendants,
                            },
                        );
                    }
                }
                stop_guard.finish();
                Err("Backend stop preempted by Windows system shutdown.".to_string())
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    pub(crate) fn stop_backend_with_timeout(&self, timeout: Duration) -> Result<(), String> {
        self.stop_backend_log_rotation_worker();
        let mut guard = self
            .child
            .lock()
            .map_err(|_| "Backend process lock poisoned.".to_string())?;

        // A completed `Child` is not evidence that the backend endpoint is unused.
        // Drop it without another stop request; callers verify the endpoint before
        // reporting a bridge stop or spawning a replacement.
        let (pid, already_exited) = {
            let Some(child) = guard.as_mut() else {
                if let Some(pid) = self.last_recorded_pid() {
                    let _ = self.restart_stop_pid.compare_exchange(
                        0,
                        pid,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                return Ok(());
            };
            let pid = child.id();
            // Keep the stop target even when this handle has already exited, so update
            // recovery and retries run the same process confirmation as a restart.
            self.restart_stop_pid.store(pid, Ordering::Release);
            match child.try_wait() {
                Ok(Some(status)) => (pid, Some(status.to_string())),
                Ok(None) => (pid, None),
                Err(error) => {
                    append_desktop_log(&format!(
                        "failed to poll backend process status before stop: pid={pid}, error={error}"
                    ));
                    (pid, None)
                }
            }
        };
        if let Some(status) = already_exited {
            append_desktop_log(&format!(
                "backend process already exited before stop, drop stale handle: pid={pid}, status={status}"
            ));
            *guard = None;
            return Ok(());
        }

        // Prefer the identity captured while the process was certainly alive. Re-reading it
        // here could describe a recycled PID instead of the backend this shell spawned.
        let identity = self.stop_identity(pid);
        let graceful = {
            let Some(child) = guard.as_mut() else {
                return Ok(());
            };
            process_control::stop_child_process_gracefully(child, timeout, append_desktop_log)
        };

        if graceful {
            // Drop the reaped handle before confirming so a retried stop cannot kill
            // the stale PID, and release the child lock before the confirming wait so the
            // bridge and readiness probes are not blocked for the whole timeout.
            *guard = None;
            drop(guard);
            confirm_process_identity_exit(
                identity,
                Duration::from_millis(BACKEND_EXIT_CONFIRM_TIMEOUT_MS),
                append_restart_log,
            )?;
            return Ok(());
        }

        Err(format!(
            "Backend process did not exit after {}ms graceful stop timeout.",
            timeout.as_millis()
        ))
    }

    /// Identity to hold a stop against, preferring the one recorded at spawn time.
    ///
    /// The recorded identity was captured while the process was certainly alive; capturing
    /// again after the fact can describe a recycled PID.
    fn stop_identity(&self, pid: u32) -> process_control::ProcessIdentity {
        self.spawned_identity_for(pid)
            .unwrap_or_else(|| process_control::capture_process_identity(pid))
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn record_shutdown_event(
        &self,
        pid: u32,
        event: Option<process_control::WindowsShutdownEvent>,
    ) {
        match self.shutdown_event.lock() {
            Ok(mut guard) => *guard = event.map(|event| (pid, event)),
            Err(error) => append_desktop_log(&format!(
                "backend shutdown event lock poisoned on spawn: pid={pid}, error={error}"
            )),
        }
    }

    #[cfg(target_os = "windows")]
    fn take_shutdown_event(&self, pid: u32) -> Option<process_control::WindowsShutdownEvent> {
        match self.shutdown_event.lock() {
            Ok(mut guard) => {
                if guard
                    .as_ref()
                    .is_some_and(|(recorded_pid, _)| *recorded_pid == pid)
                {
                    guard.take().map(|(_, event)| event)
                } else {
                    None
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend shutdown event lock poisoned on stop: pid={pid}, error={error}"
                ));
                None
            }
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn clear_shutdown_event_for_pid(&self, pid: u32) {
        let _ = self.take_shutdown_event(pid);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn stop_backend_for_system_shutdown(&self, timeout: Duration) -> Result<(), String> {
        let start = Instant::now();
        self.stop_backend_log_rotation_worker();

        // If a normal graceful stop is in flight, preempt its multi-second wait and wait
        // only a short bounded handoff window so WM_QUERYENDSESSION never blocks behind it.
        let active_target = {
            let mut active_guard = match self.active_stop.lock() {
                Ok(guard) => guard,
                Err(error) => error.into_inner(),
            };
            if let Some(active) = active_guard.as_ref() {
                active.abort_graceful_wait.store(true, Ordering::Release);
                let active_pid = active.pid;
                let active_root_created_at = active.root_created_at;
                let handoff_budget = (timeout / 4).min(Duration::from_millis(250));
                let handoff_start = Instant::now();
                while active_guard.is_some() {
                    let remaining = handoff_budget.saturating_sub(handoff_start.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    let (next_guard, wait_result) =
                        match self.active_stop_cv.wait_timeout(active_guard, remaining) {
                            Ok(result) => result,
                            Err(error) => error.into_inner(),
                        };
                    active_guard = next_guard;
                    if wait_result.timed_out() {
                        break;
                    }
                }
                if active_guard.is_some() {
                    Some((active_pid, active_root_created_at))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((active_pid, active_root_created_at)) = active_target {
            // The in-flight stop did not yield within the short handoff window (for example
            // while blocked inside taskkill); terminate natively with root_handle_pinned=false
            // so root_pid and descendants are verified by creation timestamp before termination.
            append_desktop_log(&format!(
                "in-flight backend stop did not yield during Windows shutdown; terminating process tree natively: pid={active_pid}"
            ));
            process_control::terminate_process_tree_native(
                active_pid,
                active_root_created_at,
                false,
                &append_desktop_log,
            );
            let remaining = timeout.saturating_sub(start.elapsed());
            let mut tracked = self
                .take_pending_descendant_cleanup_for_pid(active_pid)
                .map(|pending| pending.descendants)
                .unwrap_or_default();
            let descendants_clean = process_control::cleanup_windows_descendants_after_exit(
                active_pid,
                active_root_created_at,
                &mut tracked,
                remaining,
                &append_desktop_log,
            );
            let identity = process_control::ProcessIdentity {
                pid: active_pid,
                created_at: active_root_created_at,
            };
            let root_exited = process_control::wait_for_process_identity_exit(
                identity,
                timeout.saturating_sub(start.elapsed()),
                Duration::from_millis(25),
            ) == process_control::ProcessExitOutcome::Exited;
            if root_exited && descendants_clean {
                return Ok(());
            }
            return Err(format!(
                "Backend process did not exit after {}ms Windows shutdown stop timeout.",
                timeout.as_millis()
            ));
        }

        if let Some(ClaimedChildStop {
            mut child,
            stop_guard,
            ..
        }) = self.claim_child_for_stop()?
        {
            let pid = child.id();
            let shutdown_event = self.take_shutdown_event(pid);
            let initial_descendants = self
                .take_pending_descendant_cleanup_for_pid(pid)
                .map(|item| item.descendants)
                .unwrap_or_default();

            // System shutdown is time critical, so unlike the restart flow it does not spend
            // extra time confirming the exit; the OS is about to terminate everything anyway.
            match process_control::stop_child_process_for_system_shutdown(
                &mut child,
                shutdown_event.as_ref(),
                &initial_descendants,
                timeout.saturating_sub(start.elapsed()),
                append_desktop_log,
            ) {
                process_control::WindowsStopOutcome::Stopped => {
                    drop(child);
                    stop_guard.finish();
                    return Ok(());
                }
                process_control::WindowsStopOutcome::LauncherStillRunning {
                    root_created_at,
                    descendants,
                } => {
                    self.restore_child_if_empty(child);
                    if !descendants.is_empty() {
                        self.store_pending_descendant_cleanup(
                            process_control::PendingDescendantCleanup {
                                launcher_handle: None,
                                root_pid: pid,
                                root_created_at,
                                descendants,
                            },
                        );
                    }
                    stop_guard.finish();
                    return Err(format!(
                        "Backend process did not exit after {}ms Windows shutdown stop timeout.",
                        timeout.as_millis()
                    ));
                }
                process_control::WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                    root_created_at,
                    descendants,
                } => {
                    self.store_pending_descendant_cleanup(
                        process_control::PendingDescendantCleanup {
                            launcher_handle: Some(child),
                            root_pid: pid,
                            root_created_at,
                            descendants,
                        },
                    );
                    stop_guard.finish();
                    return Err(format!(
                        "Backend descendants did not exit after {}ms Windows shutdown stop timeout.",
                        timeout.as_millis()
                    ));
                }
                process_control::WindowsStopOutcome::PreemptedForSystemShutdown { .. } => {
                    self.restore_child_if_empty(child);
                    stop_guard.finish();
                    return Err(format!(
                        "Backend process did not exit after {}ms Windows shutdown stop timeout.",
                        timeout.as_millis()
                    ));
                }
            }
        }

        if let Some((mut pending, stop_guard)) = self.claim_pending_descendant_cleanup_for_stop() {
            let remaining = timeout.saturating_sub(start.elapsed());
            let fallback_reserve = (remaining / 3).min(Duration::from_millis(300));
            let first_budget = remaining.saturating_sub(fallback_reserve);
            let mut cleaned = process_control::cleanup_windows_descendants_after_exit(
                pending.root_pid,
                pending.root_created_at,
                &mut pending.descendants,
                first_budget,
                &append_desktop_log,
            );
            if !cleaned {
                process_control::terminate_process_tree_native(
                    pending.root_pid,
                    pending.root_created_at,
                    pending.launcher_handle.is_some(),
                    &append_desktop_log,
                );
                cleaned = process_control::cleanup_windows_descendants_after_exit(
                    pending.root_pid,
                    pending.root_created_at,
                    &mut pending.descendants,
                    timeout.saturating_sub(start.elapsed()),
                    &append_desktop_log,
                );
            }
            if cleaned {
                drop(pending);
                stop_guard.finish();
                return Ok(());
            }
            self.store_pending_descendant_cleanup(pending);
            stop_guard.finish();
            return Err(format!(
                "Backend descendants did not exit after {}ms Windows shutdown stop timeout.",
                timeout.as_millis()
            ));
        }

        Ok(())
    }

    /// Remember which process was just spawned, while it is certainly still alive.
    pub(crate) fn record_spawned_identity(&self, pid: u32) {
        let identity = process_control::capture_process_identity(pid);
        match self.last_spawned_identity.lock() {
            Ok(mut guard) => *guard = Some(identity),
            Err(error) => append_desktop_log(&format!(
                "backend last-spawned identity lock poisoned on spawn: pid={pid}, error={error}"
            )),
        }
    }

    /// Identity recorded for `pid`, used to detect PID recycling across a restart.
    pub(crate) fn spawned_identity_for(
        &self,
        pid: u32,
    ) -> Option<process_control::ProcessIdentity> {
        match self.last_spawned_identity.lock() {
            Ok(guard) => guard.filter(|identity| identity.pid == pid),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend last-spawned identity lock poisoned when reading pid={pid}: {error}"
                ));
                None
            }
        }
    }

    /// PID of the child handle this shell still tracks, without polling it.
    pub(crate) fn tracked_child_pid(&self) -> Option<u32> {
        let direct = match self.child.lock() {
            Ok(guard) => guard.as_ref().map(std::process::Child::id),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend child lock poisoned when reading tracked pid: {error}"
                ));
                None
            }
        };
        if direct.is_some() {
            return direct;
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(pid) = match self.active_stop.lock() {
                Ok(guard) => guard.as_ref().map(|active| active.pid),
                Err(error) => error.into_inner().as_ref().map(|active| active.pid),
            } {
                return Some(pid);
            }
            if let Some(pid) = match self.pending_descendant_cleanup.lock() {
                Ok(guard) => guard.as_ref().map(|pending| pending.root_pid),
                Err(error) => error.into_inner().as_ref().map(|pending| pending.root_pid),
            } {
                return Some(pid);
            }
        }
        None
    }

    /// PID the shell last spawned, kept even after the `Child` handle was dropped.
    ///
    /// This is what lets a restart name the backend that it must confirm gone when the
    /// handle was already reaped — the exact situation that used to hide a still-running
    /// backend behind a handle reporting `None`.
    pub(crate) fn last_recorded_pid(&self) -> Option<u32> {
        match self.last_spawned_identity.lock() {
            Ok(guard) => guard.map(|identity| identity.pid),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend last-spawned identity lock poisoned when reading pid: {error}"
                ));
                None
            }
        }
    }

    pub(crate) fn stop_backend_log_rotation_worker(&self) {
        match self.log_rotator_stop.lock() {
            Ok(mut guard) => {
                if let Some(flag) = guard.take() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend log rotator stop flag lock poisoned: {error}"
                ));
            }
        }
    }

    fn child_matches_pid_and_alive(&self, child_pid: u32) -> bool {
        let mut guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend child lock poisoned while checking log rotator worker pid={child_pid}: {error}"
                ));
                return false;
            }
        };

        let poll = {
            let Some(child) = guard.as_mut() else {
                return false;
            };
            if child.id() != child_pid {
                return false;
            }
            child.try_wait()
        };

        match poll {
            Ok(None) => true,
            Ok(Some(status)) => {
                append_desktop_log(&format!(
                    "backend process exited, stop log rotator worker: pid={child_pid}, status={status}"
                ));
                // Drop the reaped handle right away. Keeping it would leave a `Child`
                // whose `try_wait` returns `Some` instantly, and the restart flow would
                // read that as "backend already stopped" while the PID may already have
                // been recycled by an unrelated process.
                #[cfg(target_os = "windows")]
                self.clear_shutdown_event_for_pid(child_pid);
                *guard = None;
                false
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "failed to poll backend process status for log rotator worker pid={child_pid}: {error}"
                ));
                false
            }
        }
    }

    pub(crate) fn start_backend_log_rotation_worker(
        &self,
        app: &AppHandle,
        log_path: PathBuf,
        child_pid: u32,
    ) {
        self.stop_backend_log_rotation_worker();
        let stop_flag = Arc::new(AtomicBool::new(false));
        match self.log_rotator_stop.lock() {
            Ok(mut guard) => {
                *guard = Some(stop_flag.clone());
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend log rotator stop flag lock poisoned on start: {error}"
                ));
                return;
            }
        }

        let app_handle = app.clone();
        thread::spawn(move || {
            let log_scope = format!("backend(pid={child_pid})");
            loop {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(BACKEND_LOG_ROTATION_CHECK_INTERVAL);
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let state = app_handle.state::<BackendState>();
                if !state.child_matches_pid_and_alive(child_pid) {
                    break;
                }
                logging::rotate_log_if_needed(
                    &log_path,
                    BACKEND_LOG_MAX_BYTES,
                    LOG_BACKUP_COUNT,
                    &log_scope,
                    true,
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::confirm_process_identity_exit;
    use crate::process_control;
    use std::time::Duration;

    #[test]
    fn failed_stop_confirmation_logs_the_returned_error() {
        let identity = process_control::capture_process_identity(std::process::id());
        let mut messages = Vec::new();

        let error = confirm_process_identity_exit(identity, Duration::ZERO, |message| {
            messages.push(message.to_string());
        })
        .expect_err("a live process must fail exit confirmation");

        assert_eq!(messages, vec![error]);
    }

    #[test]
    fn successful_stop_confirmation_does_not_log_an_error() {
        let identity = process_control::ProcessIdentity {
            pid: 0,
            created_at: None,
        };
        let mut messages = Vec::new();

        assert_eq!(
            confirm_process_identity_exit(identity, Duration::ZERO, |message| {
                messages.push(message.to_string());
            }),
            Ok(())
        );
        assert!(messages.is_empty());
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_retry_stop_retries_pending_descendant_cleanup_instead_of_reporting_success() {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut launcher = Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn short-lived launcher");
        let _ = launcher.wait().expect("wait for launcher");
        let root_pid = launcher.id();
        let root_created_at = process_control::capture_child_creation_time(&launcher);

        let mut survivor = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn surviving descendant");
        let survivor_identity = process_control::capture_process_identity(survivor.id());

        let state = BackendState::default();
        state.record_spawned_identity(root_pid);
        state.store_pending_descendant_cleanup(process_control::PendingDescendantCleanup {
            launcher_handle: Some(launcher),
            root_pid,
            root_created_at,
            descendants: vec![survivor_identity],
        });

        let retry_result = state.stop_backend_with_timeout(Duration::from_secs(2));
        let survivor_probe = process_control::probe_process(survivor_identity.pid);

        // Safety cleanup in case the assertion fails.
        let _ = survivor.kill();
        let _ = survivor.wait();

        assert!(
            retry_result.is_ok(),
            "retrying stop must clean up pending descendants and succeed: {retry_result:?}"
        );
        assert!(
            !state.has_active_stop_or_pending_descendant_cleanup(),
            "pending descendant cleanup state must clear once cleanup succeeds"
        );
        assert_eq!(
            survivor_probe,
            process_control::ProcessProbe::Missing,
            "pending surviving descendant must be terminated on retry"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_system_shutdown_preempts_in_flight_graceful_stop_without_blocking() {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            sync::Arc,
            thread,
            time::Instant,
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let event = process_control::WindowsShutdownEvent::create().expect("create shutdown event");
        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn unresponsive backend child");
        let child_pid = child.id();

        let state = Arc::new(BackendState::default());
        state.record_spawned_identity(child_pid);
        state.record_shutdown_event(child_pid, Some(event));
        *state.child.lock().expect("lock child") = Some(child);

        let bg_state = Arc::clone(&state);
        let bg_handle =
            thread::spawn(move || bg_state.stop_backend_with_timeout(Duration::from_secs(5)));

        // Wait until the normal stop has taken the child and entered the 5-second event wait.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_deadline {
            if state.has_active_stop_or_pending_descendant_cleanup()
                && state.child.lock().expect("lock child").is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "expected normal stop to be active before system shutdown arrives"
        );

        let shutdown_start = Instant::now();
        let shutdown_result = state.stop_backend_for_system_shutdown(Duration::from_millis(1_000));
        let shutdown_elapsed = shutdown_start.elapsed();
        let bg_result = bg_handle.join().expect("join normal stop thread");

        // Safety cleanup in case of failure.
        if let Some(mut leftover) = state.child.lock().expect("lock child").take() {
            let _ = leftover.kill();
            let _ = leftover.wait();
        }

        assert!(
            shutdown_elapsed < Duration::from_millis(2_000),
            "WM_QUERYENDSESSION shutdown must not block behind a 5s graceful wait (took {}ms)",
            shutdown_elapsed.as_millis()
        );
        assert!(
            shutdown_result.is_ok(),
            "system shutdown must terminate the backend cleanly: {shutdown_result:?}"
        );
        assert!(
            bg_result.is_err(),
            "preempted normal stop should return an error without launching taskkill: {bg_result:?}"
        );
        assert_eq!(
            process_control::probe_process(child_pid),
            process_control::ProcessProbe::Missing,
            "backend child must be gone after system shutdown preemption"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_stop_claim_transfers_ownership_atomically_without_empty_gap() {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn child");
        let child_pid = child.id();

        let state = BackendState::default();
        *state.child.lock().expect("lock child") = Some(child);

        // Claiming child must atomically populate active_stop before releasing child.
        let super::ClaimedChildStop {
            child: mut claimed_child,
            stop_guard,
            ..
        } = state
            .claim_child_for_stop()
            .expect("claim child")
            .expect("expected child to be claimed");
        let root_created_at = process_control::capture_child_creation_time(&claimed_child);
        assert!(state.child.lock().expect("lock child").is_none());
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "active_stop must already be registered when child is taken"
        );
        assert_eq!(state.tracked_child_pid(), Some(child_pid));

        // Transitioning to pending_descendant_cleanup before finishing stop_guard leaves no gap.
        let _ = claimed_child.kill();
        let _ = claimed_child.wait();
        state.store_pending_descendant_cleanup(process_control::PendingDescendantCleanup {
            launcher_handle: Some(claimed_child),
            root_pid: child_pid,
            root_created_at,
            descendants: Vec::new(),
        });
        stop_guard.finish();
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "pending_descendant_cleanup must retain ownership after stop_guard finishes"
        );

        // Claiming pending_descendant_cleanup must atomically populate active_stop.
        let (pending, pending_guard) = state
            .claim_pending_descendant_cleanup_for_stop()
            .expect("expected pending cleanup to be claimed");
        assert!(state
            .pending_descendant_cleanup
            .lock()
            .expect("lock pending")
            .is_none());
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "active_stop must already be registered when pending cleanup is claimed"
        );
        drop(pending);
        pending_guard.finish();
        assert!(!state.has_active_stop_or_pending_descendant_cleanup());
    }
}
