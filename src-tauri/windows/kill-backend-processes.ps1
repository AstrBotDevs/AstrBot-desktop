param(
    [Parameter(Mandatory = $false)]
    [string]$InstallDir
)

$desktopProcessNames = @(
    "astrbot-desktop-tauri.exe",
    "astrbot.exe"
)
$pythonProcessNames = @(
    "python.exe",
    "pythonw.exe",
    "python3.exe"
)
$targetProcessNames = $pythonProcessNames + $desktopProcessNames

if (-not ('AstrBotCleanupPathNative' -as [type])) {
    try {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class AstrBotCleanupPathNative {
    private const uint FILE_SHARE_READ = 0x00000001;
    private const uint FILE_SHARE_WRITE = 0x00000002;
    private const uint FILE_SHARE_DELETE = 0x00000004;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint VOLUME_NAME_DOS = 0x0;

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(
        string lpFileName,
        uint dwDesiredAccess,
        uint dwShareMode,
        IntPtr lpSecurityAttributes,
        uint dwCreationDisposition,
        uint dwFlagsAndAttributes,
        IntPtr hTemplateFile
    );

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandleW(
        IntPtr hFile,
        StringBuilder lpszFilePath,
        uint cchFilePath,
        uint dwFlags
    );

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CloseHandle(IntPtr hObject);

    public static string GetFinalPathName(string path) {
        if (string.IsNullOrWhiteSpace(path)) {
            return null;
        }

        string openPath = path;
        if (openPath.Length >= 248 && !openPath.StartsWith(@"\\?\", StringComparison.OrdinalIgnoreCase)) {
            if (openPath.StartsWith(@"\\", StringComparison.Ordinal)) {
                openPath = @"\\?\UNC\" + openPath.Substring(2);
            } else {
                openPath = @"\\?\" + openPath;
            }
        }

        IntPtr invalidHandle = new IntPtr(-1);
        IntPtr handle = CreateFileW(
            openPath,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            IntPtr.Zero,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            IntPtr.Zero
        );
        if (handle == IntPtr.Zero || handle == invalidHandle) {
            return null;
        }

        try {
            StringBuilder buffer = new StringBuilder(512);
            uint written = GetFinalPathNameByHandleW(handle, buffer, (uint)buffer.Capacity, VOLUME_NAME_DOS);
            if (written == 0) {
                return null;
            }
            if (written >= (uint)buffer.Capacity) {
                buffer = new StringBuilder((int)written + 1);
                written = GetFinalPathNameByHandleW(handle, buffer, (uint)buffer.Capacity, VOLUME_NAME_DOS);
                if (written == 0 || written >= (uint)buffer.Capacity) {
                    return null;
                }
            }
            return buffer.ToString(0, (int)written);
        } finally {
            CloseHandle(handle);
        }
    }
}
"@ -ErrorAction SilentlyContinue
    } catch {
        # Continue with lexical normalization if Add-Type is unavailable in a restricted host.
    }
}

function Get-CurrentWorkingDirectory {
    try {
        $psLocation = (Get-Location -PSProvider FileSystem -ErrorAction Stop).ProviderPath
        if (-not [string]::IsNullOrWhiteSpace($psLocation)) {
            return $psLocation
        }
    } catch {
    }
    try {
        return [System.IO.Directory]::GetCurrentDirectory()
    } catch {
        return $null
    }
}

function ConvertTo-NormalizedPath {
    param(
        [Parameter(Mandatory = $false)]
        [string]$PathValue,
        [switch]$AllowRelative
    )

    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        return $null
    }

    $candidate = $PathValue.Trim()
    if ($candidate.StartsWith('\\?\UNC\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $candidate = '\\' + $candidate.Substring(8)
    } elseif ($candidate.StartsWith('\\?\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $candidate = $candidate.Substring(4)
    }

    $isAbsolute = $candidate -match '^[a-zA-Z]:[\\/]' -or $candidate.StartsWith('\\')
    if (-not $AllowRelative -and -not $isAbsolute) {
        return $null
    }

    try {
        $pathToResolve = $candidate
        if ($AllowRelative -and -not $isAbsolute -and -not ($candidate -match '^[a-zA-Z]:')) {
            $cwd = Get-CurrentWorkingDirectory
            if (-not [string]::IsNullOrWhiteSpace($cwd)) {
                $pathToResolve = [System.IO.Path]::Combine($cwd, $candidate)
            }
        }
        $fullPath = [System.IO.Path]::GetFullPath($pathToResolve)
        $pathRoot = [System.IO.Path]::GetPathRoot($fullPath)
        # Preserve the trailing separator for drive roots (e.g. C:\) so combining
        # with relative segments never yields a drive-relative path like C:backend.
        if (-not [string]::IsNullOrWhiteSpace($pathRoot) -and $fullPath -ieq $pathRoot) {
            if ($fullPath -match '^[a-zA-Z]:$') {
                return $fullPath + [string][char]92
            }
            return $fullPath
        }
        return $fullPath.TrimEnd([char]92)
    } catch {
        return $null
    }
}

function Get-PathPrefixWithSeparator {
    param(
        [Parameter(Mandatory = $false)]
        [string]$NormalizedPath
    )

    if ([string]::IsNullOrWhiteSpace($NormalizedPath)) {
        return $null
    }

    if ($NormalizedPath.EndsWith([string][char]92)) {
        return $NormalizedPath
    }

    return $NormalizedPath + [string][char]92
}

function Resolve-CanonicalPath {
    param(
        [Parameter(Mandatory = $false)]
        [string]$PathValue
    )

    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        return $null
    }

    $normalized = ConvertTo-NormalizedPath -PathValue $PathValue
    if ([string]::IsNullOrWhiteSpace($normalized)) {
        return $null
    }

    if ('AstrBotCleanupPathNative' -as [type]) {
        try {
            $finalPath = [AstrBotCleanupPathNative]::GetFinalPathName($normalized)
            if (-not [string]::IsNullOrWhiteSpace($finalPath)) {
                return (ConvertTo-NormalizedPath -PathValue $finalPath)
            }
        } catch {
            return $null
        }
    }

    return $null
}

function Resolve-CanonicalPathOrFallback {
    param(
        [Parameter(Mandatory = $false)]
        [string]$PathValue
    )

    $normalized = ConvertTo-NormalizedPath -PathValue $PathValue
    if ([string]::IsNullOrWhiteSpace($normalized)) {
        return $null
    }

    $canonical = Resolve-CanonicalPath -PathValue $normalized
    if (-not [string]::IsNullOrWhiteSpace($canonical)) {
        return $canonical
    }

    return $normalized
}

function Test-IsUnderInstallRoot {
    param(
        [Parameter(Mandatory = $false)]
        [string]$PathValue,
        [Parameter(Mandatory = $false)]
        [string]$installRoot = $script:installRoot,
        [Parameter(Mandatory = $false)]
        [string]$installRootWithSep = $script:installRootWithSep
    )

    if ([string]::IsNullOrWhiteSpace($PathValue) -or [string]::IsNullOrWhiteSpace($installRoot)) {
        return $false
    }

    $normalized = ConvertTo-NormalizedPath -PathValue $PathValue
    if ([string]::IsNullOrWhiteSpace($normalized)) {
        return $false
    }

    $normalizedInstallRoot = ConvertTo-NormalizedPath -PathValue $installRoot
    if (-not [string]::IsNullOrWhiteSpace($normalizedInstallRoot)) {
        $installRoot = $normalizedInstallRoot
    }
    if ([string]::IsNullOrWhiteSpace($installRootWithSep) -or ($installRoot.EndsWith([string][char]92) -and $installRootWithSep.EndsWith("\\"))) {
        $installRootWithSep = Get-PathPrefixWithSeparator -NormalizedPath $installRoot
    }

    return $normalized -ieq $installRoot -or $normalized.StartsWith($installRootWithSep, [System.StringComparison]::OrdinalIgnoreCase)
}

function Split-CommandLineArguments {
    param(
        [Parameter(Mandatory = $false)]
        [string]$CommandLine
    )

    if ([string]::IsNullOrWhiteSpace($CommandLine)) {
        return @()
    }

    $arguments = New-Object System.Collections.Generic.List[string]
    $current = New-Object System.Text.StringBuilder
    $inQuotes = $false
    $hasToken = $false
    $length = $CommandLine.Length

    for ($i = 0; $i -lt $length; $i++) {
        $ch = $CommandLine[$i]

        if ($ch -eq '\') {
            $backslashCount = 0
            while ($i -lt $length -and $CommandLine[$i] -eq '\') {
                $backslashCount++
                $i++
            }

            if ($i -lt $length -and $CommandLine[$i] -eq '"') {
                if ($backslashCount -ge 2) {
                    [void]$current.Append('\', [int][Math]::Floor($backslashCount / 2))
                }
                if (($backslashCount % 2) -eq 1) {
                    [void]$current.Append('"')
                    $hasToken = $true
                } else {
                    $inQuotes = -not $inQuotes
                    $hasToken = $true
                }
            } else {
                [void]$current.Append('\', $backslashCount)
                $hasToken = $true
                $i--
            }
            continue
        }

        if ($ch -eq '"') {
            $inQuotes = -not $inQuotes
            $hasToken = $true
            continue
        }

        if (-not $inQuotes -and [char]::IsWhiteSpace($ch)) {
            if ($hasToken) {
                $arguments.Add($current.ToString())
                [void]$current.Clear()
                $hasToken = $false
            }
            continue
        }

        [void]$current.Append($ch)
        $hasToken = $true
    }

    if ($hasToken) {
        $arguments.Add($current.ToString())
    }

    return $arguments.ToArray()
}

function Split-ShlexArguments {
    param(
        [Parameter(Mandatory = $false)]
        [string]$CommandLine
    )

    # Mirror Rust `shlex::split` (POSIX shell lexing) used by `launch_plan::resolve_custom_launch`
    # when parsing ASTRBOT_BACKEND_CMD so single-quoted paths with spaces, double-quoted escapes,
    # and unquoted backslash escapes tokenize identically to the desktop launcher.
    if ([string]::IsNullOrWhiteSpace($CommandLine)) {
        return @()
    }

    $arguments = New-Object System.Collections.Generic.List[string]
    $current = New-Object System.Text.StringBuilder
    $hasToken = $false
    $inSingleQuotes = $false
    $inDoubleQuotes = $false
    $length = $CommandLine.Length

    for ($i = 0; $i -lt $length; $i++) {
        $ch = $CommandLine[$i]

        if ($inSingleQuotes) {
            if ($ch -eq "'") {
                $inSingleQuotes = $false
            } else {
                [void]$current.Append($ch)
            }
            $hasToken = $true
            continue
        }

        if ($inDoubleQuotes) {
            if ($ch -eq '"') {
                $inDoubleQuotes = $false
                $hasToken = $true
                continue
            }
            if ($ch -eq '\') {
                if (($i + 1) -ge $length) {
                    return @()
                }
                $next = $CommandLine[$i + 1]
                if ($next -eq '"' -or $next -eq '\' -or $next -eq '$' -or $next -eq '`') {
                    [void]$current.Append($next)
                    $i++
                    $hasToken = $true
                    continue
                }
                if ($next -eq "`n") {
                    $i++
                    continue
                }
                if ($next -eq "`r" -and ($i + 2) -lt $length -and $CommandLine[$i + 2] -eq "`n") {
                    $i += 2
                    continue
                }
                [void]$current.Append('\')
                $hasToken = $true
                continue
            }
            [void]$current.Append($ch)
            $hasToken = $true
            continue
        }

        if ($ch -eq ' ' -or $ch -eq "`t" -or $ch -eq "`n" -or $ch -eq "`r") {
            if ($hasToken) {
                $arguments.Add($current.ToString())
                [void]$current.Clear()
                $hasToken = $false
            }
            continue
        }

        if ($ch -eq '#' -and -not $hasToken) {
            while ($i -lt $length -and $CommandLine[$i] -ne "`n") {
                $i++
            }
            continue
        }

        if ($ch -eq "'") {
            $inSingleQuotes = $true
            $hasToken = $true
            continue
        }

        if ($ch -eq '"') {
            $inDoubleQuotes = $true
            $hasToken = $true
            continue
        }

        if ($ch -eq '\') {
            if (($i + 1) -ge $length) {
                return @()
            }
            $next = $CommandLine[$i + 1]
            if ($next -eq "`n") {
                $i++
                continue
            }
            if ($next -eq "`r" -and ($i + 2) -lt $length -and $CommandLine[$i + 2] -eq "`n") {
                $i += 2
                continue
            }
            [void]$current.Append($next)
            $i++
            $hasToken = $true
            continue
        }

        [void]$current.Append($ch)
        $hasToken = $true
    }

    if ($inSingleQuotes -or $inDoubleQuotes) {
        return @()
    }

    if ($hasToken) {
        $arguments.Add($current.ToString())
    }

    return $arguments.ToArray()
}

function Get-PythonScriptPath {
    param(
        [Parameter(Mandatory = $false)]
        [string[]]$Arguments
    )

    if ($null -eq $Arguments -or $Arguments.Count -lt 2) {
        return $null
    }

    for ($i = 1; $i -lt $Arguments.Count; $i++) {
        $token = $Arguments[$i]
        if ([string]::IsNullOrEmpty($token)) {
            continue
        }

        if ($token -eq '--') {
            if (($i + 1) -lt $Arguments.Count -and $Arguments[$i + 1] -ne '-') {
                return $Arguments[$i + 1]
            }
            return $null
        }

        if ($token -eq '-') {
            return $null
        }

        if ($token.StartsWith('-')) {
            if ($token -cmatch '^-[bBdEiIOPqsSuvx]*[cm]' -or $token -in @('-V', '-h', '--help', '--version', '--help-env', '--help-xoptions', '--help-all')) {
                return $null
            }
            if ($token -cmatch '^-[bBdEiIOPqsSuvx]*[WX]$' -or $token -eq '--check-hash-based-pycs') {
                $i++
            }
            continue
        }

        return $token
    }

    return $null
}

function Test-IsPythonCommandName {
    param(
        [Parameter(Mandatory = $false)]
        [string]$ExecutableToken
    )

    if ([string]::IsNullOrWhiteSpace($ExecutableToken)) {
        return $false
    }

    $trimmed = $ExecutableToken.Trim()
    try {
        $leaf = [System.IO.Path]::GetFileName($trimmed).ToLowerInvariant()
    } catch {
        return $false
    }

    return $leaf -in @("python", "python.exe", "pythonw", "pythonw.exe", "python3", "python3.exe", "py", "py.exe")
}

function Get-BackendCommandLaunchInfo {
    param(
        [Parameter(Mandatory = $false)]
        [string[]]$Arguments,
        [Parameter(Mandatory = $false)]
        [int]$Depth = 0
    )

    if ($Depth -ge 4 -or $null -eq $Arguments -or $Arguments.Count -eq 0) {
        return $null
    }

    $exeToken = $Arguments[0]
    if ([string]::IsNullOrWhiteSpace($exeToken)) {
        return $null
    }

    if (Test-IsPythonCommandName -ExecutableToken $exeToken) {
        $scriptPath = Get-PythonScriptPath -Arguments $Arguments
        if ([string]::IsNullOrWhiteSpace($scriptPath)) {
            return $null
        }
        return [pscustomobject]@{
            ScriptPath = $scriptPath
            WorkingDirectoryOverride = $null
        }
    }

    try {
        $leaf = [System.IO.Path]::GetFileName($exeToken.Trim()).ToLowerInvariant()
    } catch {
        return $null
    }

    # Unwrap Windows cmd.exe /c or /k command wrappers.
    if ($leaf -in @("cmd", "cmd.exe")) {
        for ($i = 1; $i -lt $Arguments.Count; $i++) {
            $token = $Arguments[$i]
            if ($token -ieq '/c' -or $token -ieq '/k') {
                if (($i + 1) -ge $Arguments.Count) {
                    return $null
                }
                $remaining = @($Arguments[($i + 1)..($Arguments.Count - 1)])
                if ($remaining.Count -eq 1 -and ($remaining[0] -match '[\s"]')) {
                    $remaining = @(Split-CommandLineArguments -CommandLine $remaining[0])
                }
                return (Get-BackendCommandLaunchInfo -Arguments $remaining -Depth ($Depth + 1))
            }
            if ($token.StartsWith('/')) {
                continue
            }
            break
        }
        return $null
    }

    # Unwrap supported Python environment runner commands (e.g. uv/poetry/pipenv/pdm/conda/hatch/rye run ...).
    $runnerNames = @(
        "uv", "uv.exe",
        "poetry", "poetry.exe",
        "pipenv", "pipenv.exe",
        "pdm", "pdm.exe",
        "conda", "conda.exe",
        "hatch", "hatch.exe",
        "rye", "rye.exe"
    )
    if ($leaf -notin $runnerNames) {
        return $null
    }

    $workingDirOverride = $null
    $cwdValueFlags = @("--directory", "-C", "--cwd")
    $runnerValueFlags = @(
        "--directory", "-C", "--cwd",
        "--project", "--python", "-p", "-n", "--name", "--prefix",
        "--with", "--with-editable", "--with-requirements", "--env-file",
        "--extra", "--group", "--only-group", "--no-group",
        "--index", "--default-index", "--index-url", "--extra-index-url",
        "--find-links", "--cache-dir", "--config-file",
        "-e", "--env", "-G"
    )

    $runIndex = -1
    for ($i = 1; $i -lt $Arguments.Count; $i++) {
        $token = $Arguments[$i]
        if ([string]::IsNullOrEmpty($token)) {
            continue
        }
        if ($token -ieq "run") {
            $runIndex = $i
            break
        }
        if ($token.StartsWith('-')) {
            if ($token -match '^(--directory|-C|--cwd)=(.+)$') {
                $workingDirOverride = $Matches[2]
                continue
            }
            if ($token -in $cwdValueFlags) {
                if (($i + 1) -lt $Arguments.Count) {
                    $workingDirOverride = $Arguments[$i + 1]
                    $i++
                }
                continue
            }
            if ($token -in $runnerValueFlags -and ($i + 1) -lt $Arguments.Count) {
                $i++
            }
            continue
        }
        # Another subcommand besides `run` (e.g. `uv sync`) does not launch the backend script.
        return $null
    }

    if ($runIndex -lt 0 -or ($runIndex + 1) -ge $Arguments.Count) {
        return $null
    }

    $innerIndex = -1
    for ($i = $runIndex + 1; $i -lt $Arguments.Count; $i++) {
        $token = $Arguments[$i]
        if ([string]::IsNullOrEmpty($token)) {
            continue
        }
        if ($token -eq '--') {
            if (($i + 1) -lt $Arguments.Count) {
                $innerIndex = $i + 1
            }
            break
        }
        if ($token.StartsWith('-')) {
            if ($token -eq '-m' -or $token -eq '--module' -or $token -like '--module=*') {
                return $null
            }
            if ($token -match '^(--directory|-C|--cwd)=(.+)$') {
                $workingDirOverride = $Matches[2]
                continue
            }
            if ($token -in $cwdValueFlags) {
                if (($i + 1) -lt $Arguments.Count) {
                    $workingDirOverride = $Arguments[$i + 1]
                    $i++
                }
                continue
            }
            if ($token -in $runnerValueFlags -and ($i + 1) -lt $Arguments.Count) {
                $i++
            }
            continue
        }
        $innerIndex = $i
        break
    }

    if ($innerIndex -lt 0 -or $innerIndex -ge $Arguments.Count) {
        return $null
    }

    $innerArgs = @($Arguments[$innerIndex..($Arguments.Count - 1)])
    if (Test-IsPythonCommandName -ExecutableToken $innerArgs[0]) {
        $nested = Get-BackendCommandLaunchInfo -Arguments $innerArgs -Depth ($Depth + 1)
        if ($null -eq $nested) {
            return $null
        }
        return [pscustomobject]@{
            ScriptPath = $nested.ScriptPath
            WorkingDirectoryOverride = if (-not [string]::IsNullOrWhiteSpace($nested.WorkingDirectoryOverride)) {
                $nested.WorkingDirectoryOverride
            } else {
                $workingDirOverride
            }
        }
    }

    # Runners such as `uv run main.py` execute a Python script target directly.
    if ($innerArgs[0] -match '\.(py|pyw)$') {
        return [pscustomobject]@{
            ScriptPath = $innerArgs[0]
            WorkingDirectoryOverride = $workingDirOverride
        }
    }

    return $null
}

function Test-IsAstrBotSourceDir {
    param(
        [Parameter(Mandatory = $false)]
        [string]$CandidateDir
    )

    if ([string]::IsNullOrWhiteSpace($CandidateDir)) {
        return $false
    }

    $mainPy = [System.IO.Path]::Combine($CandidateDir, "main.py")
    $astrbotDir = [System.IO.Path]::Combine($CandidateDir, "astrbot")
    return (Test-Path -LiteralPath $mainPy -PathType Leaf) -and (Test-Path -LiteralPath $astrbotDir -PathType Container)
}

function Resolve-EffectiveBackendCwd {
    param(
        [Parameter(Mandatory = $false)]
        [string]$installRoot = $script:installRoot,
        [Parameter(Mandatory = $false)]
        [string]$BackendCwd = $env:ASTRBOT_BACKEND_CWD,
        [Parameter(Mandatory = $false)]
        [string]$SourceDir = $env:ASTRBOT_SOURCE_DIR,
        [Parameter(Mandatory = $false)]
        [string]$WorkingDirectoryOverride
    )

    $baseCwd = $null
    if (-not [string]::IsNullOrWhiteSpace($BackendCwd)) {
        # Match Rust Command::current_dir, which accepts both absolute and relative ASTRBOT_BACKEND_CWD.
        $resolvedCwd = ConvertTo-NormalizedPath -PathValue $BackendCwd -AllowRelative
        if (-not [string]::IsNullOrWhiteSpace($resolvedCwd)) {
            $baseCwd = Resolve-CanonicalPathOrFallback -PathValue $resolvedCwd
        }
    }

    if ([string]::IsNullOrWhiteSpace($baseCwd) -and -not [string]::IsNullOrWhiteSpace($SourceDir)) {
        $resolvedSource = ConvertTo-NormalizedPath -PathValue $SourceDir -AllowRelative
        if (-not [string]::IsNullOrWhiteSpace($resolvedSource) -and (Test-IsAstrBotSourceDir -CandidateDir $resolvedSource)) {
            $baseCwd = Resolve-CanonicalPathOrFallback -PathValue $resolvedSource
        }
    }

    if ([string]::IsNullOrWhiteSpace($baseCwd)) {
        $probeRoots = New-Object System.Collections.Generic.List[string]
        try {
            $currentDir = ConvertTo-NormalizedPath -PathValue (Get-CurrentWorkingDirectory)
            if (-not [string]::IsNullOrWhiteSpace($currentDir)) {
                $probeRoots.Add($currentDir)
            }
        } catch {
        }
        $normalizedInstall = ConvertTo-NormalizedPath -PathValue $installRoot
        if (-not [string]::IsNullOrWhiteSpace($normalizedInstall)) {
            $probeRoots.Add($normalizedInstall)
        }

        foreach ($probeRoot in $probeRoots) {
            foreach ($candidate in @(
                [System.IO.Path]::Combine([System.IO.Path]::Combine($probeRoot, "vendor"), "AstrBot"),
                [System.IO.Path]::Combine($probeRoot, "AstrBot"),
                $probeRoot
            )) {
                if (Test-IsAstrBotSourceDir -CandidateDir $candidate) {
                    $baseCwd = Resolve-CanonicalPathOrFallback -PathValue $candidate
                    break
                }
            }
            if (-not [string]::IsNullOrWhiteSpace($baseCwd)) {
                break
            }
        }

        if ([string]::IsNullOrWhiteSpace($baseCwd) -and $probeRoots.Count -gt 0) {
            $baseCwd = Resolve-CanonicalPathOrFallback -PathValue $probeRoots[0]
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($WorkingDirectoryOverride)) {
        $absoluteOverride = ConvertTo-NormalizedPath -PathValue $WorkingDirectoryOverride
        if (-not [string]::IsNullOrWhiteSpace($absoluteOverride)) {
            return (Resolve-CanonicalPathOrFallback -PathValue $absoluteOverride)
        }
        if (-not [string]::IsNullOrWhiteSpace($baseCwd)) {
            try {
                $combinedOverride = ConvertTo-NormalizedPath -PathValue ([System.IO.Path]::Combine($baseCwd, $WorkingDirectoryOverride))
                if (-not [string]::IsNullOrWhiteSpace($combinedOverride)) {
                    return (Resolve-CanonicalPathOrFallback -PathValue $combinedOverride)
                }
            } catch {
            }
        }
    }

    return $baseCwd
}

function Resolve-RelativePathUnderRoot {
    param(
        [Parameter(Mandatory = $false)]
        [string]$BaseDir,
        [Parameter(Mandatory = $false)]
        [string]$RelativePath
    )

    if ([string]::IsNullOrWhiteSpace($BaseDir) -or [string]::IsNullOrWhiteSpace($RelativePath)) {
        return $null
    }

    $trimmed = $RelativePath.Trim()
    if ([System.IO.Path]::IsPathRooted($trimmed) -or $trimmed -match '^[a-zA-Z]:') {
        return $null
    }

    $segments = @($trimmed -split '[\\/]')
    if ($segments.Count -eq 0) {
        return $null
    }

    foreach ($segment in $segments) {
        if ([string]::IsNullOrEmpty($segment) -or $segment -eq '.' -or $segment -eq '..') {
            return $null
        }
    }

    $normalizedBase = ConvertTo-NormalizedPath -PathValue $BaseDir
    if ([string]::IsNullOrWhiteSpace($normalizedBase)) {
        return $null
    }

    $combined = [System.IO.Path]::Combine($normalizedBase, ($segments -join [string][char]92))
    $normalized = ConvertTo-NormalizedPath -PathValue $combined
    if ([string]::IsNullOrWhiteSpace($normalized)) {
        return $null
    }

    $baseSep = Get-PathPrefixWithSeparator -NormalizedPath $normalizedBase
    if (-not (Test-IsUnderInstallRoot -PathValue $normalized -installRoot $normalizedBase -installRootWithSep $baseSep)) {
        return $null
    }

    # Mirror packaged launch canonicalization: when the file exists on disk, resolve
    # symlinks/junctions and ensure the canonical target remains within the canonical base dir.
    if (Test-Path -LiteralPath $normalized) {
        $canonicalBase = Resolve-CanonicalPath -PathValue $normalizedBase
        $canonicalTarget = Resolve-CanonicalPath -PathValue $normalized
        if (-not [string]::IsNullOrWhiteSpace($canonicalBase) -and -not [string]::IsNullOrWhiteSpace($canonicalTarget)) {
            $canonicalBaseSep = Get-PathPrefixWithSeparator -NormalizedPath $canonicalBase
            if (-not (Test-IsUnderInstallRoot -PathValue $canonicalTarget -installRoot $canonicalBase -installRootWithSep $canonicalBaseSep)) {
                return $null
            }
            return $canonicalTarget
        }
    }

    return $normalized
}

function Get-AllowedBackendScriptPaths {
    param(
        [Parameter(Mandatory = $false)]
        [string]$installRoot = $script:installRoot,
        [Parameter(Mandatory = $false)]
        [string]$BackendCmd = $env:ASTRBOT_BACKEND_CMD,
        [Parameter(Mandatory = $false)]
        [string]$BackendCwd = $env:ASTRBOT_BACKEND_CWD,
        [Parameter(Mandatory = $false)]
        [string]$SourceDir = $env:ASTRBOT_SOURCE_DIR
    )

    if ([string]::IsNullOrWhiteSpace($installRoot)) {
        return @()
    }

    $normalizedRoot = ConvertTo-NormalizedPath -PathValue $installRoot
    if ([string]::IsNullOrWhiteSpace($normalizedRoot)) {
        return @()
    }

    $allowed = New-Object System.Collections.Generic.List[string]
    $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)

    $addAllowed = {
        param([string]$CandidatePath)
        if (-not [string]::IsNullOrWhiteSpace($CandidatePath) -and $seen.Add($CandidatePath)) {
            $allowed.Add($CandidatePath)
        }
    }

    $backendDirs = @(
        [System.IO.Path]::Combine($normalizedRoot, "backend"),
        [System.IO.Path]::Combine([System.IO.Path]::Combine([System.IO.Path]::Combine($normalizedRoot, "_up_"), "resources"), "backend")
    )

    foreach ($backendDir in $backendDirs) {
        $defaultEntry = Resolve-RelativePathUnderRoot -BaseDir $backendDir -RelativePath "launch_backend.py"
        & $addAllowed $defaultEntry

        $manifestPath = [System.IO.Path]::Combine($backendDir, "runtime-manifest.json")
        if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
            try {
                $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
                if ($null -ne $manifest -and ($manifest.PSObject.Properties.Name -contains 'entrypoint') -and ($manifest.entrypoint -is [string])) {
                    $manifestEntry = Resolve-RelativePathUnderRoot -BaseDir $backendDir -RelativePath $manifest.entrypoint
                    & $addAllowed $manifestEntry
                }
            } catch {
                # Ignore unreadable or malformed runtime-manifest.json and fall back to default packaged paths.
            }
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($BackendCmd)) {
        $cmdArgs = @(Split-ShlexArguments -CommandLine $BackendCmd)
        $launchInfo = Get-BackendCommandLaunchInfo -Arguments $cmdArgs
        if ($null -ne $launchInfo -and -not [string]::IsNullOrWhiteSpace($launchInfo.ScriptPath)) {
            $cmdScript = $launchInfo.ScriptPath
            $resolvedCmdScript = ConvertTo-NormalizedPath -PathValue $cmdScript
            if ([string]::IsNullOrWhiteSpace($resolvedCmdScript)) {
                $relativeBase = Resolve-EffectiveBackendCwd `
                    -installRoot $normalizedRoot `
                    -BackendCwd $BackendCwd `
                    -SourceDir $SourceDir `
                    -WorkingDirectoryOverride $launchInfo.WorkingDirectoryOverride
                if (-not [string]::IsNullOrWhiteSpace($relativeBase)) {
                    try {
                        $resolvedCmdScript = ConvertTo-NormalizedPath -PathValue ([System.IO.Path]::Combine($relativeBase, $cmdScript))
                    } catch {
                        $resolvedCmdScript = $null
                    }
                }
            }
            if (-not [string]::IsNullOrWhiteSpace($resolvedCmdScript)) {
                $resolvedCmdScript = Resolve-CanonicalPathOrFallback -PathValue $resolvedCmdScript
                & $addAllowed $resolvedCmdScript
            }
        }
    }

    return $allowed.ToArray()
}

function Test-IsTargetBackendProcess {
    param(
        [Parameter(Mandatory = $false)]
        [string]$ProcessName,
        [Parameter(Mandatory = $false)]
        [string]$ExecutablePath,
        [Parameter(Mandatory = $false)]
        [string]$CommandLine,
        [Parameter(Mandatory = $false)]
        [string]$installRoot = $script:installRoot,
        [Parameter(Mandatory = $false)]
        [string]$installRootWithSep = $script:installRootWithSep,
        [Parameter(Mandatory = $false)]
        [string[]]$AllowedScriptPaths,
        [Parameter(Mandatory = $false)]
        [string]$BackendCmd = $env:ASTRBOT_BACKEND_CMD,
        [Parameter(Mandatory = $false)]
        [string]$BackendCwd = $env:ASTRBOT_BACKEND_CWD,
        [Parameter(Mandatory = $false)]
        [string]$SourceDir = $env:ASTRBOT_SOURCE_DIR,
        [Parameter(Mandatory = $false)]
        [string]$EffectiveBackendCwd
    )

    if ([string]::IsNullOrWhiteSpace($ProcessName) -or [string]::IsNullOrWhiteSpace($installRoot)) {
        return $false
    }

    $lowerName = $ProcessName.ToLowerInvariant()
    $isDesktopShell = $desktopProcessNames -contains $lowerName
    $isPython = $pythonProcessNames -contains $lowerName
    if (-not $isDesktopShell -and -not $isPython) {
        return $false
    }

    $argsList = @(Split-CommandLineArguments -CommandLine $CommandLine)
    $commandExePath = if ($argsList.Count -gt 0) { $argsList[0] } else { $null }

    # When ExecutablePath is reported by the OS, strictly require it to be under
    # the install root; only fall back to argv[0] when ExecutablePath is absent.
    $effectiveExePath = if (-not [string]::IsNullOrWhiteSpace($ExecutablePath)) {
        $ExecutablePath
    } else {
        $commandExePath
    }
    if (-not (Test-IsUnderInstallRoot -PathValue $effectiveExePath -installRoot $installRoot -installRootWithSep $installRootWithSep)) {
        return $false
    }

    if ($isDesktopShell) {
        return $true
    }

    # For python.exe / pythonw.exe / python3.exe, strictly require the launched script
    # to match a configured packaged/managed backend entrypoint path (default
    # launch_backend.py under direct or updater-staging backend dirs,
    # runtime-manifest.json entrypoint, or ASTRBOT_BACKEND_CMD script) so unrelated
    # helpers or same-named scripts are never killed.
    $scriptPath = Get-PythonScriptPath -Arguments $argsList
    if ([string]::IsNullOrWhiteSpace($scriptPath)) {
        return $false
    }

    $normalizedScript = ConvertTo-NormalizedPath -PathValue $scriptPath
    if ([string]::IsNullOrWhiteSpace($normalizedScript)) {
        $relativeBase = $null
        if (-not [string]::IsNullOrWhiteSpace($EffectiveBackendCwd)) {
            $relativeBase = Resolve-CanonicalPathOrFallback -PathValue (ConvertTo-NormalizedPath -PathValue $EffectiveBackendCwd -AllowRelative)
        } elseif (-not [string]::IsNullOrWhiteSpace($BackendCmd) -or -not [string]::IsNullOrWhiteSpace($BackendCwd)) {
            $workingDirOverride = $null
            if (-not [string]::IsNullOrWhiteSpace($BackendCmd)) {
                $launchInfo = Get-BackendCommandLaunchInfo -Arguments @(Split-ShlexArguments -CommandLine $BackendCmd)
                if ($null -ne $launchInfo) {
                    $workingDirOverride = $launchInfo.WorkingDirectoryOverride
                }
            }
            $relativeBase = Resolve-EffectiveBackendCwd `
                -installRoot $installRoot `
                -BackendCwd $BackendCwd `
                -SourceDir $SourceDir `
                -WorkingDirectoryOverride $workingDirOverride
        }

        if (-not [string]::IsNullOrWhiteSpace($relativeBase)) {
            try {
                $normalizedScript = ConvertTo-NormalizedPath -PathValue ([System.IO.Path]::Combine($relativeBase, $scriptPath))
            } catch {
                $normalizedScript = $null
            }
        }
    }

    if ([string]::IsNullOrWhiteSpace($normalizedScript)) {
        return $false
    }

    $canonicalScript = Resolve-CanonicalPathOrFallback -PathValue $normalizedScript

    if ($null -eq $AllowedScriptPaths) {
        $AllowedScriptPaths = @(Get-AllowedBackendScriptPaths -installRoot $installRoot -BackendCmd $BackendCmd -BackendCwd $BackendCwd -SourceDir $SourceDir)
    }

    foreach ($allowedPath in $AllowedScriptPaths) {
        if (-not [string]::IsNullOrWhiteSpace($allowedPath) -and ($normalizedScript -ieq $allowedPath -or $canonicalScript -ieq $allowedPath)) {
            return $true
        }
    }

    return $false
}

function Test-ProcessIdentityMatches {
    param(
        [Parameter(Mandatory = $true)]
        [int]$ExpectedProcessId,
        [Parameter(Mandatory = $false)]
        [string]$ExpectedName,
        [Parameter(Mandatory = $false)]
        $ExpectedCreationDate,
        [Parameter(Mandatory = $false)]
        [string]$ExpectedExecutablePath,
        [Parameter(Mandatory = $false)]
        [string]$ExpectedCommandLine,
        [Parameter(Mandatory = $false)]
        $CurrentProcess
    )

    if ($null -eq $CurrentProcess -or [int]$CurrentProcess.ProcessId -ne $ExpectedProcessId) {
        return $false
    }

    if ([string]::IsNullOrWhiteSpace($ExpectedName) -or ($CurrentProcess.Name -ine $ExpectedName)) {
        return $false
    }

    if ($null -eq $ExpectedCreationDate -or $null -eq $CurrentProcess.CreationDate) {
        return $false
    }

    try {
        # Require exact UTC creation ticks so fast PID reuse cannot pass verification.
        $expectedUtcTicks = ([datetime]$ExpectedCreationDate).ToUniversalTime().Ticks
        $currentUtcTicks = ([datetime]$CurrentProcess.CreationDate).ToUniversalTime().Ticks
        if ($currentUtcTicks -ne $expectedUtcTicks) {
            return $false
        }
    } catch {
        return $false
    }

    $hasExpectedExe = -not [string]::IsNullOrWhiteSpace($ExpectedExecutablePath)
    $hasCurrentExe = -not [string]::IsNullOrWhiteSpace($CurrentProcess.ExecutablePath)
    if ($hasExpectedExe -ne $hasCurrentExe) {
        return $false
    }
    if ($hasExpectedExe) {
        $normExpectedExe = ConvertTo-NormalizedPath -PathValue $ExpectedExecutablePath
        $normCurrentExe = ConvertTo-NormalizedPath -PathValue $CurrentProcess.ExecutablePath
        if ([string]::IsNullOrWhiteSpace($normExpectedExe) -or $normExpectedExe -ine $normCurrentExe) {
            return $false
        }
    }

    $expectedCmd = if ($null -ne $ExpectedCommandLine) { $ExpectedCommandLine } else { "" }
    $currentCmd = if ($null -ne $CurrentProcess.CommandLine) { $CurrentProcess.CommandLine } else { "" }
    return $expectedCmd -ieq $currentCmd
}

function Stop-VerifiedTargetProcess {
    param(
        [Parameter(Mandatory = $true)]
        [int]$ProcessId,
        [Parameter(Mandatory = $false)]
        [string]$ProcessName,
        [Parameter(Mandatory = $false)]
        $CreationDate,
        [Parameter(Mandatory = $false)]
        [string]$ExecutablePath,
        [Parameter(Mandatory = $false)]
        [string]$CommandLine,
        [Parameter(Mandatory = $false)]
        [string]$installRoot = $script:installRoot,
        [Parameter(Mandatory = $false)]
        [string]$installRootWithSep = $script:installRootWithSep,
        [Parameter(Mandatory = $false)]
        [string[]]$AllowedScriptPaths,
        [Parameter(Mandatory = $false)]
        [string]$BackendCmd = $env:ASTRBOT_BACKEND_CMD,
        [Parameter(Mandatory = $false)]
        [string]$BackendCwd = $env:ASTRBOT_BACKEND_CWD,
        [Parameter(Mandatory = $false)]
        [string]$SourceDir = $env:ASTRBOT_SOURCE_DIR,
        [Parameter(Mandatory = $false)]
        [string]$EffectiveBackendCwd,
        [Parameter(Mandatory = $false)]
        [int]$ExitWaitTimeoutMs = 5000
    )

    if ($null -eq $CreationDate) {
        return $false
    }

    $liveProc = $null
    try {
        $liveProc = [System.Diagnostics.Process]::GetProcessById($ProcessId)
    } catch {
        return $false
    }

    try {
        # Open the native process handle before identity checks so the PID cannot be
        # recycled before Kill(), and Kill() operates on the verified OS process object.
        try {
            $null = $liveProc.Handle
        } catch {
            # Continue with StartTime + CIM identity verification if full handle access is unavailable.
        }

        if ($liveProc.HasExited) {
            return $false
        }

        try {
            # CIM CreationDate truncates kernel FILETIME to 1 microsecond (10 ticks);
            # allow only sub-microsecond rounding difference against Process.StartTime.
            $expectedUtcTicks = ([datetime]$CreationDate).ToUniversalTime().Ticks
            $liveStartUtcTicks = $liveProc.StartTime.ToUniversalTime().Ticks
            if ([Math]::Abs($liveStartUtcTicks - $expectedUtcTicks) -gt 10) {
                return $false
            }
        } catch {
            return $false
        }

        $liveCim = Get-CimInstance Win32_Process -Filter "ProcessId = $ProcessId" -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not (Test-ProcessIdentityMatches `
                -ExpectedProcessId $ProcessId `
                -ExpectedName $ProcessName `
                -ExpectedCreationDate $CreationDate `
                -ExpectedExecutablePath $ExecutablePath `
                -ExpectedCommandLine $CommandLine `
                -CurrentProcess $liveCim)) {
            return $false
        }

        if (-not (Test-IsTargetBackendProcess `
                -ProcessName $liveCim.Name `
                -ExecutablePath $liveCim.ExecutablePath `
                -CommandLine $liveCim.CommandLine `
                -installRoot $installRoot `
                -installRootWithSep $installRootWithSep `
                -AllowedScriptPaths $AllowedScriptPaths `
                -BackendCmd $BackendCmd `
                -BackendCwd $BackendCwd `
                -SourceDir $SourceDir `
                -EffectiveBackendCwd $EffectiveBackendCwd)) {
            return $false
        }

        if ($liveProc.HasExited) {
            return $false
        }

        Write-Information "[astrbot-installer] stopping process: pid=$ProcessId" -InformationAction Continue
        try {
            $liveProc.Kill()
        } catch {
            if (-not $liveProc.HasExited) {
                return $false
            }
        }

        if ($liveProc.WaitForExit($ExitWaitTimeoutMs)) {
            return $true
        }

        Write-Warning "[astrbot-installer] timed out waiting for process exit: pid=$ProcessId timeoutMs=$ExitWaitTimeoutMs"
        return $false
    } catch {
        return $false
    } finally {
        if ($null -ne $liveProc) {
            $liveProc.Dispose()
        }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    $ErrorActionPreference = "SilentlyContinue"

    if ([string]::IsNullOrWhiteSpace($InstallDir)) {
        exit 0
    }

    $installRootRaw = ConvertTo-NormalizedPath -PathValue $InstallDir -AllowRelative
    if ([string]::IsNullOrWhiteSpace($installRootRaw)) {
        exit 0
    }

    $script:installRoot = $installRootRaw
    $script:installRootWithSep = Get-PathPrefixWithSeparator -NormalizedPath $script:installRoot
    $currentPid = $PID
    $allowedScriptPaths = @(Get-AllowedBackendScriptPaths -installRoot $script:installRoot)
    Write-Output "[astrbot-installer] install root: $script:installRoot"

    $nameFilter = ($targetProcessNames | ForEach-Object { "Name='$_'" }) -join " OR "

    Get-CimInstance Win32_Process -Filter $nameFilter |
        ForEach-Object {
            if ($_.ProcessId -eq $currentPid) {
                return
            }

            $shouldStop = Test-IsTargetBackendProcess `
                -ProcessName $_.Name `
                -ExecutablePath $_.ExecutablePath `
                -CommandLine $_.CommandLine `
                -installRoot $script:installRoot `
                -installRootWithSep $script:installRootWithSep `
                -AllowedScriptPaths $allowedScriptPaths

            if ($shouldStop) {
                Write-Output "[astrbot-installer] matched process: pid=$($_.ProcessId) name=$($_.Name) exe=$($_.ExecutablePath)"
                $stopped = Stop-VerifiedTargetProcess `
                    -ProcessId $_.ProcessId `
                    -ProcessName $_.Name `
                    -CreationDate $_.CreationDate `
                    -ExecutablePath $_.ExecutablePath `
                    -CommandLine $_.CommandLine `
                    -installRoot $script:installRoot `
                    -installRootWithSep $script:installRootWithSep `
                    -AllowedScriptPaths $allowedScriptPaths
                if (-not $stopped) {
                    Write-Output "[astrbot-installer] skipped or failed stopping process: pid=$($_.ProcessId)"
                }
            }
        }
}
