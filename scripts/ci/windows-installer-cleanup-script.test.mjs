import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const scriptPath = new URL('../../src-tauri/windows/kill-backend-processes.ps1', import.meta.url);
const scriptFilePath = fileURLToPath(scriptPath);
const hookPath = new URL('../../src-tauri/windows/nsis-installer-hooks.nsh', import.meta.url);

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
        @{ input = 'C:\\'; expected = 'C:\\' },
        @{ input = 'D:\\AstrBot\\'; expected = 'D:\\AstrBot' }
      )
      foreach ($c in $checks) {
        $actual = ConvertTo-NormalizedPath -PathValue $c.input
        if ($actual -ine $c.expected) { throw "ConvertTo-NormalizedPath('$($c.input)'): expected='$($c.expected)' actual='$actual'" }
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
        ['astrbot-desktop-tauri.exe', desktopExe, `"${desktopExe}"`, true, 'desktop shell binary'],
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

test('nsis installer hook prefers updater-staged cleanup script before install-root fallback and aborts on failure', async () => {
  const source = await readFile(hookPath, 'utf8');
  const bodyText = extractNsisMacroBody(source, 'NSIS_RUN_BACKEND_CLEANUP').join('\n');
  const stagedIdx = bodyText.search(/StrCpy\s+\$1\s+"\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_UPDATER_STAGED\}"/);
  const fileExistsIdx = bodyText.search(/IfFileExists\s+"\$1"\s+\+2\s+0/);
  const fallbackIdx = bodyText.search(/StrCpy\s+\$1\s+"\$\{ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT\}"/);

  assert.equal(getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_UPDATER_STAGED'), '$INSTDIR\\_up_\\resources\\kill-backend-processes.ps1');
  assert.equal(getNsisDefineValue(source, 'ASTRBOT_BACKEND_CLEANUP_SCRIPT_INSTALL_ROOT'), '$INSTDIR\\kill-backend-processes.ps1');
  assert.ok(stagedIdx !== -1 && fileExistsIdx !== -1 && fallbackIdx !== -1);
  assert.ok(stagedIdx < fileExistsIdx && fileExistsIdx < fallbackIdx);
  assert.match(bodyText, /nsExec::ExecToLog/);
  assert.match(bodyText, /Pop\s+\$2/);
  assert.match(bodyText, /\$\{If\}\s+\$2\s+!=\s+"0"/);
  assert.match(bodyText, /\bAbort\b/);
});

test('nsis post-install hook removes updater staging without touching user data', async () => {
  const source = await readFile(hookPath, 'utf8');
  const postInstallBody = extractNsisMacroBody(source, 'NSIS_HOOK_POSTINSTALL').join('\n');
  assert.match(postInstallBody, /RmDir\s+\/r\s+"\$INSTDIR\\_up_"/);
  assert.doesNotMatch(postInstallBody, /USERPROFILE|\\\.astrbot/);
});
