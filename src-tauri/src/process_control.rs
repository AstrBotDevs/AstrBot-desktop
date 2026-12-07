#[cfg(any(target_os = "windows", test))]
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "windows")]
use std::os::windows::io::AsRawHandle;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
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
    root_created_at: Option<u64>,
    descendant_created_at: Option<u64>,
) -> bool {
    match (root_created_at, descendant_created_at) {
        (Some(root_ts), Some(desc_ts)) => desc_ts >= root_ts,
        _ => true,
    }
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
fn terminate_process_identity_windows(identity: ProcessIdentity) -> io::Result<()> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            identity.pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if is_expected_shutdown_termination_error(&error) {
            return Ok(());
        }
        return Err(error);
    }

    let mut exit_code: u32 = 0;
    if unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE as u32
    {
        close_handle(handle);
        return Ok(());
    }

    if let Some(expected_created_at) = identity.created_at {
        if let Some(actual_created_at) = process_creation_time(handle) {
            if actual_created_at != expected_created_at {
                close_handle(handle);
                return Ok(());
            }
        }
    }

    let result = unsafe { TerminateProcess(handle, 1) };
    let error = if result == 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    close_handle(handle);

    match error {
        Some(error) if is_expected_shutdown_termination_error(&error) => Ok(()),
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(target_os = "windows")]
fn capture_live_descendant_identities(
    root_pid: u32,
    root_created_at: Option<u64>,
    previous: &[ProcessIdentity],
    log: &dyn Fn(&str),
) -> Vec<ProcessIdentity> {
    let mut by_pid: HashMap<u32, ProcessIdentity> = HashMap::new();
    let mut scan_roots = vec![root_pid];

    for identity in previous {
        let probe = probe_pid_windows(identity.pid);
        match probe {
            ProcessProbe::Missing => {
                // PID is not yet recycled, so any live process still listing it as
                // ParentProcessID (with timestamp >= root_created_at) is a real grandchild.
                scan_roots.push(identity.pid);
            }
            _ if probe_matches_identity(probe, *identity) => {
                by_pid.insert(identity.pid, *identity);
                scan_roots.push(identity.pid);
            }
            // Alive with a different creation timestamp means PID was recycled; ignore it.
            _ => {}
        }
    }

    match snapshot_process_parent_pairs() {
        Ok(entries) => {
            for desc_pid in collect_strict_descendants_from_roots(&scan_roots, &entries) {
                if desc_pid == root_pid || by_pid.contains_key(&desc_pid) {
                    continue;
                }
                let ProcessProbe::Alive { created_at } = probe_pid_windows(desc_pid) else {
                    continue;
                };
                if !is_plausible_descendant_creation_time(root_created_at, created_at) {
                    continue;
                }
                by_pid.insert(
                    desc_pid,
                    ProcessIdentity {
                        pid: desc_pid,
                        created_at,
                    },
                );
            }
        }
        Err(error) => {
            log(&format!(
                "native Windows descendant snapshot failed: root_pid={root_pid}, error={error}"
            ));
        }
    }

    let mut result: Vec<ProcessIdentity> = by_pid.into_values().collect();
    result.sort_by_key(|identity| identity.pid);
    result
}

