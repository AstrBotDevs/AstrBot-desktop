#[cfg(any(target_os = "windows", test))]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "windows")]
use std::os::windows::io::AsRawHandle;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(any(target_os = "windows", test))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "windows")]
use std::sync::Arc;
use std::{
    io,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
        ERROR_INVALID_PARAMETER, ERROR_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, HANDLE,
        INVALID_HANDLE_VALUE, STILL_ACTIVE,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CreateEventW, GetExitCodeProcess, GetProcessTimes, OpenProcess, SetEvent,
            TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        },
    },
};

/// Identity of a process this shell spawned and still believes it owns.
///
/// `created_at` is the platform creation timestamp when the platform exposes one.
/// Comparing it across probes is what keeps a recycled PID from being mistaken for the
/// backend that was captured before a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub(crate) pid: u32,
    pub(crate) created_at: Option<u64>,
}

/// Snapshot of verified live backend descendants plus whether any enumeration step failed.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DescendantSnapshot {
    pub(crate) live: Vec<ProcessIdentity>,
    pub(crate) incomplete: bool,
}

/// Result of attempting to terminate a single verified Windows descendant identity.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DescendantTerminationOutcome {
    /// Target already exited, its PID was verified recycled, or `TerminateProcess` succeeded.
    TerminatedOrGone,
    /// Captured or live creation timestamp was unavailable; skipped to avoid killing a recycled PID.
    UnverifiedSkipped,
}

/// Outcome of polling a child process handle while tracking descendants.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitForChildOutcome {
    Exited,
    TimedOut,
    Preempted,
}

/// Structured outcome of a Windows stop attempt so callers retain cleanup state on failure
/// and coordinate preemption cleanly when `WM_QUERYENDSESSION` arrives.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub(crate) enum WindowsStopOutcome {
    /// Launcher and all verified descendants exited cleanly.
    Stopped,
    /// Launcher did not exit within the budget.
    LauncherStillRunning {
        root_created_at: Option<u64>,
        descendants: Vec<ProcessIdentity>,
    },
    /// Launcher exited, but post-exit descendant cleanup failed or was incomplete.
    LauncherExitedDescendantsRemaining {
        root_created_at: Option<u64>,
        descendants: Vec<ProcessIdentity>,
    },
    /// Normal stop was preempted by a concurrent Windows system shutdown (`WM_QUERYENDSESSION`).
    PreemptedForSystemShutdown {
        launcher_exited: bool,
        root_created_at: Option<u64>,
        descendants: Vec<ProcessIdentity>,
    },
}

/// Coordinates an in-flight Windows stop without holding `BackendState::child` across waits.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub(crate) struct ActiveBackendStop {
    pub(crate) pid: u32,
    pub(crate) root_created_at: Option<u64>,
    pub(crate) abort_graceful_wait: Arc<AtomicBool>,
}

/// Retains an exited launcher handle (pinning `root_pid` against OS PID recycling) and
/// tracked descendants when post-exit cleanup fails so retries resume cleanup cleanly.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub(crate) struct PendingDescendantCleanup {
    pub(crate) launcher_handle: Option<Child>,
    pub(crate) root_pid: u32,
    pub(crate) root_created_at: Option<u64>,
    pub(crate) descendants: Vec<ProcessIdentity>,
}

/// Result of a single liveness probe for one PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessProbe {
    /// No running process owns this PID.
    Missing,
    /// A running process owns this PID; `created_at` is set when the platform reports it.
    Alive { created_at: Option<u64> },
    /// The platform refused to answer. Callers must not read this as proof of exit.
    Unknown,
}

const FORCE_STOP_WAIT_MIN_MS: u64 = 200;
const CHILD_EXIT_POLL_INTERVAL_MS: u64 = 50;
#[cfg(any(target_os = "windows", test))]
const WINDOWS_GRACEFUL_SHUTDOWN_EVENT_WAIT_MAX_MS: u64 = 5_000;
#[cfg(target_os = "windows")]
const WINDOWS_GRACEFUL_STOP_NONZERO_WAIT_MS: u64 = 350;
#[cfg(target_os = "windows")]
const FORCE_STOP_WAIT_MAX_WINDOWS_MS: u64 = 2_200;
#[cfg(not(target_os = "windows"))]
const FORCE_STOP_WAIT_MAX_NON_WINDOWS_MS: u64 = 1_500;
#[cfg(target_os = "windows")]
const WINDOWS_CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Session-local Win32 manual-reset event shared with the packaged Windows backend launcher.
///
/// The desktop shell creates the event before spawning `launch_backend.py` and passes its
/// unique `Local\...` name via `ASTRBOT_BACKEND_SHUTDOWN_EVENT`. Calling [`signal`] wakes
/// the launcher's watcher thread so it can deliver `SIGINT` inside Python, giving the
/// backend time to run plugin `terminate()`, SQLite WAL checkpoints, and log flushes before
/// falling back to `taskkill /F`.
#[cfg(target_os = "windows")]
pub(crate) struct WindowsShutdownEvent {
    handle: HANDLE,
    name: String,
}

// Win32 event handles are thread-safe kernel objects (`SetEvent` and `CloseHandle` may be
// called from any thread in the owning process).
#[cfg(target_os = "windows")]
unsafe impl Send for WindowsShutdownEvent {}
#[cfg(target_os = "windows")]
unsafe impl Sync for WindowsShutdownEvent {}

#[cfg(target_os = "windows")]
impl std::fmt::Debug for WindowsShutdownEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WindowsShutdownEvent([redacted])")
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsShutdownEvent {
    fn drop(&mut self) {
        close_handle(self.handle);
    }
}

#[cfg(target_os = "windows")]
impl WindowsShutdownEvent {
    pub(crate) fn create() -> io::Result<Self> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| {
            io::Error::other(format!(
                "failed to generate Windows shutdown event name: {error}"
            ))
        })?;
        let mut name = String::with_capacity("Local\\AstrBotDesktopShutdown-".len() + 32);
        name.push_str("Local\\AstrBotDesktopShutdown-");
        for byte in nonce {
            use std::fmt::Write as _;
            let _ = write!(&mut name, "{byte:02x}");
        }

        Self::create_named(name)
    }

    fn create_named(name: String) -> io::Result<Self> {
        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // Clear any stale thread LastError before CreateEventW so a pre-existing
        // ERROR_ALREADY_EXISTS cannot masquerade as a name collision on a new event.
        unsafe { SetLastError(0) };
        // Manual-reset, initially non-signaled, default session DACL, non-inheritable.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide_name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let last_error = io::Error::last_os_error();
        if last_error.raw_os_error().map(|code| code as u32) == Some(ERROR_ALREADY_EXISTS) {
            close_handle(handle);
            return Err(last_error);
        }

        Ok(Self { handle, name })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn signal(&self) -> io::Result<()> {
        if unsafe { SetEvent(self.handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(any(target_os = "windows", test))]
fn compute_windows_event_graceful_wait(timeout: Duration) -> Duration {
    timeout.min(Duration::from_millis(
        WINDOWS_GRACEFUL_SHUTDOWN_EVENT_WAIT_MAX_MS,
    ))
}

#[cfg(any(target_os = "windows", test))]
fn compute_windows_system_shutdown_graceful_wait(timeout: Duration) -> Duration {
    timeout / 2
}

#[cfg(not(target_os = "windows"))]
fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> bool {
    let start = Instant::now();
    let poll_interval = Duration::from_millis(CHILD_EXIT_POLL_INTERVAL_MS);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    return false;
                }
                thread::sleep(poll_interval.min(timeout.saturating_sub(elapsed)));
            }
            Err(_) => return false,
        }
    }
}

fn run_stop_command<F>(
    pid: u32,
    label: &str,
    program: &str,
    args: &[&str],
    log: F,
) -> io::Result<ExitStatus>
where
    F: Fn(&str) + Copy,
{
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        // Avoid flashing transient black console windows when invoking taskkill.
        command.creation_flags(WINDOWS_CREATE_NO_WINDOW);
    }
    let status = command.status();

    match &status {
        Ok(exit_status) if exit_status.success() => {}
        Ok(exit_status) => log(&format!(
            "{label} returned non-zero: pid={pid}, status={exit_status:?}"
        )),
        Err(error) => log(&format!(
            "{label} failed to start: pid={pid}, error={error}"
        )),
    }

    status
}

fn compute_followup_wait(timeout: Duration, max_extra_wait: Duration) -> Duration {
    if timeout.is_zero() {
        Duration::ZERO
    } else {
        (timeout / 4)
            .max(Duration::from_millis(FORCE_STOP_WAIT_MIN_MS))
            .min(max_extra_wait)
    }
}

fn resolve_graceful_wait_timeout<F>(
    pid: u32,
    timeout: Duration,
    non_success_wait_cap: Duration,
    graceful_status: &io::Result<ExitStatus>,
    command_label: &str,
    log: F,
) -> Duration
where
    F: Fn(&str) + Copy,
{
    match graceful_status {
        Ok(status) if status.success() => timeout,
        _ => {
            let shortened_wait = timeout.min(non_success_wait_cap);
            if shortened_wait < timeout {
                let outcome = match graceful_status {
                    Ok(status) => format!("status={status:?}"),
                    Err(error) => format!("error={error}"),
                };
                log(&format!(
                    "{command_label} not successful; shorten graceful wait: pid={pid}, {outcome}, requested_wait_ms={}, effective_wait_ms={}",
                    timeout.as_millis(),
                    shortened_wait.as_millis()
                ));
            }
            shortened_wait
        }
    }
}

#[cfg(target_os = "windows")]
fn close_handle(handle: HANDLE) {
    unsafe {
        CloseHandle(handle);
    }
}

