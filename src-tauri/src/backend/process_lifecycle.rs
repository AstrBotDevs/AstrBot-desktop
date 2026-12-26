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
struct ActiveStopSnapshot {
    pid: u32,
    root_created_at: Option<u64>,
    process_job: Option<Arc<process_control::WindowsProcessJob>>,
    pinned_root_handle: Option<Arc<process_control::PinnedProcessHandle>>,
}

#[cfg(target_os = "windows")]
enum NormalStopTarget<'a> {
    NothingRunning,
    ClaimedChild(ClaimedChildStop<'a>),
    ClaimedPending(
        process_control::PendingDescendantCleanup,
        ActiveStopGuard<'a>,
    ),
}

#[cfg(target_os = "windows")]
enum SystemShutdownStopTarget<'a> {
    NothingRunning,
    ClaimedChild(ClaimedChildStop<'a>),
    ClaimedPending(
        process_control::PendingDescendantCleanup,
        ActiveStopGuard<'a>,
    ),
    ActiveStopYielded,
    ActiveStopTimedOut(ActiveStopSnapshot),
}

#[cfg(target_os = "windows")]
struct ActiveStopGuard<'a> {
    state: &'a BackendState,
    stop_id: u64,
    released: bool,
}

#[cfg(target_os = "windows")]
impl<'a> ActiveStopGuard<'a> {
    #[cfg(test)]
    fn register(
        state: &'a BackendState,
        pid: u32,
        root_created_at: Option<u64>,
        process_job: Option<Arc<process_control::WindowsProcessJob>>,
        pinned_root_handle: Option<Arc<process_control::PinnedProcessHandle>>,
        abort_graceful_wait: Arc<AtomicBool>,
    ) -> Self {
        let stop_id = state.next_stop_id.fetch_add(1, Ordering::AcqRel);
        let active = process_control::ActiveBackendStop {
            stop_id,
            pid,
            root_created_at,
            process_job,
            pinned_root_handle,
            abort_graceful_wait,
        };
        match state.active_stop.lock() {
            Ok(mut guard) => {
                *guard = Some(active);
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend active-stop lock poisoned on register: pid={pid}, error={error}"
                ));
                *error.into_inner() = Some(active);
            }
        }
        Self {
            state,
            stop_id,
            released: false,
        }
    }

    fn finish(mut self) {
        self.clear();
        self.released = true;
    }

    /// Atomically restore child/pending/event/job ownership and clear this guard's
    /// `active_stop` slot using the canonical lock order:
    /// `child` -> `active_stop` -> `pending_descendant_cleanup` -> `shutdown_event` -> `process_job`.
    ///
    /// Keeping restoration and active-stop release under the same critical section prevents a
    /// concurrent stop caller from claiming the restored `Child` and having its newer
    /// `ActiveBackendStop` overwritten when this guard finishes.
    fn finish_restoring(
        mut self,
        restored_child: Option<std::process::Child>,
        restored_pending: Option<process_control::PendingDescendantCleanup>,
        restored_shutdown_event: Option<(u32, process_control::WindowsShutdownEvent)>,
        restored_process_job: Option<(u32, Arc<process_control::WindowsProcessJob>)>,
    ) {
        let mut child_guard = match self.state.child.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend child lock poisoned on atomic stop restore: {error}"
                ));
                error.into_inner()
            }
        };
        let mut active_guard = match self.state.active_stop.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend active-stop lock poisoned on atomic stop restore: {error}"
                ));
                error.into_inner()
            }
        };
        let mut pending_guard = match self.state.pending_descendant_cleanup.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on atomic stop restore: {error}"
                ));
                error.into_inner()
            }
        };

        if let Some((pid, event)) = restored_shutdown_event {
            self.state.record_shutdown_event(pid, Some(event));
        }
        if let Some((pid, job)) = restored_process_job {
            self.state.record_process_job(pid, Some(job));
        }
        if let Some(child) = restored_child {
            if child_guard.is_none() {
                *child_guard = Some(child);
            }
        }
        if let Some(pending) = restored_pending {
            *pending_guard = Some(pending);
        }

        let cleared = if active_guard
            .as_ref()
            .is_some_and(|active| active.stop_id == self.stop_id)
        {
            *active_guard = None;
            true
        } else {
            false
        };

        drop(pending_guard);
        drop(active_guard);
        drop(child_guard);
        self.released = true;
        if cleared {
            self.state.active_stop_cv.notify_all();
        }
    }

    fn clear(&self) {
        let cleared = match self.state.active_stop.lock() {
            Ok(mut guard) => {
                if guard
                    .as_ref()
                    .is_some_and(|active| active.stop_id == self.stop_id)
                {
                    *guard = None;
                    true
                } else {
                    false
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend active-stop lock poisoned on clear: {error}"
                ));
                let mut inner = error.into_inner();
                if inner
                    .as_ref()
                    .is_some_and(|active| active.stop_id == self.stop_id)
                {
                    *inner = None;
                    true
                } else {
                    false
                }
            }
        };
        if cleared {
            self.state.active_stop_cv.notify_all();
        }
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
        let active_guard = match self.active_stop.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        if active_guard.is_some() {
            return true;
        }
        match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard.is_some(),
            Err(error) => error.into_inner().is_some(),
        }
    }

    #[cfg(all(target_os = "windows", test))]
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
    fn restore_pending_descendant_cleanup(
        &self,
        pending: process_control::PendingDescendantCleanup,
    ) {
        let mut guard = match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on restore: {error}"
                ));
                error.into_inner()
            }
        };
        if let Some(existing) = guard.as_mut() {
            if existing.root_pid == pending.root_pid {
                if existing.launcher_handle.is_none() {
                    existing.launcher_handle = pending.launcher_handle;
                }
                if existing.pinned_root_handle.is_none() {
                    existing.pinned_root_handle = pending.pinned_root_handle;
                }
                if existing.root_created_at.is_none() {
                    existing.root_created_at = pending.root_created_at;
                }
                if existing.process_job.is_none() {
                    existing.process_job = pending.process_job;
                }
                for identity in pending.descendants {
                    if !existing
                        .descendants
                        .iter()
                        .any(|item| item.pid == identity.pid)
                    {
                        existing.descendants.push(identity);
                    }
                }
            }
        } else {
            *guard = Some(pending);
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

    /// Atomically inspect `child`, `active_stop`, and `pending_descendant_cleanup` under the
    /// canonical lock order (`child` -> `active_stop` -> `pending_descendant_cleanup`) so
    /// concurrent stops never fall through to `NothingRunning` while another stop owns a restored
    /// child or pending descendant cleanup, and wait time is deducted against `deadline`.
    #[cfg(target_os = "windows")]
    fn acquire_target_for_normal_stop(
        &self,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<NormalStopTarget<'_>, String> {
        let mut waited_for_active_stop = false;
        loop {
            let mut child_guard = self
                .child
                .lock()
                .map_err(|_| "Backend process lock poisoned.".to_string())?;
            let mut active_guard = match self.active_stop.lock() {
                Ok(guard) => guard,
                Err(error) => error.into_inner(),
            };
            let mut pending_guard = match self.pending_descendant_cleanup.lock() {
                Ok(guard) => guard,
                Err(error) => error.into_inner(),
            };

            if active_guard.is_some() {
                waited_for_active_stop = true;
                // Release child and pending locks before waiting so the in-flight stop's
                // `finish_restoring` can acquire locks in canonical order without deadlock.
                drop(pending_guard);
                drop(child_guard);

                while active_guard.is_some() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(format!(
                            "Another backend stop did not complete within {}ms.",
                            timeout.as_millis()
                        ));
                    }
                    let (next_guard, wait_result) =
                        match self.active_stop_cv.wait_timeout(active_guard, remaining) {
                            Ok(result) => result,
                            Err(error) => error.into_inner(),
                        };
                    active_guard = next_guard;
                    if wait_result.timed_out() && active_guard.is_some() {
                        return Err(format!(
                            "Another backend stop did not complete within {}ms.",
                            timeout.as_millis()
                        ));
                    }
                }
                drop(active_guard);
                continue;
            }

            if child_guard.is_none() && pending_guard.is_none() {
                return Ok(NormalStopTarget::NothingRunning);
            }

            if waited_for_active_stop
                && deadline.saturating_duration_since(Instant::now()).is_zero()
            {
                return Err(format!(
                    "Another backend stop did not complete within {}ms.",
                    timeout.as_millis()
                ));
            }

            if let Some(child) = child_guard.take() {
                let pid = child.id();
                let root_created_at = process_control::capture_child_creation_time(&child);
                let pinned_root_handle =
                    process_control::PinnedProcessHandle::duplicate_from_child(&child)
                        .ok()
                        .map(Arc::new);
                let process_job = self.cloned_process_job_for_pid(pid);
                let abort_flag = Arc::new(AtomicBool::new(false));
                let stop_id = self.next_stop_id.fetch_add(1, Ordering::AcqRel);
                *active_guard = Some(process_control::ActiveBackendStop {
                    stop_id,
                    pid,
                    root_created_at,
                    process_job,
                    pinned_root_handle,
                    abort_graceful_wait: abort_flag.clone(),
                });
                drop(pending_guard);
                drop(active_guard);
                drop(child_guard);
                return Ok(NormalStopTarget::ClaimedChild(ClaimedChildStop {
                    child,
                    abort_flag,
                    stop_guard: ActiveStopGuard {
                        state: self,
                        stop_id,
                        released: false,
                    },
                }));
            }

            if let Some(pending) = pending_guard.take() {
                let stop_id = self.next_stop_id.fetch_add(1, Ordering::AcqRel);
                let pinned_root_handle = pending.clone_or_duplicate_pinned_root();
                *active_guard = Some(process_control::ActiveBackendStop {
                    stop_id,
                    pid: pending.root_pid,
                    root_created_at: pending.root_created_at,
                    process_job: pending.process_job.clone(),
                    pinned_root_handle,
                    abort_graceful_wait: Arc::new(AtomicBool::new(false)),
                });
                drop(pending_guard);
                drop(active_guard);
                drop(child_guard);
                return Ok(NormalStopTarget::ClaimedPending(
                    pending,
                    ActiveStopGuard {
                        state: self,
                        stop_id,
                        released: false,
                    },
                ));
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn retry_pending_descendant_cleanup(
        &self,
        mut pending: process_control::PendingDescendantCleanup,
        stop_guard: ActiveStopGuard<'_>,
        remaining_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<(), String> {
        let pid = pending.root_pid;
        self.restart_stop_pid.store(pid, Ordering::Release);
        let mut identity = self.stop_identity(pid);
        if identity.created_at.is_none() {
            identity.created_at = pending.root_created_at;
        }

        let cleaned = process_control::cleanup_windows_descendants_after_exit(
            pending.root_pid,
            pending.root_created_at,
            pending.is_root_pinned(),
            pending.process_job.as_deref(),
            &mut pending.descendants,
            remaining_timeout,
            &append_desktop_log,
        );
        if cleaned {
            self.clear_shutdown_event_for_pid(pid);
            self.clear_process_job_for_pid(pid);
            drop(pending);
            stop_guard.finish();
            confirm_process_identity_exit(
                identity,
                Duration::from_millis(BACKEND_EXIT_CONFIRM_TIMEOUT_MS),
                append_restart_log,
            )?;
            return Ok(());
        }

        // Retain the launcher handle, job object, and tracked descendants atomically while clearing active_stop.
        stop_guard.finish_restoring(None, Some(pending), None, None);
        Err(format!(
            "Backend descendant cleanup did not complete after {}ms stop timeout.",
            total_timeout.as_millis()
        ))
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn stop_backend_with_timeout(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        self.stop_backend_log_rotation_worker();

        let (mut child, abort_flag, stop_guard) =
            match self.acquire_target_for_normal_stop(deadline, timeout)? {
                NormalStopTarget::NothingRunning => {
                    if let Some(pid) = self.last_recorded_pid() {
                        let _ = self.restart_stop_pid.compare_exchange(
                            0,
                            pid,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                    }
                    return Ok(());
                }
                NormalStopTarget::ClaimedPending(pending, pending_stop_guard) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    return self.retry_pending_descendant_cleanup(
                        pending,
                        pending_stop_guard,
                        remaining,
                        timeout,
                    );
                }
                NormalStopTarget::ClaimedChild(ClaimedChildStop {
                    child,
                    abort_flag,
                    stop_guard,
                }) => (child, abort_flag, stop_guard),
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
            let process_job = self.take_process_job(pid);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(mut pending) = self.take_pending_descendant_cleanup_for_pid(pid) {
                if pending.root_created_at.is_none() {
                    pending.root_created_at = process_control::capture_child_creation_time(&child);
                }
                if pending.launcher_handle.is_none() {
                    pending.launcher_handle = Some(child);
                }
                if pending.process_job.is_none() {
                    pending.process_job = process_job;
                }
                return self
                    .retry_pending_descendant_cleanup(pending, stop_guard, remaining, timeout);
            }
            // Always run descendant cleanup while `child` still pins `pid`, including when Job
            // Object creation/assignment failed so the parent-verified Toolhelp fallback runs
            // and retains any incomplete cleanup state for retry.
            let root_created_at = process_control::capture_child_creation_time(&child);
            let mut descendants = Vec::new();
            if !process_control::cleanup_windows_descendants_after_exit(
                pid,
                root_created_at,
                true,
                process_job.as_deref(),
                &mut descendants,
                remaining,
                &append_desktop_log,
            ) {
                stop_guard.finish_restoring(
                    None,
                    Some(process_control::PendingDescendantCleanup {
                        launcher_handle: Some(child),
                        pinned_root_handle: None,
                        root_pid: pid,
                        root_created_at,
                        process_job,
                        descendants,
                    }),
                    None,
                    None,
                );
                return Err(format!(
                    "Backend launcher exited before stop, but descendant cleanup did not complete after {}ms timeout.",
                    timeout.as_millis()
                ));
            }
            append_desktop_log(&format!(
                "backend process already exited before stop, drop stale handle: pid={pid}, status={status}"
            ));
            self.clear_shutdown_event_for_pid(pid);
            drop(process_job);
            drop(child);
            stop_guard.finish();
            return Ok(());
        }

        // Prefer the identity captured while the process was certainly alive. Re-reading it
        // here could describe a recycled PID instead of the backend this shell spawned.
        let identity = self.stop_identity(pid);
        let shutdown_event = self.take_shutdown_event(pid);
        let pending_for_pid = self.take_pending_descendant_cleanup_for_pid(pid);
        let process_job = self.take_process_job(pid).or_else(|| {
            pending_for_pid
                .as_ref()
                .and_then(|item| item.process_job.clone())
        });
        let initial_descendants = pending_for_pid
            .map(|pending| pending.descendants)
            .unwrap_or_default();

        let remaining = deadline.saturating_duration_since(Instant::now());
        let outcome = process_control::stop_child_process_gracefully(
            &mut child,
            shutdown_event.as_ref(),
            process_job.as_deref(),
            &initial_descendants,
            remaining,
            Some(&abort_flag),
            append_desktop_log,
        );

        match outcome {
            process_control::WindowsStopOutcome::Stopped => {
                drop(process_job);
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
                let pending = if !descendants.is_empty() {
                    Some(process_control::PendingDescendantCleanup {
                        launcher_handle: None,
                        pinned_root_handle: None,
                        root_pid: pid,
                        root_created_at,
                        process_job: process_job.clone(),
                        descendants,
                    })
                } else {
                    None
                };
                stop_guard.finish_restoring(
                    Some(child),
                    pending,
                    None,
                    process_job.map(|job| (pid, job)),
                );
                Err(format!(
                    "Backend process did not exit after {}ms graceful stop timeout.",
                    timeout.as_millis()
                ))
            }
            process_control::WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                root_created_at,
                descendants,
            } => {
                // Keep the reaped launcher handle and job object pinned inside
                // PendingDescendantCleanup atomically while clearing active_stop.
                stop_guard.finish_restoring(
                    None,
                    Some(process_control::PendingDescendantCleanup {
                        launcher_handle: Some(child),
                        pinned_root_handle: None,
                        root_pid: pid,
                        root_created_at,
                        process_job,
                        descendants,
                    }),
                    None,
                    None,
                );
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
                    stop_guard.finish_restoring(
                        None,
                        Some(process_control::PendingDescendantCleanup {
                            launcher_handle: Some(child),
                            pinned_root_handle: None,
                            root_pid: pid,
                            root_created_at,
                            process_job,
                            descendants,
                        }),
                        None,
                        None,
                    );
                } else {
                    let pending = if !descendants.is_empty() {
                        Some(process_control::PendingDescendantCleanup {
                            launcher_handle: None,
                            pinned_root_handle: None,
                            root_pid: pid,
                            root_created_at,
                            process_job: process_job.clone(),
                            descendants,
                        })
                    } else {
                        None
                    };
                    stop_guard.finish_restoring(
                        Some(child),
                        pending,
                        shutdown_event.map(|event| (pid, event)),
                        process_job.map(|job| (pid, job)),
                    );
                }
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
    pub(crate) fn record_process_job(
        &self,
        pid: u32,
        job: Option<Arc<process_control::WindowsProcessJob>>,
    ) {
        match self.process_job.lock() {
            Ok(mut guard) => *guard = job.map(|job| (pid, job)),
            Err(error) => append_desktop_log(&format!(
                "backend process job lock poisoned on spawn: pid={pid}, error={error}"
            )),
        }
    }

    #[cfg(target_os = "windows")]
    fn cloned_process_job_for_pid(
        &self,
        pid: u32,
    ) -> Option<Arc<process_control::WindowsProcessJob>> {
        match self.process_job.lock() {
            Ok(guard) => guard
                .as_ref()
                .filter(|(recorded_pid, _)| *recorded_pid == pid)
                .map(|(_, job)| Arc::clone(job)),
            Err(error) => {
                append_desktop_log(&format!(
                    "backend process job lock poisoned on clone: pid={pid}, error={error}"
                ));
                None
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn take_process_job(&self, pid: u32) -> Option<Arc<process_control::WindowsProcessJob>> {
        match self.process_job.lock() {
            Ok(mut guard) => {
                if guard
                    .as_ref()
                    .is_some_and(|(recorded_pid, _)| *recorded_pid == pid)
                {
                    guard.take().map(|(_, job)| job)
                } else {
                    None
                }
            }
            Err(error) => {
                append_desktop_log(&format!(
                    "backend process job lock poisoned on stop: pid={pid}, error={error}"
                ));
                None
            }
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn clear_process_job_for_pid(&self, pid: u32) {
        let _ = self.take_process_job(pid);
    }

    /// Atomically inspect `child`, `active_stop`, and `pending_descendant_cleanup` under the
    /// canonical lock order (`child` -> `active_stop` -> `pending_descendant_cleanup`) so a
    /// concurrent normal stop can never slip between active-stop detection and claiming.
    #[cfg(target_os = "windows")]
    fn acquire_target_for_system_shutdown(
        &self,
        start: Instant,
        timeout: Duration,
        allow_handoff_wait: bool,
    ) -> Result<SystemShutdownStopTarget<'_>, String> {
        let mut child_guard = self
            .child
            .lock()
            .map_err(|_| "Backend process lock poisoned.".to_string())?;
        let mut active_guard = match self.active_stop.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };
        let mut pending_guard = match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard,
            Err(error) => error.into_inner(),
        };

        if let Some(active) = active_guard.as_ref() {
            active.abort_graceful_wait.store(true, Ordering::Release);
            // Release child and pending locks before waiting so the preempted stop's
            // `finish_restoring` can acquire locks in canonical order without deadlock.
            drop(pending_guard);
            drop(child_guard);

            let handoff_budget = if allow_handoff_wait {
                (timeout.saturating_sub(start.elapsed()) / 4).min(Duration::from_millis(250))
            } else {
                Duration::ZERO
            };
            let handoff_start = Instant::now();
            while let Some(active) = active_guard.as_ref() {
                active.abort_graceful_wait.store(true, Ordering::Release);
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

            return if let Some(active) = active_guard.as_ref() {
                Ok(SystemShutdownStopTarget::ActiveStopTimedOut(
                    ActiveStopSnapshot {
                        pid: active.pid,
                        root_created_at: active.root_created_at,
                        process_job: active.process_job.clone(),
                        pinned_root_handle: active.pinned_root_handle.clone(),
                    },
                ))
            } else {
                Ok(SystemShutdownStopTarget::ActiveStopYielded)
            };
        }

        if let Some(child) = child_guard.take() {
            let pid = child.id();
            let root_created_at = process_control::capture_child_creation_time(&child);
            let pinned_root_handle =
                process_control::PinnedProcessHandle::duplicate_from_child(&child)
                    .ok()
                    .map(Arc::new);
            let process_job = self.cloned_process_job_for_pid(pid);
            let abort_flag = Arc::new(AtomicBool::new(false));
            let stop_id = self.next_stop_id.fetch_add(1, Ordering::AcqRel);
            *active_guard = Some(process_control::ActiveBackendStop {
                stop_id,
                pid,
                root_created_at,
                process_job,
                pinned_root_handle,
                abort_graceful_wait: abort_flag.clone(),
            });
            drop(pending_guard);
            drop(active_guard);
            drop(child_guard);
            return Ok(SystemShutdownStopTarget::ClaimedChild(ClaimedChildStop {
                child,
                abort_flag,
                stop_guard: ActiveStopGuard {
                    state: self,
                    stop_id,
                    released: false,
                },
            }));
        }

        if let Some(pending) = pending_guard.take() {
            let stop_id = self.next_stop_id.fetch_add(1, Ordering::AcqRel);
            let pinned_root_handle = pending.clone_or_duplicate_pinned_root();
            *active_guard = Some(process_control::ActiveBackendStop {
                stop_id,
                pid: pending.root_pid,
                root_created_at: pending.root_created_at,
                process_job: pending.process_job.clone(),
                pinned_root_handle,
                abort_graceful_wait: Arc::new(AtomicBool::new(false)),
            });
            drop(pending_guard);
            drop(active_guard);
            drop(child_guard);
            return Ok(SystemShutdownStopTarget::ClaimedPending(
                pending,
                ActiveStopGuard {
                    state: self,
                    stop_id,
                    released: false,
                },
            ));
        }

        Ok(SystemShutdownStopTarget::NothingRunning)
    }

    #[cfg(target_os = "windows")]
    fn finish_system_shutdown_after_handoff_timeout(
        &self,
        active_target: ActiveStopSnapshot,
        start: Instant,
        timeout: Duration,
    ) -> Result<(), String> {
        let ActiveStopSnapshot {
            pid: active_pid,
            root_created_at: active_root_created_at,
            process_job: active_job,
            pinned_root_handle: active_pinned_handle,
        } = active_target;

        // Retain any matching pending cleanup struct (including its launcher handle) for the
        // entire handoff cleanup and restore it if cleanup does not succeed.
        let mut pending_for_pid = self.take_pending_descendant_cleanup_for_pid(active_pid);
        let pinned_root_handle = active_pinned_handle
            .or_else(|| {
                pending_for_pid.as_ref().and_then(
                    process_control::PendingDescendantCleanup::clone_or_duplicate_pinned_root,
                )
            })
            .or_else(|| {
                active_root_created_at.and_then(|created_at| {
                    process_control::PinnedProcessHandle::open_verified(active_pid, created_at)
                        .map(Arc::new)
                })
            });
        let root_handle_pinned = pinned_root_handle.is_some()
            || pending_for_pid
                .as_ref()
                .is_some_and(process_control::PendingDescendantCleanup::is_root_pinned);
        let effective_job = active_job.or_else(|| {
            pending_for_pid
                .as_ref()
                .and_then(|item| item.process_job.clone())
        });

        // The in-flight stop did not yield within the short handoff window (for example while
        // blocked inside taskkill); terminate via the owning Job Object when available, or fall
        // back to parent-and-timestamp verified native process-tree termination while holding an
        // independently owned launcher handle.
        append_desktop_log(&format!(
            "in-flight backend stop did not yield during Windows shutdown; terminating process tree natively: pid={active_pid}"
        ));
        process_control::terminate_job_or_native_tree(
            active_pid,
            active_root_created_at,
            root_handle_pinned,
            effective_job.as_deref(),
            "shutdown handoff timeout",
            &append_desktop_log,
        );

        let remaining = timeout.saturating_sub(start.elapsed());
        let mut extra_tracked = Vec::new();
        let tracked = match pending_for_pid.as_mut() {
            Some(pending) => &mut pending.descendants,
            None => &mut extra_tracked,
        };
        let descendants_clean = process_control::cleanup_windows_descendants_after_exit(
            active_pid,
            active_root_created_at,
            root_handle_pinned,
            effective_job.as_deref(),
            tracked,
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
            drop(pending_for_pid);
            drop(pinned_root_handle);
            return Ok(());
        }

        if let Some(mut pending) = pending_for_pid {
            if pending.pinned_root_handle.is_none() {
                pending.pinned_root_handle = pinned_root_handle;
            }
            if pending.process_job.is_none() {
                pending.process_job = effective_job;
            }
            self.restore_pending_descendant_cleanup(pending);
        } else if !descendants_clean
            && (!extra_tracked.is_empty()
                || effective_job.is_some()
                || pinned_root_handle.is_some())
        {
            self.restore_pending_descendant_cleanup(process_control::PendingDescendantCleanup {
                launcher_handle: None,
                pinned_root_handle,
                root_pid: active_pid,
                root_created_at: active_root_created_at,
                process_job: effective_job,
                descendants: extra_tracked,
            });
        }

        Err(format!(
            "Backend process did not exit after {}ms Windows shutdown stop timeout.",
            timeout.as_millis()
        ))
    }

    #[cfg(target_os = "windows")]
    fn finish_system_shutdown_for_claimed_child(
        &self,
        claimed: ClaimedChildStop<'_>,
        start: Instant,
        timeout: Duration,
    ) -> Result<(), String> {
        let ClaimedChildStop {
            mut child,
            stop_guard,
            ..
        } = claimed;
        let pid = child.id();
        let shutdown_event = self.take_shutdown_event(pid);
        let pending_for_pid = self.take_pending_descendant_cleanup_for_pid(pid);
        let process_job = self.take_process_job(pid).or_else(|| {
            pending_for_pid
                .as_ref()
                .and_then(|item| item.process_job.clone())
        });
        let initial_descendants = pending_for_pid
            .map(|item| item.descendants)
            .unwrap_or_default();

        // System shutdown is time critical, so unlike the restart flow it does not spend
        // extra time confirming the exit; the OS is about to terminate everything anyway.
        match process_control::stop_child_process_for_system_shutdown(
            &mut child,
            shutdown_event.as_ref(),
            process_job.as_deref(),
            &initial_descendants,
            timeout.saturating_sub(start.elapsed()),
            append_desktop_log,
        ) {
            process_control::WindowsStopOutcome::Stopped => {
                drop(process_job);
                drop(child);
                stop_guard.finish();
                Ok(())
            }
            process_control::WindowsStopOutcome::LauncherStillRunning {
                root_created_at,
                descendants,
            } => {
                let pending = if !descendants.is_empty() {
                    Some(process_control::PendingDescendantCleanup {
                        launcher_handle: None,
                        pinned_root_handle: None,
                        root_pid: pid,
                        root_created_at,
                        process_job: process_job.clone(),
                        descendants,
                    })
                } else {
                    None
                };
                stop_guard.finish_restoring(
                    Some(child),
                    pending,
                    None,
                    process_job.map(|job| (pid, job)),
                );
                Err(format!(
                    "Backend process did not exit after {}ms Windows shutdown stop timeout.",
                    timeout.as_millis()
                ))
            }
            process_control::WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                root_created_at,
                descendants,
            } => {
                stop_guard.finish_restoring(
                    None,
                    Some(process_control::PendingDescendantCleanup {
                        launcher_handle: Some(child),
                        pinned_root_handle: None,
                        root_pid: pid,
                        root_created_at,
                        process_job,
                        descendants,
                    }),
                    None,
                    None,
                );
                Err(format!(
                    "Backend descendants did not exit after {}ms Windows shutdown stop timeout.",
                    timeout.as_millis()
                ))
            }
            process_control::WindowsStopOutcome::PreemptedForSystemShutdown { .. } => {
                stop_guard.finish_restoring(
                    Some(child),
                    None,
                    shutdown_event.map(|event| (pid, event)),
                    process_job.map(|job| (pid, job)),
                );
                Err(format!(
                    "Backend process did not exit after {}ms Windows shutdown stop timeout.",
                    timeout.as_millis()
                ))
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn finish_system_shutdown_for_claimed_pending(
        &self,
        mut pending: process_control::PendingDescendantCleanup,
        stop_guard: ActiveStopGuard<'_>,
        start: Instant,
        timeout: Duration,
    ) -> Result<(), String> {
        let remaining = timeout.saturating_sub(start.elapsed());
        let fallback_reserve = (remaining / 3).min(Duration::from_millis(300));
        let first_budget = remaining.saturating_sub(fallback_reserve);
        let root_handle_pinned = pending.is_root_pinned();
        let mut cleaned = process_control::cleanup_windows_descendants_after_exit(
            pending.root_pid,
            pending.root_created_at,
            root_handle_pinned,
            pending.process_job.as_deref(),
            &mut pending.descendants,
            first_budget,
            &append_desktop_log,
        );
        if !cleaned {
            process_control::terminate_job_or_native_tree(
                pending.root_pid,
                pending.root_created_at,
                root_handle_pinned,
                pending.process_job.as_deref(),
                "pending cleanup during shutdown",
                &append_desktop_log,
            );
            cleaned = process_control::cleanup_windows_descendants_after_exit(
                pending.root_pid,
                pending.root_created_at,
                root_handle_pinned,
                pending.process_job.as_deref(),
                &mut pending.descendants,
                timeout.saturating_sub(start.elapsed()),
                &append_desktop_log,
            );
        }
        if cleaned {
            let pid = pending.root_pid;
            self.clear_shutdown_event_for_pid(pid);
            self.clear_process_job_for_pid(pid);
            drop(pending);
            stop_guard.finish();
            return Ok(());
        }
        stop_guard.finish_restoring(None, Some(pending), None, None);
        Err(format!(
            "Backend descendants did not exit after {}ms Windows shutdown stop timeout.",
            timeout.as_millis()
        ))
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn stop_backend_for_system_shutdown(&self, timeout: Duration) -> Result<(), String> {
        const MAX_HANDOFF_RETRIES: usize = 8;

        let start = Instant::now();
        self.stop_backend_log_rotation_worker();

        let mut handoff_retries = 0;
        loop {
            let allow_handoff_wait = handoff_retries < MAX_HANDOFF_RETRIES;
            match self.acquire_target_for_system_shutdown(start, timeout, allow_handoff_wait)? {
                SystemShutdownStopTarget::NothingRunning => return Ok(()),
                SystemShutdownStopTarget::ActiveStopYielded => {
                    handoff_retries += 1;
                    continue;
                }
                SystemShutdownStopTarget::ActiveStopTimedOut(snapshot) => {
                    return self
                        .finish_system_shutdown_after_handoff_timeout(snapshot, start, timeout);
                }
                SystemShutdownStopTarget::ClaimedChild(claimed) => {
                    return self.finish_system_shutdown_for_claimed_child(claimed, start, timeout);
                }
                SystemShutdownStopTarget::ClaimedPending(pending, stop_guard) => {
                    return self.finish_system_shutdown_for_claimed_pending(
                        pending, stop_guard, start, timeout,
                    );
                }
            }
        }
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

    /// Reap an exited Windows child while the caller still holds `self.child`.
    ///
    /// Preserves the exited launcher handle (pinning `root_pid` against OS PID recycling) and
    /// any owning Job Object in `pending_descendant_cleanup` whenever live descendants exist or
    /// verification is incomplete, so a subsequent stop cleans them up regardless of which thread
    /// observed the exit first. Releases handles immediately when zero descendants remain so
    /// startup retries are not blocked after a clean crash.
    #[cfg(target_os = "windows")]
    pub(crate) fn reap_exited_child_locked(&self, child: std::process::Child) {
        let pid = child.id();
        let root_created_at = process_control::capture_child_creation_time(&child);
        // Lock order: caller holds `child` -> acquire `pending_descendant_cleanup` ->
        // `shutdown_event` -> `process_job`.
        let mut pending_guard = match self.pending_descendant_cleanup.lock() {
            Ok(guard) => guard,
            Err(error) => {
                append_desktop_log(&format!(
                    "backend pending descendant cleanup lock poisoned on early reap: pid={pid}, error={error}"
                ));
                error.into_inner()
            }
        };
        let existing_pending = if pending_guard
            .as_ref()
            .is_some_and(|pending| pending.root_pid == pid)
        {
            pending_guard.take()
        } else {
            None
        };

        self.clear_shutdown_event_for_pid(pid);
        let process_job = self.take_process_job(pid).or_else(|| {
            existing_pending
                .as_ref()
                .and_then(|pending| pending.process_job.clone())
        });
        let existing_descendants = existing_pending
            .as_ref()
            .map(|pending| pending.descendants.clone())
            .unwrap_or_default();

        let pending_descendants = if let Some(job) = process_job.as_deref() {
            match job.live_descendant_pids(pid) {
                Ok(live_pids) if live_pids.is_empty() && existing_descendants.is_empty() => None,
                Ok(_) => Some(existing_descendants),
                Err(error) => {
                    append_desktop_log(&format!(
                        "failed to query Windows job object on early launcher exit; deferring descendant cleanup to stop: pid={pid}, error={error}"
                    ));
                    Some(existing_descendants)
                }
            }
        } else {
            let snapshot = process_control::capture_live_descendant_identities(
                pid,
                root_created_at,
                true,
                &existing_descendants,
                &append_desktop_log,
            );
            if snapshot.live.is_empty() && !snapshot.incomplete {
                None
            } else {
                let mut descendants = existing_descendants;
                process_control::update_tracked_descendants(&mut descendants, &snapshot);
                Some(descendants)
            }
        };

        if let Some(descendants) = pending_descendants {
            append_desktop_log(&format!(
                "backend launcher exited with pending descendant cleanup; retaining pinned launcher handle: pid={pid}, has_job={}, tracked_descendants={}",
                process_job.is_some(),
                descendants.len()
            ));
            let pinned_root_handle = existing_pending
                .as_ref()
                .and_then(|pending| pending.pinned_root_handle.clone());
            *pending_guard = Some(process_control::PendingDescendantCleanup {
                launcher_handle: Some(child),
                pinned_root_handle,
                root_pid: pid,
                root_created_at: root_created_at.or_else(|| {
                    existing_pending
                        .as_ref()
                        .and_then(|pending| pending.root_created_at)
                }),
                process_job,
                descendants,
            });
        } else {
            drop(process_job);
            drop(child);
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
                // Drop the reaped handle right away (or transfer it into pending
                // descendant cleanup on Windows when descendants remain). Keeping it in
                // `self.child` would leave a `Child` whose `try_wait` returns `Some`
                // instantly, and the restart flow would read that as "backend already
                // stopped" while the PID may already have been recycled by an unrelated
                // process.
                #[cfg(target_os = "windows")]
                {
                    if let Some(exited_child) = guard.take() {
                        self.reap_exited_child_locked(exited_child);
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    *guard = None;
                }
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
            pinned_root_handle: None,
            root_pid,
            root_created_at,
            process_job: None,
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
        let (mut claimed_child, stop_guard) = match state
            .acquire_target_for_normal_stop(
                std::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("acquire child target")
        {
            super::NormalStopTarget::ClaimedChild(super::ClaimedChildStop {
                child,
                stop_guard,
                ..
            }) => (child, stop_guard),
            _ => panic!("expected child to be claimed"),
        };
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
        stop_guard.finish_restoring(
            None,
            Some(process_control::PendingDescendantCleanup {
                launcher_handle: Some(claimed_child),
                pinned_root_handle: None,
                root_pid: child_pid,
                root_created_at,
                process_job: None,
                descendants: Vec::new(),
            }),
            None,
            None,
        );
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "pending_descendant_cleanup must retain ownership after stop_guard finishes"
        );

        // Claiming pending_descendant_cleanup must atomically populate active_stop.
        let (pending, pending_guard) = match state
            .acquire_target_for_normal_stop(
                std::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .expect("acquire pending target")
        {
            super::NormalStopTarget::ClaimedPending(pending, guard) => (pending, guard),
            _ => panic!("expected pending cleanup to be claimed"),
        };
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
        assert!(matches!(
            state
                .acquire_target_for_normal_stop(
                    std::time::Instant::now() + Duration::from_secs(1),
                    Duration::from_secs(1),
                )
                .expect("acquire idle target"),
            super::NormalStopTarget::NothingRunning
        ));
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_stale_active_stop_guard_never_clears_newer_concurrent_stop() {
        use crate::BackendState;
        use std::sync::{atomic::AtomicBool, Arc};

        let state = BackendState::default();
        let first_guard = super::ActiveStopGuard::register(
            &state,
            100,
            Some(1),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let second_guard = super::ActiveStopGuard::register(
            &state,
            100,
            Some(1),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let second_id = second_guard.stop_id;

        // Finishing the older guard must leave the newer active_stop intact.
        first_guard.finish();
        let active_id_after_first = state
            .active_stop
            .lock()
            .expect("lock active_stop")
            .as_ref()
            .map(|active| active.stop_id);
        assert_eq!(
            active_id_after_first,
            Some(second_id),
            "older ActiveStopGuard must never clear a newer concurrent stop registration"
        );

        // Only the owning guard clears the slot.
        second_guard.finish();
        assert!(state
            .active_stop
            .lock()
            .expect("lock active_stop")
            .is_none());
    }

    #[cfg(target_os = "windows")]
    struct TestProcessHandleGuard {
        pid: u32,
        handle: windows_sys::Win32::Foundation::HANDLE,
    }

    // SAFETY: Win32 process handles are kernel objects valid across threads in the same process,
    // and shared methods only issue read-only `WaitForSingleObject` calls while `CloseHandle`
    // executes exclusively in `Drop` after all references are gone.
    #[cfg(target_os = "windows")]
    unsafe impl Send for TestProcessHandleGuard {}
    #[cfg(target_os = "windows")]
    unsafe impl Sync for TestProcessHandleGuard {}

    #[cfg(target_os = "windows")]
    impl TestProcessHandleGuard {
        fn open_verified(identity: process_control::ProcessIdentity) -> Self {
            use windows_sys::Win32::{
                Foundation::{CloseHandle, FILETIME},
                System::Threading::{
                    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
                },
            };

            let expected_created_at = identity
                .created_at
                .expect("expected verified worker creation timestamp");
            let handle = unsafe {
                OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    identity.pid,
                )
            };
            assert!(
                !handle.is_null(),
                "failed to open spawned worker handle for pid={}",
                identity.pid
            );
            let mut creation = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let mut exit = creation;
            let mut kernel = creation;
            let mut user = creation;
            let times_ok = unsafe {
                GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
            } != 0;
            let actual_created_at =
                (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
            if !times_ok || actual_created_at != expected_created_at {
                unsafe { CloseHandle(handle) };
                panic!(
                    "worker handle identity mismatch for pid={}: expected={expected_created_at}, times_ok={times_ok}, actual={actual_created_at}",
                    identity.pid
                );
            }
            Self {
                pid: identity.pid,
                handle,
            }
        }

        fn is_alive(&self) -> bool {
            use windows_sys::Win32::{
                Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject,
            };
            unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
        }

        fn wait_for_exit(&self, timeout_ms: u32) -> bool {
            use windows_sys::Win32::{
                Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
            };
            unsafe { WaitForSingleObject(self.handle, timeout_ms) == WAIT_OBJECT_0 }
        }
    }

    #[cfg(target_os = "windows")]
    impl Drop for TestProcessHandleGuard {
        fn drop(&mut self) {
            use windows_sys::Win32::{
                Foundation::{CloseHandle, WAIT_OBJECT_0},
                System::Threading::{TerminateProcess, WaitForSingleObject},
            };
            // Emergency test teardown strictly outside test assertions.
            unsafe {
                if WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.handle, 1);
                    let _ = WaitForSingleObject(self.handle, 2_000);
                }
                CloseHandle(self.handle);
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn spawn_exited_no_job_launcher_with_live_workers(
    ) -> (std::process::Child, Vec<TestProcessHandleGuard>) {
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            time::Instant,
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut launcher = Command::new("cmd.exe")
            .args(["/C", "start /B ping.exe -n 30 127.0.0.1 >NUL & exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn launcher cmd");
        let root_pid = launcher.id();
        let root_created_at = process_control::capture_child_creation_time(&launcher);

        // Wait until launcher has exited while its ping.exe worker is alive and verified.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut descendants = Vec::new();
        while Instant::now() < deadline {
            let exited = launcher.try_wait().ok().flatten().is_some();
            descendants = process_control::capture_live_descendant_identities(
                root_pid,
                root_created_at,
                true,
                &[],
                &|_| {},
            )
            .live;
            if exited && !descendants.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            launcher.try_wait().ok().flatten().is_some(),
            "expected launcher to have exited before stop"
        );
        assert!(
            !descendants.is_empty(),
            "expected spawned worker process to be alive after launcher exit"
        );

        let workers: Vec<TestProcessHandleGuard> = descendants
            .into_iter()
            .map(TestProcessHandleGuard::open_verified)
            .collect();
        for worker in &workers {
            assert!(
                worker.is_alive(),
                "captured worker handle pid={} must be alive before stopping",
                worker.pid
            );
        }
        (launcher, workers)
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_already_exited_launcher_without_job_still_cleans_up_surviving_descendant() {
        use crate::BackendState;

        let (launcher, workers) = spawn_exited_no_job_launcher_with_live_workers();
        let root_pid = launcher.id();

        let state = BackendState::default();
        state.record_spawned_identity(root_pid);
        // Intentionally leave process_job as None to exercise the Job-Object-failure fallback.
        *state.child.lock().expect("lock child") = Some(launcher);

        let result = state.stop_backend_with_timeout(Duration::from_secs(2));
        assert!(
            result.is_ok(),
            "stop must clean up surviving descendants via Toolhelp fallback when process_job is None: {result:?}"
        );
        assert!(
            !state.has_active_stop_or_pending_descendant_cleanup(),
            "cleanup state must be clear after fallback succeeds"
        );

        // Wait on the exact worker handle(s) captured before stopping rather than re-running cleanup.
        for worker in &workers {
            assert!(
                worker.wait_for_exit(500),
                "worker pid={} must exit during the first stop_backend_with_timeout",
                worker.pid
            );
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_log_worker_reap_of_no_job_launcher_preserves_descendant_cleanup() {
        use crate::BackendState;

        let (launcher, workers) = spawn_exited_no_job_launcher_with_live_workers();
        let root_pid = launcher.id();
        let event = process_control::WindowsShutdownEvent::create().expect("create shutdown event");

        let state = BackendState::default();
        state.record_spawned_identity(root_pid);
        state.record_shutdown_event(root_pid, Some(event));
        // Intentionally leave process_job as None to exercise the Job-Object-failure path.
        *state.child.lock().expect("lock child") = Some(launcher);

        assert!(
            !state.child_matches_pid_and_alive(root_pid),
            "log rotator observer must observe exited launcher and stop"
        );
        assert!(state.child.lock().expect("lock child").is_none());
        assert!(state.shutdown_event.lock().expect("lock event").is_none());
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "reaping an exited no-job launcher with live descendants must transfer ownership into pending cleanup"
        );
        for worker in &workers {
            assert!(
                worker.is_alive(),
                "worker pid={} should still be alive before stop_backend_with_timeout runs",
                worker.pid
            );
        }

        let result = state.stop_backend_with_timeout(Duration::from_secs(2));
        assert!(
            result.is_ok(),
            "subsequent stop must clean up pending descendants transferred by log worker: {result:?}"
        );
        assert!(
            !state.has_active_stop_or_pending_descendant_cleanup(),
            "pending cleanup state must clear after stop succeeds"
        );
        for worker in &workers {
            assert!(
                worker.wait_for_exit(500),
                "worker pid={} must exit when stop_backend_with_timeout drains pending cleanup",
                worker.pid
            );
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_live_child_pid_reap_of_no_job_launcher_preserves_descendant_cleanup() {
        use crate::BackendState;

        let (launcher, workers) = spawn_exited_no_job_launcher_with_live_workers();
        let root_pid = launcher.id();
        let event = process_control::WindowsShutdownEvent::create().expect("create shutdown event");

        let state = BackendState::default();
        state.record_spawned_identity(root_pid);
        state.record_shutdown_event(root_pid, Some(event));
        // Intentionally leave process_job as None to exercise the Job-Object-failure path.
        *state.child.lock().expect("lock child") = Some(launcher);

        let err = state
            .live_child_pid()
            .expect_err("readiness observer must report early launcher exit");
        assert!(err.contains("exited before becoming reachable"));
        assert!(state.child.lock().expect("lock child").is_none());
        assert!(state.shutdown_event.lock().expect("lock event").is_none());
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "live_child_pid reaping an exited no-job launcher with live descendants must transfer ownership into pending cleanup"
        );
        for worker in &workers {
            assert!(
                worker.is_alive(),
                "worker pid={} should still be alive before stop_backend_with_timeout runs",
                worker.pid
            );
        }

        let result = state.stop_backend_with_timeout(Duration::from_secs(2));
        assert!(
            result.is_ok(),
            "subsequent stop must clean up pending descendants transferred by live_child_pid: {result:?}"
        );
        assert!(
            !state.has_active_stop_or_pending_descendant_cleanup(),
            "pending cleanup state must clear after stop succeeds"
        );
        for worker in &workers {
            assert!(
                worker.wait_for_exit(500),
                "worker pid={} must exit when stop_backend_with_timeout drains pending cleanup",
                worker.pid
            );
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_system_shutdown_handoff_timeout_retains_pending_cleanup_and_pins_root_handle() {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            sync::{atomic::AtomicBool, Arc},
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
        let _ = launcher.wait().expect("wait launcher");
        let root_pid = launcher.id();
        let root_created_at = process_control::capture_child_creation_time(&launcher);
        let pinned_root = Arc::new(
            process_control::PinnedProcessHandle::duplicate_from_child(&launcher)
                .expect("duplicate launcher handle"),
        );

        // Register an unyielding active stop plus pending cleanup with an unverifiable descendant
        // (created_at = None) so cleanup is guaranteed to fail and must retain the pending state
        // along with its launcher handle instead of dropping it.
        let state = BackendState::default();
        let active_guard = super::ActiveStopGuard::register(
            &state,
            root_pid,
            root_created_at,
            None,
            Some(Arc::clone(&pinned_root)),
            Arc::new(AtomicBool::new(false)),
        );
        state.store_pending_descendant_cleanup(process_control::PendingDescendantCleanup {
            launcher_handle: Some(launcher),
            pinned_root_handle: None,
            root_pid,
            root_created_at,
            process_job: None,
            descendants: vec![process_control::ProcessIdentity {
                pid: std::process::id(),
                created_at: None,
            }],
        });

        let err = state
            .stop_backend_for_system_shutdown(Duration::from_millis(120))
            .expect_err("incomplete descendant cleanup during handoff must return Err");
        assert!(err.contains("Windows shutdown stop timeout"));

        let retained = state
            .pending_descendant_cleanup
            .lock()
            .expect("lock pending")
            .take()
            .expect("pending cleanup must be restored on handoff cleanup failure");
        assert_eq!(retained.root_pid, root_pid);
        assert!(
            retained.launcher_handle.is_some(),
            "retained launcher handle must not be dropped during handoff cleanup"
        );
        assert!(
            retained.is_root_pinned(),
            "retained pending cleanup must keep root PID pinned"
        );
        active_guard.finish();
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_system_shutdown_never_misses_concurrent_normal_stop_claim_race() {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            sync::{Arc, Barrier},
            thread,
            time::Instant,
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        for _ in 0..4 {
            let event =
                process_control::WindowsShutdownEvent::create().expect("create shutdown event");
            let child = Command::new("ping.exe")
                .args(["-n", "30", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .expect("spawn unresponsive child");
            let child_pid = child.id();

            let state = Arc::new(BackendState::default());
            state.record_spawned_identity(child_pid);
            state.record_shutdown_event(child_pid, Some(event));
            *state.child.lock().expect("lock child") = Some(child);

            let barrier = Arc::new(Barrier::new(2));
            let normal_state = Arc::clone(&state);
            let normal_barrier = Arc::clone(&barrier);
            let normal_thread = thread::spawn(move || {
                normal_barrier.wait();
                normal_state.stop_backend_with_timeout(Duration::from_secs(5))
            });

            barrier.wait();
            let shutdown_start = Instant::now();
            let shutdown_result =
                state.stop_backend_for_system_shutdown(Duration::from_millis(1_500));
            let shutdown_elapsed = shutdown_start.elapsed();
            let _ = normal_thread.join().expect("join normal stop thread");

            if let Some(mut leftover) = state.child.lock().expect("lock child").take() {
                let _ = leftover.kill();
                let _ = leftover.wait();
            }

            assert!(
                shutdown_result.is_ok(),
                "system shutdown must atomically claim or preempt concurrent normal stop: {shutdown_result:?}"
            );
            assert!(
                shutdown_elapsed < Duration::from_millis(2_500),
                "system shutdown must not wait behind concurrent 5s stop (took {}ms)",
                shutdown_elapsed.as_millis()
            );
            assert_eq!(
                process_control::probe_process(child_pid),
                process_control::ProcessProbe::Missing,
                "backend process must not survive a concurrent stop/shutdown race"
            );
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_concurrent_dual_stop_racing_pending_cleanup_never_returns_false_ok_and_deducts_budget(
    ) {
        use crate::BackendState;
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            sync::{atomic::AtomicBool, Arc},
            thread,
            time::Instant,
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        // Part 1: Two concurrent stops wake together after an active stop restores an unverifiable
        // pending descendant cleanup. Neither caller may fall through to Ok(()) while the other
        // owns cleanup, and elapsed active_stop wait time must be deducted from the timeout budget.
        let mut launcher = Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn short-lived launcher");
        let _ = launcher.wait().expect("wait launcher");
        let root_pid = launcher.id();
        let root_created_at = process_control::capture_child_creation_time(&launcher);

        let state = Arc::new(BackendState::default());
        let initial_guard = super::ActiveStopGuard::register(
            &state,
            root_pid,
            root_created_at,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        );

        let long_state = Arc::clone(&state);
        let long_thread = thread::spawn(move || {
            let started = Instant::now();
            let result = long_state.stop_backend_with_timeout(Duration::from_millis(360));
            (result, started.elapsed())
        });
        let short_state = Arc::clone(&state);
        let short_thread = thread::spawn(move || {
            let started = Instant::now();
            let result = short_state.stop_backend_with_timeout(Duration::from_millis(180));
            (result, started.elapsed())
        });

        // Hold active_stop long enough for both concurrent stops to park on active_stop_cv.
        thread::sleep(Duration::from_millis(80));
        initial_guard.finish_restoring(
            None,
            Some(process_control::PendingDescendantCleanup {
                launcher_handle: Some(launcher),
                pinned_root_handle: None,
                root_pid,
                root_created_at,
                process_job: None,
                descendants: vec![process_control::ProcessIdentity {
                    pid: std::process::id(),
                    created_at: None,
                }],
            }),
            None,
            None,
        );

        let (long_result, long_elapsed) = long_thread.join().expect("join long stop thread");
        let (short_result, short_elapsed) = short_thread.join().expect("join short stop thread");

        assert!(
            long_result.is_err(),
            "longer concurrent stop must never return Ok(()) while pending cleanup remains incomplete: {long_result:?}"
        );
        assert!(
            short_result.is_err(),
            "shorter concurrent stop must never return Ok(()) while another stop owns pending cleanup: {short_result:?}"
        );
        assert!(
            short_elapsed >= Duration::from_millis(140)
                && short_elapsed < Duration::from_millis(700),
            "shorter stop must wait up to its deducted budget rather than returning early or hanging (took {}ms)",
            short_elapsed.as_millis()
        );
        assert!(
            long_elapsed >= Duration::from_millis(300) && long_elapsed < Duration::from_millis(900),
            "longer stop must deduct active_stop wait time from its 360ms budget (took {}ms)",
            long_elapsed.as_millis()
        );
        assert!(
            state.has_active_stop_or_pending_descendant_cleanup(),
            "incomplete pending cleanup must stay retained after both concurrent stops time out"
        );
        // Clear synthetic unverifiable pending state before Part 2.
        let _ = state
            .pending_descendant_cleanup
            .lock()
            .expect("lock pending")
            .take();

        // Part 2: When pending cleanup owns a real surviving worker, neither racing stop may
        // return Ok(()) until that worker has actually exited.
        let (launcher2, workers2) = spawn_exited_no_job_launcher_with_live_workers();
        let root_pid2 = launcher2.id();
        let root_created_at2 = process_control::capture_child_creation_time(&launcher2);
        let state2 = Arc::new(BackendState::default());
        state2.record_spawned_identity(root_pid2);
        let initial_guard2 = super::ActiveStopGuard::register(
            &state2,
            root_pid2,
            root_created_at2,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        );

        let workers_arc = Arc::new(workers2);
        let s2_a = Arc::clone(&state2);
        let w_a = Arc::clone(&workers_arc);
        let t_a = thread::spawn(move || {
            let res = s2_a.stop_backend_with_timeout(Duration::from_secs(3));
            let any_alive_after_return = w_a.iter().any(TestProcessHandleGuard::is_alive);
            (res, any_alive_after_return)
        });
        let s2_b = Arc::clone(&state2);
        let w_b = Arc::clone(&workers_arc);
        let t_b = thread::spawn(move || {
            let res = s2_b.stop_backend_with_timeout(Duration::from_secs(3));
            let any_alive_after_return = w_b.iter().any(TestProcessHandleGuard::is_alive);
            (res, any_alive_after_return)
        });

        thread::sleep(Duration::from_millis(60));
        initial_guard2.finish_restoring(
            None,
            Some(process_control::PendingDescendantCleanup {
                launcher_handle: Some(launcher2),
                pinned_root_handle: None,
                root_pid: root_pid2,
                root_created_at: root_created_at2,
                process_job: None,
                descendants: Vec::new(),
            }),
            None,
            None,
        );

        let (res_a, alive_a) = t_a.join().expect("join racing stop A");
        let (res_b, alive_b) = t_b.join().expect("join racing stop B");
        assert!(res_a.is_ok(), "racing stop A should succeed: {res_a:?}");
        assert!(res_b.is_ok(), "racing stop B should succeed: {res_b:?}");
        assert!(
            !alive_a && !alive_b,
            "neither concurrent stop may return Ok(()) while a pending worker is still alive (alive_a={alive_a}, alive_b={alive_b})"
        );
        assert!(!state2.has_active_stop_or_pending_descendant_cleanup());
    }
}
