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
    "pythonw.exe"
)
$targetProcessNames = $pythonProcessNames + $desktopProcessNames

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

    if (-not $AllowRelative) {
        if (-not ($candidate -match '^[a-zA-Z]:[\\/]' -or $candidate.StartsWith('\\'))) {
            return $null
        }
    }

    try {
        return [System.IO.Path]::GetFullPath($candidate).TrimEnd([char]92)
    } catch {
        return $null
    }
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

    $baseSep = $normalizedBase + [string][char]92
    if (-not (Test-IsUnderInstallRoot -PathValue $normalized -installRoot $normalizedBase -installRootWithSep $baseSep)) {
        return $null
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
        [string]$BackendCwd = $env:ASTRBOT_BACKEND_CWD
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
        $defaultEntry = ConvertTo-NormalizedPath -PathValue ([System.IO.Path]::Combine($backendDir, "launch_backend.py"))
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
        $cmdArgs = @(Split-CommandLineArguments -CommandLine $BackendCmd)
        if ($cmdArgs.Count -ge 2 -and (Test-IsPythonCommandName -ExecutableToken $cmdArgs[0])) {
            $cmdScript = Get-PythonScriptPath -Arguments $cmdArgs
            if (-not [string]::IsNullOrWhiteSpace($cmdScript)) {
                $resolvedCmdScript = ConvertTo-NormalizedPath -PathValue $cmdScript
                if ([string]::IsNullOrWhiteSpace($resolvedCmdScript)) {
                    $relativeBase = if (-not [string]::IsNullOrWhiteSpace($BackendCwd)) {
                        ConvertTo-NormalizedPath -PathValue $BackendCwd
                    } else {
                        $normalizedRoot
                    }
                    if (-not [string]::IsNullOrWhiteSpace($relativeBase)) {
                        try {
                            $resolvedCmdScript = ConvertTo-NormalizedPath -PathValue ([System.IO.Path]::Combine($relativeBase, $cmdScript))
                        } catch {
                            $resolvedCmdScript = $null
                        }
                    }
                }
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
        [string[]]$AllowedScriptPaths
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

    # For python.exe / pythonw.exe, strictly require the launched script to match
    # a configured packaged/managed backend entrypoint path (default launch_backend.py
    # under direct or updater-staging backend dirs, runtime-manifest.json entrypoint,
    # or ASTRBOT_BACKEND_CMD script) so unrelated helpers or same-named scripts are
    # never killed.
    $scriptPath = Get-PythonScriptPath -Arguments $argsList
    if ([string]::IsNullOrWhiteSpace($scriptPath)) {
        return $false
    }

    $normalizedScript = ConvertTo-NormalizedPath -PathValue $scriptPath
    if ([string]::IsNullOrWhiteSpace($normalizedScript)) {
        return $false
    }

    if ($null -eq $AllowedScriptPaths) {
        $AllowedScriptPaths = @(Get-AllowedBackendScriptPaths -installRoot $installRoot)
    }

    foreach ($allowedPath in $AllowedScriptPaths) {
        if (-not [string]::IsNullOrWhiteSpace($allowedPath) -and $normalizedScript -ieq $allowedPath) {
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
        $expectedUtc = ([datetime]$ExpectedCreationDate).ToUniversalTime()
        $currentUtc = ([datetime]$CurrentProcess.CreationDate).ToUniversalTime()
        if ([Math]::Abs(($currentUtc - $expectedUtc).TotalMilliseconds) -gt 10) {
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
        [string[]]$AllowedScriptPaths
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
        # Open the native process handle before identity checks so Kill() operates
        # on the verified OS process object rather than reopening by PID.
        try {
            $null = $liveProc.Handle
        } catch {
            # Continue with StartTime + CIM identity verification if full handle access is unavailable.
        }

        if ($liveProc.HasExited) {
            return $false
        }

        try {
            $expectedUtc = ([datetime]$CreationDate).ToUniversalTime()
            $liveStartUtc = $liveProc.StartTime.ToUniversalTime()
            if ([Math]::Abs(($liveStartUtc - $expectedUtc).TotalMilliseconds) -gt 1000) {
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
                -AllowedScriptPaths $AllowedScriptPaths)) {
            return $false
        }

        if ($liveProc.HasExited) {
            return $false
        }

        Write-Output "[astrbot-installer] stopping process: pid=$ProcessId"
        $liveProc.Kill()
        return $true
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
    $script:installRootWithSep = $script:installRoot + [string][char]92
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
                    Write-Output "[astrbot-installer] skipped stopping process after identity recheck: pid=$($_.ProcessId)"
                }
            }
        }
}