#[cfg(any(target_os = "windows", test))]
fn collect_strict_descendants_from_roots(root_pids: &[u32], entries: &[(u32, u32)]) -> Vec<u32> {
    let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, parent_pid) in entries {
        children_by_parent
            .entry(*parent_pid)
            .or_default()
            .push(*pid);
    }

    let mut descendants = Vec::new();
    let mut discovered: HashSet<u32> = root_pids.iter().copied().collect();
    let mut stack: Vec<u32> = root_pids.to_vec();
    while let Some(parent_pid) = stack.pop() {
        let Some(children) = children_by_parent.get(&parent_pid) else {
            continue;
        };
        for pid in children {
            if discovered.insert(*pid) {
                descendants.push(*pid);
                stack.push(*pid);
            }
        }
    }
    descendants
}

#[cfg(any(target_os = "windows", test))]
fn collect_descendant_processes(root_pid: u32, entries: &[(u32, u32)]) -> Vec<u32> {
    let mut tree = collect_strict_descendants_from_roots(&[root_pid], entries);
    tree.push(root_pid);
    tree
}

#[cfg(any(target_os = "windows", test))]
fn is_plausible_descendant_creation_time(
    parent_created_at: Option<u64>,
    descendant_created_at: Option<u64>,
) -> bool {
    match (parent_created_at, descendant_created_at) {
        (Some(parent_ts), Some(desc_ts)) => desc_ts >= parent_ts,
        // Never treat a process with an unavailable creation timestamp as a verified
        // descendant; without both timestamps PID recycling cannot be ruled out.
        _ => false,
    }
}

#[cfg(any(target_os = "windows", test))]
fn verify_descendant_creation_time_for_termination(
    expected_created_at: Option<u64>,
    actual_created_at: Option<u64>,
) -> Result<bool, &'static str> {
    let Some(expected) = expected_created_at else {
        return Err("missing captured creation timestamp");
    };
    let Some(actual) = actual_created_at else {
        return Err("unable to query live creation timestamp");
    };
    Ok(actual == expected)
}

#[cfg(target_os = "windows")]
fn snapshot_process_parent_pairs() -> io::Result<Vec<(u32, u32)>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    let mut entries = Vec::new();
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let first_ok = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    if !first_ok {
        let error = io::Error::last_os_error();
        close_handle(snapshot);
        return Err(error);
    }

    loop {
        entries.push((entry.th32ProcessID, entry.th32ParentProcessID));
        let next_ok = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        if !next_ok {
            let error = io::Error::last_os_error();
            if is_process_snapshot_end_error(&error) {
                break;
            }
            close_handle(snapshot);
            return Err(error);
        }
    }
    close_handle(snapshot);

    Ok(entries)
}

#[cfg(target_os = "windows")]
fn snapshot_process_tree(root_pid: u32) -> io::Result<Vec<u32>> {
    let entries = snapshot_process_parent_pairs()?;
    Ok(collect_descendant_processes(root_pid, &entries))
}

#[cfg(all(test, not(target_os = "windows")))]
const ERROR_ACCESS_DENIED: u32 = 5;
#[cfg(all(test, not(target_os = "windows")))]
const ERROR_INVALID_PARAMETER: u32 = 87;
#[cfg(all(test, not(target_os = "windows")))]
const ERROR_NO_MORE_FILES: u32 = 18;
#[cfg(all(test, not(target_os = "windows")))]
const ERROR_NOT_FOUND: u32 = 1168;

#[cfg(any(target_os = "windows", test))]
fn is_process_snapshot_end_error(error: &io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    code as u32 == ERROR_NO_MORE_FILES
}

/// Probe a PID for liveness on Windows without trusting any `Child` handle.
///
/// `OpenProcess` fails with `ERROR_INVALID_PARAMETER` only when the PID is truly gone,
/// so it separates "no such process" from "the process exists but denies us access".
/// A live process is additionally stamped with its creation time, which is what makes
/// PID recycling detectable: a recycled PID would come back with a different stamp.
#[cfg(target_os = "windows")]
fn probe_pid_windows(pid: u32) -> ProcessProbe {
    if pid == 0 {
        return ProcessProbe::Missing;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_INVALID_PARAMETER) => ProcessProbe::Missing,
            // The PID still resolves but we may not query it: treat as alive so a
            // permission problem can never be mistaken for a clean exit.
            Some(ERROR_ACCESS_DENIED) => ProcessProbe::Alive { created_at: None },
            _ => ProcessProbe::Unknown,
        };
    }

    let mut exit_code: u32 = 0;
    let exit_code_ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0;
    if exit_code_ok && exit_code != STILL_ACTIVE as u32 {
        close_handle(handle);
        return ProcessProbe::Missing;
    }

    let created_at = process_creation_time(handle);
    close_handle(handle);

    if !exit_code_ok {
        return ProcessProbe::Unknown;
    }

    ProcessProbe::Alive { created_at }
}

/// Read a process creation timestamp in 100 ns units, matching `FILETIME` semantics.
#[cfg(target_os = "windows")]
fn process_creation_time(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    let ok =
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } != 0;
    if !ok {
        return None;
    }

    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

#[cfg(target_os = "windows")]
pub(crate) fn capture_child_creation_time(child: &Child) -> Option<u64> {
    process_creation_time(child.as_raw_handle() as HANDLE)
}

/// Probe a PID for liveness on Unix via the `/proc` filesystem, which also exposes the
/// process start time needed for recycling detection.
#[cfg(not(target_os = "windows"))]
fn probe_pid_unix(pid: u32, proc_root: &std::path::Path) -> ProcessProbe {
    use std::fs;

    if pid == 0 {
        return ProcessProbe::Missing;
    }

    let proc_dir = proc_root.join(pid.to_string());
    match fs::metadata(&proc_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match fs::metadata(proc_root.join("self")) {
                Ok(_) => ProcessProbe::Missing,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // No procfs: honour POSIX signal 0 as the liveness test instead.
                    probe_pid_with_signal(pid)
                }
                Err(_) => ProcessProbe::Unknown,
            };
        }
        // An unreadable entry does not prove that the process has exited.
        Err(_) => return ProcessProbe::Unknown,
    }

    let stat = match fs::read_to_string(proc_dir.join("stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ProcessProbe::Missing,
        Err(_) => return ProcessProbe::Unknown,
    };

    // A zombie or dead task still holds a /proc entry but no longer runs, so treat both
    // as exited. Field 3 of /proc/<pid>/stat is the state letter, after the "(name)" tail.
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, trailer)| trailer.trim_start().chars().next());
    if matches!(state, Some('Z') | Some('X') | Some('x')) {
        return ProcessProbe::Missing;
    }

    let created_at = stat
        .rsplit_once(')')
        .and_then(|(_, trailer)| trailer.split_whitespace().nth(19))
        .and_then(|value| value.parse::<u64>().ok());

    ProcessProbe::Alive { created_at }
}

#[cfg(not(target_os = "windows"))]
fn probe_pid_with_signal(pid: u32) -> ProcessProbe {
    // `SystemTime` has no per-process creation stamp, so recycling stays undetectable
    // on exotic platforms; falling back to `Unknown` would be worse than a plain probe.
    // Signal 0 performs the permission and existence checks without delivering a signal.
    let output = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => ProcessProbe::Alive { created_at: None },
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
            if stderr.contains("no such process") {
                ProcessProbe::Missing
            } else if stderr.contains("permitted") || stderr.contains("permission denied") {
                // The PID exists but belongs to another user, so it is still alive.
                ProcessProbe::Alive { created_at: None }
            } else {
                // The `kill` invocation itself failed, which says nothing about the PID.
                // Reporting Unknown makes the caller refuse the restart instead of
                // assuming a clean exit.
                ProcessProbe::Unknown
            }
        }
        Err(_) => ProcessProbe::Unknown,
    }
}

/// Probe one PID for liveness. Never blocks longer than a couple of system calls.
pub(crate) fn probe_process(pid: u32) -> ProcessProbe {
    #[cfg(target_os = "windows")]
    {
        probe_pid_windows(pid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        probe_pid_unix(pid, std::path::Path::new("/proc"))
    }
}

fn probe_matches_identity(probe: ProcessProbe, identity: ProcessIdentity) -> bool {
    match probe {
        ProcessProbe::Missing => false,
        ProcessProbe::Unknown => true,
        ProcessProbe::Alive { created_at } => match (identity.created_at, created_at) {
            (Some(expected), Some(actual)) => expected == actual,
            // Without a timestamp on either side the PID alone is all we have, so a
            // live process on that PID must be treated as the old backend.
            _ => true,
        },
    }
}

/// Capture the identity of a still-running process, so later probes can tell the
/// original process apart from a recycled PID.
pub(crate) fn capture_process_identity(pid: u32) -> ProcessIdentity {
    let created_at = match probe_process(pid) {
        ProcessProbe::Alive { created_at } => created_at,
        ProcessProbe::Missing | ProcessProbe::Unknown => None,
    };
    ProcessIdentity { pid, created_at }
}

/// Outcome of waiting for a previously spawned process to disappear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessExitOutcome {
    /// The PID is gone, or it now belongs to a different process.
    Exited,
    /// The PID still answers and still matches the captured identity.
    StillRunning,
}

/// Poll until the captured process is gone or `timeout` elapses.
///
/// This deliberately ignores the `Child` handle. `Child::try_wait` reports `Some` for a
/// handle whose process is long gone, which is exactly how a restart used to conclude
/// "backend stopped" while an unrelated process still held the listening port.
pub(crate) fn wait_for_process_identity_exit(
    identity: ProcessIdentity,
    timeout: Duration,
    poll_interval: Duration,
) -> ProcessExitOutcome {
    wait_for_process_identity_exit_with(identity, timeout, poll_interval, probe_process)
}

