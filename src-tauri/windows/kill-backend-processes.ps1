param(
    [string]$InstallDir
)

$desktopProcessNames = @("astrbot-desktop-tauri.exe", "astrbot.exe")
$pythonProcessNames = @("python.exe", "pythonw.exe", "python3.exe")
$targetProcessNames = $pythonProcessNames + $desktopProcessNames

if (-not ('AstrBotCleanupNative' -as [type])) {
    try {
        Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public sealed class AstrBotPinnedProcessOpenResult {
    public IntPtr Handle;
    public int LastError;
    public bool NotFound;
}

public static class AstrBotCleanupNative {
    private const uint FILE_SHARE_ALL = 0x00000007;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint GENERIC_READ = 0x80000000;
    private const uint INVALID_FILE_ATTRIBUTES = 0xFFFFFFFF;
    private const uint FILE_ATTRIBUTE_DIRECTORY = 0x10;
    private const uint VOLUME_NAME_DOS = 0x0;
    private const uint PROCESS_TERMINATE = 0x0001;
    private const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
    private const uint SYNCHRONIZE = 0x00100000;
    private const uint WAIT_OBJECT_0 = 0x00000000;
    private const uint WAIT_TIMEOUT = 0x00000102;
    private const int ERROR_INVALID_PARAMETER = 87;
    private const int ERROR_INSUFFICIENT_BUFFER = 122;

    [StructLayout(LayoutKind.Sequential)]
    private struct FILETIME { public uint dwLowDateTime; public uint dwHighDateTime; }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(string lpFileName, uint dwDesiredAccess, uint dwShareMode,
        IntPtr lpSecurityAttributes, uint dwCreationDisposition, uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFileAttributesW(string lpFileName);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandleW(IntPtr hFile, StringBuilder lpszFilePath, uint cchFilePath, uint dwFlags);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(uint dwDesiredAccess, [MarshalAs(UnmanagedType.Bool)] bool bInheritHandle, uint dwProcessId);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool QueryFullProcessImageNameW(IntPtr hProcess, uint dwFlags, StringBuilder lpExeName, ref uint lpdwSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetProcessTimes(IntPtr hProcess, out FILETIME creation, out FILETIME exit, out FILETIME kernel, out FILETIME user);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CloseHandle(IntPtr hObject);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CommandLineToArgvW(string lpCmdLine, out int pNumArgs);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr LocalFree(IntPtr hMem);

    public static string[] SplitCommandLine(string commandLine) {
        if (string.IsNullOrWhiteSpace(commandLine)) return new string[0];
        int argc;
        IntPtr argv = CommandLineToArgvW(commandLine, out argc);
        if (argv == IntPtr.Zero) return new string[0];
        try {
            string[] args = new string[argc];
            for (int i = 0; i < argc; i++) {
                args[i] = Marshal.PtrToStringUni(Marshal.ReadIntPtr(argv, i * IntPtr.Size)) ?? string.Empty;
            }
            return args;
        } finally {
            LocalFree(argv);
        }
    }

    private static bool IsAsciiLetter(char c) {
        return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z');
    }

    private static bool HasInvalidPathSegmentChars(string segment) {
        foreach (char c in segment) {
            if (c < 0x20 || c == '"' || c == '<' || c == '>' || c == '|' || c == '*' || c == '?' || c == ':') {
                return true;
            }
        }
        return false;
    }

    public static string NormalizeAbsolutePath(string path) {
        if (string.IsNullOrWhiteSpace(path)) return null;
        string candidate = path.Trim();
        if (candidate.IndexOf('\0') >= 0) return null;

        if (candidate.StartsWith(@"\\?\UNC\", StringComparison.OrdinalIgnoreCase)) {
            candidate = @"\\" + candidate.Substring(8);
        } else if (candidate.StartsWith(@"\\?\", StringComparison.OrdinalIgnoreCase)) {
            candidate = candidate.Substring(4);
        }

        candidate = candidate.Replace('/', '\\');

        bool isUnc = false;
        string root;
        string remainder;
        if (candidate.StartsWith(@"\\", StringComparison.Ordinal)) {
            isUnc = true;
            string[] uncParts = candidate.Substring(2).Split(new char[] { '\\' }, StringSplitOptions.RemoveEmptyEntries);
            if (uncParts.Length < 2) return null;
            if (uncParts[0] == "." || uncParts[0] == ".." || uncParts[0] == "?" || uncParts[1] == "." || uncParts[1] == "..") return null;
            if (HasInvalidPathSegmentChars(uncParts[0]) || HasInvalidPathSegmentChars(uncParts[1])) return null;
            root = @"\\" + uncParts[0] + @"\" + uncParts[1];
            remainder = uncParts.Length > 2 ? string.Join(@"\", uncParts, 2, uncParts.Length - 2) : string.Empty;
        } else if (candidate.Length == 2 && IsAsciiLetter(candidate[0]) && candidate[1] == ':') {
            root = candidate + @"\";
            remainder = string.Empty;
        } else if (candidate.Length >= 3 && IsAsciiLetter(candidate[0]) && candidate[1] == ':' && candidate[2] == '\\') {
            root = candidate.Substring(0, 3);
            remainder = candidate.Substring(3);
        } else {
            return null;
        }

        List<string> segments = new List<string>();
        foreach (string rawSegment in remainder.Split('\\')) {
            if (string.IsNullOrEmpty(rawSegment) || rawSegment == ".") continue;
            if (rawSegment == "..") {
                if (segments.Count > 0) segments.RemoveAt(segments.Count - 1);
                continue;
            }
            if (HasInvalidPathSegmentChars(rawSegment)) return null;
            segments.Add(rawSegment);
        }

        if (segments.Count == 0) return root;
        return isUnc ? (root + @"\" + string.Join(@"\", segments)) : (root + string.Join(@"\", segments));
    }

    private static string ToExtendedPath(string path) {
        string normalized = NormalizeAbsolutePath(path);
        if (string.IsNullOrWhiteSpace(normalized)) return null;
        if (normalized.StartsWith(@"\\", StringComparison.Ordinal)) {
            return @"\\?\UNC\" + normalized.Substring(2);
        }
        return @"\\?\" + normalized;
    }

    public static bool DirectoryExists(string path) {
        string ext = ToExtendedPath(path);
        if (string.IsNullOrWhiteSpace(ext)) return false;
        uint attrs = GetFileAttributesW(ext);
        return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    }

    public static bool FileExists(string path) {
        string ext = ToExtendedPath(path);
        if (string.IsNullOrWhiteSpace(ext)) return false;
        uint attrs = GetFileAttributesW(ext);
        return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0;
    }

    public static string ReadAllTextUtf8(string path) {
        string ext = ToExtendedPath(path);
        if (string.IsNullOrWhiteSpace(ext)) return null;
        IntPtr handle = CreateFileW(ext, GENERIC_READ, FILE_SHARE_ALL, IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero);
        if (handle == IntPtr.Zero || handle == new IntPtr(-1)) return null;
        using (SafeFileHandle safeHandle = new SafeFileHandle(handle, true))
        using (FileStream stream = new FileStream(safeHandle, FileAccess.Read))
        using (StreamReader reader = new StreamReader(stream, Encoding.UTF8, true)) {
            return reader.ReadToEnd();
        }
    }

    public static string GetFinalPathName(string path) {
        string openPath = ToExtendedPath(path);
        if (string.IsNullOrWhiteSpace(openPath)) return null;
        IntPtr handle = CreateFileW(openPath, 0, FILE_SHARE_ALL, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero);
        if (handle == IntPtr.Zero || handle == new IntPtr(-1)) return null;
        try {
            StringBuilder buf = new StringBuilder(512);
            uint n = GetFinalPathNameByHandleW(handle, buf, (uint)buf.Capacity, VOLUME_NAME_DOS);
            if (n == 0) return null;
            if (n >= (uint)buf.Capacity) {
                buf = new StringBuilder((int)n + 1);
                n = GetFinalPathNameByHandleW(handle, buf, (uint)buf.Capacity, VOLUME_NAME_DOS);
                if (n == 0 || n >= (uint)buf.Capacity) return null;
            }
            return buf.ToString(0, (int)n);
        } finally {
            CloseHandle(handle);
        }
    }

    public static AstrBotPinnedProcessOpenResult OpenPinnedProcess(uint processId) {
        return OpenWithRights(processId, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE);
    }

    public static AstrBotPinnedProcessOpenResult OpenQueryProcess(uint processId) {
        return OpenWithRights(processId, PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE);
    }

    private static AstrBotPinnedProcessOpenResult OpenWithRights(uint processId, uint rights) {
        AstrBotPinnedProcessOpenResult res = new AstrBotPinnedProcessOpenResult();
        IntPtr h = OpenProcess(rights, false, processId);
        if (h == IntPtr.Zero) {
            res.LastError = Marshal.GetLastWin32Error();
            res.NotFound = (res.LastError == ERROR_INVALID_PARAMETER);
        } else {
            res.Handle = h;
        }
        return res;
    }

    public static void ClosePinnedProcess(IntPtr handle) {
        if (handle != IntPtr.Zero && handle != new IntPtr(-1)) CloseHandle(handle);
    }

    public static long GetProcessCreationTimeTicks(IntPtr handle) {
        if (handle == IntPtr.Zero) return -1;
        FILETIME creation, exit, kernel, user;
        if (!GetProcessTimes(handle, out creation, out exit, out kernel, out user)) return -1;
        return ((long)creation.dwHighDateTime << 32) | (long)creation.dwLowDateTime;
    }

    public static string GetProcessImagePath(IntPtr handle) {
        if (handle == IntPtr.Zero) return null;
        for (int cap = 1024; cap <= 32768; cap *= 2) {
            StringBuilder buf = new StringBuilder(cap);
            uint size = (uint)buf.Capacity;
            if (QueryFullProcessImageNameW(handle, 0, buf, ref size)) return buf.ToString(0, (int)size);
            if (Marshal.GetLastWin32Error() != ERROR_INSUFFICIENT_BUFFER) return null;
        }
        return null;
    }

    // Returns: 0 = exited, 1 = still running, -1 = wait error.
    public static int GetProcessWaitState(IntPtr handle) {
        if (handle == IntPtr.Zero) return -1;
        uint state = WaitForSingleObject(handle, 0);
        return state == WAIT_OBJECT_0 ? 0 : (state == WAIT_TIMEOUT ? 1 : -1);
    }

    public static bool TerminatePinnedProcess(IntPtr handle) {
        if (handle == IntPtr.Zero) return false;
        if (TerminateProcess(handle, 1)) return true;
        // TerminateProcess can return ERROR_ACCESS_DENIED if the process just exited.
        return WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
    }

    public static bool WaitForProcessExit(IntPtr handle, uint timeoutMs) {
        return handle != IntPtr.Zero && WaitForSingleObject(handle, timeoutMs) == WAIT_OBJECT_0;
    }
}
"@ -ErrorAction Stop
    } catch {
        # Fail closed whenever native Win32 helpers are unavailable.
    }
}

function ConvertTo-NormalizedPath {
    param([string]$PathValue, [switch]$AllowRelative)

    if ([string]::IsNullOrWhiteSpace($PathValue)) { return $null }

    $candidate = $PathValue.Trim()
    if ($candidate.StartsWith('\\?\UNC\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $candidate = '\\' + $candidate.Substring(8)
    } elseif ($candidate.StartsWith('\\?\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $candidate = $candidate.Substring(4)
    }

    # Treat bare drive designators (e.g. NSIS drive-root $INSTDIR "D:") as the drive root
    # rather than letting Path.GetFullPath resolve them to the process's drive-relative CWD.
    if ($candidate -match '^[A-Za-z]:$') {
        $candidate = $candidate + '\'
    }

    $isAbsolute = $candidate -match '^[a-zA-Z]:[\\/]' -or $candidate.StartsWith('\\')
    if (-not $AllowRelative -and -not $isAbsolute) { return $null }

    try {
        $pathToResolve = $candidate
        if ($AllowRelative -and -not $isAbsolute) {
            if ($candidate -match '^[a-zA-Z]:') {
                $pathToResolve = [System.IO.Path]::GetFullPath($candidate)
            } else {
                $cwd = try { (Get-Location -PSProvider FileSystem -ErrorAction Stop).ProviderPath } catch { [System.IO.Directory]::GetCurrentDirectory() }
                if ([string]::IsNullOrWhiteSpace($cwd)) { return $null }
                $pathToResolve = $cwd.TrimEnd('\', '/') + '\' + $candidate
            }
        }
        if ('AstrBotCleanupNative' -as [type]) {
            return [AstrBotCleanupNative]::NormalizeAbsolutePath($pathToResolve)
        }
        $fullPath = [System.IO.Path]::GetFullPath($pathToResolve)
        $pathRoot = [System.IO.Path]::GetPathRoot($fullPath)
        if (-not [string]::IsNullOrWhiteSpace($pathRoot) -and $fullPath -ieq $pathRoot) {
            return $(if ($fullPath -match '^[a-zA-Z]:$') { $fullPath + '\' } else { $fullPath })
        }
        return $fullPath.TrimEnd('\')
    } catch {
        return $null
    }
}

function Get-PathPrefixWithSeparator {
    param([string]$NormalizedPath)
    if ([string]::IsNullOrWhiteSpace($NormalizedPath)) { return $null }
    if ($NormalizedPath.EndsWith('\')) { return $NormalizedPath }
    return $NormalizedPath + '\'
}

function Resolve-CanonicalPath {
    param([string]$PathValue)

    $normalized = ConvertTo-NormalizedPath -PathValue $PathValue
    if ([string]::IsNullOrWhiteSpace($normalized) -or -not ('AstrBotCleanupNative' -as [type])) {
        return $null
    }
    try {
        $finalPath = [AstrBotCleanupNative]::GetFinalPathName($normalized)
        if ([string]::IsNullOrWhiteSpace($finalPath)) { return $null }
        return (ConvertTo-NormalizedPath -PathValue $finalPath)
    } catch {
        return $null
    }
}

function Test-IsUnderInstallRoot {
    param(
        [string]$PathValue,
        [string]$installRoot = $script:installRoot,
        [string]$installRootWithSep = $script:installRootWithSep
    )

    if ([string]::IsNullOrWhiteSpace($PathValue) -or [string]::IsNullOrWhiteSpace($installRoot)) {
        return $false
    }

    $canonicalInstallRoot = Resolve-CanonicalPath -PathValue $installRoot
    $normalized = Resolve-CanonicalPath -PathValue $PathValue
    if ([string]::IsNullOrWhiteSpace($canonicalInstallRoot) -or [string]::IsNullOrWhiteSpace($normalized)) {
        return $false
    }

    $installRoot = $canonicalInstallRoot
    $installRootWithSep = Get-PathPrefixWithSeparator -NormalizedPath $installRoot
    return $normalized -ieq $installRoot -or $normalized.StartsWith($installRootWithSep, [System.StringComparison]::OrdinalIgnoreCase)
}

function Split-CommandLineArguments {
    param([string]$CommandLine)
    if ([string]::IsNullOrWhiteSpace($CommandLine) -or -not ('AstrBotCleanupNative' -as [type])) {
        return @()
    }
    return @([AstrBotCleanupNative]::SplitCommandLine($CommandLine))
}

function Get-PythonScriptPath {
    param([string[]]$Arguments)

    if ($null -eq $Arguments -or $Arguments.Count -lt 2) { return $null }

    for ($i = 1; $i -lt $Arguments.Count; $i++) {
        $token = $Arguments[$i]
        if ([string]::IsNullOrEmpty($token)) { continue }
        if ($token -eq '--') {
            return $(if (($i + 1) -lt $Arguments.Count -and $Arguments[$i + 1] -ne '-') { $Arguments[$i + 1] } else { $null })
        }
        if ($token -eq '-') { return $null }
        if ($token.StartsWith('-')) {
            # Use case-sensitive matching so verbosity flags (-v / -vv) are never
            # misclassified as version flags (-V / -VV).
            if ($token -cmatch '^-[bBdEiIOPqRsSuvx]*([cmh?]|V+)' -or $token -cin @('-V', '-h', '-?', '--help', '--version', '--help-env', '--help-xoptions', '--help-all')) {
                return $null
            }
            if ($token -cmatch '^-[bBdEiIOPqRsSuvx]*[WX]$' -or $token -ceq '--check-hash-based-pycs') {
                $i++
            }
            continue
        }
        return $token
    }
    return $null
}

function Resolve-CanonicalRelativeFileUnderBase {
    param([string]$BaseDir, [string]$RelativePath, [string]$InstallRoot)

    if ([string]::IsNullOrWhiteSpace($BaseDir) -or [string]::IsNullOrWhiteSpace($RelativePath) -or [string]::IsNullOrWhiteSpace($InstallRoot)) {
        return $null
    }

    $trimmedRel = $RelativePath.Trim()
    if ($trimmedRel -match '^[a-zA-Z]:' -or $trimmedRel.StartsWith('\') -or $trimmedRel.StartsWith('/')) {
        return $null
    }

    $segments = $trimmedRel -split '[\\/]'
    if ($segments.Count -eq 0) { return $null }
    foreach ($segment in $segments) {
        if ([string]::IsNullOrEmpty($segment) -or $segment -eq '.' -or $segment -eq '..') {
            return $null
        }
    }

    $canonicalRoot = Resolve-CanonicalPath -PathValue $InstallRoot
    $canonicalBase = Resolve-CanonicalPath -PathValue $BaseDir
    if ([string]::IsNullOrWhiteSpace($canonicalRoot) -or [string]::IsNullOrWhiteSpace($canonicalBase)) {
        return $null
    }

    $canonicalRootSep = Get-PathPrefixWithSeparator -NormalizedPath $canonicalRoot
    if (-not $canonicalBase.StartsWith($canonicalRootSep, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $null
    }
    $canonicalBaseSep = Get-PathPrefixWithSeparator -NormalizedPath $canonicalBase

    $candidate = $canonicalBaseSep + ($segments -join '\')
    if (-not ('AstrBotCleanupNative' -as [type]) -or -not [AstrBotCleanupNative]::FileExists($candidate)) { return $null }

    $canonicalCandidate = Resolve-CanonicalPath -PathValue $candidate
    if ([string]::IsNullOrWhiteSpace($canonicalCandidate)) { return $null }
    if (-not $canonicalCandidate.StartsWith($canonicalBaseSep, [System.StringComparison]::OrdinalIgnoreCase)) { return $null }
    if (-not $canonicalCandidate.StartsWith($canonicalRootSep, [System.StringComparison]::OrdinalIgnoreCase)) { return $null }

    return $canonicalCandidate
}

function Get-AllowedBackendScriptPaths {
    param([string]$installRoot = $script:installRoot)

    $allowed = New-Object System.Collections.Generic.List[string]
    $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    $addAllowed = {
        param([string]$Candidate)
        if (-not [string]::IsNullOrWhiteSpace($Candidate) -and $seen.Add($Candidate)) { $allowed.Add($Candidate) }
    }

    $canonicalRoot = Resolve-CanonicalPath -PathValue $installRoot
    if ([string]::IsNullOrWhiteSpace($canonicalRoot)) { return @() }
    $canonicalRootSep = Get-PathPrefixWithSeparator -NormalizedPath $canonicalRoot

    $backendDirs = @(
        ($canonicalRootSep + "backend"),
        ($canonicalRootSep + "_up_\resources\backend")
    )

    foreach ($backendDir in $backendDirs) {
        $canonicalBackendDir = Resolve-CanonicalPath -PathValue $backendDir
        if ([string]::IsNullOrWhiteSpace($canonicalBackendDir) -or -not $canonicalBackendDir.StartsWith($canonicalRootSep, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }

        $hasDeclaredEntrypoint = $false
        $manifestPath = Resolve-CanonicalRelativeFileUnderBase -BaseDir $canonicalBackendDir -RelativePath "runtime-manifest.json" -InstallRoot $canonicalRoot
        if (-not [string]::IsNullOrWhiteSpace($manifestPath)) {
            try {
                $manifestRaw = [AstrBotCleanupNative]::ReadAllTextUtf8($manifestPath)
                $manifest = if ($null -ne $manifestRaw) { $manifestRaw | ConvertFrom-Json } else { $null }
                if ($null -ne $manifest -and ($manifest.PSObject.Properties.Name -contains 'entrypoint') -and ($null -ne $manifest.entrypoint)) {
                    $hasDeclaredEntrypoint = $true
                    if ($manifest.entrypoint -is [string]) {
                        & $addAllowed (Resolve-CanonicalRelativeFileUnderBase -BaseDir $canonicalBackendDir -RelativePath $manifest.entrypoint -InstallRoot $canonicalRoot)
                    }
                }
            } catch {
                # Ignore malformed runtime-manifest.json and fall back to the default packaged path.
            }
        }

        if (-not $hasDeclaredEntrypoint) {
            & $addAllowed (Resolve-CanonicalRelativeFileUnderBase -BaseDir $canonicalBackendDir -RelativePath "launch_backend.py" -InstallRoot $canonicalRoot)
        }
    }

    return $allowed.ToArray()
}

function Test-IsAllowedDesktopExecutable {
    param(
        [string]$ProcessName,
        [string]$ExecutablePath,
        [string]$installRoot = $script:installRoot
    )

    if ([string]::IsNullOrWhiteSpace($ProcessName) -or [string]::IsNullOrWhiteSpace($ExecutablePath) -or [string]::IsNullOrWhiteSpace($installRoot)) {
        return $false
    }

    $lowerName = $ProcessName.ToLowerInvariant()
    if ($desktopProcessNames -notcontains $lowerName) {
        return $false
    }

    $canonicalInstallRoot = Resolve-CanonicalPath -PathValue $installRoot
    $canonicalExe = Resolve-CanonicalPath -PathValue $ExecutablePath
    if ([string]::IsNullOrWhiteSpace($canonicalInstallRoot) -or [string]::IsNullOrWhiteSpace($canonicalExe)) {
        return $false
    }

    $canonicalRootSep = Get-PathPrefixWithSeparator -NormalizedPath $canonicalInstallRoot
    foreach ($shellName in $desktopProcessNames) {
        if ($canonicalExe -ieq ($canonicalRootSep + $shellName)) {
            return $true
        }
    }
    return $false
}

function Test-IsTargetBackendProcess {
    param(
        [string]$ProcessName,
        [string]$ExecutablePath,
        [string]$CommandLine,
        [string]$installRoot = $script:installRoot,
        [string]$installRootWithSep = $script:installRootWithSep,
        [string[]]$AllowedScriptPaths
    )

    if ([string]::IsNullOrWhiteSpace($ProcessName) -or [string]::IsNullOrWhiteSpace($ExecutablePath) -or [string]::IsNullOrWhiteSpace($installRoot)) {
        return $false
    }

    $lowerName = $ProcessName.ToLowerInvariant()
    $isDesktopShell = $desktopProcessNames -contains $lowerName
    $isPython = $pythonProcessNames -contains $lowerName
    if (-not $isDesktopShell -and -not $isPython) { return $false }

    # For the desktop shell, require the canonical image to match one of the exact
    # install-root shell binaries so nested portable copies under $installRoot are never stopped.
    if ($isDesktopShell) {
        return (Test-IsAllowedDesktopExecutable -ProcessName $ProcessName -ExecutablePath $ExecutablePath -installRoot $installRoot)
    }

    # Require a verified OS ExecutablePath canonically under the install root; never trust argv[0].
    if (-not (Test-IsUnderInstallRoot -PathValue $ExecutablePath -installRoot $installRoot -installRootWithSep $installRootWithSep)) {
        return $false
    }

    # For packaged Python processes, strictly require an absolute canonical script path
    # matching an allowlisted packaged entrypoint inside the install root.
    $scriptPath = Get-PythonScriptPath -Arguments @(Split-CommandLineArguments -CommandLine $CommandLine)
    $canonicalScript = Resolve-CanonicalPath -PathValue $scriptPath
    if ([string]::IsNullOrWhiteSpace($canonicalScript)) { return $false }

    if ($null -eq $AllowedScriptPaths) {
        $AllowedScriptPaths = @(Get-AllowedBackendScriptPaths -installRoot $installRoot)
    }

    foreach ($allowedPath in $AllowedScriptPaths) {
        if (-not [string]::IsNullOrWhiteSpace($allowedPath) -and $canonicalScript -ieq $allowedPath) {
            return $true
        }
    }
    return $false
}

function Get-ProcessCreationFileTime {
    param([Parameter(Mandatory = $true)][int]$ProcessId)

    if ($ProcessId -le 0 -or -not ('AstrBotCleanupNative' -as [type])) { return $null }
    $openResult = [AstrBotCleanupNative]::OpenQueryProcess([uint32]$ProcessId)
    if ($openResult.Handle -eq [IntPtr]::Zero) { return $null }
    try {
        $ticks = [AstrBotCleanupNative]::GetProcessCreationTimeTicks($openResult.Handle)
        return $(if ($ticks -gt 0) { [Int64]$ticks } else { $null })
    } finally {
        [AstrBotCleanupNative]::ClosePinnedProcess($openResult.Handle)
    }
}

function Test-ProcessIdentityMatches {
    param(
        [Parameter(Mandatory = $true)][int]$ExpectedProcessId,
        [string]$ExpectedName,
        [Int64]$ExpectedCreationFileTime,
        [string]$ExpectedExecutablePath,
        [string]$ExpectedCommandLine,
        $CurrentProcess
    )

    if ($null -eq $CurrentProcess -or [int]$CurrentProcess.ProcessId -ne $ExpectedProcessId) { return $false }
    if ([string]::IsNullOrWhiteSpace($ExpectedName) -or ($CurrentProcess.Name -ine $ExpectedName)) { return $false }

    # Require exact 100-ns kernel FILETIME equality with zero truncation tolerance.
    if ($ExpectedCreationFileTime -le 0 -or $null -eq $CurrentProcess.CreationFileTime) { return $false }
    if ([Int64]$CurrentProcess.CreationFileTime -ne $ExpectedCreationFileTime) { return $false }

    if ([string]::IsNullOrWhiteSpace($ExpectedExecutablePath) -or [string]::IsNullOrWhiteSpace($CurrentProcess.ExecutablePath)) {
        return $false
    }
    $canonicalExpectedExe = Resolve-CanonicalPath -PathValue $ExpectedExecutablePath
    $canonicalCurrentExe = Resolve-CanonicalPath -PathValue $CurrentProcess.ExecutablePath
    if ([string]::IsNullOrWhiteSpace($canonicalExpectedExe) -or $canonicalExpectedExe -ine $canonicalCurrentExe) {
        return $false
    }

    $expectedCmd = if ($null -ne $ExpectedCommandLine) { $ExpectedCommandLine } else { "" }
    $currentCmd = if ($null -ne $CurrentProcess.CommandLine) { $CurrentProcess.CommandLine } else { "" }
    return $expectedCmd -ieq $currentCmd
}

function Invoke-TerminatePinnedProcess {
    param([Parameter(Mandatory = $true)][IntPtr]$Handle)
    return [AstrBotCleanupNative]::TerminatePinnedProcess($Handle)
}

function Wait-PinnedProcessExit {
    param([Parameter(Mandatory = $true)][IntPtr]$Handle, [Parameter(Mandatory = $true)][int]$TimeoutMs)
    if ($TimeoutMs -lt 0) { return $false }
    return [AstrBotCleanupNative]::WaitForProcessExit($Handle, [uint32]$TimeoutMs)
}

function Invoke-StopVerifiedTargetProcess {
    param(
        [Parameter(Mandatory = $true)][int]$ProcessId,
        [string]$ProcessName,
        [Int64]$ExpectedCreationFileTime,
        [string]$ExecutablePath,
        [string]$CommandLine,
        [string]$installRoot = $script:installRoot,
        [string]$installRootWithSep = $script:installRootWithSep,
        [string[]]$AllowedScriptPaths,
        [int]$ExitWaitTimeoutMs = 5000
    )

    if ($ProcessId -le 0 -or $ExitWaitTimeoutMs -lt 0 -or -not ('AstrBotCleanupNative' -as [type])) {
        return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'invalid arguments or native helper unavailable' }
    }

    $enforceExpectedIdentity = $PSBoundParameters.ContainsKey('ExpectedCreationFileTime')

    # Pin the process with one least-privilege Win32 handle before verification so the
    # kernel cannot recycle the PID between verification, termination, and exit wait.
    $openResult = [AstrBotCleanupNative]::OpenPinnedProcess([uint32]$ProcessId)
    if ($openResult.Handle -eq [IntPtr]::Zero) {
        if ($openResult.NotFound) {
            return [pscustomobject]@{ Outcome = 'AlreadyExited'; Reason = 'process no longer exists' }
        }
        return [pscustomobject]@{ Outcome = 'Failed'; Reason = "OpenProcess failed (win32=$($openResult.LastError))" }
    }

    $handle = $openResult.Handle
    try {
        $waitState = [AstrBotCleanupNative]::GetProcessWaitState($handle)
        if ($waitState -eq 0) { return [pscustomobject]@{ Outcome = 'AlreadyExited'; Reason = 'process already exited' } }
        if ($waitState -ne 1) { return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'failed to query pinned process wait state' } }

        $liveCreationFileTime = [AstrBotCleanupNative]::GetProcessCreationTimeTicks($handle)
        if ($liveCreationFileTime -le 0) {
            return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'GetProcessTimes failed' }
        }
        if ($enforceExpectedIdentity -and $liveCreationFileTime -ne $ExpectedCreationFileTime) {
            return [pscustomobject]@{ Outcome = 'Mismatch'; Reason = 'creation FILETIME mismatch' }
        }

        $canonicalLiveImage = Resolve-CanonicalPath -PathValue ([AstrBotCleanupNative]::GetProcessImagePath($handle))
        if ([string]::IsNullOrWhiteSpace($canonicalLiveImage)) {
            return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'failed to resolve pinned image path' }
        }

        $liveCim = Get-CimInstance Win32_Process -Filter "ProcessId = $ProcessId" -ErrorAction SilentlyContinue | Select-Object -First 1
        $waitStateAfterCim = [AstrBotCleanupNative]::GetProcessWaitState($handle)
        if ($waitStateAfterCim -eq 0) { return [pscustomobject]@{ Outcome = 'AlreadyExited'; Reason = 'process exited during verification' } }
        if ($waitStateAfterCim -ne 1 -or $null -eq $liveCim) {
            return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'CIM query failed while pinned handle remained active' }
        }

        $canonicalCimExe = Resolve-CanonicalPath -PathValue $liveCim.ExecutablePath
        if ([string]::IsNullOrWhiteSpace($canonicalCimExe) -or $canonicalCimExe -ine $canonicalLiveImage) {
            return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'CIM executable path missing or disagreed with pinned handle image' }
        }

        if ($enforceExpectedIdentity) {
            $liveIdentity = [pscustomobject]@{
                ProcessId        = [int]$liveCim.ProcessId
                Name             = $liveCim.Name
                CreationFileTime = [Int64]$liveCreationFileTime
                ExecutablePath   = $canonicalLiveImage
                CommandLine      = $liveCim.CommandLine
            }
            if (-not (Test-ProcessIdentityMatches -ExpectedProcessId $ProcessId -ExpectedName $ProcessName `
                    -ExpectedCreationFileTime $ExpectedCreationFileTime -ExpectedExecutablePath $ExecutablePath `
                    -ExpectedCommandLine $CommandLine -CurrentProcess $liveIdentity)) {
                return [pscustomobject]@{ Outcome = 'Mismatch'; Reason = 'process identity mismatch' }
            }
        }

        if (-not (Test-IsTargetBackendProcess -ProcessName $liveCim.Name -ExecutablePath $canonicalLiveImage `
                -CommandLine $liveCim.CommandLine -installRoot $installRoot -installRootWithSep $installRootWithSep `
                -AllowedScriptPaths $AllowedScriptPaths)) {
            return [pscustomobject]@{ Outcome = 'Mismatch'; Reason = 'pinned live process does not match install-root target policy' }
        }

        $waitStateBeforeKill = [AstrBotCleanupNative]::GetProcessWaitState($handle)
        if ($waitStateBeforeKill -eq 0) { return [pscustomobject]@{ Outcome = 'AlreadyExited'; Reason = 'process exited before termination' } }
        if ($waitStateBeforeKill -ne 1) { return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'failed to verify process state before termination' } }

        Write-Information "[astrbot-installer] stopping process: pid=$ProcessId" -InformationAction Continue
        if (-not (Invoke-TerminatePinnedProcess -Handle $handle)) {
            return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'TerminateProcess failed' }
        }

        if (Wait-PinnedProcessExit -Handle $handle -TimeoutMs $ExitWaitTimeoutMs) {
            return [pscustomobject]@{ Outcome = 'Stopped'; Reason = '' }
        }

        Write-Warning "[astrbot-installer] timed out waiting for process exit: pid=$ProcessId timeoutMs=$ExitWaitTimeoutMs"
        return [pscustomobject]@{ Outcome = 'Failed'; Reason = 'exit wait timed out' }
    } catch {
        return [pscustomobject]@{ Outcome = 'Failed'; Reason = $_.Exception.Message }
    } finally {
        [AstrBotCleanupNative]::ClosePinnedProcess($handle)
    }
}

function Stop-VerifiedTargetProcess {
    param(
        [Parameter(Mandatory = $true)][int]$ProcessId,
        [string]$ProcessName,
        [Int64]$ExpectedCreationFileTime,
        [string]$ExecutablePath,
        [string]$CommandLine,
        [string]$installRoot = $script:installRoot,
        [string]$installRootWithSep = $script:installRootWithSep,
        [string[]]$AllowedScriptPaths,
        [int]$ExitWaitTimeoutMs = 5000
    )

    $result = Invoke-StopVerifiedTargetProcess @PSBoundParameters
    return ($null -ne $result -and $result.Outcome -eq 'Stopped')
}

function Invoke-BackendCleanup {
    param([string]$InstallDir, [ref]$ExitCodeOut)

    $setExitCode = { param([int]$Code) if ($null -ne $ExitCodeOut) { $ExitCodeOut.Value = $Code } }

    $effectiveInstallDir = if ($PSBoundParameters.ContainsKey('InstallDir')) {
        $InstallDir
    } else {
        $env:ASTRBOT_CLEANUP_INSTALL_DIR
    }

    if ([string]::IsNullOrWhiteSpace($effectiveInstallDir)) { & $setExitCode 0; return }
    if (-not ('AstrBotCleanupNative' -as [type])) {
        Write-Warning "[astrbot-installer] native Win32 helpers are unavailable; failing closed"
        & $setExitCode 1
        return
    }

    $installRootRaw = ConvertTo-NormalizedPath -PathValue $effectiveInstallDir -AllowRelative
    if ([string]::IsNullOrWhiteSpace($installRootRaw)) {
        Write-Warning "[astrbot-installer] failed to normalize install root: $effectiveInstallDir"
        & $setExitCode 1
        return
    }

    if (-not [AstrBotCleanupNative]::DirectoryExists($installRootRaw)) {
        Write-Output "[astrbot-installer] install root: $installRootRaw"
        & $setExitCode 0
        return
    }

    $canonicalInstallRoot = Resolve-CanonicalPath -PathValue $installRootRaw
    if ([string]::IsNullOrWhiteSpace($canonicalInstallRoot)) {
        Write-Warning "[astrbot-installer] failed to canonicalize install root: $installRootRaw"
        & $setExitCode 1
        return
    }

    $script:installRoot = $canonicalInstallRoot
    $script:installRootWithSep = Get-PathPrefixWithSeparator -NormalizedPath $script:installRoot
    $currentPid = $PID
    $allowedScriptPaths = @(Get-AllowedBackendScriptPaths -installRoot $script:installRoot)
    Write-Output "[astrbot-installer] install root: $script:installRoot"

    $nameFilter = ($targetProcessNames | ForEach-Object { "Name='$_'" }) -join " OR "
    try {
        $candidates = @(Get-CimInstance Win32_Process -Filter $nameFilter -ErrorAction Stop)
    } catch {
        Write-Warning "[astrbot-installer] failed to enumerate running processes: $($_.Exception.Message)"
        & $setExitCode 1
        return
    }

    $hadStopFailure = $false
    foreach ($proc in $candidates) {
        if ($null -eq $proc -or [int]$proc.ProcessId -eq $currentPid) { continue }
        if (-not (Test-IsTargetBackendProcess -ProcessName $proc.Name -ExecutablePath $proc.ExecutablePath `
                -CommandLine $proc.CommandLine -installRoot $script:installRoot -installRootWithSep $script:installRootWithSep `
                -AllowedScriptPaths $allowedScriptPaths)) {
            continue
        }

        Write-Output "[astrbot-installer] matched process: pid=$($proc.ProcessId) name=$($proc.Name) exe=$($proc.ExecutablePath)"
        $stopResult = Invoke-StopVerifiedTargetProcess -ProcessId ([int]$proc.ProcessId) `
            -installRoot $script:installRoot -installRootWithSep $script:installRootWithSep -AllowedScriptPaths $allowedScriptPaths

        if ($null -eq $stopResult -or $stopResult.Outcome -eq 'Failed') {
            $reason = if ($null -ne $stopResult) { $stopResult.Reason } else { 'unknown failure' }
            Write-Output "[astrbot-installer] failed stopping process: pid=$($proc.ProcessId) reason=$reason"
            $hadStopFailure = $true
        } elseif ($stopResult.Outcome -ne 'Stopped') {
            Write-Output "[astrbot-installer] skipped process: pid=$($proc.ProcessId) outcome=$($stopResult.Outcome) reason=$($stopResult.Reason)"
        }
    }

    & $setExitCode $(if ($hadStopFailure) { 1 } else { 0 })
}

if ($MyInvocation.InvocationName -ne '.') {
    $ErrorActionPreference = "SilentlyContinue"
    $cleanupExitCode = 0
    $invokeParams = @{ ExitCodeOut = ([ref]$cleanupExitCode) }
    if ($PSBoundParameters.ContainsKey('InstallDir')) {
        $invokeParams['InstallDir'] = $InstallDir
    }
    Invoke-BackendCleanup @invokeParams
    exit $cleanupExitCode
}
