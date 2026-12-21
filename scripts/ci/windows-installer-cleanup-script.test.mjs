import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const scriptPath = new URL('../../src-tauri/windows/kill-backend-processes.ps1', import.meta.url);
const scriptFilePath = fileURLToPath(scriptPath);
const hookPath = new URL('../../src-tauri/windows/nsis-installer-hooks.nsh', import.meta.url);

function extractNsisMacroBody(source, macroName) {
  const lines = source.split('\n');
  const startPattern = new RegExp(`^\\s*!macro\\s+${macroName}(?:\\s|$)`, 'i');
  const endPattern = /^\s*!macroend\b/i;
  const startIdx = lines.findIndex((line) => startPattern.test(line));

  assert.notEqual(startIdx, -1, `Expected NSIS macro ${macroName} to exist`);

  const endIdx = lines.findIndex((line, index) => index > startIdx && endPattern.test(line));

  assert.notEqual(endIdx, -1, `Expected end of NSIS macro ${macroName}`);
  return lines.slice(startIdx + 1, endIdx).map((line) => line.trim());
}

function getNsisDefineValue(source, defineName) {
  const targetDefinePattern = new RegExp(`^!define\\s+${defineName}(?:\\s+(.+))?$`, 'i');
  const definePattern = new RegExp(
    `^!define\\s+${defineName}\\s+("([^"\\s]+)"|'([^'\\s]+)'|([^"'\\n\\s]+))$`,
    'i'
  );

  for (const line of source.split('\n')) {
    const trimmedLine = line.trim();
    const targetMatch = trimmedLine.match(targetDefinePattern);

    if (!targetMatch) {
      continue;
    }

    const match = trimmedLine.match(definePattern);

    if (!match) {
      throw new Error(`Expected NSIS define ${defineName} to have a simple literal value`);
    }

    const value = match[2] ?? match[3] ?? match[4];
    if (!value) {
      throw new Error(`Expected NSIS define ${defineName} to have a simple literal value`);
    }
    return value;
  }

  return undefined;
}

test('extractNsisMacroBody tolerates macro keyword casing and macroend comments', () => {
  const source = `!MACRO NSIS_RUN_BACKEND_CLEANUP optional\nStrCpy $1 "foo"\n!MacroEnd ; end`;

  assert.deepEqual(extractNsisMacroBody(source, 'NSIS_RUN_BACKEND_CLEANUP'), ['StrCpy $1 "foo"']);
});

test('getNsisDefineValue fails clearly on unsupported target define syntax', () => {
  assert.throws(
    () =>
      getNsisDefineValue(
        '!define ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT $INSTDIR\\kill-backend-processes.ps1 extra-token',
        'ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT'
      ),
    /simple literal value/
  );
});