/// Same as [`wait_for_process_identity_exit`] with an injectable probe, so the timeout and
/// recycling rules can be exercised without spawning real processes.
pub(crate) fn wait_for_process_identity_exit_with<F>(
    identity: ProcessIdentity,
    timeout: Duration,
    poll_interval: Duration,
    probe: F,
) -> ProcessExitOutcome
where
    F: Fn(u32) -> ProcessProbe,
{
    let start = Instant::now();
    let poll_interval = poll_interval.max(Duration::from_millis(10));

    loop {
        if !probe_matches_identity(probe(identity.pid), identity) {
            return ProcessExitOutcome::Exited;
        }

        if start.elapsed() >= timeout {
            return ProcessExitOutcome::StillRunning;
        }

        let remaining = timeout.saturating_sub(start.elapsed());
        thread::sleep(poll_interval.min(remaining));
    }
}

#[cfg(target_os = "windows")]
fn terminate_process_by_pid(pid: u32) -> io::Result<()> {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if is_expected_shutdown_termination_error(&error) {
            return Ok(());
        }
        return Err(error);
    }

    let result = unsafe { TerminateProcess(handle, 1) };
    let error = if result == 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    close_handle(handle);

    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_expected_shutdown_termination_error(error: &io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    matches!(
        code as u32,
        ERROR_ACCESS_DENIED | ERROR_INVALID_PARAMETER | ERROR_NOT_FOUND
    )
}

#[cfg(target_os = "windows")]
struct OwnedHandle(HANDLE);

#[cfg(target_os = "windows")]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        close_handle(self.0);
    }
}

#[cfg(target_os = "windows")]
enum PinnedTrackedDescendant {
    Missing,
    VerifiedAlive {
        _handle: OwnedHandle,
        created_at: u64,
    },
    Recycled,
    Unverifiable,
}

#[cfg(target_os = "windows")]
fn probe_and_pin_tracked_descendant_windows(identity: ProcessIdentity) -> PinnedTrackedDescendant {
    if identity.pid == 0 {
        return PinnedTrackedDescendant::Missing;
    }
    let Some(expected_created_at) = identity.created_at else {
        return PinnedTrackedDescendant::Unverifiable;
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, identity.pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_INVALID_PARAMETER) => PinnedTrackedDescendant::Missing,
            _ => PinnedTrackedDescendant::Unverifiable,
        };
    }
    let handle = OwnedHandle(handle);

    let mut exit_code: u32 = 0;
    let exit_code_ok = unsafe { GetExitCodeProcess(handle.0, &mut exit_code) } != 0;
    if !exit_code_ok {
        return PinnedTrackedDescendant::Unverifiable;
    }
    if exit_code != STILL_ACTIVE as u32 {
        return PinnedTrackedDescendant::Missing;
    }

    let Some(actual_created_at) = process_creation_time(handle.0) else {
        return PinnedTrackedDescendant::Unverifiable;
    };

    if actual_created_at == expected_created_at {
        PinnedTrackedDescendant::VerifiedAlive {
            _handle: handle,
            created_at: actual_created_at,
        }
    } else {
        PinnedTrackedDescendant::Recycled
    }
}

#[cfg(target_os = "windows")]
fn terminate_process_identity_windows(
    identity: ProcessIdentity,
    log: &dyn Fn(&str),
) -> io::Result<DescendantTerminationOutcome> {
    if identity.created_at.is_none() {
        log(&format!(
            "skipping descendant termination: missing captured creation timestamp for pid={}",
            identity.pid
        ));
        return Ok(DescendantTerminationOutcome::UnverifiedSkipped);
    }

    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            identity.pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_INVALID_PARAMETER | ERROR_NOT_FOUND) => {
                Ok(DescendantTerminationOutcome::TerminatedOrGone)
            }
            _ => Err(error),
        };
    }
    let handle = OwnedHandle(handle);

    let mut exit_code: u32 = 0;
    if unsafe { GetExitCodeProcess(handle.0, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE as u32
    {
        return Ok(DescendantTerminationOutcome::TerminatedOrGone);
    }

    let actual_created_at = process_creation_time(handle.0);
    match verify_descendant_creation_time_for_termination(identity.created_at, actual_created_at) {
        Ok(true) => {}
        Ok(false) => {
            // PID now belongs to a different process; leave it untouched.
            return Ok(DescendantTerminationOutcome::TerminatedOrGone);
        }
        Err(reason) => {
            log(&format!(
                "skipping descendant termination for pid={}: {reason}",
                identity.pid
            ));
            return Ok(DescendantTerminationOutcome::UnverifiedSkipped);
        }
    }

    let result = unsafe { TerminateProcess(handle.0, 1) };
    if result != 0 {
        return Ok(DescendantTerminationOutcome::TerminatedOrGone);
    }

    let error = io::Error::last_os_error();
    let mut post_exit_code: u32 = 0;
    if unsafe { GetExitCodeProcess(handle.0, &mut post_exit_code) } != 0
        && post_exit_code != STILL_ACTIVE as u32
    {
        return Ok(DescendantTerminationOutcome::TerminatedOrGone);
    }

    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_FOUND) => {
            Ok(DescendantTerminationOutcome::TerminatedOrGone)
        }
        _ => Err(error),
    }
}

#[cfg(any(target_os = "windows", test))]
fn collect_verified_descendants_from_entries<FP>(
    root_pid: u32,
    scan_roots: Vec<(u32, u64)>,
    by_pid: &mut HashMap<u32, ProcessIdentity>,
    entries: &[(u32, u32)],
    probe: FP,
    log: &dyn Fn(&str),
) -> bool
where
    FP: Fn(u32) -> ProcessProbe,
{
    let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, parent_pid) in entries {
        children_by_parent
            .entry(*parent_pid)
            .or_default()
            .push(*pid);
    }

    let mut incomplete = false;
    let mut discovered: HashSet<u32> = scan_roots.iter().map(|(pid, _)| *pid).collect();
    discovered.insert(root_pid);
    let mut stack: Vec<(u32, u64)> = scan_roots;

    while let Some((parent_pid, parent_created_at)) = stack.pop() {
        let Some(children) = children_by_parent.get(&parent_pid) else {
            continue;
        };
        for &desc_pid in children {
            if desc_pid == root_pid || !discovered.insert(desc_pid) {
                continue;
            }
            if let Some(existing) = by_pid.get(&desc_pid) {
                if let Some(existing_ts) = existing.created_at {
                    stack.push((desc_pid, existing_ts));
                }
                continue;
            }
            match probe(desc_pid) {
                ProcessProbe::Missing => {}
                ProcessProbe::Unknown => {
                    incomplete = true;
                    log(&format!(
                        "native Windows descendant probe returned unknown: root_pid={root_pid}, pid={desc_pid}"
                    ));
                }
                ProcessProbe::Alive { created_at: None } => {
                    incomplete = true;
                    log(&format!(
                        "native Windows descendant probe missing creation timestamp: root_pid={root_pid}, pid={desc_pid}"
                    ));
                }
                ProcessProbe::Alive {
                    created_at: Some(desc_ts),
                } => {
                    if !is_plausible_descendant_creation_time(
                        Some(parent_created_at),
                        Some(desc_ts),
                    ) {
                        continue;
                    }
                    by_pid.insert(
                        desc_pid,
                        ProcessIdentity {
                            pid: desc_pid,
                            created_at: Some(desc_ts),
                        },
                    );
                    stack.push((desc_pid, desc_ts));
                }
            }
        }
    }

    incomplete
}

#[cfg(test)]
fn capture_live_descendant_identities_with<FP, FS>(
    root_pid: u32,
    root_created_at: Option<u64>,
    previous: &[ProcessIdentity],
    probe: FP,
    snapshot_pairs: FS,
    log: &dyn Fn(&str),
) -> DescendantSnapshot
where
    FP: Fn(u32) -> ProcessProbe,
    FS: FnOnce() -> io::Result<Vec<(u32, u32)>>,
{
    let mut by_pid: HashMap<u32, ProcessIdentity> = HashMap::new();
    let mut scan_roots: Vec<(u32, u64)> = Vec::new();
    let mut incomplete = false;

    if let Some(root_ts) = root_created_at {
        scan_roots.push((root_pid, root_ts));
    } else {
        incomplete = true;
        log(&format!(
            "cannot verify descendants from root without launcher creation timestamp: root_pid={root_pid}"
        ));
    }

    for identity in previous {
        let Some(expected_ts) = identity.created_at else {
            incomplete = true;
            log(&format!(
                "tracked descendant missing creation timestamp; skipping as ancestry root: root_pid={root_pid}, pid={}",
                identity.pid
            ));
            continue;
        };
        match probe(identity.pid) {
            // Never use a Missing PID as an ancestry root: Windows can recycle that PID
            // before the process snapshot runs and associate unrelated children with it.
            ProcessProbe::Missing => {}
            ProcessProbe::Alive {
                created_at: Some(actual_ts),
            } if actual_ts == expected_ts => {
                by_pid.insert(identity.pid, *identity);
                scan_roots.push((identity.pid, actual_ts));
            }
            // Alive with a different timestamp means PID was recycled; ignore safely.
            ProcessProbe::Alive {
                created_at: Some(_),
            } => {}
            ProcessProbe::Alive { created_at: None } | ProcessProbe::Unknown => {
                incomplete = true;
                log(&format!(
                    "tracked descendant identity could not be verified: root_pid={root_pid}, pid={}",
                    identity.pid
                ));
            }
        }
    }

    match snapshot_pairs() {
        Ok(entries) => {
            if collect_verified_descendants_from_entries(
                root_pid,
                scan_roots,
                &mut by_pid,
                &entries,
                probe,
                log,
            ) {
                incomplete = true;
            }
        }
        Err(error) => {
            incomplete = true;
            log(&format!(
                "native Windows descendant snapshot failed: root_pid={root_pid}, error={error}"
            ));
        }
    }

    let mut live: Vec<ProcessIdentity> = by_pid.into_values().collect();
    live.sort_by_key(|identity| identity.pid);
    DescendantSnapshot { live, incomplete }
}

