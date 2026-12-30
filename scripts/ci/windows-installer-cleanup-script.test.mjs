import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { copyFile, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const scriptPath = new URL('../../src-tauri/windows/kill-backend-processes.ps1', import.meta.url);
const scriptFilePath = fileURLToPath(scriptPath);
const hookPath = new URL('../../src-tauri/windows/nsis-installer-hooks.nsh', import.meta.url);
const hookFilePath = fileURLToPath(hookPath);

function resolveMakensisPath() {
  const explicit = process.env.MAKENSIS?.trim();
  if (explicit && existsSync(explicit)) return explicit;

  const candidates = [
    'C:\\Program Files (x86)\\NSIS\\makensis.exe',
    'C:\\Program Files\\NSIS\\makensis.exe',
  ];
  if (process.env.LOCALAPPDATA) {
    candidates.push(join(process.env.LOCALAPPDATA, 'tauri', 'NSIS', 'makensis.exe'));
  }
  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }

  try {
    const found = execFileSync('where.exe', ['makensis.exe'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
      .split(/\r?\n/)
      .map((line) => line.trim())
      .find((line) => line.length > 0 && existsSync(line));
    if (found) return found;
  } catch {}
  return null;
}

function toExtendedWinPath(pathValue) {
  if (pathValue.startsWith('\\\\?\\')) return pathValue;
  if (pathValue.startsWith('\\\\')) return `\\\\?\\UNC\\${pathValue.slice(2)}`;
  return `\\\\?\\${pathValue}`;
}

function extractNsisMacroBody(source, macroName) {
  const lines = source.split('\n');
  const startIdx = lines.findIndex((line) => new RegExp(`^\\s*!macro\\s+${macroName}(?:\\s|$)`, 'i').test(line));
  assert.notEqual(startIdx, -1, `Expected NSIS macro ${macroName} to exist`);
  const endIdx = lines.findIndex((line, index) => index > startIdx && /^\s*!macroend\b/i.test(line));
  assert.notEqual(endIdx, -1, `Expected end of NSIS macro ${macroName}`);
  return lines.slice(startIdx + 1, endIdx).map((line) => line.trim());
}

function getNsisDefineValue(source, defineName) {
  const targetDefinePattern = new RegExp(`^!define\\s+${defineName}(?:\\s+(.+))?$`, 'i');
  const definePattern = new RegExp(`^!define\\s+${defineName}\\s+("([^"\\s]+)"|'([^'\\s]+)'|([^"'\\n\\s]+))$`, 'i');
  for (const line of source.split('\n')) {
    const trimmed = line.trim();
    if (!targetDefinePattern.test(trimmed)) continue;
    const match = trimmed.match(definePattern);
    const value = match?.[2] ?? match?.[3] ?? match?.[4];
    if (!value) throw new Error(`Expected NSIS define ${defineName} to have a simple literal value`);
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

test('windows cleanup script emits diagnostic logging and keeps stop helper return pure boolean', async () => {
  const source = await readFile(scriptPath, 'utf8');
  assert.match(source, /Write-Output\s+"\[astrbot-installer\]\s+install root:/);
  assert.match(source, /Write-Output\s+"\[astrbot-installer\]\s+matched process:/);
  assert.match(source, /Write-Information\s+"\[astrbot-installer\]\s+stopping process:.*-InformationAction\s+Continue/);
  const stopFnsMatch = source.match(/function Invoke-StopVerifiedTargetProcess[\s\S]*?(?=\r?\nfunction Invoke-BackendCleanup)/);
  assert.ok(stopFnsMatch, 'Expected stop helper function bodies');
  assert.doesNotMatch(stopFnsMatch[0], /\bWrite-Output\b/);
});

test('windows cleanup script only matches processes canonically under the provided install root', async () => {
  const source = await readFile(scriptPath, 'utf8');
  assert.match(source, /function Test-IsUnderInstallRoot/);
  assert.match(source, /\$normalized -ieq \$installRoot/);
  assert.match(source, /\$normalized\.StartsWith\(\$installRootWithSep/);
});

test('windows cleanup script scopes to packaged entrypoints, uses pinned Win32 handles, and ignores inherited env overrides', async () => {
  const source = await readFile(scriptPath, 'utf8');
  for (const pattern of [
    /function Test-IsTargetBackendProcess/,
    /function Get-PythonScriptPath/,
    /function Get-AllowedBackendScriptPaths/,
    /function Resolve-CanonicalPath/,
    /function Test-ProcessIdentityMatches/,
    /function Stop-VerifiedTargetProcess/,
    /"python3\.exe"/,
    /QueryFullProcessImageNameW/,
    /GetProcessTimes/,
    /TerminateProcess/,
    /WaitForSingleObject/,
    /-cin\s+@\(/,
    /launch_backend\.py/,
    /runtime-manifest\.json/,
  ]) {
    assert.match(source, pattern);
  }
  assert.doesNotMatch(source, /ASTRBOT_BACKEND_CMD|ASTRBOT_BACKEND_CWD|ASTRBOT_SOURCE_DIR/);
});

if (process.platform === 'win32') {
  test('windows cleanup script normalizes extended-length and drive-root paths and fails closed on missing paths', () => {
    const escapedScript = scriptFilePath.replace(/'/g, "''");
    const psCommand = `
      . '${escapedScript}'
      $checks = @(
        @{ input = '\\\\?\\D:\\AstrBot\\backend\\launch_backend.py'; expected = 'D:\\AstrBot\\backend\\launch_backend.py' },
        @{ input = '\\\\?\\UNC\\server\\share\\AstrBot\\backend\\launch_backend.py'; expected = '\\\\server\\share\\AstrBot\\backend\\launch_backend.py' },
        @{ input = '\\\\?\\C:\\'; expected = 'C:\\' },
        @{ input = '\\\\?\\D:'; expected = 'D:\\' },
        @{ input = 'C:\\'; expected = 'C:\\' },
        @{ input = 'D:\\'; expected = 'D:\\' },
        @{ input = 'D:'; expected = 'D:\\' },
        @{ input = 'D:\\AstrBot\\'; expected = 'D:\\AstrBot' },
        @{ input = 'D:\\AstrBot\\\\\\'; expected = 'D:\\AstrBot' }
      )
      foreach ($c in $checks) {
        $actual = ConvertTo-NormalizedPath -PathValue $c.input
        if ($actual -ine $c.expected) { throw "ConvertTo-NormalizedPath('$($c.input)'): expected='$($c.expected)' actual='$actual'" }
        $actualAllowRel = ConvertTo-NormalizedPath -PathValue $c.input -AllowRelative
        if ($actualAllowRel -ine $c.expected) { throw "ConvertTo-NormalizedPath('$($c.input)' -AllowRelative): expected='$($c.expected)' actual='$actualAllowRel'" }
      }
      # Ensure bare drive designator (X:) resolves to X:\ even when CWD on drive X: is a nested subdirectory.
      $nestedDir = Join-Path ([System.IO.Path]::GetTempPath()) 'astrbot-bare-drive-cwd-check'
      New-Item -ItemType Directory -Path $nestedDir -Force | Out-Null
      $origLoc = Get-Location
      try {
        Set-Location -LiteralPath $nestedDir
        $drivePrefix = $nestedDir.Substring(0, 2)
        $expectedRoot = $drivePrefix + '\\'
        $resolvedBare = ConvertTo-NormalizedPath -PathValue $drivePrefix -AllowRelative
        if ($resolvedBare -ine $expectedRoot) { throw "bare drive '$drivePrefix' resolved to '$resolvedBare' instead of '$expectedRoot'" }
      } finally {
        Set-Location -LiteralPath $origLoc
        Remove-Item -LiteralPath $nestedDir -Force -ErrorAction SilentlyContinue
      }
      foreach ($malformed in @('D:"', 'D:\\AstrBot"', '\\\\server\\share"\\AstrBot')) {
        if ($null -ne (ConvertTo-NormalizedPath -PathValue $malformed)) { throw "malformed path '$malformed' must fail closed" }
        if ($null -ne (ConvertTo-NormalizedPath -PathValue $malformed -AllowRelative)) { throw "malformed path '$malformed' (-AllowRelative) must fail closed" }
      }
      if ((Get-PathPrefixWithSeparator -NormalizedPath 'C:\\') -ine 'C:\\') { throw 'drive root prefix mismatch' }
      if ((Get-PathPrefixWithSeparator -NormalizedPath 'D:\\AstrBot') -ine 'D:\\AstrBot\\') { throw 'dir prefix mismatch' }
      if ((Resolve-CanonicalPath -PathValue 'C:\\') -ine 'C:\\') { throw 'canonical drive root mismatch' }
      if ($null -ne (Resolve-CanonicalPath -PathValue 'C:\\astrbot-missing-9f7e6d5c\\launch_backend.py')) { throw 'missing path must fail closed' }
      Write-Output 'PASS:NORMALIZE'
    `;
    const output = execFileSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand], { encoding: 'utf8' });
    assert.match(output, /PASS:NORMALIZE/);
  });

  test('windows cleanup script precise matching guards against false kills and case-sensitive flags in PowerShell', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-match-test-'));
    try {
      const installRoot = join(tempRoot, 'Program Files Like', 'AstrBot');
      const siblingRoot = join(tempRoot, 'Program Files Like', 'AstrBot2');
      const outsideRoot = join(tempRoot, 'Outside');

      const dirs = [
        join(installRoot, 'backend', 'python'),
        join(installRoot, '_up_', 'resources', 'backend', 'python'),
        join(installRoot, 'backend', 'nested'),
        join(installRoot, 'portable'),
        join(installRoot, 'plugins', 'helper'),
        join(siblingRoot, 'backend', 'python'),
        join(outsideRoot, 'python'),
      ];
      await Promise.all(dirs.map((d) => mkdir(d, { recursive: true })));

      const pyExe = join(installRoot, 'backend', 'python', 'python.exe');
      const py3Exe = join(installRoot, 'backend', 'python', 'python3.exe');
      const pywExe = join(installRoot, 'backend', 'python', 'pythonw.exe');
      const stagingPyExe = join(installRoot, '_up_', 'resources', 'backend', 'python', 'python.exe');
      const desktopExe = join(installRoot, 'astrbot-desktop-tauri.exe');
      const desktopAltExe = join(installRoot, 'astrbot.exe');
      const nestedPortableDesktopExe = join(installRoot, 'portable', 'astrbot.exe');
      const nestedPortableTauriExe = join(installRoot, 'portable', 'astrbot-desktop-tauri.exe');
      const outsidePyExe = join(outsideRoot, 'python', 'python.exe');
      const outsideDesktopExe = join(outsideRoot, 'astrbot.exe');
      const siblingPyExe = join(siblingRoot, 'backend', 'python', 'python.exe');
      const directScript = join(installRoot, 'backend', 'launch_backend.py');
      const fakeScript = join(installRoot, 'backend', 'launch_backend_fake.py');
      const stagingScript = join(installRoot, '_up_', 'resources', 'backend', 'launch_backend.py');
      const nestedScript = join(installRoot, 'backend', 'nested', 'launch_backend.py');
      const pluginSameName = join(installRoot, 'plugins', 'helper', 'launch_backend.py');
      const pluginMain = join(installRoot, 'plugins', 'helper', 'main.py');
      const siblingScript = join(siblingRoot, 'backend', 'launch_backend.py');
      const outsideScript = join(outsideRoot, 'launch_backend.py');

      await Promise.all(
        [
          pyExe, py3Exe, pywExe, stagingPyExe, desktopExe, desktopAltExe,
          nestedPortableDesktopExe, nestedPortableTauriExe,
          outsidePyExe, outsideDesktopExe, siblingPyExe,
          directScript, fakeScript, stagingScript, nestedScript,
          pluginSameName, pluginMain, siblingScript, outsideScript,
        ].map((f) => writeFile(f, '', 'utf8'))
      );

      const cases = [
        ['python.exe', pyExe, `"${pyExe}" "${directScript}" --webui-dir "${join(installRoot, 'webui')}"`, true, 'standard packaged backend'],
        ['python3.exe', py3Exe, `"${py3Exe}" "${directScript}"`, true, 'python3.exe packaged backend'],
        ['pythonw.exe', pywExe, `"${pywExe}" "${directScript}"`, true, 'pythonw.exe packaged backend'],
        ['python.exe', `\\\\?\\${pyExe}`, `"\\\\?\\${pyExe}" "\\\\?\\${directScript}"`, true, 'extended-length path prefix'],
        ['python.exe', stagingPyExe, `"\\\\?\\${stagingPyExe}" -X utf8 -u -v -vv "\\\\?\\${stagingScript}"`, true, 'updater staging with -v/-vv'],
        ['python.exe', pyExe, `"${pyExe}" -V "${directScript}"`, false, 'uppercase -V rejected'],
        ['python.exe', pyExe, `"${pyExe}" -VV "${directScript}"`, false, 'uppercase -VV rejected'],
        ['python.exe', pyExe, `"${pyExe}" -h "${directScript}"`, false, '-h help rejected'],
        ['astrbot-desktop-tauri.exe', desktopExe, `"${desktopExe}"`, true, 'desktop shell binary at install root'],
        ['astrbot.exe', desktopAltExe, `"${desktopAltExe}"`, true, 'astrbot.exe shell binary at install root'],
        ['astrbot.exe', nestedPortableDesktopExe, `"${nestedPortableDesktopExe}"`, false, 'nested portable astrbot.exe rejected'],
        ['astrbot-desktop-tauri.exe', nestedPortableTauriExe, `"${nestedPortableTauriExe}"`, false, 'nested portable astrbot-desktop-tauri.exe rejected'],
        ['python.exe', '', `"${pyExe}" "${directScript}"`, false, 'missing ExecutablePath rejected'],
        ['astrbot.exe', '', `"${desktopAltExe}"`, false, 'missing desktop ExecutablePath rejected'],
        ['python.exe', outsidePyExe, `"${pyExe}" "${directScript}"`, false, 'external exe with in-root cmd'],
        ['astrbot.exe', outsideDesktopExe, `"${desktopAltExe}"`, false, 'external desktop with in-root argv0'],
        ['python.exe', pyExe, `"${pyExe}" "${pluginSameName}"`, false, 'same-named plugin script'],
        ['python.exe', pyExe, `"${pyExe}" "${nestedScript}"`, false, 'nested same-named backend script'],
        ['python.exe', pyExe, `"${pyExe}" -X utf8 "${pluginMain}" --host 127.0.0.1`, false, 'plugin helper ignored even with inherited env'],
        ['python.exe', pyExe, `"${pyExe}" -m pytest -q tests/test_launch_backend.py`, false, 'pytest -m invocation'],
        ['python.exe', pyExe, `"${pyExe}" -c "open('${directScript.replace(/\\/g, '\\\\')}')"`, false, 'inline -c referencing launch_backend.py'],
        ['python.exe', pyExe, `"${pyExe}" "${outsideScript}"`, false, 'outside launch_backend.py'],
        ['python.exe', pyExe, `"${pyExe}" "${fakeScript}"`, false, 'similar filename inside install root'],
        ['python.exe', siblingPyExe, `"${siblingPyExe}" "${siblingScript}"`, false, 'sibling prefix dir'],
        ['python.exe', pyExe, `"${pyExe}" launch_backend.py`, false, 'relative script path rejected'],
        ['python.exe', pyExe, `"${pyExe}"`, false, 'bare python without script'],
      ].map(([name, exe, cmd, expect, label]) => ({ name, exe, cmd, expect, label }));

      const payload = { root: installRoot, untrustedEnvCmd: `"${pyExe}" "${pluginMain}"`, untrustedEnvCwd: join(installRoot, 'plugins', 'helper'), cases };
      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const psCommand = `
        . '${escapedScript}'
        $p = [Console]::In.ReadToEnd() | ConvertFrom-Json
        $orig = @($env:ASTRBOT_BACKEND_CMD, $env:ASTRBOT_BACKEND_CWD, $env:ASTRBOT_SOURCE_DIR)
        try {
          $env:ASTRBOT_BACKEND_CMD = $p.untrustedEnvCmd
          $env:ASTRBOT_BACKEND_CWD = $p.untrustedEnvCwd
          $env:ASTRBOT_SOURCE_DIR = $p.untrustedEnvCwd
          $root = Resolve-CanonicalPath -PathValue $p.root
          $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
          $allowed = @(Get-AllowedBackendScriptPaths -installRoot $root)
          $failures = @()
          foreach ($c in $p.cases) {
            $actual = Test-IsTargetBackendProcess -ProcessName $c.name -ExecutablePath $c.exe -CommandLine $c.cmd -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed
            if ($actual -ne [bool]$c.expect) { $failures += "$($c.label): expected=$($c.expect) actual=$actual" }
          }
          if ($failures.Count -gt 0) { Write-Error ($failures -join '; '); exit 1 }
          Write-Output "PASS:$($p.cases.Count)"
        } finally {
          $env:ASTRBOT_BACKEND_CMD, $env:ASTRBOT_BACKEND_CWD, $env:ASTRBOT_SOURCE_DIR = $orig
        }
      `;
      const output = execFileSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand], {
        encoding: 'utf8',
        input: JSON.stringify(payload),
      });
      assert.match(output, new RegExp(`PASS:${cases.length}`));
    } finally {
      await rm(tempRoot, { recursive: true, force: true });
    }
  });

  test('windows cleanup script fails closed on escaping junctions, broken junctions, and 1-tick FILETIME mismatch', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-canonical-test-'));
    try {
      const installRoot = join(tempRoot, 'install');
      const directBackend = join(installRoot, 'backend');
      const directPyDir = join(directBackend, 'python');
      const realEntryDir = join(directBackend, 'real_entry');
      const stagingBackend = join(installRoot, '_up_', 'resources', 'backend');
      const outsideDir = join(tempRoot, 'outside_target');
      const brokenTargetDir = join(tempRoot, 'soon_deleted_target');
      const junctionedInstallRoot = join(tempRoot, 'install_with_escaped_backend');
      const outsideBackendDir = join(tempRoot, 'outside_backend');
      const outsidePyDir = join(tempRoot, 'outside_python');

      await Promise.all(
        [directPyDir, realEntryDir, stagingBackend, outsideDir, brokenTargetDir, junctionedInstallRoot, outsideBackendDir, outsidePyDir]
          .map((d) => mkdir(d, { recursive: true }))
      );

      const pyExe = join(directPyDir, 'python.exe');
      const outsidePyExe = join(outsidePyDir, 'python.exe');
      const canonicalManifestTarget = join(realEntryDir, 'start_backend.py');
      const outsideEscapeScript = join(outsideDir, 'escape.py');
      const outsideBackendScript = join(outsideBackendDir, 'launch_backend.py');

      await Promise.all([
        writeFile(pyExe, '', 'utf8'),
        writeFile(outsidePyExe, '', 'utf8'),
        writeFile(canonicalManifestTarget, 'print("backend")\n', 'utf8'),
        writeFile(outsideEscapeScript, 'print("outside")\n', 'utf8'),
        writeFile(outsideBackendScript, 'print("outside-backend")\n', 'utf8'),
        writeFile(join(brokenTargetDir, 'broken.py'), 'print("broken")\n', 'utf8'),
      ]);

      await symlink(realEntryDir, join(directBackend, 'linked_entry'), 'junction');
      await symlink(outsideDir, join(stagingBackend, 'escaped_link'), 'junction');
      await writeFile(join(directBackend, 'runtime-manifest.json'), JSON.stringify({ entrypoint: 'linked_entry/start_backend.py' }), 'utf8');
      await writeFile(join(stagingBackend, 'runtime-manifest.json'), JSON.stringify({ entrypoint: 'escaped_link/escape.py' }), 'utf8');

      const brokenLinkDir = join(directBackend, 'broken_link');
      await symlink(brokenTargetDir, brokenLinkDir, 'junction');
      await rm(brokenTargetDir, { recursive: true, force: true });

      await symlink(outsideBackendDir, join(junctionedInstallRoot, 'backend'), 'junction');
      const linkedOutsidePyDir = join(installRoot, 'linked_outside_py');
      await symlink(outsidePyDir, linkedOutsidePyDir, 'junction');

      const payload = {
        installRoot,
        junctionedInstallRoot,
        pyExe,
        linkedOutsidePyExe: join(linkedOutsidePyDir, 'python.exe'),
        outsidePyExe,
        canonicalManifestTarget,
        linkedManifestScript: join(directBackend, 'linked_entry', 'start_backend.py'),
        outsideEscapeScript,
        escapedStagingScript: join(stagingBackend, 'escaped_link', 'escape.py'),
        brokenLinkScript: join(brokenLinkDir, 'broken.py'),
        junctionedBackendScript: join(junctionedInstallRoot, 'backend', 'launch_backend.py'),
      };
      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const psCommand = `
        . '${escapedScript}'
        $p = [Console]::In.ReadToEnd() | ConvertFrom-Json
        $root = Resolve-CanonicalPath -PathValue $p.installRoot
        $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
        $allowed = @(Get-AllowedBackendScriptPaths -installRoot $root)
        $canonTarget = Resolve-CanonicalPath -PathValue $p.canonicalManifestTarget
        $canonEscape = Resolve-CanonicalPath -PathValue $p.outsideEscapeScript

        if ($allowed -notcontains $canonTarget) { throw 'in-backend junction target missing from allowlist' }
        if ($allowed -contains $canonEscape) { throw 'escaping junction target entered allowlist' }
        if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.pyExe -CommandLine ('"' + $p.pyExe + '" "' + $p.linkedManifestScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed)) { throw 'in-backend junction entrypoint should match' }
        if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.pyExe -CommandLine ('"' + $p.pyExe + '" "' + $p.escapedStagingScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed) { throw 'escaping junction entrypoint must be rejected' }
        if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.pyExe -CommandLine ('"' + $p.pyExe + '" "' + $p.brokenLinkScript + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed) { throw 'broken junction must fail closed' }
        if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.linkedOutsidePyExe -CommandLine ('"' + $p.linkedOutsidePyExe + '" "' + $canonTarget + '"') -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths $allowed) { throw 'outside-junctioned exe must be rejected' }

        $jRoot = Resolve-CanonicalPath -PathValue $p.junctionedInstallRoot
        $jAllowed = @(Get-AllowedBackendScriptPaths -installRoot $jRoot)
        if ($jAllowed.Count -ne 0) { throw "escaping backend dir junction must yield empty allowlist: $($jAllowed -join ', ')" }

        $ft = [Int64]134000000000000000
        $cmd = '"' + $p.pyExe + '" "' + $canonTarget + '"'
        $same = [pscustomobject]@{ ProcessId = 4321; Name = 'python.exe'; CreationFileTime = $ft; ExecutablePath = $p.pyExe; CommandLine = $cmd }
        $oneTick = [pscustomobject]@{ ProcessId = 4321; Name = 'python.exe'; CreationFileTime = ($ft + 1); ExecutablePath = $p.pyExe; CommandLine = $cmd }
        $noExe = [pscustomobject]@{ ProcessId = 4321; Name = 'python.exe'; CreationFileTime = $ft; ExecutablePath = ''; CommandLine = $cmd }
        $diffExe = [pscustomobject]@{ ProcessId = 4321; Name = 'python.exe'; CreationFileTime = $ft; ExecutablePath = $p.outsidePyExe; CommandLine = $cmd }
        if (-not (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationFileTime $ft -ExpectedExecutablePath $p.pyExe -ExpectedCommandLine $cmd -CurrentProcess $same)) { throw 'exact identity should match' }
        if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationFileTime $ft -ExpectedExecutablePath $p.pyExe -ExpectedCommandLine $cmd -CurrentProcess $oneTick) { throw '1-tick FILETIME mismatch must be rejected' }
        if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationFileTime $ft -ExpectedExecutablePath '' -ExpectedCommandLine $cmd -CurrentProcess $noExe) { throw 'missing ExecutablePath must be rejected' }
        if (Test-ProcessIdentityMatches -ExpectedProcessId 4321 -ExpectedName 'python.exe' -ExpectedCreationFileTime $ft -ExpectedExecutablePath $p.pyExe -ExpectedCommandLine $cmd -CurrentProcess $diffExe) { throw 'different ExecutablePath must be rejected' }
        Write-Output 'PASS:CANONICAL'
      `;
      const output = execFileSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand], {
        encoding: 'utf8',
        input: JSON.stringify(payload),
      });
      assert.match(output, /PASS:CANONICAL/);
    } finally {
      await rm(tempRoot, { recursive: true, force: true });
    }
  });

  test('windows cleanup script honors manifest-only entrypoints, exact root desktop binaries, and >260-char paths', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-edge-test-'));
    try {
      // 1. Non-default manifest entrypoint must NOT also allow unlisted launch_backend.py.
      const customRoot = join(tempRoot, 'manifest_custom');
      const customBackend = join(customRoot, 'backend');
      const customPyDir = join(customBackend, 'python');
      await mkdir(customPyDir, { recursive: true });
      const customPyExe = join(customPyDir, 'python.exe');
      const customEntry = join(customBackend, 'custom_entry.py');
      const unlistedDefault = join(customBackend, 'launch_backend.py');
      await Promise.all([
        writeFile(customPyExe, '', 'utf8'),
        writeFile(customEntry, 'print("custom")\n', 'utf8'),
        writeFile(unlistedDefault, 'print("default")\n', 'utf8'),
        writeFile(join(customBackend, 'runtime-manifest.json'), JSON.stringify({ entrypoint: 'custom_entry.py' }), 'utf8'),
      ]);

      // 2. Manifest without entrypoint falls back to launch_backend.py.
      const noEntryRoot = join(tempRoot, 'manifest_no_entry');
      const noEntryBackend = join(noEntryRoot, 'backend');
      await mkdir(noEntryBackend, { recursive: true });
      const fallbackDefault = join(noEntryBackend, 'launch_backend.py');
      await Promise.all([
        writeFile(fallbackDefault, 'print("fallback")\n', 'utf8'),
        writeFile(join(noEntryBackend, 'runtime-manifest.json'), JSON.stringify({ mode: 'packaged' }), 'utf8'),
      ]);

      // 3. Long path exceeding legacy MAX_PATH (260 chars).
      const longSegments = ['long_root_a'.repeat(5), 'long_root_b'.repeat(5), 'long_root_c'.repeat(5), 'long_root_d'.repeat(5), 'AstrBot'];
      const longInstallRoot = join(tempRoot, ...longSegments);
      assert.ok(longInstallRoot.length > 260, `Expected longInstallRoot > 260 chars, got ${longInstallRoot.length}`);
      const longBackend = join(longInstallRoot, 'backend');
      const longPyDir = join(longBackend, 'python');
      const longPortableDir = join(longInstallRoot, 'portable');
      await Promise.all([
        mkdir(toExtendedWinPath(longPyDir), { recursive: true }),
        mkdir(toExtendedWinPath(longPortableDir), { recursive: true }),
      ]);
      const longPyExe = join(longPyDir, 'python.exe');
      const longManifestEntry = join(longBackend, 'long_entry.py');
      const longUnlistedDefault = join(longBackend, 'launch_backend.py');
      const longRootDesktop = join(longInstallRoot, 'astrbot.exe');
      const longPortableDesktop = join(longPortableDir, 'astrbot.exe');
      await Promise.all([
        writeFile(toExtendedWinPath(longPyExe), '', 'utf8'),
        writeFile(toExtendedWinPath(longManifestEntry), 'print("long")\n', 'utf8'),
        writeFile(toExtendedWinPath(longUnlistedDefault), 'print("long-default")\n', 'utf8'),
        writeFile(toExtendedWinPath(join(longBackend, 'runtime-manifest.json')), JSON.stringify({ entrypoint: 'long_entry.py' }), 'utf8'),
        writeFile(toExtendedWinPath(longRootDesktop), '', 'utf8'),
        writeFile(toExtendedWinPath(longPortableDesktop), '', 'utf8'),
      ]);

      const payload = {
        customRoot,
        customPyExe,
        customEntry,
        unlistedDefault,
        noEntryRoot,
        fallbackDefault,
        longInstallRoot,
        longPyExe,
        longManifestEntry,
        longUnlistedDefault,
        longRootDesktop,
        longPortableDesktop,
      };
      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const psCommand = `
        . '${escapedScript}'
        $p = [Console]::In.ReadToEnd() | ConvertFrom-Json

        # A. Manifest with custom entrypoint excludes unlisted launch_backend.py.
        $cRoot = Resolve-CanonicalPath -PathValue $p.customRoot
        $cRootSep = Get-PathPrefixWithSeparator -NormalizedPath $cRoot
        $cAllowed = @(Get-AllowedBackendScriptPaths -installRoot $cRoot)
        $cEntryCanon = Resolve-CanonicalPath -PathValue $p.customEntry
        $cDefaultCanon = Resolve-CanonicalPath -PathValue $p.unlistedDefault
        if ($cAllowed -notcontains $cEntryCanon) { throw 'custom manifest entrypoint missing from allowlist' }
        if ($cAllowed -contains $cDefaultCanon) { throw 'unlisted launch_backend.py must not be allowed when manifest declares another entrypoint' }
        if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.customPyExe -CommandLine ('"' + $p.customPyExe + '" "' + $p.customEntry + '"') -installRoot $cRoot -installRootWithSep $cRootSep -AllowedScriptPaths $cAllowed)) { throw 'declared custom entrypoint should match' }
        if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.customPyExe -CommandLine ('"' + $p.customPyExe + '" "' + $p.unlistedDefault + '"') -installRoot $cRoot -installRootWithSep $cRootSep -AllowedScriptPaths $cAllowed) { throw 'unlisted launch_backend.py must not match' }

        # B. Manifest without entrypoint falls back to launch_backend.py.
        $nRoot = Resolve-CanonicalPath -PathValue $p.noEntryRoot
        $nAllowed = @(Get-AllowedBackendScriptPaths -installRoot $nRoot)
        $nDefaultCanon = Resolve-CanonicalPath -PathValue $p.fallbackDefault
        if ($nAllowed -notcontains $nDefaultCanon) { throw 'launch_backend.py should be allowed when manifest omits entrypoint' }

        # C. Long paths (>260 chars) normalize, canonicalize, read manifest, and match cleanly.
        $longDotDot = $p.longInstallRoot + '\\backend\\sub\\..\\long_entry.py'
        $normLong = ConvertTo-NormalizedPath -PathValue ('\\\\?\\' + $longDotDot)
        if ($normLong -ine $p.longManifestEntry) { throw "long path normalization mismatch: $normLong" }
        $lRoot = Resolve-CanonicalPath -PathValue $p.longInstallRoot
        if ([string]::IsNullOrWhiteSpace($lRoot) -or $lRoot.Length -le 260) { throw "long install root failed canonicalization: $lRoot" }
        $lRootSep = Get-PathPrefixWithSeparator -NormalizedPath $lRoot
        $lAllowed = @(Get-AllowedBackendScriptPaths -installRoot $lRoot)
        $lEntryCanon = Resolve-CanonicalPath -PathValue ('\\\\?\\' + $p.longManifestEntry)
        if ($lAllowed -notcontains $lEntryCanon) { throw 'long manifest entrypoint missing from allowlist' }
        if ($lAllowed.Count -ne 1) { throw "unexpected long allowlist entries: $($lAllowed -join ', ')" }
        if (-not (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.longPyExe -CommandLine ('"' + $p.longPyExe + '" "' + $p.longManifestEntry + '"') -installRoot $lRoot -installRootWithSep $lRootSep -AllowedScriptPaths $lAllowed)) { throw 'long-path backend should match' }
        if (Test-IsTargetBackendProcess -ProcessName 'python.exe' -ExecutablePath $p.longPyExe -CommandLine ('"' + $p.longPyExe + '" "' + $p.longUnlistedDefault + '"') -installRoot $lRoot -installRootWithSep $lRootSep -AllowedScriptPaths $lAllowed) { throw 'long-path unlisted launch_backend.py must not match' }
        if (-not (Test-IsTargetBackendProcess -ProcessName 'astrbot.exe' -ExecutablePath $p.longRootDesktop -CommandLine ('"' + $p.longRootDesktop + '"') -installRoot $lRoot -installRootWithSep $lRootSep -AllowedScriptPaths $lAllowed)) { throw 'long-path root desktop shell should match' }
        if (Test-IsTargetBackendProcess -ProcessName 'astrbot.exe' -ExecutablePath $p.longPortableDesktop -CommandLine ('"' + $p.longPortableDesktop + '"') -installRoot $lRoot -installRootWithSep $lRootSep -AllowedScriptPaths $lAllowed) { throw 'long-path nested portable desktop shell must be rejected' }

        # D. Stubbed canonical paths: C:\\AstrBot\\astrbot.exe matches while C:\\AstrBot\\portable\\astrbot.exe is rejected.
        $origResolve = ${'${function:Resolve-CanonicalPath}'}
        try {
          function Resolve-CanonicalPath { param([string]$PathValue) return (ConvertTo-NormalizedPath -PathValue $PathValue) }
          if (-not (Test-IsTargetBackendProcess -ProcessName 'astrbot.exe' -ExecutablePath 'C:\\AstrBot\\astrbot.exe' -CommandLine '"C:\\AstrBot\\astrbot.exe"' -installRoot 'C:\\AstrBot' -installRootWithSep 'C:\\AstrBot\\' -AllowedScriptPaths @())) { throw 'stubbed root astrbot.exe should match' }
          if (Test-IsTargetBackendProcess -ProcessName 'astrbot.exe' -ExecutablePath 'C:\\AstrBot\\portable\\astrbot.exe' -CommandLine '"C:\\AstrBot\\portable\\astrbot.exe"' -installRoot 'C:\\AstrBot' -installRootWithSep 'C:\\AstrBot\\' -AllowedScriptPaths @()) { throw 'stubbed nested portable astrbot.exe must be rejected' }
        } finally {
          Set-Item -Path function:Resolve-CanonicalPath -Value $origResolve
        }
        Write-Output 'PASS:EDGES'
      `;
      const output = execFileSync('powershell.exe', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand], {
        encoding: 'utf8',
        input: JSON.stringify(payload),
      });
      assert.match(output, /PASS:EDGES/);
    } finally {
      await rm(toExtendedWinPath(tempRoot), { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  test('Stop-VerifiedTargetProcess enforces exact FILETIME, genuinely waits on pinned handle, and cleanup exits nonzero on failure', async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-cleanup-kill-test-'));
    const children = [];
    const spawnChild = (exePath, args) => {
      const child = spawn(exePath, args, { stdio: 'ignore', windowsHide: true });
      assert.ok(child.pid, `expected spawned test process (${exePath}) to have a PID`);
      children.push(child);
      return child;
    };

    try {
      const desktopExe = join(tempRoot, 'astrbot.exe');
      const backendPyDir = join(tempRoot, 'backend', 'python');
      const pluginDir = join(tempRoot, 'plugins');
      await Promise.all([mkdir(backendPyDir, { recursive: true }), mkdir(pluginDir, { recursive: true })]);

      const fakePyExe = join(backendPyDir, 'python.exe');
      const backendScript = join(tempRoot, 'backend', 'launch_backend.py');
      const pluginScript = join(pluginDir, 'helper.py');
      await Promise.all([
        copyFile(process.execPath, desktopExe),
        copyFile(process.execPath, fakePyExe),
        writeFile(backendScript, 'setInterval(() => {}, 10000);\n', 'utf8'),
        writeFile(pluginScript, 'setInterval(() => {}, 10000);\n', 'utf8'),
      ]);

      const waitChild = spawnChild(desktopExe, ['-e', 'setInterval(() => {}, 10000);']);
      const killChild = spawnChild(desktopExe, ['-e', 'setInterval(() => {}, 10000);']);

      const triggerFile = join(tempRoot, 'trigger-delayed-exit.flag');
      let delayedKillTimer = null;
      const pollTrigger = setInterval(async () => {
        try {
          await readFile(triggerFile);
          clearInterval(pollTrigger);
          delayedKillTimer = setTimeout(() => {
            try { waitChild.kill('SIGKILL'); } catch {}
          }, 180);
        } catch {}
      }, 25);

      const escapedScript = scriptFilePath.replace(/'/g, "''");
      const escapedRoot = tempRoot.replace(/'/g, "''");
      const escapedTrigger = triggerFile.replace(/'/g, "''");

      try {
        const psCommand = `
          . '${escapedScript}'
          $root = Resolve-CanonicalPath -PathValue '${escapedRoot}'
          $rootSep = Get-PathPrefixWithSeparator -NormalizedPath $root
          $waitPid = ${waitChild.pid}; $killPid = ${killChild.pid}
          $waitCim = Get-CimInstance Win32_Process -Filter "ProcessId = $waitPid" | Select-Object -First 1
          $waitFt = Get-ProcessCreationFileTime -ProcessId $waitPid
          if ($null -eq $waitCim -or $null -eq $waitFt) { throw 'failed to inspect waitChild' }

          # A. 1-tick FILETIME mismatch must refuse to kill and return single [bool] $false.
          $rWrong = Stop-VerifiedTargetProcess -ProcessId $waitCim.ProcessId -ProcessName $waitCim.Name -ExpectedCreationFileTime ($waitFt + 1) -ExecutablePath $waitCim.ExecutablePath -CommandLine $waitCim.CommandLine -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths @() -ExitWaitTimeoutMs 500
          if (-not ($rWrong -is [bool]) -or $rWrong) { throw '1-tick FILETIME mismatch must return single boolean false' }

          # B. Genuine exit-wait timeout: stub terminate as no-op and verify WaitForSingleObject blocks >= 120ms and returns $false.
          $origTerm = ${'${function:Invoke-TerminatePinnedProcess}'}
          $sw = [System.Diagnostics.Stopwatch]::StartNew()
          try {
            function Invoke-TerminatePinnedProcess { param([IntPtr]$Handle) return $true }
            $rTimeout = Stop-VerifiedTargetProcess -ProcessId $waitCim.ProcessId -ProcessName $waitCim.Name -ExpectedCreationFileTime $waitFt -ExecutablePath $waitCim.ExecutablePath -CommandLine $waitCim.CommandLine -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths @() -ExitWaitTimeoutMs 180
          } finally {
            $sw.Stop()
            Set-Item -Path function:Invoke-TerminatePinnedProcess -Value $origTerm
          }
          if (-not ($rTimeout -is [bool]) -or $rTimeout) { throw 'exit wait timeout must return single boolean false' }
          if ($sw.ElapsedMilliseconds -lt 120) { throw "exit wait returned too quickly ($($sw.ElapsedMilliseconds)ms)" }

          # C. Nonzero cleanup exit code when stopping a matched process fails.
          $exitCodeOnFail = 0
          try {
            function Invoke-TerminatePinnedProcess { param([IntPtr]$Handle) return $false }
            Invoke-BackendCleanup -InstallDir $root -ExitCodeOut ([ref]$exitCodeOnFail) | Out-Null
          } finally {
            Set-Item -Path function:Invoke-TerminatePinnedProcess -Value $origTerm
          }
          if ($exitCodeOnFail -ne 1) { throw "Invoke-BackendCleanup must return exit code 1 on stop failure, got $exitCodeOnFail" }

          # D. Genuine delayed-exit wait: blocks until external kill after ~180ms, then returns $true.
          $obs = [AstrBotCleanupNative]::OpenQueryProcess([uint32]$waitPid)
          try {
            $sw2 = [System.Diagnostics.Stopwatch]::StartNew()
            try {
              function Invoke-TerminatePinnedProcess { param([IntPtr]$Handle) Set-Content -LiteralPath '${escapedTrigger}' -Value 'go' -Encoding ASCII; return $true }
              $rDelayed = Stop-VerifiedTargetProcess -ProcessId $waitCim.ProcessId -ProcessName $waitCim.Name -ExpectedCreationFileTime $waitFt -ExecutablePath $waitCim.ExecutablePath -CommandLine $waitCim.CommandLine -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths @() -ExitWaitTimeoutMs 4000
            } finally {
              $sw2.Stop()
              Set-Item -Path function:Invoke-TerminatePinnedProcess -Value $origTerm
            }
            if (-not ($rDelayed -is [bool]) -or -not $rDelayed) { throw 'delayed exit wait should return single boolean true' }
            if ($sw2.ElapsedMilliseconds -lt 120) { throw "returned before delayed exit ($($sw2.ElapsedMilliseconds)ms)" }
            if ([AstrBotCleanupNative]::GetProcessWaitState($obs.Handle) -ne 0) { throw 'waitChild still running after true return' }
          } finally {
            [AstrBotCleanupNative]::ClosePinnedProcess($obs.Handle)
          }

          # E. Real unstubbed TerminateProcess + WaitForSingleObject on killChild + already-exited check.
          $killCim = Get-CimInstance Win32_Process -Filter "ProcessId = $killPid" | Select-Object -First 1
          $killFt = Get-ProcessCreationFileTime -ProcessId $killPid
          $kObs = [AstrBotCleanupNative]::OpenQueryProcess([uint32]$killPid)
          try {
            $stopped = Stop-VerifiedTargetProcess -ProcessId $killCim.ProcessId -ProcessName $killCim.Name -ExpectedCreationFileTime $killFt -ExecutablePath $killCim.ExecutablePath -CommandLine $killCim.CommandLine -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths @() -ExitWaitTimeoutMs 5000
            if (-not ($stopped -is [bool]) -or -not $stopped) { throw 'live kill should return single boolean true' }
            if ([AstrBotCleanupNative]::GetProcessWaitState($kObs.Handle) -ne 0) { throw 'killChild still running after true return' }
          } finally {
            [AstrBotCleanupNative]::ClosePinnedProcess($kObs.Handle)
          }
          $rGone = Stop-VerifiedTargetProcess -ProcessId $killCim.ProcessId -ProcessName $killCim.Name -ExpectedCreationFileTime $killFt -ExecutablePath $killCim.ExecutablePath -CommandLine $killCim.CommandLine -installRoot $root -installRootWithSep $rootSep -AllowedScriptPaths @() -ExitWaitTimeoutMs 100
          if (-not ($rGone -is [bool]) -or $rGone) { throw 'already-exited PID must return single boolean false' }
          Write-Output 'PASS:WAIT_EXIT'
        `;
        const { stdout: output } = await execFileAsync(
          'powershell.exe',
          ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', psCommand],
          { encoding: 'utf8' }
        );
        assert.match(output, /PASS:WAIT_EXIT/);
      } finally {
        clearInterval(pollTrigger);
        if (delayedKillTimer) clearTimeout(delayedKillTimer);
      }

      // End-to-end CLI invocation: stops packaged backend python.exe while leaving plugin python.exe alive.
      const backendChild = spawnChild(fakePyExe, [backendScript]);
      const pluginChild = spawnChild(fakePyExe, [pluginScript]);
      const cliOutput = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath, '-InstallDir', tempRoot],
        { encoding: 'utf8' }
      );
      assert.match(cliOutput, /\[astrbot-installer\] install root:/);
      assert.match(cliOutput, new RegExp(`matched process: pid=${backendChild.pid}\\b`));
      assert.doesNotMatch(cliOutput, new RegExp(`matched process: pid=${pluginChild.pid}\\b`));
      assert.throws(() => process.kill(backendChild.pid, 0), 'backend child should have been terminated');
      assert.doesNotThrow(() => process.kill(pluginChild.pid, 0), 'unrelated plugin python should stay alive');

      // End-to-end CLI via ASTRBOT_CLEANUP_INSTALL_DIR with trailing backslash (simulating NSIS /D=D:\AstrBot\):
      // bypasses Win32 CommandLineToArgvW \" quote escaping and stops the packaged backend cleanly.
      const envBackendChild = spawnChild(fakePyExe, [backendScript]);
      const envCliOutput = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath],
        {
          encoding: 'utf8',
          env: { ...process.env, ASTRBOT_CLEANUP_INSTALL_DIR: `${tempRoot}\\` },
        }
      );
      assert.match(envCliOutput, /\[astrbot-installer\] install root:/);
      assert.match(envCliOutput, new RegExp(`matched process: pid=${envBackendChild.pid}\\b`));
      assert.doesNotMatch(envCliOutput, new RegExp(`matched process: pid=${pluginChild.pid}\\b`));
      assert.throws(() => process.kill(envBackendChild.pid, 0), 'env-passed trailing-backslash install root must stop backend');
      assert.doesNotThrow(() => process.kill(pluginChild.pid, 0), 'unrelated plugin python should stay alive');

      // Explicit -InstallDir remains backward-compatible and takes precedence over ASTRBOT_CLEANUP_INSTALL_DIR.
      const overrideBackendChild = spawnChild(fakePyExe, [backendScript]);
      const overrideCliOutput = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath, '-InstallDir', tempRoot],
        {
          encoding: 'utf8',
          env: { ...process.env, ASTRBOT_CLEANUP_INSTALL_DIR: 'D:"' },
        }
      );
      assert.match(overrideCliOutput, new RegExp(`matched process: pid=${overrideBackendChild.pid}\\b`));
      assert.throws(() => process.kill(overrideBackendChild.pid, 0), 'explicit -InstallDir must override env var');
      assert.doesNotThrow(() => process.kill(pluginChild.pid, 0), 'unrelated plugin python should stay alive');

      // Malformed non-empty install paths (such as mangled CommandLineToArgvW quotes D:" or D:\AstrBot")
      // must emit a warning and fail closed with exit code 1 rather than silently succeeding.
      for (const badCase of [
        { label: 'env D:"', args: ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath], env: { ...process.env, ASTRBOT_CLEANUP_INSTALL_DIR: 'D:"' } },
        { label: 'env D:\\AstrBot"', args: ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath], env: { ...process.env, ASTRBOT_CLEANUP_INSTALL_DIR: 'D:\\AstrBot"' } },
        { label: 'param D:"', args: ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath, '-InstallDir', 'D:"'], env: { ...process.env } },
        { label: 'param D:\\AstrBot"', args: ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptFilePath, '-InstallDir', 'D:\\AstrBot"'], env: { ...process.env } },
      ]) {
        let failedError = null;
        try {
          execFileSync('powershell.exe', badCase.args, { encoding: 'utf8', env: badCase.env });
        } catch (err) {
          failedError = err;
        }
        assert.ok(failedError, `expected malformed install dir (${badCase.label}) to exit non-zero`);
        assert.equal(failedError.status, 1, `expected exit code 1 for ${badCase.label}`);
        const combinedOutput = `${failedError.stdout ?? ''}\n${failedError.stderr ?? ''}`;
        assert.match(combinedOutput, /failed to normalize install root/i, `expected warning for ${badCase.label}`);
      }
    } finally {
      await Promise.all(
        children.map((child) => {
          if (!child || child.exitCode !== null || child.signalCode !== null) return Promise.resolve();
          return new Promise((resolve) => {
            child.once('close', resolve);
            try { child.kill('SIGKILL'); } catch { resolve(); }
          });
        })
      );
      await rm(tempRoot, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  test('compiled NSIS installer extracts incoming cleanup script to $PLUGINSDIR during in-place upgrade without running old root marker', async (t) => {
    const makensisPath = resolveMakensisPath();
    if (!makensisPath) {
      if (process.env.CI) {
        assert.fail('makensis.exe must be installed in Windows CI to verify NSIS upgrade hook behavior');
      }
      t.skip('makensis.exe not available locally');
      return;
    }

    const tempRoot = await mkdtemp(join(tmpdir(), 'astrbot-nsis-upgrade-test-'));
    const children = [];
    const spawnChild = (exePath, args) => {
      const child = spawn(exePath, args, { stdio: 'ignore', windowsHide: true });
      assert.ok(child.pid, `expected spawned test process (${exePath}) to have a PID`);
      children.push(child);
      return child;
    };

    try {
      const buildDir = join(tempRoot, 'nsis-build');
      const installRoot = join(tempRoot, 'installed-app');
      const backendPyDir = join(installRoot, 'backend', 'python');
      const pluginDir = join(installRoot, 'plugins');
      await Promise.all([
        mkdir(buildDir, { recursive: true }),
        mkdir(backendPyDir, { recursive: true }),
        mkdir(pluginDir, { recursive: true }),
      ]);

      const markerFlagPath = join(installRoot, 'old-root-marker-ran.txt');
      const oldRootScriptPath = join(installRoot, 'kill-backend-processes.ps1');
      const fakePyExe = join(backendPyDir, 'python.exe');
      const backendScript = join(installRoot, 'backend', 'launch_backend.py');
      const pluginScript = join(pluginDir, 'helper.py');
      const incomingPayload = join(buildDir, 'incoming-payload.txt');
      const nsiScript = join(buildDir, 'upgrade-test.nsi');
      const installerExe = join(buildDir, 'upgrade-test-setup.exe');

      await Promise.all([
        // Marker script simulating an older installed script at $INSTDIR with no _up_\resources staging dir.
        writeFile(
          oldRootScriptPath,
          `param([string]$InstallDir)\nSet-Content -LiteralPath '${markerFlagPath.replace(/'/g, "''")}' -Value 'OLD_SCRIPT_RAN' -Encoding ASCII\nexit 99\n`,
          'utf8'
        ),
        copyFile(process.execPath, fakePyExe),
        writeFile(backendScript, 'setInterval(() => {}, 10000);\n', 'utf8'),
        writeFile(pluginScript, 'setInterval(() => {}, 10000);\n', 'utf8'),
        writeFile(incomingPayload, 'upgraded-ok\n', 'utf8'),
      ]);

      assert.equal(existsSync(join(installRoot, '_up_')), false, 'precondition: no _up_ staging directory');

      const nsiSource = [
        'Unicode true',
        'RequestExecutionLevel user',
        'SilentInstall silent',
        'SilentUnInstall silent',
        '!include "LogicLib.nsh"',
        '!define PRODUCTNAME "AstrBotUpgradeTest"',
        '!define MAINBINARYNAME "astrbot"',
        `!include "${hookFilePath}"`,
        'Name "AstrBotUpgradeTest"',
        `OutFile "${installerExe}"`,
        `InstallDir "${installRoot}"`,
        'Var DeleteAppDataCheckboxState',
        'Var UpdateMode',
        '',
        'Section Install',
        '  SetOutPath "$INSTDIR"',
        '  !insertmacro NSIS_HOOK_PREINSTALL',
        `  File "/oname=installed-marker.txt" "${incomingPayload}"`,
        '  WriteUninstaller "$INSTDIR\\uninstall.exe"',
        'SectionEnd',
        '',
        'Section Uninstall',
        '  !insertmacro NSIS_HOOK_PREUNINSTALL',
        '  Delete "$INSTDIR\\installed-marker.txt"',
        'SectionEnd',
        '',
      ].join('\r\n');
      await writeFile(nsiScript, nsiSource, 'utf8');

      execFileSync(makensisPath, ['/V2', nsiScript], { encoding: 'utf8' });
      assert.equal(existsSync(installerExe), true, 'expected compiled NSIS installer');

      // 1. In-place upgrade: PREINSTALL runs before resources are extracted; old root marker must never execute.
      // Pass a trailing backslash via /D=... when temp path has no spaces so NSIS exercises trailing-backslash $INSTDIR.
      const upgradeBackendChild = spawnChild(fakePyExe, [backendScript]);
      const pluginChild = spawnChild(fakePyExe, [pluginScript]);
      const installArgs = installRoot.includes(' ') ? ['/S'] : ['/S', `/D=${installRoot}\\`];

      await execFileAsync(installerExe, installArgs, { encoding: 'utf8' });

      assert.equal(existsSync(markerFlagPath), false, 'old root marker script must never run during in-place upgrade');
      assert.equal(await readFile(join(installRoot, 'installed-marker.txt'), 'utf8'), 'upgraded-ok\n');
      assert.throws(() => process.kill(upgradeBackendChild.pid, 0), 'embedded incoming cleanup script must stop packaged backend');
      assert.doesNotThrow(() => process.kill(pluginChild.pid, 0), 'embedded incoming cleanup script must leave unrelated plugin python running');

      // 2. Uninstall: PREUNINSTALL also uses embedded $PLUGINSDIR copy and handles trailing-backslash _?=... cleanly.
      const uninstallBackendChild = spawnChild(fakePyExe, [backendScript]);
      await execFileAsync(join(installRoot, 'uninstall.exe'), ['/S', `_?=${installRoot}\\`], { encoding: 'utf8' });

      assert.equal(existsSync(markerFlagPath), false, 'old root marker script must never run during uninstall');
      assert.equal(existsSync(join(installRoot, 'installed-marker.txt')), false, 'uninstaller should remove installed payload');
      assert.throws(() => process.kill(uninstallBackendChild.pid, 0), 'embedded uninstaller cleanup script must stop packaged backend');
      assert.doesNotThrow(() => process.kill(pluginChild.pid, 0), 'embedded uninstaller cleanup script must leave unrelated plugin python running');
    } finally {
      await Promise.all(
        children.map((child) => {
          if (!child || child.exitCode !== null || child.signalCode !== null) return Promise.resolve();
          return new Promise((resolve) => {
            child.once('close', resolve);
            try { child.kill('SIGKILL'); } catch { resolve(); }
          });
        })
      );
      await rm(tempRoot, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });
}

test('nsis installer hook embeds incoming cleanup script into $PLUGINSDIR and aborts on extraction or cleanup failure', async () => {
  const source = await readFile(hookPath, 'utf8');
  const codeText = extractNsisMacroBody(source, 'NSIS_RUN_BACKEND_CLEANUP')
    .filter((line) => line.length > 0 && !line.startsWith(';'))
    .join('\n');
  const initIdx = codeText.search(/\bInitPluginsDir\b/);
  const extractIdx = codeText.search(/File\s+"\/oname=\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_EXTRACTED\}"\s+"\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_SOURCE\}"/);
  const setEnvIdx = codeText.search(/System::Call\s+'kernel32::SetEnvironmentVariable\(t "\$\{ASTRBOT_BACKEND_CLEANUP_INSTALL_DIR_ENV\}",\s*t r3\)\s*i\.r2'/);
  const execIdx = codeText.search(/nsExec::ExecToLog\s+'"\$0"\s+-NoProfile\s+-ExecutionPolicy\s+Bypass\s+-File\s+"\$1"'/);
  const unsetEnvIdx = codeText.search(/System::Call\s+'kernel32::SetEnvironmentVariable\(t "\$\{ASTRBOT_BACKEND_CLEANUP_INSTALL_DIR_ENV\}",\s*p 0\)'/);

  assert.equal(getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_SOURCE'), '${__FILEDIR__}\\kill-backend-processes.ps1');
  assert.equal(getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_EXTRACTED'), '$PLUGINSDIR\\kill-backend-processes.ps1');
  assert.equal(getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_INSTALL_DIR_ENV'), 'ASTRBOT_CLEANUP_INSTALL_DIR');
  assert.ok(initIdx !== -1 && extractIdx !== -1 && setEnvIdx !== -1 && execIdx !== -1 && unsetEnvIdx !== -1);
  assert.ok(initIdx < extractIdx && extractIdx < setEnvIdx && setEnvIdx < execIdx && execIdx < unsetEnvIdx);
  assert.doesNotMatch(codeText, /\$INSTDIR\\(?:_up_\\resources\\)?kill-backend-processes\.ps1/i);
  assert.doesNotMatch(codeText, /-InstallDir\b/i);
  assert.match(codeText, /\$\{If\}\s+\$\{Errors\}/);
  assert.match(codeText, /\$\{If\}\s+\$2\s*=\s*0/);
  assert.match(codeText, /Pop\s+\$2/);
  assert.match(codeText, /\$\{If\}\s+\$2\s+!=\s+"0"/);
  assert.match(codeText, /\bAbort\b/);
});

test('nsis post-install hook removes updater staging without touching user data', async () => {
  const source = await readFile(hookPath, 'utf8');
  const postInstallBody = extractNsisMacroBody(source, 'NSIS_HOOK_POSTINSTALL').join('\n');
  assert.match(postInstallBody, /RmDir\s+\/r\s+"\$INSTDIR\\_up_"/);
  assert.doesNotMatch(postInstallBody, /USERPROFILE|\\\.astrbot/);
});