/// Stop any backend descendant processes that survived after the launcher exited.
///
/// The caller must still hold the launcher's `Child` handle while invoking this helper so
/// Windows cannot recycle `root_pid` during the post-exit snapshot.
#[cfg(target_os = "windows")]
fn cleanup_windows_descendants_after_exit(
    root_pid: u32,
    root_created_at: Option<u64>,
    pre_descendants: &[ProcessIdentity],
    wait_budget: Duration,
    log: &dyn Fn(&str),
) -> bool {
    let start = Instant::now();
    let mut tracked = pre_descendants.to_vec();
    let poll_interval = Duration::from_millis(CHILD_EXIT_POLL_INTERVAL_MS);

    loop {
        let live = capture_live_descendant_identities(root_pid, root_created_at, &tracked, log);
        if live.is_empty() {
            return true;
        }

        let pids: Vec<u32> = live.iter().map(|identity| identity.pid).collect();
        log(&format!(
            "backend launcher exited with live descendant process(es); terminating descendants: root_pid={root_pid}, descendants={pids:?}"
        ));

        for identity in &live {
            if !tracked.iter().any(|existing| existing.pid == identity.pid) {
                tracked.push(*identity);
            }
            if let Err(error) = terminate_process_identity_windows(*identity) {
                log(&format!(
                    "native Windows descendant termination failed: root_pid={root_pid}, pid={}, error={error}",
                    identity.pid
                ));
            }
        }

        // Poll until the terminated batch disappears or the bounded wait expires.
        loop {
            let still_live: Vec<u32> = live
                .iter()
                .filter(|identity| {
                    probe_matches_identity(probe_pid_windows(identity.pid), **identity)
                })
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

        if start.elapsed() >= wait_budget {
            let remaining =
                capture_live_descendant_identities(root_pid, root_created_at, &tracked, log);
            if remaining.is_empty() {
                return true;
            }
            let pids: Vec<u32> = remaining.iter().map(|identity| identity.pid).collect();
            log(&format!(
                "descendant process(es) remained alive when cleanup budget expired: root_pid={root_pid}, descendants={pids:?}"
            ));
            return false;
        }
    }
}

#[cfg(target_os = "windows")]
fn terminate_process_tree_native(root_pid: u32, log: &dyn Fn(&str)) {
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
        if let Err(error) = terminate_process_by_pid(pid) {
            if !is_expected_shutdown_termination_error(&error) {
                log(&format!(
                    "native Windows process termination failed: pid={pid}, error={error}"
                ));
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn force_kill_windows_process_tree<F>(
    child: &mut Child,
    pid: u32,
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
    wait_for_child_exit(child, followup_wait)
}

#[cfg(target_os = "windows")]
pub(crate) fn stop_child_process_for_system_shutdown<F>(
    child: &mut Child,
    shutdown_event: Option<&WindowsShutdownEvent>,
    timeout: Duration,
    log: F,
) -> bool
where
    F: Fn(&str) + Copy,
{
    let pid = child.id();
    let start = Instant::now();
    let root_created_at = process_creation_time(child.as_raw_handle() as HANDLE);
    let pre_descendants = capture_live_descendant_identities(pid, root_created_at, &[], &log);

    if let Some(event) = shutdown_event {
        let graceful_wait = compute_windows_system_shutdown_graceful_wait(timeout);
        if !graceful_wait.is_zero() {
            match event.signal() {
                Ok(()) => {
                    if wait_for_child_exit(child, graceful_wait) {
                        let remaining_wait = timeout.saturating_sub(start.elapsed());
                        if cleanup_windows_descendants_after_exit(
                            pid,
                            root_created_at,
                            &pre_descendants,
                            remaining_wait,
                            &log,
                        ) {
                            log(&format!(
                                "backend exited gracefully during Windows shutdown: pid={pid}"
                            ));
                            return true;
                        }
                        return false;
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

    terminate_process_tree_native(pid, &log);
    let child_exited = wait_for_child_exit(child, timeout.saturating_sub(start.elapsed()));
    if !child_exited {
        return false;
    }
    cleanup_windows_descendants_after_exit(
        pid,
        root_created_at,
        &pre_descendants,
        timeout.saturating_sub(start.elapsed()),
        &log,
    )
}

#[cfg(target_os = "windows")]
pub(crate) fn stop_child_process_gracefully<F>(
    child: &mut Child,
    shutdown_event: Option<&WindowsShutdownEvent>,
    timeout: Duration,
    log: F,
) -> bool
where
    F: Fn(&str) + Copy,
{
    let pid = child.id();
    let root_created_at = process_creation_time(child.as_raw_handle() as HANDLE);
    let pre_descendants = capture_live_descendant_identities(pid, root_created_at, &[], &log);

    if let Some(event) = shutdown_event {
        match event.signal() {
            Ok(()) => {
                let event_wait = compute_windows_event_graceful_wait(timeout);
                log(&format!(
                    "signaled Windows backend shutdown event: pid={pid}, wait_ms={}",
                    event_wait.as_millis()
                ));
                if wait_for_child_exit(child, event_wait) {
                    let descendant_wait = compute_followup_wait(
                        timeout,
                        Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
                    );
                    if cleanup_windows_descendants_after_exit(
                        pid,
                        root_created_at,
                        &pre_descendants,
                        descendant_wait,
                        &log,
                    ) {
                        log(&format!(
                            "backend exited gracefully after Windows shutdown event: pid={pid}"
                        ));
                        return true;
                    }
                    return false;
                }
                let forced_exit = force_kill_windows_process_tree(
                    child,
                    pid,
                    timeout,
                    "shutdown-event-timeout",
                    log,
                );
                if !forced_exit {
                    return false;
                }
                let descendant_wait = compute_followup_wait(
                    timeout,
                    Duration::from_millis(FORCE_STOP_WAIT_MAX_WINDOWS_MS),
                );
                return cleanup_windows_descendants_after_exit(
                    pid,
                    root_created_at,
                    &pre_descendants,
                    descendant_wait,
                    &log,
                );
            }
            Err(error) => {
                log(&format!(
                    "failed to signal Windows backend shutdown event: pid={pid}, error={error}"
                ));
            }
        }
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

    if wait_for_child_exit(child, graceful_wait_timeout) {
        return true;
    }

    force_kill_windows_process_tree(child, pid, timeout, &format!("{graceful_status:?}"), log)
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
        assert!(is_plausible_descendant_creation_time(None, Some(50)));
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
                capture_live_descendant_identities(root_pid, root_created_at, &[], &|_| {});
            if !descendants.is_empty() && launcher.try_wait().ok().flatten().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !descendants.is_empty(),
            "expected spawned descendant process to be running after launcher exit"
        );

        let stopped = stop_child_process_gracefully(
            &mut launcher,
            Some(&event),
            Duration::from_secs(2),
            |_| {},
        );
        let still_alive: Vec<u32> = descendants
            .iter()
            .filter(|identity| probe_matches_identity(probe_pid_windows(identity.pid), **identity))
            .map(|identity| identity.pid)
            .collect();

        // Safety cleanup in case of assertion failure.
        for identity in &descendants {
            let _ = terminate_process_identity_windows(*identity);
        }

        assert!(
            stopped,
            "graceful stop should report success after terminating descendants"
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