#[cfg(target_os = "windows")]
fn capture_live_descendant_identities(
    root_pid: u32,
    root_created_at: Option<u64>,
    previous: &[ProcessIdentity],
    log: &dyn Fn(&str),
) -> DescendantSnapshot {
    let mut by_pid: HashMap<u32, ProcessIdentity> = HashMap::new();
    let mut scan_roots: Vec<(u32, u64)> = Vec::new();
    let mut pinned_handles: Vec<OwnedHandle> = Vec::new();
    let mut incomplete = false;

    if let Some(root_ts) = root_created_at {
        scan_roots.push((root_pid, root_ts));
    } else {
        incomplete = true;
        log(&format!(
            "cannot verify descendants from root without launcher creation timestamp: root_pid={root_pid}"
        ));
    }

    for identity in previous {
        match probe_and_pin_tracked_descendant_windows(*identity) {
            // Never use an exited or recycled PID as an ancestry scan root.
            PinnedTrackedDescendant::Missing | PinnedTrackedDescendant::Recycled => {}
            PinnedTrackedDescendant::VerifiedAlive {
                _handle,
                created_at,
            } => {
                // Holding the handle across snapshot_process_parent_pairs prevents Windows
                // from recycling this PID while we inspect its children.
                pinned_handles.push(_handle);
                by_pid.insert(identity.pid, *identity);
                scan_roots.push((identity.pid, created_at));
            }
            PinnedTrackedDescendant::Unverifiable => {
                incomplete = true;
                log(&format!(
                    "tracked descendant identity could not be verified: root_pid={root_pid}, pid={}",
                    identity.pid
                ));
            }
        }
    }

    match snapshot_process_parent_pairs() {
        Ok(entries) => {
            if collect_verified_descendants_from_entries(
                root_pid,
                scan_roots,
                &mut by_pid,
                &entries,
                probe_pid_windows,
                log,
            ) {
                incomplete = true;
            }
        }
        Err(error) => {
            incomplete = true;
            log(&format!(
                "native Windows descendant snapshot failed: root_pid={root_pid}, error={error}"
            ));
        }
    }

    drop(pinned_handles);

    let mut live: Vec<ProcessIdentity> = by_pid.into_values().collect();
    live.sort_by_key(|identity| identity.pid);
    DescendantSnapshot { live, incomplete }
}

