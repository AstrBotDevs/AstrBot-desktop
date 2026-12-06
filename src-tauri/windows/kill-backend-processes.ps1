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
        [string]$installRootWithSep = $script:installRootWithSep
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

    $exeUnderInstallRoot = (Test-IsUnderInstallRoot -PathValue $ExecutablePath -installRoot $installRoot -installRootWithSep $installRootWithSep) -or
        (Test-IsUnderInstallRoot -PathValue $commandExePath -installRoot $installRoot -installRootWithSep $installRootWithSep)
    if (-not $exeUnderInstallRoot) {
        return $false
    }

    if ($isDesktopShell) {
        return $true
    }

    # For python.exe / pythonw.exe, strictly require the launched script to be
    # launch_backend.py under the current install root so pytest, plugin child
    # processes, or unrelated tools using the bundled Python are never killed.
    $scriptPath = Get-PythonScriptPath -Arguments $argsList
    if ([string]::IsNullOrWhiteSpace($scriptPath)) {
        return $false
    }

    $normalizedScript = ConvertTo-NormalizedPath -PathValue $scriptPath
    if ([string]::IsNullOrWhiteSpace($normalizedScript)) {
        return $false
    }

    if (-not (Test-IsUnderInstallRoot -PathValue $normalizedScript -installRoot $installRoot -installRootWithSep $installRootWithSep)) {
        return $false
    }

    return [System.IO.Path]::GetFileName($normalizedScript) -ieq "launch_backend.py"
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
                -installRootWithSep $script:installRootWithSep

            if ($shouldStop) {
                Write-Output "[astrbot-installer] matched process: pid=$($_.ProcessId) name=$($_.Name) exe=$($_.ExecutablePath)"
                Write-Output "[astrbot-installer] stopping process: pid=$($_.ProcessId)"
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            }
        }
}