test('windows cleanup script emits diagnostic logging for install root and process termination', async () => {
  const source = await readFile(scriptPath, 'utf8');

  assert.match(source, /Write-Output\s+"\[astrbot-installer\]\s+install root:/);
  assert.match(source, /Write-Output\s+"\[astrbot-installer\]\s+matched process:/);
  assert.match(
    source,
    /Write-Information\s+"\[astrbot-installer\]\s+stopping process:.*-InformationAction\s+Continue/
  );
  const stopFnMatch = source.match(
    /function Stop-VerifiedTargetProcess[\s\S]*?(?=\r?\nif \(\$MyInvocation\.InvocationName)/
  );
  assert.ok(stopFnMatch, 'Expected Stop-VerifiedTargetProcess function body');
  assert.doesNotMatch(stopFnMatch[0], /\bWrite-Output\b/);
});

test('windows cleanup script only matches processes under the provided install root', async () => {
  const source = await readFile(scriptPath, 'utf8');

  assert.match(source, /function Test-IsUnderInstallRoot/);
  assert.match(source, /\$normalized -ieq \$installRoot/);
  assert.match(source, /\$normalized\.StartsWith\(\$installRootWithSep/);
});

test('windows cleanup script matches configured backend entrypoints, normalizes extended paths, and revalidates PIDs', async () => {
  const source = await readFile(scriptPath, 'utf8');

  assert.match(source, /function Test-IsTargetBackendProcess/);
  assert.match(source, /function Split-ShlexArguments/);
  assert.match(source, /function Get-PythonScriptPath/);
  assert.match(source, /function Get-BackendCommandLaunchInfo/);
  assert.match(source, /function Get-AllowedBackendScriptPaths/);
  assert.match(source, /function Resolve-EffectiveBackendCwd/);
  assert.match(source, /function Resolve-CanonicalPath/);
  assert.match(source, /function Test-ProcessIdentityMatches/);
  assert.match(source, /function Stop-VerifiedTargetProcess/);
  assert.match(source, /"python3\.exe"/);
  assert.match(
    source,
    /\$candidate\.StartsWith\('\\\\\?\\UNC\\',[\s\S]*?\$candidate\.Substring\(8\)[\s\S]*?\$candidate\.StartsWith\('\\\\\?\\',[\s\S]*?\$candidate\.Substring\(4\)/
  );
  assert.match(source, /\$liveProc\.WaitForExit\(/);
  assert.match(source, /\$currentUtcTicks -ne \$expectedUtcTicks/);
  assert.match(source, /launch_backend\.py/);
  assert.match(source, /runtime-manifest\.json/);
  assert.match(source, /ASTRBOT_BACKEND_CMD/);
});

if (process.platform === 'win32') {
  test('windows cleanup script normalizes extended-length and drive-root paths in PowerShell', () => {
    const escapedScript = scriptFilePath.replace(/'/g, "''");
    const psCommand = `
      . '${escapedScript}'
      $checks = @(
        @{ input = '\\\\?\\D:\\AstrBot\\backend\\launch_backend.py'; expected = 'D:\\AstrBot\\backend\\launch_backend.py' },
        @{ input = '\\\\?\\UNC\\server\\share\\AstrBot\\backend\\launch_backend.py'; expected = '\\\\server\\share\\AstrBot\\backend\\launch_backend.py' },
        @{ input = '\\\\?\\C:\\'; expected = 'C:\\' },
        @{ input = 'C:\\'; expected = 'C:\\' },
        @{ input = 'D:\\AstrBot\\'; expected = 'D:\\AstrBot' }
      )
      foreach ($check in $checks) {
        $actual = ConvertTo-NormalizedPath -PathValue $check.input
        if ($actual -ine $check.expected) {
          throw "ConvertTo-NormalizedPath('$($check.input)'): expected='$($check.expected)' actual='$actual'"
        }
      }
      if ((Get-PathPrefixWithSeparator -NormalizedPath 'C:\\') -ine 'C:\\') {
        throw 'drive root prefix must keep a single trailing separator'
      }
      if ((Get-PathPrefixWithSeparator -NormalizedPath 'D:\\AstrBot') -ine 'D:\\AstrBot\\') {
        throw 'directory prefix must append a trailing separator'
      }
      $driveRootAllowed = @(Get-AllowedBackendScriptPaths -installRoot 'C:\\' -BackendCmd '' -BackendCwd '')
      if ($driveRootAllowed -notcontains 'C:\\backend\\launch_backend.py') {
        throw "drive-root install lost allowed path: $($driveRootAllowed -join ', ')"
      }
      if ($driveRootAllowed -notcontains 'C:\\_up_\\resources\\backend\\launch_backend.py') {
        throw "drive-root install lost updater staging path: $($driveRootAllowed -join ', ')"
      }
      Write-Output 'PASS:NORMALIZE'
    `;
    const output = execFileSync(
      'powershell.exe',
      ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand],
      { encoding: 'utf8' }
    );
    assert.match(output, /PASS:NORMALIZE/);
  });

  test('windows cleanup script precise matching guards against false kills in PowerShell', () => {
    const cases = [
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" D:\\AstrBot\\backend\\launch_backend.py --webui-dir D:\\AstrBot\\webui',
        expect: true,
        label: 'standard packaged backend',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python3.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python3.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python3.exe" D:\\AstrBot\\backend\\launch_backend.py',
        expect: true,
        label: 'python3.exe packaged backend',
      },
      {
        root: 'C:\\',
        name: 'python.exe',
        exe: 'C:\\backend\\python\\python.exe',
        cmd: '"C:\\backend\\python\\python.exe" C:\\backend\\launch_backend.py',
        expect: true,
        label: 'drive-root packaged backend',
      },
      {
        root: 'C:\\',
        name: 'python.exe',
        exe: 'D:\\backend\\python\\python.exe',
        cmd: '"D:\\backend\\python\\python.exe" D:\\backend\\launch_backend.py',
        expect: false,
        label: 'different drive rejected for drive-root install',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"\\\\?\\D:\\AstrBot\\backend\\python\\python.exe" \\\\?\\D:\\AstrBot\\backend\\launch_backend.py --webui-dir \\\\?\\D:\\AstrBot\\webui',
        expect: true,
        label: 'extended-length path prefix',
      },
      {
        root: 'C:\\Program Files\\AstrBot',
        name: 'python.exe',
        exe: 'C:\\Program Files\\AstrBot\\backend\\python\\python.exe',
        cmd: '"C:\\Program Files\\AstrBot\\backend\\python\\python.exe" "C:\\Program Files\\AstrBot\\backend\\launch_backend.py" --webui-dir "C:\\Program Files\\AstrBot\\webui"',
        expect: true,
        label: 'quoted install path with spaces',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: '',
        cmd: '"\\\\?\\D:\\AstrBot\\_up_\\resources\\backend\\python\\python.exe" -X utf8 -u "\\\\?\\D:\\AstrBot\\_up_\\resources\\backend\\launch_backend.py"',
        expect: true,
        label: 'updater staging with python flags',
      },
      {
        root: 'D:\\AstrBot',
        name: 'astrbot-desktop-tauri.exe',
        exe: 'D:\\AstrBot\\astrbot-desktop-tauri.exe',
        cmd: '"D:\\AstrBot\\astrbot-desktop-tauri.exe"',
        expect: true,
        label: 'desktop shell binary',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'C:\\Python312\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" "D:\\AstrBot\\backend\\launch_backend.py"',
        expect: false,
        label: 'external executable path with in-root command line',
      },
      {
        root: 'D:\\AstrBot',
        name: 'astrbot.exe',
        exe: 'C:\\Other\\astrbot.exe',
        cmd: '"D:\\AstrBot\\astrbot.exe"',
        expect: false,
        label: 'external desktop binary with in-root argv0',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" "D:\\AstrBot\\plugins\\helper\\launch_backend.py"',
        expect: false,
        label: 'other same-named launch_backend.py inside install root',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" "D:\\AstrBot\\backend\\nested\\launch_backend.py"',
        expect: false,
        label: 'nested same-named launch_backend.py under backend dir',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: 'D:\\AstrBot\\backend\\python\\python.exe -X utf8 D:\\Plugins\\example_plugin\\main.py --host 127.0.0.1',
        expect: false,
        label: 'plugin helper script',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" -m pytest -q tests/test_launch_backend.py',
        expect: false,
        label: 'pytest module invocation',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" -c "open(\'D:\\\\AstrBot\\\\backend\\\\launch_backend.py\')"',
        expect: false,
        label: 'inline -c code referencing launch_backend.py',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" D:\\Other\\launch_backend.py',
        expect: false,
        label: 'launch_backend.py outside install root',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" D:\\AstrBot\\backend\\launch_backend_fake.py',
        expect: false,
        label: 'similar filename inside install root',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot2\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot2\\backend\\python\\python.exe" D:\\AstrBot2\\backend\\launch_backend.py',
        expect: false,
        label: 'sibling prefix directory',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe" launch_backend.py',
        expect: false,
        label: 'relative script path without custom backend config',
      },
      {
        root: 'D:\\AstrBot',
        name: 'python.exe',
        exe: 'D:\\AstrBot\\backend\\python\\python.exe',
        cmd: '"D:\\AstrBot\\backend\\python\\python.exe"',
        expect: false,
        label: 'bare python without script',
      },
    ];
    const escapedScript = scriptFilePath.replace(/'/g, "''");
    const psCommand = `
      . '${escapedScript}'
      $cases = [Console]::In.ReadToEnd() | ConvertFrom-Json
      $failures = @()
      foreach ($c in $cases) {
        $root = ConvertTo-NormalizedPath -PathValue $c.root
        $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
        $allowed = @(Get-AllowedBackendScriptPaths -installRoot $root -BackendCmd '' -BackendCwd '')
        $actual = Test-IsTargetBackendProcess -ProcessName $c.name -ExecutablePath $c.exe -CommandLine $c.cmd -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed -BackendCmd '' -BackendCwd ''
        if ($actual -ne [bool]$c.expect) {
          $failures += "$($c.label): expected=$($c.expect) actual=$actual"
        }
      }
      if ($failures.Count -gt 0) {
        Write-Error ($failures -join '; ')
        exit 1
      }
      Write-Output "PASS:$($cases.Count)"
    `;
    const output = execFileSync(
      'powershell.exe',
      ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand],
      { encoding: 'utf8', input: JSON.stringify(cases) }
    );
    assert.match(output, new RegExp(`PASS:${cases.length}`));
  });

  test('windows cleanup script honors manifest symlinks, env defaults, wrappers, relative CWDs, and strict PID identity', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-test-'));
    try {
      const installRoot = join(tempRoot, 'install');
      const directBackend = join(installRoot, 'backend');
      const realEntryDir = join(directBackend, 'real_entry');
      const stagingBackend = join(installRoot, '_up_', 'resources', 'backend');
      const externalCwd = join(tempRoot, 'external_workspace');
      const relativeWorkspace = join(tempRoot, 'rel_workspace');
      const sourceDir = join(tempRoot, 'astrbot_source');
      const outsideEscapeDir = join(tempRoot, 'outside_target');

      await mkdir(realEntryDir, { recursive: true });
      await mkdir(stagingBackend, { recursive: true });
      await mkdir(externalCwd, { recursive: true });
      await mkdir(relativeWorkspace, { recursive: true });
      await mkdir(join(sourceDir, 'astrbot'), { recursive: true });
      await mkdir(outsideEscapeDir, { recursive: true });

      const canonicalManifestTarget = join(realEntryDir, 'start_backend.py');
      await writeFile(canonicalManifestTarget, 'print("backend")\n', 'utf8');
      await writeFile(join(sourceDir, 'main.py'), 'print("source")\n', 'utf8');
      await writeFile(join(outsideEscapeDir, 'escape.py'), 'print("outside")\n', 'utf8');

      // Create an in-backend junction (works without elevated privileges on Windows)
      // plus an escaping junction pointing outside the backend directory.
      const linkedEntryDir = join(directBackend, 'linked_entry');
      await symlink(realEntryDir, linkedEntryDir, 'junction');
      const escapedLinkDir = join(stagingBackend, 'escaped_link');
      await symlink(outsideEscapeDir, escapedLinkDir, 'junction');

      await writeFile(
        join(directBackend, 'runtime-manifest.json'),
        JSON.stringify({ entrypoint: 'linked_entry/start_backend.py' }),
        'utf8'
      );
      await writeFile(
        join(stagingBackend, 'runtime-manifest.json'),
        JSON.stringify({ entrypoint: 'escaped_link/escape.py' }),
        'utf8'
      );

      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const escapedInstallRoot = installRoot.replace(/'/g, "''");
      const escapedTempRoot = tempRoot.replace(/'/g, "''");
      const escapedExternalCwd = externalCwd.replace(/'/g, "''");
      const escapedSourceDir = sourceDir.replace(/'/g, "''");

      const psCommand = `
        . '${escapedScript}'
        $root = ConvertTo-NormalizedPath -PathValue '${escapedInstallRoot}'
        $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
        $tempBase = '${escapedTempRoot}'
        $extCwd = '${escapedExternalCwd}'
        $srcDir = '${escapedSourceDir}'
        $pyExe = Join-Path $root 'backend\\python\\python.exe'
        $canonicalManifestScript = Resolve-CanonicalPathOrFallback -PathValue (Join-Path $root 'backend\\real_entry\\start_backend.py')
        $escapedTargetScript = Resolve-CanonicalPathOrFallback -PathValue (Join-Path $tempBase 'outside_target\\escape.py')
        $envCmdScript = Join-Path $root 'backend\\env_backend.py'

        $origCmd = $env:ASTRBOT_BACKEND_CMD
        $origCwd = $env:ASTRBOT_BACKEND_CWD
        $origSource = $env:ASTRBOT_SOURCE_DIR
        try {
          # 1. Symlinked/junctioned manifest entrypoint canonicalization & escape rejection.
          $env:ASTRBOT_BACKEND_CMD = ''
          $env:ASTRBOT_BACKEND_CWD = ''
          $env:ASTRBOT_SOURCE_DIR = ''
          $allowedManifest = @(Get-AllowedBackendScriptPaths -installRoot $root)
          if ($allowedManifest -notcontains $canonicalManifestScript) {
            throw "canonical manifest target missing from allowlist: $($allowedManifest -join ', ')"
          }
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine ('"' + $pyExe + '" "' + $canonicalManifestScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedManifest)) {
            throw 'canonicalized manifest symlink entrypoint should match'
          }
          if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine ('"' + $pyExe + '" "' + $escapedTargetScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedManifest) {
            throw 'manifest symlink escaping backend directory must be rejected'
          }

          # 2. Default ASTRBOT_BACKEND_CMD env reading (calling Get-AllowedBackendScriptPaths without -BackendCmd).
          $backendCmd = '"' + $pyExe + '" -u "' + $envCmdScript + '" --port 6185'
          $env:ASTRBOT_BACKEND_CMD = $backendCmd
          $env:ASTRBOT_BACKEND_CWD = ''
          $allowedEnv = @(Get-AllowedBackendScriptPaths -installRoot $root)
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine $backendCmd -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedEnv)) {
            throw 'ASTRBOT_BACKEND_CMD default env reading should match'
          }

          # 3. Relative script path with external ASTRBOT_BACKEND_CWD outside install root.
          $env:ASTRBOT_BACKEND_CMD = '"' + $pyExe + '" relative_entry.py --port 6185'
          $env:ASTRBOT_BACKEND_CWD = $extCwd
          $allowedRelExt = @(Get-AllowedBackendScriptPaths -installRoot $root)
          $expectedExtScript = Resolve-CanonicalPathOrFallback -PathValue (Join-Path $extCwd 'relative_entry.py')
          if ($allowedRelExt -notcontains $expectedExtScript) {
            throw "external cwd relative script missing: $($allowedRelExt -join ', ')"
          }
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine ('"' + $pyExe + '" relative_entry.py --port 6185') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedRelExt)) {
            throw 'process launched with relative script under external ASTRBOT_BACKEND_CWD should match'
          }

          # 4. Wrapper command (uv run) with relative ASTRBOT_BACKEND_CWD.
          Push-Location $tempBase
          try {
            $env:ASTRBOT_BACKEND_CMD = 'uv run --no-sync python custom_uv.py --port 6185'
            $env:ASTRBOT_BACKEND_CWD = 'rel_workspace'
            $allowedUv = @(Get-AllowedBackendScriptPaths -installRoot $root)
            $expectedUvScript = Resolve-CanonicalPathOrFallback -PathValue (Join-Path (Join-Path $tempBase 'rel_workspace') 'custom_uv.py')
            if ($allowedUv -notcontains $expectedUvScript) {
              throw "uv wrapper relative cwd script missing: $($allowedUv -join ', ')"
            }
            if (-not (Test-IsTargetBackendProcess -ProcessName 'python3.exe' -ExecutablePath (Join-Path $root 'backend\\python\\python3.exe') -CommandLine ('"' + (Join-Path $root 'backend\\python\\python3.exe') + '" custom_uv.py --port 6185') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedUv)) {
              throw 'python3.exe launched via uv wrapper with relative ASTRBOT_BACKEND_CWD should match'
            }
          } finally {
            Pop-Location
          }

          # 5. Wrapper command (uv run --directory / cmd /c) and ASTRBOT_SOURCE_DIR fallback when ASTRBOT_BACKEND_CWD is unset.
          $env:ASTRBOT_BACKEND_CMD = 'uv run --directory "' + $extCwd + '" wrapped_direct.py'
          $env:ASTRBOT_BACKEND_CWD = ''
          $env:ASTRBOT_SOURCE_DIR = ''
          $allowedUvDir = @(Get-AllowedBackendScriptPaths -installRoot $root)
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine ('"' + $pyExe + '" wrapped_direct.py') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedUvDir)) {
            throw 'uv run --directory wrapper should match relative process script'
          }

          $env:ASTRBOT_BACKEND_CMD = 'cmd.exe /d /c "python main.py"'
          $env:ASTRBOT_BACKEND_CWD = ''
          $env:ASTRBOT_SOURCE_DIR = $srcDir
          $allowedSource = @(Get-AllowedBackendScriptPaths -installRoot $root)
          $expectedSourceMain = Resolve-CanonicalPathOrFallback -PathValue (Join-Path $srcDir 'main.py')
          if ($allowedSource -notcontains $expectedSourceMain) {
            throw "cmd wrapper with ASTRBOT_SOURCE_DIR fallback missing: $($allowedSource -join ', ')"
          }
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $pyExe -CommandLine ('"' + $pyExe + '" main.py') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedSource)) {
            throw 'cmd /c wrapper with ASTRBOT_SOURCE_DIR should match relative process script'
          }

          # 5b. POSIX shlex ASTRBOT_BACKEND_CMD with single-quoted paths containing spaces (matching Rust shlex::split).
          $spacedExe = Join-Path $root 'backend\\python\\python.exe'
          $spacedDir = Join-Path $tempBase 'Bot Files'
          New-Item -ItemType Directory -Force -Path $spacedDir | Out-Null
          $spacedScript = Join-Path $spacedDir 'main.py'
          Set-Content -LiteralPath $spacedScript -Value 'print("spaced")' -Encoding UTF8
          $spacedExeForward = $spacedExe.Replace('\\', '/')
          $spacedScriptForward = $spacedScript.Replace('\\', '/')
          $env:ASTRBOT_BACKEND_CMD = "'" + $spacedExeForward + "' '" + $spacedScriptForward + "'"
          $env:ASTRBOT_BACKEND_CWD = ''
          $env:ASTRBOT_SOURCE_DIR = ''
          $shlexTokens = @(Split-ShlexArguments -CommandLine $env:ASTRBOT_BACKEND_CMD)
          if ($shlexTokens.Count -ne 2 -or $shlexTokens[0] -ne $spacedExeForward -or $shlexTokens[1] -ne $spacedScriptForward) {
            throw "Split-ShlexArguments failed on single-quoted paths with spaces: count=$($shlexTokens.Count) tokens=$($shlexTokens -join ' | ')"
          }
          $allowedSingleQuoted = @(Get-AllowedBackendScriptPaths -installRoot $root)
          $expectedSpacedScript = Resolve-CanonicalPathOrFallback -PathValue $spacedScript
          if ($allowedSingleQuoted -notcontains $expectedSpacedScript) {
            throw "single-quoted ASTRBOT_BACKEND_CMD script missing from allowlist: $($allowedSingleQuoted -join ', ')"
          }
          if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $spacedExe -CommandLine ('"' + $spacedExe + '" "' + $spacedScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowedSingleQuoted)) {
            throw 'process launched via single-quoted POSIX shlex ASTRBOT_BACKEND_CMD should match'
          }
          $unclosedTokens = @(Split-ShlexArguments -CommandLine "'C:/Program Files/unclosed")
          if ($unclosedTokens.Count -ne 0) {
            throw "unclosed single quote must return empty token list, got $($unclosedTokens.Count)"
          }

          # 6. Strict exact-tick process identity verification (rejects fast 1ms / 1us PID reuse).
          $created = [datetime]'2026-12-07T10:00:00.123456Z'
          $sameProc = [pscustomobject]@{
            ProcessId = 4321
            Name = 'python.exe'
            CreationDate = $created
            ExecutablePath = $pyExe
            CommandLine = $backendCmd
          }
          if (-not (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationDate $created -ExpectedExecutablePath $pyExe -ExpectedCommandLine $backendCmd -CurrentProcess $sameProc)) {
            throw 'matching process identity should succeed'
          }
          $fastReusedProc = [pscustomobject]@{
            ProcessId = 4321
            Name = 'python.exe'
            CreationDate = $created.AddMilliseconds(1)
            ExecutablePath = $pyExe
            CommandLine = $backendCmd
          }
          if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationDate $created -ExpectedExecutablePath $pyExe -ExpectedCommandLine $backendCmd -CurrentProcess $fastReusedProc) {
            throw 'fast 1ms PID reuse must be rejected'
          }
          $microReusedProc = [pscustomobject]@{
            ProcessId = 4321
            Name = 'python.exe'
            CreationDate = $created.AddTicks(10)
            ExecutablePath = $pyExe
            CommandLine = $backendCmd
          }
          if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationDate $created -ExpectedExecutablePath $pyExe -ExpectedCommandLine $backendCmd -CurrentProcess $microReusedProc) {
            throw '1us PID reuse must be rejected'
          }
          $differentExe = [pscustomobject]@{
            ProcessId = 4321
            Name = 'python.exe'
            CreationDate = $created
            ExecutablePath = 'C:\\Python312\\python.exe'
            CommandLine = $backendCmd
          }
          if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationDate $created -ExpectedExecutablePath $pyExe -ExpectedCommandLine $backendCmd -CurrentProcess $differentExe) {
            throw 'different ExecutablePath must be rejected'
          }
          Write-Output 'PASS:EXTENDED'
        } finally {
          $env:ASTRBOT_BACKEND_CMD = $origCmd
          $env:ASTRBOT_BACKEND_CWD = $origCwd
          $env:ASTRBOT_SOURCE_DIR = $origSource
        }
      `;
      const output = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand],
        { encoding: 'utf8' }
      );
      assert.match(output, /PASS:EXTENDED/);
    } finally {
      await rm(tempRoot, { recursive: true, force: true });
    }
  });

  test('Stop-VerifiedTargetProcess waits for target process exit before returning success', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-kill-test-'));
    let child = null;
    try {
      const dummyExe = join(tempRoot, 'astrbot.exe');
      await copyFile(process.execPath, dummyExe);
      child = spawn(dummyExe, ['-e', 'setInterval(() => {}, 10000);'], {
        stdio: 'ignore',
        windowsHide: true,
      });
      assert.ok(child.pid, 'expected spawned test process to have a PID');

      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const escapedRoot = tempRoot.replace(/'/g, "''");
      const psCommand = `
        . '${escapedScript}'
        $root = ConvertTo-NormalizedPath -PathValue '${escapedRoot}'
        $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
        $targetPid = ${child.pid}
        $cim = Get-CimInstance Win32_Process -Filter "ProcessId = $targetPid" | Select-Object -First 1
        if ($null -eq $cim) {
          throw 'spawned test process not found via CIM'
        }
        $stopped = Stop-VerifiedTargetProcess \`
          -ProcessId $cim.ProcessId \`
          -ProcessName $cim.Name \`
          -CreationDate $cim.CreationDate \`
          -ExecutablePath $cim.ExecutablePath \`
          -CommandLine $cim.CommandLine \`
          -installRoot $root \`
          -installRootWithSep $rootSep \`
          -AllowedScriptPaths @() \`
          -ExitWaitTimeoutMs 5000
        if (-not ($stopped -is [bool]) -or -not $stopped) {
          throw "Stop-VerifiedTargetProcess should return a single boolean true after process exits, got type=$($stopped.GetType().FullName) value=$stopped"
        }
        $stillAlive = Get-Process -Id $targetPid -ErrorAction SilentlyContinue
        if ($null -ne $stillAlive -and -not $stillAlive.HasExited) {
          throw 'target process was still alive after Stop-VerifiedTargetProcess returned true'
        }
        # Verify failure path also returns a single [bool] $false (not an array polluted by diagnostic output).
        $missingResult = Stop-VerifiedTargetProcess \`
          -ProcessId $targetPid \`
          -ProcessName $cim.Name \`
          -CreationDate $cim.CreationDate \`
          -ExecutablePath $cim.ExecutablePath \`
          -CommandLine $cim.CommandLine \`
          -installRoot $root \`
          -installRootWithSep $rootSep \`
          -AllowedScriptPaths @() \`
          -ExitWaitTimeoutMs 100
        if (-not ($missingResult -is [bool]) -or $missingResult) {
          throw "Stop-VerifiedTargetProcess should return a single boolean false for exited target, got type=$($missingResult.GetType().FullName) value=$missingResult"
        }
        Write-Output 'PASS:WAIT_EXIT'
      `;
      const output = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand],
        { encoding: 'utf8' }
      );
      assert.match(output, /PASS:WAIT_EXIT/);
    } finally {
      if (child && child.exitCode === null) {
        try {
          child.kill('SIGKILL');
        } catch {
          // Process already exited.
        }
      }
      await rm(tempRoot, { recursive: true, force: true });
    }
  });
}

test('nsis installer hook looks for the install-root cleanup script before updater fallback', async () => {
  const source = await readFile(hookPath, 'utf8');
  const macroBody = extractNsisMacroBody(source, 'NSIS_RUN_BACKEND_CLEANUP');
  const bodyText = macroBody.join('\n');
  const primaryPattern = /StrCpy\s+\$1\s+"\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT\}"/;
  const fileExistsPattern = /IfFileExists\s+"\$1"\s+\+2\s+0/;
  const fallbackPattern = /StrCpy\s+\$1\s+"\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_UPDATER_FALLBACK\}"/;
  const primaryIdx = bodyText.search(primaryPattern);
  const fileExistsIdx = bodyText.search(fileExistsPattern);
  const fallbackIdx = bodyText.search(fallbackPattern);

  assert.equal(
    getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT'),
    '$INSTDIR\\kill-backend-processes.ps1'
  );
  assert.equal(
    getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_UPDATER_FALLBACK'),
    '$INSTDIR\\_up_\\resources\\kill-backend-processes.ps1'
  );
  assert.ok(primaryIdx !== -1);
  assert.ok(fileExistsIdx !== -1);
  assert.ok(fallbackIdx !== -1);
  assert.ok(primaryIdx < fileExistsIdx && fileExistsIdx < fallbackIdx);
  assert.ok(/nsExec::ExecToLog/.test(bodyText));
});

test('nsis post-install hook removes updater staging without touching user data', async () => {
  const source = await readFile(hookPath, 'utf8');
  const postInstallBody = extractNsisMacroBody(source, 'NSIS_HOOK_POSTINSTALL').join('\n');

  assert.match(postInstallBody, /RmDir\s+\/r\s+"\$INSTDIR\\_up_"/);
  assert.doesNotMatch(postInstallBody, /USERPROFILE|\\\.astrbot/);
});
