import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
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
  assert.match(source, /Write-Output\s+"\[astrbot-installer\]\s+stopping process:/);
});

test('windows cleanup script only matches processes under the provided install root', async () => {
  const source = await readFile(scriptPath, 'utf8');

  assert.match(source, /function Test-IsUnderInstallRoot/);
  assert.match(source, /\$normalized -ieq \$installRoot/);
  assert.match(source, /\$normalized\.StartsWith\(\$installRootWithSep/);
});

test('windows cleanup script requires python processes to run install-root launch_backend.py and normalizes extended paths', async () => {
  const source = await readFile(scriptPath, 'utf8');

  assert.match(source, /function Test-IsTargetBackendProcess/);
  assert.match(source, /function Get-PythonScriptPath/);
  assert.match(source, /\\\\\?\\/);
  assert.match(source, /launch_backend\.py/);
});

if (process.platform === 'win32') {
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
        label: 'relative script path',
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
        $root = $c.root
        $rootSep = $root + '\\'
        $actual = Test-IsTargetBackendProcess -ProcessName $c.name -ExecutablePath $c.exe -CommandLine $c.cmd -installRoot $root -installRootWithSep $rootSep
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