#[cfg(any(target_os = "windows", test))]
fn merge_tracked_descendants(tracked: &mut Vec<ProcessIdentity>, live: &[ProcessIdentity]) {
    for identity in live {
        if let Some(existing) = tracked.iter_mut().find(|item| item.pid == identity.pid) {
            if existing.created_at != identity.created_at {
                *existing = *identity;
            }
        } else {
            tracked.push(*identity);
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn update_tracked_descendants(tracked: &mut Vec<ProcessIdentity>, snapshot: &DescendantSnapshot) {
    if !snapshot.incomplete {
        *tracked = snapshot.live.clone();
    } else {
        merge_tracked_descendants(tracked, &snapshot.live);
    }
}

#[cfg(any(target_os = "windows", test))]
fn wait_for_child_exit_tracking_descendants_with<FW, FC>(
    tracked: &mut Vec<ProcessIdentity>,
    timeout: Duration,
    abort_flag: Option<&AtomicBool>,
    mut try_wait_exited: FW,
    mut refresh_descendants: FC,
) -> WaitForChildOutcome
where
    FW: FnMut() -> bool,
    FC: FnMut(&[ProcessIdentity]) -> DescendantSnapshot,
{
    let start = Instant::now();
    let poll_interval = Duration::from_millis(CHILD_EXIT_POLL_INTERVAL_MS);
    loop {
        if try_wait_exited() {
            return WaitForChildOutcome::Exited;
        }
        let snapshot = refresh_descendants(tracked);
        update_tracked_descendants(tracked, &snapshot);
        if abort_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return WaitForChildOutcome::Preempted;
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return WaitForChildOutcome::TimedOut;
        }
        thread::sleep(poll_interval.min(timeout.saturating_sub(elapsed)));
    }
}

#[cfg(target_os = "windows")]
fn wait_for_child_exit_tracking_descendants(
    child: &mut Child,
    root_created_at: Option<u64>,
    tracked: &mut Vec<ProcessIdentity>,
    timeout: Duration,
    abort_flag: Option<&AtomicBool>,
    log: &dyn Fn(&str),
) -> WaitForChildOutcome {
    let root_pid = child.id();
    wait_for_child_exit_tracking_descendants_with(
        tracked,
        timeout,
        abort_flag,
        || matches!(child.try_wait(), Ok(Some(_))),
        |previous| capture_live_descendant_identities(root_pid, root_created_at, previous, log),
    )
}

#[cfg(any(target_os = "windows", test))]
fn cleanup_windows_descendants_after_exit_with<FC, FT, FP>(
    root_pid: u32,
    tracked: &mut Vec<ProcessIdentity>,
    wait_budget: Duration,
    mut capture: FC,
    mut terminate: FT,
    probe: FP,
    log: &dyn Fn(&str),
) -> bool
where
    FC: FnMut(&[ProcessIdentity]) -> DescendantSnapshot,
    FT: FnMut(ProcessIdentity) -> io::Result<DescendantTerminationOutcome>,
    FP: Fn(u32) -> ProcessProbe,
{
    let start = Instant::now();
    let poll_interval = Duration::from_millis(CHILD_EXIT_POLL_INTERVAL_MS);

    loop {
        let snapshot = capture(tracked);
        update_tracked_descendants(tracked, &snapshot);

        if snapshot.live.is_empty() {
            if !snapshot.incomplete {
                return true;
            }
            let elapsed = start.elapsed();
            if elapsed >= wait_budget {
                log(&format!(
                    "descendant cleanup could not confirm all descendants exited due to incomplete enumeration: root_pid={root_pid}"
                ));
                return false;
            }
            thread::sleep(poll_interval.min(wait_budget.saturating_sub(elapsed)));
            continue;
        }

        let pids: Vec<u32> = snapshot.live.iter().map(|identity| identity.pid).collect();
        log(&format!(
            "backend launcher exited with live descendant process(es); terminating descendants: root_pid={root_pid}, descendants={pids:?}"
        ));

        let mut had_unverified_or_error = snapshot.incomplete;
        let mut terminated_targets = Vec::new();
        for identity in &snapshot.live {
            match terminate(*identity) {
                Ok(DescendantTerminationOutcome::TerminatedOrGone) => {
                    terminated_targets.push(*identity);
                }
                Ok(DescendantTerminationOutcome::UnverifiedSkipped) => {
                    had_unverified_or_error = true;
                }
                Err(error) => {
                    had_unverified_or_error = true;
                    log(&format!(
                        "native Windows descendant termination failed: root_pid={root_pid}, pid={}, error={error}",
                        identity.pid
                    ));
                }
            }
        }

        // Poll until the terminated batch disappears or the bounded wait expires.
        if !terminated_targets.is_empty() {
            loop {
                let still_live: Vec<u32> = terminated_targets
                    .iter()
                    .filter(|identity| probe_matches_identity(probe(identity.pid), **identity))
                    .map(|identity| identity.pid)
                    .collect();
                if still_live.is_empty() {
                    break;
                }
                let elapsed = start.elapsed();
                if elapsed >= wait_budget {
                    log(&format!(
                        "descendant process(es) still running after forced termination: root_pid={root_pid}, descendants={still_live:?}"
                    ));
                    return false;
                }
                thread::sleep(poll_interval.min(wait_budget.saturating_sub(elapsed)));
            }
        }

        let elapsed = start.elapsed();
        if elapsed >= wait_budget {
            let remaining = capture(tracked);
            update_tracked_descendants(tracked, &remaining);
            if remaining.live.is_empty() && !remaining.incomplete && !had_unverified_or_error {
                return true;
            }
            let pids: Vec<u32> = remaining.live.iter().map(|identity| identity.pid).collect();
            log(&format!(
                "descendant cleanup incomplete when cleanup budget expired: root_pid={root_pid}, descendants={pids:?}, incomplete={}, had_unverified_or_error={had_unverified_or_error}",
                remaining.incomplete
            ));
            return false;
        }

        if terminated_targets.is_empty() {
            thread::sleep(poll_interval.min(wait_budget.saturating_sub(elapsed)));
        }
    }
}

/// Stop any backend descendant processes that survived after the launcher exited.
///
/// The caller must still hold the launcher's `Child` handle while invoking this helper so
/// Windows cannot recycle `root_pid` during the post-exit snapshot.
#[cfg(target_os = "windows")]
pub(crate) fn cleanup_windows_descendants_after_exit(
    root_pid: u32,
    root_created_at: Option<u64>,
    tracked: &mut Vec<ProcessIdentity>,
    wait_budget: Duration,
    log: &dyn Fn(&str),
) -> bool {
    cleanup_windows_descendants_after_exit_with(
        root_pid,
        tracked,
        wait_budget,
        |previous| capture_live_descendant_identities(root_pid, root_created_at, previous, log),
        |identity| terminate_process_identity_windows(identity, log),
        probe_pid_windows,
        log,
    )
}

#[cfg(any(target_os = "windows", test))]
fn should_terminate_native_tree_member(
    is_root: bool,
    root_created_at: Option<u64>,
    actual_created_at: Option<u64>,
    root_handle_pinned: bool,
) -> bool {
    if is_root {
        match root_created_at {
            Some(expected_ts) => actual_created_at == Some(expected_ts),
            None => root_handle_pinned,
        }
    } else {
        is_plausible_descendant_creation_time(root_created_at, actual_created_at)
    }
}

#[cfg(target_os = "windows")]
fn terminate_verified_native_descendant(
    pid: u32,
    root_created_at: Option<u64>,
    log: &dyn Fn(&str),
) {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if !is_expected_shutdown_termination_error(&error) {
            log(&format!(
                "native Windows process termination open failed: pid={pid}, error={error}"
            ));
        }
        return;
    }
    let handle = OwnedHandle(handle);

    let mut exit_code: u32 = 0;
    if unsafe { GetExitCodeProcess(handle.0, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE as u32
    {
        return;
    }

    let actual_created_at = process_creation_time(handle.0);
    if !should_terminate_native_tree_member(false, root_created_at, actual_created_at, false) {
        log(&format!(
            "skipping native Windows descendant termination: unverified or older creation timestamp for pid={pid}"
        ));
        return;
    }

    if unsafe { TerminateProcess(handle.0, 1) } == 0 {
        let error = io::Error::last_os_error();
        if !is_expected_shutdown_termination_error(&error) {
            log(&format!(
                "native Windows process termination failed: pid={pid}, error={error}"
            ));
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn terminate_process_tree_native(
    root_pid: u32,
    root_created_at: Option<u64>,
    root_handle_pinned: bool,
    log: &dyn Fn(&str),
) {
    // When the caller does not hold `Child` (e.g. system-shutdown handoff timeout),
    // verify and pin `root_pid` before snapshotting so a recycled PID is never scanned or killed.
    let _pinned_root = if !root_handle_pinned {
        match probe_and_pin_tracked_descendant_windows(ProcessIdentity {
            pid: root_pid,
            created_at: root_created_at,
        }) {
            PinnedTrackedDescendant::VerifiedAlive { _handle, .. } => Some(_handle),
            PinnedTrackedDescendant::Missing | PinnedTrackedDescendant::Recycled => return,
            PinnedTrackedDescendant::Unverifiable => {
                log(&format!(
                    "skipping unpinned native Windows process-tree termination: cannot verify root identity for pid={root_pid}"
                ));
                return;
            }
        }
    } else {
        None
    };

    let process_tree = match snapshot_process_tree(root_pid) {
        Ok(process_tree) => process_tree,
        Err(error) => {
            log(&format!(
                "native Windows process tree snapshot failed: pid={root_pid}, error={error}"
            ));
            vec![root_pid]
        }
    };

    for pid in process_tree {
        if pid == root_pid {
            if root_created_at.is_some() {
                if let Err(error) = terminate_process_identity_windows(
                    ProcessIdentity {
                        pid: root_pid,
                        created_at: root_created_at,
                    },
                    log,
                ) {
                    if !is_expected_shutdown_termination_error(&error) {
                        log(&format!(
                            "native Windows root process termination failed: pid={root_pid}, error={error}"
                        ));
                    }
                }
            } else if root_handle_pinned {
                if let Err(error) = terminate_process_by_pid(root_pid) {
                    if !is_expected_shutdown_termination_error(&error) {
                        log(&format!(
                            "native Windows root process termination failed: pid={root_pid}, error={error}"
                        ));
                    }
                }
            }
            continue;
        }
        terminate_verified_native_descendant(pid, root_created_at, log);
    }
}

#[cfg(any(target_os = "windows", test))]
fn finish_system_shutdown_after_event_exit<FC1, FF, FC2>(
    pid: u32,
    tracked: &mut Vec<ProcessIdentity>,
    mut initial_cleanup: FC1,
    mut native_tree_fallback: FF,
    mut final_cleanup: FC2,
    log: &dyn Fn(&str),
) -> bool
where
    FC1: FnMut(&mut Vec<ProcessIdentity>) -> bool,
    FF: FnMut(),
    FC2: FnMut(&mut Vec<ProcessIdentity>) -> bool,
{
    if initial_cleanup(tracked) {
        log(&format!(
            "backend exited gracefully during Windows shutdown: pid={pid}"
        ));
        return true;
    }
    log(&format!(
        "descendant cleanup incomplete after graceful exit during Windows shutdown; running native process-tree fallback: pid={pid}"
    ));
    native_tree_fallback();
    final_cleanup(tracked)
}

#[cfg(target_os = "windows")]
fn force_kill_windows_process_tree<F>(
    child: &mut Child,
    pid: u32,
    root_created_at: Option<u64>,
    tracked_descendants: &mut Vec<ProcessIdentity>,
    timeout: Duration,
    graceful_detail: &str,
    log: F,
) -> bool
where
    F: Fn(&str) + Copy,
{
    let pid_arg = pid.to_string();
    let force_status = run_stop_command(
        pid,
        "taskkill force stop",
        "taskkill",
        &["/pid", &pid_arg, "/t", "/f"],
        log,
    );

    let followup_wait = compute_followup_wait(
        timeout,
        Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
    );
    log(&format!(
        "child graceful stop timed out, force-kill issued: pid={pid}, graceful={graceful_detail}, force={force_status:?}, followup_wait_ms={}",
        followup_wait.as_millis(),
    ));
    wait_for_child_exit_tracking_descendants(
        child,
        root_created_at,
        tracked_descendants,
        followup_wait,
        None,
        &log,
    ) == WaitForChildOutcome::Exited
}

#[cfg(target_os = "windows")]
pub(crate) fn stop_child_process_for_system_shutdown<F>(
    child: &mut Child,
    shutdown_event: Option<&WindowsShutdownEvent>,
    initial_descendants: &[ProcessIdentity],
    timeout: Duration,
    log: F,
) -> WindowsStopOutcome
where
    F: Fn(&str) + Copy,
{
    let pid = child.id();
    let start = Instant::now();
    let root_created_at = process_creation_time(child.as_raw_handle() as HANDLE);
    let mut tracked_descendants = initial_descendants.to_vec();
    let initial_snapshot =
        capture_live_descendant_identities(pid, root_created_at, &tracked_descendants, &log);
    update_tracked_descendants(&mut tracked_descendants, &initial_snapshot);

    if let Some(event) = shutdown_event {
        let graceful_wait = compute_windows_system_shutdown_graceful_wait(timeout);
        if !graceful_wait.is_zero() {
            match event.signal() {
                Ok(()) => {
                    if wait_for_child_exit_tracking_descendants(
                        child,
                        root_created_at,
                        &mut tracked_descendants,
                        graceful_wait,
                        None,
                        &log,
                    ) == WaitForChildOutcome::Exited
                    {
                        let remaining_wait = timeout.saturating_sub(start.elapsed());
                        let fallback_reserve = (remaining_wait / 3).min(Duration::from_millis(300));
                        let first_cleanup_budget = remaining_wait.saturating_sub(fallback_reserve);
                        let cleaned = finish_system_shutdown_after_event_exit(
                            pid,
                            &mut tracked_descendants,
                            |tracked| {
                                cleanup_windows_descendants_after_exit(
                                    pid,
                                    root_created_at,
                                    tracked,
                                    first_cleanup_budget,
                                    &log,
                                )
                            },
                            || terminate_process_tree_native(pid, root_created_at, true, &log),
                            |tracked| {
                                cleanup_windows_descendants_after_exit(
                                    pid,
                                    root_created_at,
                                    tracked,
                                    timeout.saturating_sub(start.elapsed()),
                                    &log,
                                )
                            },
                            &log,
                        );
                        return if cleaned {
                            WindowsStopOutcome::Stopped
                        } else {
                            WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                                root_created_at,
                                descendants: tracked_descendants,
                            }
                        };
                    }
                }
                Err(error) => {
                    log(&format!(
                        "failed to signal Windows backend shutdown event during system shutdown: pid={pid}, error={error}"
                    ));
                }
            }
        }
    }

    terminate_process_tree_native(pid, root_created_at, true, &log);
    let child_exited = wait_for_child_exit_tracking_descendants(
        child,
        root_created_at,
        &mut tracked_descendants,
        timeout.saturating_sub(start.elapsed()),
        None,
        &log,
    ) == WaitForChildOutcome::Exited;
    if !child_exited {
        return WindowsStopOutcome::LauncherStillRunning {
            root_created_at,
            descendants: tracked_descendants,
        };
    }
    if cleanup_windows_descendants_after_exit(
        pid,
        root_created_at,
        &mut tracked_descendants,
        timeout.saturating_sub(start.elapsed()),
        &log,
    ) {
        WindowsStopOutcome::Stopped
    } else {
        WindowsStopOutcome::LauncherExitedDescendantsRemaining {
            root_created_at,
            descendants: tracked_descendants,
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn stop_child_process_gracefully<F>(
    child: &mut Child,
    shutdown_event: Option<&WindowsShutdownEvent>,
    initial_descendants: &[ProcessIdentity],
    timeout: Duration,
    abort_flag: Option<&AtomicBool>,
    log: F,
) -> WindowsStopOutcome
where
    F: Fn(&str) + Copy,
{
    let pid = child.id();
    let root_created_at = process_creation_time(child.as_raw_handle() as HANDLE);
    let mut tracked_descendants = initial_descendants.to_vec();
    let initial_snapshot =
        capture_live_descendant_identities(pid, root_created_at, &tracked_descendants, &log);
    update_tracked_descendants(&mut tracked_descendants, &initial_snapshot);

    if let Some(event) = shutdown_event {
        match event.signal() {
            Ok(()) => {
                let event_wait = compute_windows_event_graceful_wait(timeout);
                log(&format!(
                    "signaled Windows backend shutdown event: pid={pid}, wait_ms={}",
                    event_wait.as_millis()
                ));
                match wait_for_child_exit_tracking_descendants(
                    child,
                    root_created_at,
                    &mut tracked_descendants,
                    event_wait,
                    abort_flag,
                    &log,
                ) {
                    WaitForChildOutcome::Exited => {
                        let descendant_wait = compute_followup_wait(
                            timeout,
                            Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
                        );
                        if cleanup_windows_descendants_after_exit(
                            pid,
                            root_created_at,
                            &mut tracked_descendants,
                            descendant_wait,
                            &log,
                        ) {
                            log(&format!(
                                "backend exited gracefully after Windows shutdown event: pid={pid}"
                            ));
                            return WindowsStopOutcome::Stopped;
                        }
                        return WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                            root_created_at,
                            descendants: tracked_descendants,
                        };
                    }
                    WaitForChildOutcome::Preempted => {
                        let launcher_exited = matches!(child.try_wait(), Ok(Some(_)));
                        return WindowsStopOutcome::PreemptedForSystemShutdown {
                            launcher_exited,
                            root_created_at,
                            descendants: tracked_descendants,
                        };
                    }
                    WaitForChildOutcome::TimedOut => {}
                }

                if abort_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    let launcher_exited = matches!(child.try_wait(), Ok(Some(_)));
                    return WindowsStopOutcome::PreemptedForSystemShutdown {
                        launcher_exited,
                        root_created_at,
                        descendants: tracked_descendants,
                    };
                }

                let forced_exit = force_kill_windows_process_tree(
                    child,
                    pid,
                    root_created_at,
                    &mut tracked_descendants,
                    timeout,
                    "shutdown-event-timeout",
                    log,
                );
                if !forced_exit {
                    return WindowsStopOutcome::LauncherStillRunning {
                        root_created_at,
                        descendants: tracked_descendants,
                    };
                }
                let descendant_wait = compute_followup_wait(
                    timeout,
                    Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
                );
                return if cleanup_windows_descendants_after_exit(
                    pid,
                    root_created_at,
                    &mut tracked_descendants,
                    descendant_wait,
                    &log,
                ) {
                    WindowsStopOutcome::Stopped
                } else {
                    WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                        root_created_at,
                        descendants: tracked_descendants,
                    }
                };
            }
            Err(error) => {
                log(&format!(
                    "failed to signal Windows backend shutdown event: pid={pid}, error={error}"
                ));
            }
        }
    }

    if abort_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        let launcher_exited = matches!(child.try_wait(), Ok(Some(_)));
        return WindowsStopOutcome::PreemptedForSystemShutdown {
            launcher_exited,
            root_created_at,
            descendants: tracked_descendants,
        };
    }

    // Fallback when no shutdown event is attached (dev/custom command or event error):
    // keep the existing taskkill-based process-tree cleanup.
    let pid_arg = pid.to_string();
    let graceful_status = run_stop_command(
        pid,
        "taskkill graceful stop",
        "taskkill",
        &["/pid", &pid_arg, "/t"],
        log,
    );

    let graceful_wait_timeout = resolve_graceful_wait_timeout(
        pid,
        timeout,
        Duration::from_millis(WINDOWS_GRACEFUL_STOP_NONZERO_WAIT_MS),
        &graceful_status,
        "taskkill graceful stop",
        log,
    );

    match wait_for_child_exit_tracking_descendants(
        child,
        root_created_at,
        &mut tracked_descendants,
        graceful_wait_timeout,
        abort_flag,
        &log,
    ) {
        WaitForChildOutcome::Exited => {
            let descendant_wait = compute_followup_wait(
                timeout,
                Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
            );
            return if cleanup_windows_descendants_after_exit(
                pid,
                root_created_at,
                &mut tracked_descendants,
                descendant_wait,
                &log,
            ) {
                WindowsStopOutcome::Stopped
            } else {
                WindowsStopOutcome::LauncherExitedDescendantsRemaining {
                    root_created_at,
                    descendants: tracked_descendants,
                }
            };
        }
        WaitForChildOutcome::Preempted => {
            let launcher_exited = matches!(child.try_wait(), Ok(Some(_)));
            return WindowsStopOutcome::PreemptedForSystemShutdown {
                launcher_exited,
                root_created_at,
                descendants: tracked_descendants,
            };
        }
        WaitForChildOutcome::TimedOut => {}
    }

    if abort_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        let launcher_exited = matches!(child.try_wait(), Ok(Some(_)));
        return WindowsStopOutcome::PreemptedForSystemShutdown {
            launcher_exited,
            root_created_at,
            descendants: tracked_descendants,
        };
    }

    let forced_exit = force_kill_windows_process_tree(
        child,
        pid,
        root_created_at,
        &mut tracked_descendants,
        timeout,
        &format!("{graceful_status:?}"),
        log,
    );
    if !forced_exit {
        return WindowsStopOutcome::LauncherStillRunning {
            root_created_at,
            descendants: tracked_descendants,
        };
    }
    let descendant_wait = compute_followup_wait(
        timeout,
        Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
    );
    if cleanup_windows_descendants_after_exit(
        pid,
        root_created_at,
        &mut tracked_descendants,
        descendant_wait,
        &log,
    ) {
        WindowsStopOutcome::Stopped
    } else {
        WindowsStopOutcome::LauncherExitedDescendantsRemaining {
            root_created_at,
            descendants: tracked_descendants,
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn stop_child_process_gracefully<F>(child: &mut Child, timeout: Duration, log: F) -> bool
where
    F: Fn(&str) + Copy,
{
    // Normal Unix app exits intentionally keep the existing external kill-based
    // process cleanup.
    let pid = child.id();
    let pid_arg = pid.to_string();

    let graceful_status = run_stop_command(pid, "kill -TERM", "kill", &["-TERM", &pid_arg], log);

    let graceful_wait_timeout =
        resolve_graceful_wait_timeout(pid, timeout, timeout, &graceful_status, "kill -TERM", log);
    if wait_for_child_exit(child, graceful_wait_timeout) {
        return true;
    }

    let force_status = run_stop_command(pid, "kill -KILL", "kill", &["-KILL", &pid_arg], log);

    let followup_wait = compute_followup_wait(
        timeout,
        Duration::from_millis(FORCE_STOP_WAIT_MAX_NON_WINDOWS_MS),
    );
    log(&format!(
        "child graceful stop timed out, force-kill issued: pid={pid}, graceful={graceful_status:?}, force={force_status:?}, followup_wait_ms={}",
        followup_wait.as_millis(),
    ));

    wait_for_child_exit(child, followup_wait)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn collect_descendant_processes_deduplicates_with_cycles() {
        let tree = collect_descendant_processes(
            10,
            &[(11, 10), (12, 10), (13, 11), (13, 11), (10, 13), (99, 98)],
        );

        assert_eq!(tree.len(), 4);
        assert!(tree.contains(&10));
        assert!(tree.contains(&11));
        assert!(tree.contains(&12));
        assert!(tree.contains(&13));
        assert!(!tree.contains(&99));
        assert_eq!(tree.last(), Some(&10));
    }

    #[test]
    fn expected_shutdown_termination_errors_match_windows_race_codes() {
        for code in [
            ERROR_ACCESS_DENIED,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_FOUND,
        ] {
            let error = io::Error::from_raw_os_error(code as i32);
            assert!(is_expected_shutdown_termination_error(&error));
        }

        let unexpected = io::Error::from_raw_os_error(123_456);
        assert!(!is_expected_shutdown_termination_error(&unexpected));
        assert!(!is_expected_shutdown_termination_error(&io::Error::other(
            "no os code"
        )));
    }

    #[test]
    fn process_snapshot_end_error_only_matches_no_more_files() {
        let end = io::Error::from_raw_os_error(ERROR_NO_MORE_FILES as i32);
        assert!(is_process_snapshot_end_error(&end));

        let unexpected = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
        assert!(!is_process_snapshot_end_error(&unexpected));
        assert!(!is_process_snapshot_end_error(&io::Error::other(
            "no os code"
        )));
    }

    #[test]
    fn compute_followup_wait_respects_min_and_cap() {
        assert_eq!(
            compute_followup_wait(Duration::from_millis(0), Duration::from_millis(900)),
            Duration::ZERO
        );
        assert_eq!(
            compute_followup_wait(Duration::from_millis(100), Duration::from_millis(900)),
            Duration::from_millis(200)
        );
        assert_eq!(
            compute_followup_wait(Duration::from_millis(9_000), Duration::from_millis(900)),
            Duration::from_millis(900)
        );
    }

    #[test]
    fn resolve_graceful_wait_timeout_shortens_and_logs_on_failure() {
        let logs = Mutex::new(Vec::new());
        let graceful_status: io::Result<ExitStatus> = Err(io::Error::other("simulated failure"));
        let wait = resolve_graceful_wait_timeout(
            42,
            Duration::from_millis(2_000),
            Duration::from_millis(350),
            &graceful_status,
            "taskkill graceful stop",
            |message| logs.lock().expect("lock logs").push(message.to_string()),
        );

        assert_eq!(wait, Duration::from_millis(350));
        let snapshot = logs.lock().expect("lock logs");
        assert_eq!(snapshot.len(), 1);
        assert!(snapshot[0].contains("shorten graceful wait"));
    }

    #[test]
    fn windows_event_graceful_wait_caps_timeout_at_five_seconds() {
        assert_eq!(
            compute_windows_event_graceful_wait(Duration::from_millis(10_000)),
            Duration::from_millis(5_000)
        );
        assert_eq!(
            compute_windows_event_graceful_wait(Duration::from_millis(3_000)),
            Duration::from_millis(3_000)
        );
        assert_eq!(
            compute_windows_system_shutdown_graceful_wait(Duration::from_millis(2_000)),
            Duration::from_millis(1_000)
        );
    }

    #[test]
    fn collect_strict_descendants_from_roots_tracks_orphans_after_intermediate_exit() {
        let descendants = collect_strict_descendants_from_roots(
            &[10, 20],
            &[(20, 10), (30, 20), (31, 30), (99, 98)],
        );
        assert_eq!(descendants, vec![30, 31]);
        assert!(is_plausible_descendant_creation_time(Some(100), Some(100)));
        assert!(is_plausible_descendant_creation_time(Some(100), Some(120)));
        assert!(!is_plausible_descendant_creation_time(Some(100), Some(99)));
        assert!(!is_plausible_descendant_creation_time(None, Some(50)));
        assert!(!is_plausible_descendant_creation_time(Some(100), None));
        assert!(!is_plausible_descendant_creation_time(None, None));
    }

    #[test]
    fn missing_tracked_descendant_pid_is_not_used_as_ancestry_scan_root() {
        // Tracked descendant PID 20 (ts=110) has exited (Missing). Before/during snapshot,
        // PID 20 is reused by an unrelated process whose child is PID 30 (ts=500 >= root 100).
        // Because PID 20 is Missing, it must NOT be added to scan_roots, so PID 30 is ignored.
        let snapshot = capture_live_descendant_identities_with(
            10,
            Some(100),
            &[ProcessIdentity {
                pid: 20,
                created_at: Some(110),
            }],
            |pid| match pid {
                20 => ProcessProbe::Missing,
                30 => ProcessProbe::Alive {
                    created_at: Some(500),
                },
                _ => ProcessProbe::Missing,
            },
            || Ok(vec![(30, 20)]),
            &|_| {},
        );
        assert!(!snapshot.incomplete);
        assert!(snapshot.live.is_empty());
    }

    #[test]
    fn recycled_tracked_descendant_pid_is_not_used_as_ancestry_scan_root() {
        let snapshot = capture_live_descendant_identities_with(
            10,
            Some(100),
            &[ProcessIdentity {
                pid: 20,
                created_at: Some(110),
            }],
            |pid| match pid {
                20 => ProcessProbe::Alive {
                    created_at: Some(450),
                },
                30 => ProcessProbe::Alive {
                    created_at: Some(500),
                },
                _ => ProcessProbe::Missing,
            },
            || Ok(vec![(20, 999), (30, 20)]),
            &|_| {},
        );
        assert!(!snapshot.incomplete);
        assert!(snapshot.live.is_empty());
    }

    #[test]
    fn verify_descendant_creation_time_for_termination_requires_both_timestamps() {
        assert_eq!(
            verify_descendant_creation_time_for_termination(Some(100), Some(100)),
            Ok(true)
        );
        assert_eq!(
            verify_descendant_creation_time_for_termination(Some(100), Some(101)),
            Ok(false)
        );
        assert!(verify_descendant_creation_time_for_termination(None, Some(100)).is_err());
        assert!(verify_descendant_creation_time_for_termination(Some(100), None).is_err());
        assert!(verify_descendant_creation_time_for_termination(None, None).is_err());
    }

    #[test]
    fn snapshot_or_probe_failures_mark_descendant_cleanup_incomplete() {
        let snap_err = capture_live_descendant_identities_with(
            10,
            Some(100),
            &[],
            |_| ProcessProbe::Missing,
            || Err(io::Error::other("snapshot failed")),
            &|_| {},
        );
        assert!(snap_err.incomplete);
        assert!(snap_err.live.is_empty());

        let unknown_probe = capture_live_descendant_identities_with(
            10,
            Some(100),
            &[],
            |pid| match pid {
                20 => ProcessProbe::Unknown,
                _ => ProcessProbe::Missing,
            },
            || Ok(vec![(20, 10)]),
            &|_| {},
        );
        assert!(unknown_probe.incomplete);
        assert!(unknown_probe.live.is_empty());

        let missing_ts = capture_live_descendant_identities_with(
            10,
            Some(100),
            &[],
            |pid| match pid {
                20 => ProcessProbe::Alive { created_at: None },
                _ => ProcessProbe::Missing,
            },
            || Ok(vec![(20, 10)]),
            &|_| {},
        );
        assert!(missing_ts.incomplete);
        assert!(missing_ts.live.is_empty());

        let mut tracked = Vec::new();
        let cleaned = cleanup_windows_descendants_after_exit_with(
            10,
            &mut tracked,
            Duration::from_millis(60),
            |_| DescendantSnapshot {
                live: Vec::new(),
                incomplete: true,
            },
            |_| Ok(DescendantTerminationOutcome::TerminatedOrGone),
            |_| ProcessProbe::Missing,
            &|_| {},
        );
        assert!(
            !cleaned,
            "incomplete descendant enumeration must never report cleanup success"
        );
    }

    #[test]
    fn unverified_descendant_skip_marks_cleanup_failed_without_false_success() {
        let mut tracked = vec![ProcessIdentity {
            pid: 20,
            created_at: None,
        }];
        let cleaned = cleanup_windows_descendants_after_exit_with(
            10,
            &mut tracked,
            Duration::from_millis(60),
            |_| DescendantSnapshot {
                live: vec![ProcessIdentity {
                    pid: 20,
                    created_at: None,
                }],
                incomplete: false,
            },
            |_| Ok(DescendantTerminationOutcome::UnverifiedSkipped),
            |_| ProcessProbe::Alive { created_at: None },
            &|_| {},
        );
        assert!(!cleaned);
    }

    #[test]
    fn wait_for_child_exit_refreshes_descendants_and_respects_preemption() {
        use std::cell::Cell;

        let mut tracked = vec![ProcessIdentity {
            pid: 20,
            created_at: Some(110),
        }];
        let poll_count = Cell::new(0_u32);
        let outcome = wait_for_child_exit_tracking_descendants_with(
            &mut tracked,
            Duration::from_millis(500),
            None,
            || {
                let next = poll_count.get() + 1;
                poll_count.set(next);
                next >= 3
            },
            |previous| {
                // On tick 1, intermediate PID 20 spawns grandchild PID 30.
                // On tick 2, intermediate PID 20 exits while grandchild PID 30 remains.
                if poll_count.get() == 1 {
                    DescendantSnapshot {
                        live: vec![
                            ProcessIdentity {
                                pid: 20,
                                created_at: Some(110),
                            },
                            ProcessIdentity {
                                pid: 30,
                                created_at: Some(120),
                            },
                        ],
                        incomplete: false,
                    }
                } else {
                    assert!(
                        previous.iter().any(|item| item.pid == 30),
                        "grandchild captured during wait must be passed to subsequent refreshes"
                    );
                    DescendantSnapshot {
                        live: vec![ProcessIdentity {
                            pid: 30,
                            created_at: Some(120),
                        }],
                        incomplete: false,
                    }
                }
            },
        );
        assert_eq!(outcome, WaitForChildOutcome::Exited);
        assert_eq!(
            tracked,
            vec![ProcessIdentity {
                pid: 30,
                created_at: Some(120),
            }]
        );

        let abort_flag = AtomicBool::new(true);
        let mut tracked_preempt = Vec::new();
        let preempted = wait_for_child_exit_tracking_descendants_with(
            &mut tracked_preempt,
            Duration::from_secs(5),
            Some(&abort_flag),
            || false,
            |_| DescendantSnapshot::default(),
        );
        assert_eq!(preempted, WaitForChildOutcome::Preempted);
    }

    #[test]
    fn native_tree_member_verification_rejects_recycled_root_and_unverified_descendants() {
        // Root must match exact captured timestamp when available, regardless of pin state.
        assert!(should_terminate_native_tree_member(
            true,
            Some(100),
            Some(100),
            false
        ));
        assert!(!should_terminate_native_tree_member(
            true,
            Some(100),
            Some(200),
            false
        ));
        assert!(!should_terminate_native_tree_member(
            true,
            Some(100),
            Some(200),
            true
        ));
        assert!(!should_terminate_native_tree_member(
            true,
            Some(100),
            None,
            false
        ));
        assert!(!should_terminate_native_tree_member(
            true, None, None, false
        ));
        assert!(should_terminate_native_tree_member(true, None, None, true));

        // Descendants require both timestamps and descendant_ts >= root_ts.
        assert!(should_terminate_native_tree_member(
            false,
            Some(100),
            Some(120),
            true
        ));
        assert!(!should_terminate_native_tree_member(
            false,
            Some(100),
            Some(99),
            true
        ));
        assert!(!should_terminate_native_tree_member(
            false,
            Some(100),
            None,
            true
        ));
        assert!(!should_terminate_native_tree_member(
            false,
            None,
            Some(120),
            true
        ));
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn unpinned_native_tree_termination_skips_recycled_root_pid() {
        let mut live_unrelated = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(WINDOWS_CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn unrelated process");
        let pid = live_unrelated.id();
        let actual_identity = capture_process_identity(pid);
        assert!(actual_identity.created_at.is_some());

        // Pass a mismatched root_created_at simulating a recycled PID after handoff timeout.
        terminate_process_tree_native(pid, Some(1), false, &|_| {});

        let still_alive = probe_matches_identity(probe_pid_windows(pid), actual_identity);
        let _ = live_unrelated.kill();
        let _ = live_unrelated.wait();

        assert!(
            still_alive,
            "unpinned native process-tree termination must not kill a process whose creation time does not match root_created_at"
        );
    }

    #[test]
    fn system_shutdown_runs_native_fallback_when_post_exit_cleanup_fails() {
        let mut fallback_called = false;
        let mut final_called = false;
        let mut tracked = Vec::new();
        let cleaned = finish_system_shutdown_after_event_exit(
            42,
            &mut tracked,
            |_| false,
            || fallback_called = true,
            |_| {
                final_called = true;
                true
            },
            &|_| {},
        );
        assert!(
            fallback_called,
            "native fallback must run after cleanup failure"
        );
        assert!(
            final_called,
            "final cleanup check must run after native fallback"
        );
        assert!(cleaned);

        let mut skipped_fallback = false;
        let mut tracked2 = Vec::new();
        let clean_first = finish_system_shutdown_after_event_exit(
            42,
            &mut tracked2,
            |_| true,
            || skipped_fallback = true,
            |_| false,
            &|_| {},
        );
        assert!(!skipped_fallback);
        assert!(clean_first);
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_shutdown_event_signals_session_local_handle_and_redacts_debug() {
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{OpenEventW, WaitForSingleObject},
        };
        const EVENT_SYNCHRONIZE: u32 = 0x0010_0000;

        // Pre-seed a stale ERROR_ALREADY_EXISTS on the calling thread to verify
        // CreateEventW clears LastError before checking for name collisions.
        unsafe { SetLastError(ERROR_ALREADY_EXISTS) };
        let event = WindowsShutdownEvent::create().expect("create shutdown event");
        assert!(event.name().starts_with("Local\\AstrBotDesktopShutdown-"));
        assert_eq!(format!("{event:?}"), "WindowsShutdownEvent([redacted])");

        let collision = WindowsShutdownEvent::create_named(event.name().to_string())
            .expect_err("duplicate event name must still fail with ERROR_ALREADY_EXISTS");
        assert_eq!(
            collision.raw_os_error().map(|code| code as u32),
            Some(ERROR_ALREADY_EXISTS)
        );

        let wide_name: Vec<u16> = event
            .name()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let watcher_handle = unsafe { OpenEventW(EVENT_SYNCHRONIZE, 0, wide_name.as_ptr()) };
        assert!(!watcher_handle.is_null(), "watcher must open event by name");

        let before = unsafe { WaitForSingleObject(watcher_handle, 0) };
        assert_eq!(before, WAIT_TIMEOUT);

        event.signal().expect("signal shutdown event");

        let after = unsafe { WaitForSingleObject(watcher_handle, 0) };
        close_handle(watcher_handle);
        assert_eq!(after, WAIT_OBJECT_0);
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_graceful_stop_terminates_surviving_descendant_after_launcher_exits() {
        let event = WindowsShutdownEvent::create().expect("create shutdown event");
        let mut launcher = Command::new("cmd.exe")
            .args(["/C", "start /B ping.exe -n 30 127.0.0.1 >NUL & exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(WINDOWS_CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn launcher cmd");

        let root_pid = launcher.id();
        let root_created_at = process_creation_time(launcher.as_raw_handle() as HANDLE);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut descendants = Vec::new();
        while Instant::now() < deadline {
            descendants =
                capture_live_descendant_identities(root_pid, root_created_at, &[], &|_| {}).live;
            if !descendants.is_empty() && launcher.try_wait().ok().flatten().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !descendants.is_empty(),
            "expected spawned descendant process to be running after launcher exit"
        );

        let outcome = stop_child_process_gracefully(
            &mut launcher,
            Some(&event),
            &[],
            Duration::from_secs(2),
            None,
            |_| {},
        );
        let still_alive: Vec<u32> = descendants
            .iter()
            .filter(|identity| probe_matches_identity(probe_pid_windows(identity.pid), **identity))
            .map(|identity| identity.pid)
            .collect();

        // Safety cleanup in case of assertion failure.
        for identity in &descendants {
            let _ = terminate_process_identity_windows(*identity, &|_| {});
        }

        assert!(
            matches!(outcome, WindowsStopOutcome::Stopped),
            "graceful stop should report success after terminating descendants, got {outcome:?}"
        );
        assert!(
            still_alive.is_empty(),
            "surviving descendant(s) must be terminated: {still_alive:?}"
        );
    }

    fn test_identity(pid: u32, created_at: Option<u64>) -> ProcessIdentity {
        ProcessIdentity { pid, created_at }
    }

    #[test]
    fn missing_probe_never_matches_a_identity() {
        assert!(!probe_matches_identity(
            ProcessProbe::Missing,
            test_identity(42, Some(7))
        ));
        assert!(!probe_matches_identity(
            ProcessProbe::Missing,
            test_identity(42, None)
        ));
    }

    #[test]
    fn alive_probe_matches_only_when_the_creation_stamp_agrees() {
        assert!(probe_matches_identity(
            ProcessProbe::Alive {
                created_at: Some(7)
            },
            test_identity(42, Some(7))
        ));
        assert!(
            !probe_matches_identity(
                ProcessProbe::Alive {
                    created_at: Some(8)
                },
                test_identity(42, Some(7))
            ),
            "a different creation stamp means the PID was recycled"
        );
        assert!(
            probe_matches_identity(
                ProcessProbe::Alive { created_at: None },
                test_identity(42, None)
            ),
            "without timestamps the PID alone is the only evidence left"
        );
        assert!(
            probe_matches_identity(
                ProcessProbe::Alive {
                    created_at: Some(7)
                },
                test_identity(42, None)
            ),
            "an unknown expected stamp must not clear a live PID"
        );
    }

    #[test]
    fn unknown_probe_is_treated_as_still_running() {
        assert!(
            probe_matches_identity(ProcessProbe::Unknown, test_identity(42, Some(7))),
            "a probe the OS refused to answer must never be read as proof of exit"
        );
    }

    #[test]
    fn wait_returns_exited_as_soon_as_the_probe_reports_missing() {
        let outcome = wait_for_process_identity_exit_with(
            test_identity(42, Some(7)),
            Duration::from_millis(1_000),
            Duration::from_millis(10),
            |_| ProcessProbe::Missing,
        );

        assert_eq!(outcome, ProcessExitOutcome::Exited);
    }

    #[test]
    fn wait_returns_still_running_after_the_timeout_elapses() {
        let start = Instant::now();
        let outcome = wait_for_process_identity_exit_with(
            test_identity(42, Some(7)),
            Duration::from_millis(50),
            Duration::from_millis(10),
            |_| ProcessProbe::Alive {
                created_at: Some(7),
            },
        );

        assert_eq!(outcome, ProcessExitOutcome::StillRunning);
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "the timeout must actually be spent before giving up"
        );
    }

    #[test]
    fn wait_keeps_polling_until_a_late_exit_is_observed() {
        let remaining = Mutex::new(3_u8);
        let outcome = wait_for_process_identity_exit_with(
            test_identity(42, Some(7)),
            Duration::from_millis(2_000),
            Duration::from_millis(10),
            |_| {
                let mut remaining = remaining.lock().expect("lock remaining");
                if *remaining == 0 {
                    ProcessProbe::Missing
                } else {
                    *remaining -= 1;
                    ProcessProbe::Alive {
                        created_at: Some(7),
                    }
                }
            },
        );

        assert_eq!(outcome, ProcessExitOutcome::Exited);
    }

    #[test]
    fn wait_treats_the_current_process_as_alive() {
        // Sanity check of the real probe: this test process is definitely running, so a
        // zero timeout must report it as still there rather than missing.
        let identity = capture_process_identity(std::process::id());
        let outcome =
            wait_for_process_identity_exit(identity, Duration::ZERO, Duration::from_millis(10));
        assert_eq!(outcome, ProcessExitOutcome::StillRunning);
    }

    #[test]
    fn wait_reports_an_impossible_pid_as_exited() {
        // PID 0 is never a real user process on Windows, and the Unix probe rejects it too.
        let identity = test_identity(0, None);
        let outcome = wait_for_process_identity_exit(
            identity,
            Duration::from_millis(50),
            Duration::from_millis(10),
        );
        assert_eq!(outcome, ProcessExitOutcome::Exited);
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn signal_probe_reports_a_missing_pid_as_exited() {
        // Reap a real child so the PID is valid but no longer exists. An out-of-range
        // PID can be rejected as invalid input by kill rather than reported as missing.
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id();
        assert!(child.wait().expect("reap short-lived child").success());

        assert_eq!(probe_pid_with_signal(pid), ProcessProbe::Missing);
    }

    #[test]
    #[cfg(unix)]
    fn proc_probe_keeps_metadata_errors_inconclusive() {
        let proc_root = tempfile::tempdir().expect("create proc fixture");
        std::fs::create_dir(proc_root.path().join("self")).expect("create self entry");
        let pid_entry = proc_root.path().join("42");
        std::os::unix::fs::symlink("42", &pid_entry).expect("create symlink loop");
        assert!(std::fs::metadata(pid_entry).is_err());

        assert_eq!(probe_pid_unix(42, proc_root.path()), ProcessProbe::Unknown);
    }

    #[test]
    #[cfg(unix)]
    fn proc_probe_keeps_procfs_detection_errors_inconclusive() {
        let proc_root = tempfile::tempdir().expect("create proc fixture");
        std::os::unix::fs::symlink("self", proc_root.path().join("self"))
            .expect("create self symlink loop");

        assert_eq!(
            probe_pid_unix(std::process::id(), proc_root.path()),
            ProcessProbe::Unknown
        );
    }

    #[test]
    #[cfg(unix)]
    fn proc_probe_reports_a_missing_entry_when_procfs_is_available() {
        let proc_root = tempfile::tempdir().expect("create proc fixture");
        std::fs::create_dir(proc_root.path().join("self")).expect("create self entry");

        assert_eq!(probe_pid_unix(42, proc_root.path()), ProcessProbe::Missing);
    }

    #[test]
    #[cfg(unix)]
    fn proc_probe_uses_signal_when_procfs_is_absent() {
        let fixture = tempfile::tempdir().expect("create absent proc fixture");

        assert_eq!(
            probe_pid_unix(std::process::id(), &fixture.path().join("absent")),
            ProcessProbe::Alive { created_at: None }
        );
    }
}
