import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

import {
  copyTree,
  createPythonInstallEnv,
  prunePythonBytecodeArtifacts,
  resolveAndValidateRuntimeSource,
  resolveRuntimePython,
} from './runtime-layout-utils.mjs';
import {
  resolveExpectedRuntimeVersion,
  validateRuntimePython,
} from './runtime-version-utils.mjs';
import {
  patchLinuxRuntimeRpaths,
  pruneLinuxTkinterRuntime,
} from './runtime-linux-compat-utils.mjs';
import { isWindowsArm64BundledRuntime } from './runtime-arch-utils.mjs';
import { generateRuntimeCoreLock } from './runtime-core-lock.mjs';
import { createRuntimeManifest } from './runtime-manifest.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const projectRoot = path.resolve(__dirname, '..', '..');
const sourceDir = process.env.ASTRBOT_SOURCE_DIR
  ? path.resolve(process.env.ASTRBOT_SOURCE_DIR)
  : null;
const outputDir = path.join(projectRoot, 'resources', 'backend');
const appDir = path.join(outputDir, 'app');
const runtimeDir = path.join(outputDir, 'python');
const manifestPath = path.join(outputDir, 'runtime-manifest.json');
const runtimeCoreLockPath = path.join(appDir, 'runtime-core-lock.json');
const launcherPath = path.join(outputDir, 'launch_backend.py');
const launcherTemplatePath = path.join(__dirname, 'templates', 'launch_backend.py');
const importScannerScriptPath = path.join(__dirname, 'tools', 'scan_imports.py');
const validateDiscordScriptPath = path.join(__dirname, 'tools', 'validate_discord.py');

const runtimeSource =
  process.env.ASTRBOT_DESKTOP_BACKEND_RUNTIME ||
  process.env.ASTRBOT_DESKTOP_CPYTHON_HOME;
const requirePipProbe = process.env.ASTRBOT_DESKTOP_REQUIRE_PIP === '1';
const desktopVersionOverride = process.env.ASTRBOT_DESKTOP_VERSION || '';
const sourceRef = process.env.ASTRBOT_SOURCE_GIT_REF || '';
const sourceCommit = process.env.ASTRBOT_SOURCE_GIT_COMMIT || '';

const requiredSourceEntries = [
  'astrbot',
  'main.py',
  'requirements.txt',
  'samples/stt_health_check.wav',
];
const optionalSourceEntries = ['changelogs'];

const requireSourceDir = () => {
  if (!sourceDir) {
    throw new Error('Missing ASTRBOT_SOURCE_DIR for backend build.');
  }
  if (!fs.existsSync(path.join(sourceDir, 'main.py'))) {
    throw new Error(`Invalid ASTRBOT_SOURCE_DIR: ${sourceDir}. main.py not found.`);
  }
  return sourceDir;
};

const prepareOutputDirs = () => {
  fs.rmSync(outputDir, { recursive: true, force: true });
  fs.mkdirSync(outputDir, { recursive: true });
  fs.mkdirSync(appDir, { recursive: true });
};

const resolveImportScannerPythonExecutable = () => {
  if (process.env.ASTRBOT_DESKTOP_IMPORT_SCANNER_PYTHON) {
    return process.env.ASTRBOT_DESKTOP_IMPORT_SCANNER_PYTHON;
  }
  if (process.env.PYTHON) {
    return process.env.PYTHON;
  }
  return process.platform === 'win32' ? 'python' : 'python3';
};

const IMPORT_SCANNER_TIMEOUT_MS = 30_000;
const importScannerCache = new Map();

const buildScannerCacheKey = (filePath) => {
  try {
    const stat = fs.statSync(filePath);
    return `${filePath}:${stat.mtimeMs}:${stat.size}`;
  } catch {
    return '';
  }
};

const invokeScannerProcess = (filePath) => {
  const scannerPython = resolveImportScannerPythonExecutable();
  return spawnSync(scannerPython, [importScannerScriptPath, filePath], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: IMPORT_SCANNER_TIMEOUT_MS,
  });
};

const parseScannerOutput = (result) => {
  if (result.error) {
    return { ok: false, type: 'process', reason: result.error };
  }

  if (result.status !== 0) {
    const details = result.stderr?.trim() || `exit code ${result.status}`;
    return { ok: false, type: 'exit', reason: new Error(details) };
  }

  try {
    const parsed = JSON.parse(result.stdout || '[]');
    if (!Array.isArray(parsed)) {
      throw new Error('scanner output is not an array');
    }
    return { ok: true, value: parsed };
  } catch (error) {
    return {
      ok: false,
      type: 'json',
      reason: error instanceof Error ? error : new Error(String(error)),
    };
  }
};

const warnImportScannerFailure = (filePath, details) => {
  console.warn(
    `[build-backend] failed to scan imports for ${path.basename(filePath)}: ${details}`,
  );
};

const runImportScanner = (filePath) => {
  const cacheKey = buildScannerCacheKey(filePath);
  if (cacheKey && importScannerCache.has(cacheKey)) {
    return importScannerCache.get(cacheKey);
  }

  const result = invokeScannerProcess(filePath);

  if (result.error) {
    if (result.error.code === 'ETIMEDOUT') {
      console.warn(
        `[build-backend] import scanner timed out after ${IMPORT_SCANNER_TIMEOUT_MS}ms for ${path.basename(filePath)}; skipping import analysis for this file.`,
      );
      return [];
    }
    warnImportScannerFailure(filePath, result.error.message || 'unknown process error');
    return [];
  }

  const parsedOutput = parseScannerOutput(result);
  if (!parsedOutput.ok) {
    if (parsedOutput.type === 'json') {
      console.warn(
        `[build-backend] invalid import scanner output for ${path.basename(filePath)}: ${parsedOutput.reason.message}`,
      );
    } else {
      warnImportScannerFailure(filePath, parsedOutput.reason.message);
    }
    return [];
  }

  if (cacheKey) {
    importScannerCache.set(cacheKey, parsedOutput.value);
  }
  return parsedOutput.value;
};

const addRootModule = (imports, relativeBareImports, name, fromRelativeBareImport = false) => {
  if (typeof name !== 'string') {
    return;
  }

  const rootModule = name.split('.')[0].trim();
  if (!rootModule || rootModule === '*') {
    return;
  }

  imports.add(rootModule);
  if (fromRelativeBareImport) {
    relativeBareImports.add(rootModule);
  }
};

const handleImportDescriptor = (descriptor, imports, relativeBareImports) => {
  if (typeof descriptor.module === 'string' && descriptor.module.trim()) {
    addRootModule(imports, relativeBareImports, descriptor.module);
  }
};

const handleFromDescriptor = (descriptor, imports, relativeBareImports) => {
  const level = Number.isInteger(descriptor.level) ? descriptor.level : 0;
  const moduleSpec = typeof descriptor.module === 'string' ? descriptor.module.trim() : '';
  const names = Array.isArray(descriptor.names) ? descriptor.names : [];

  if (level > 0) {
    if (moduleSpec) {
      addRootModule(imports, relativeBareImports, moduleSpec);
      return;
    }

    for (const importedName of names) {
      if (typeof importedName !== 'string') {
        continue;
      }
      addRootModule(imports, relativeBareImports, importedName, true);
    }
    return;
  }

  if (moduleSpec) {
    addRootModule(imports, relativeBareImports, moduleSpec);
  }
};

const extractImportedRootModules = (filePath) => {
  const imports = new Set();
  const relativeBareImports = new Set();
  for (const descriptor of runImportScanner(filePath)) {
    if (!descriptor || typeof descriptor !== 'object') {
      continue;
    }

    if (descriptor.kind === 'import') {
      handleImportDescriptor(descriptor, imports, relativeBareImports);
      continue;
    }

    if (descriptor.kind === 'from') {
      handleFromDescriptor(descriptor, imports, relativeBareImports);
    }
  }

  return { imports, relativeBareImports };
};

const buildModuleCandidate = (resolvedSourceDir, entry) => {
  if (entry.isFile() && path.extname(entry.name) === '.py') {
    return {
      name: path.basename(entry.name, '.py'),
      relativePath: entry.name,
      scanPath: path.join(resolvedSourceDir, entry.name),
      isPackage: false,
    };
  }

  if (!entry.isDirectory()) {
    return null;
  }

  const initPath = path.join(resolvedSourceDir, entry.name, '__init__.py');
  if (!fs.existsSync(initPath)) {
    return null;
  }

  return {
    name: entry.name,
    relativePath: entry.name,
    scanPath: initPath,
    isPackage: true,
  };
};

const choosePreferredModule = (existingModule, candidateModule) => {
  if (!existingModule) {
    return {
      module: candidateModule,
      warning: '',
    };
  }

  if (existingModule.isPackage && !candidateModule.isPackage) {
    return {
      module: candidateModule,
      warning:
        `[build-backend] both module file and package found for "${candidateModule.name}", ` +
        `preferring ${candidateModule.relativePath}`,
    };
  }

  if (!existingModule.isPackage && candidateModule.isPackage) {
    return {
      module: existingModule,
      warning:
        `[build-backend] both module file and package found for "${candidateModule.name}", ` +
        `preferring ${existingModule.relativePath}`,
    };
  }

  return {
    module: existingModule,
    warning: '',
  };
};

const listAvailableRootModules = (resolvedSourceDir) => {
  // The desktop bundle currently tracks root-level modules/packages under sourceDir.
  // Nested package-only relative imports are not traversed as independent entries because
  // top-level package directories are copied as whole trees once selected.
  const modules = new Map();
  const entries = fs.readdirSync(resolvedSourceDir, { withFileTypes: true });

  for (const entry of entries) {
    const candidateModule = buildModuleCandidate(resolvedSourceDir, entry);
    if (!candidateModule) {
      continue;
    }

    const { module, warning } = choosePreferredModule(
      modules.get(candidateModule.name),
      candidateModule,
    );
    if (warning) {
      console.warn(warning);
    }
    modules.set(candidateModule.name, module);
  }

  return modules;
};

const logUnresolvedImports = (unresolvedImports, entryFile) => {
  if (unresolvedImports.length === 0) {
    return;
  }

  const decorated = unresolvedImports
    .map(({ file, module }) => `${file} -> ${module}`)
    .sort()
    .join(', ');

  console.warn(
    `[build-backend] unresolved root module imports while scanning ${entryFile}: ` +
      `${decorated} ` +
      '(these may be stdlib/third-party imports; verify local helper modules are present when needed).',
  );
};

const visitFileAndCollectImports = (currentFile) => {
  if (!fs.existsSync(currentFile)) {
    return null;
  }
  return extractImportedRootModules(currentFile);
};

const handleImportedModule = ({
  importedModule,
  availableModules,
  relativeBareImports,
  currentFile,
  entryFile,
  required,
  queue,
  unresolvedImports,
}) => {
  const moduleEntry = availableModules.get(importedModule);
  if (!moduleEntry) {
    if (!relativeBareImports.has(importedModule)) {
      unresolvedImports.push({
        file: path.basename(currentFile),
        module: importedModule,
      });
    }
    return;
  }

  if (moduleEntry.relativePath === entryFile) {
    return;
  }

  if (!required.has(moduleEntry.relativePath)) {
    required.add(moduleEntry.relativePath);
    queue.push(moduleEntry.scanPath);
  }
};

const resolveRequiredRootPythonFiles = (resolvedSourceDir, entryFile = 'main.py') => {
  const availableModules = listAvailableRootModules(resolvedSourceDir);
  const required = new Set();
  const visitedFiles = new Set();
  const unresolvedImports = [];
  const queue = [path.join(resolvedSourceDir, entryFile)];

  while (queue.length > 0) {
    const currentFile = queue.shift();
    if (!currentFile || visitedFiles.has(currentFile)) {
      continue;
    }
    visitedFiles.add(currentFile);
    const importsInfo = visitFileAndCollectImports(currentFile);
    if (!importsInfo) {
      continue;
    }

    const { imports: importedModules, relativeBareImports } = importsInfo;
    for (const importedModule of importedModules) {
      handleImportedModule({
        importedModule,
        availableModules,
        relativeBareImports,
        currentFile,
        entryFile,
        required,
        queue,
        unresolvedImports,
      });
    }
  }

  logUnresolvedImports(unresolvedImports, entryFile);
  return Array.from(required).sort();
};

const copyAppSources = (resolvedSourceDir) => {
  const requiredEntries = new Set(requiredSourceEntries);
  for (const relativePath of resolveRequiredRootPythonFiles(resolvedSourceDir, 'main.py')) {
    requiredEntries.add(relativePath);
  }

  for (const relativePath of requiredEntries) {
    const sourcePath = path.join(resolvedSourceDir, relativePath);
    const targetPath = path.join(appDir, relativePath);
    if (!fs.existsSync(sourcePath)) {
      throw new Error(`Backend source path does not exist: ${sourcePath}`);
    }
    copyTree(sourcePath, targetPath);
  }

  // Changelog files are used by dashboard changelog APIs; keep build resilient for older sources.
  for (const relativePath of optionalSourceEntries) {
    const sourcePath = path.join(resolvedSourceDir, relativePath);
    if (!fs.existsSync(sourcePath)) {
      continue;
    }
    const targetPath = path.join(appDir, relativePath);
    copyTree(sourcePath, targetPath);
  }
};

const prepareRuntimeExecutable = (runtimeSourceReal) => {
  copyTree(runtimeSourceReal, runtimeDir, { dereference: true });
  const runtimePython = resolveRuntimePython({ runtimeRoot: runtimeDir, outputDir });
  if (!runtimePython) {
    throw new Error(
      `Cannot find Python executable in runtime: ${runtimeDir}. Expected python under bin/ or Scripts/.`,
    );
  }
  return runtimePython;
};

const writeLauncherScript = () => {
  if (!fs.existsSync(launcherTemplatePath)) {
    throw new Error(`Launcher template does not exist: ${launcherTemplatePath}`);
  }
  const content = fs.readFileSync(launcherTemplatePath, 'utf8');
  fs.writeFileSync(launcherPath, content, 'utf8');
};

const readCoreVersion = (resolvedSourceDir) => {
  const explicitVersion = String(process.env.ASTRBOT_CORE_VERSION || '').trim();
  if (explicitVersion) {
    return explicitVersion;
  }

  const pyprojectPath = path.join(resolvedSourceDir, 'pyproject.toml');
  const content = fs.readFileSync(pyprojectPath, 'utf8');
  const match = /^version\s*=\s*["']([^"']+)["']/m.exec(content);
  if (!match) {
    throw new Error(`Cannot resolve AstrBot Core version from ${pyprojectPath}.`);
  }
  return match[1];
};

const writeRuntimeManifest = (runtimePython, resolvedSourceDir) => {
  const coreVersion = readCoreVersion(resolvedSourceDir);
  const manifest = createRuntimeManifest({
    python: runtimePython.relative,
    entrypoint: path.basename(launcherPath),
    app: path.relative(outputDir, appDir),
    desktopVersion: desktopVersionOverride || coreVersion,
    coreVersion,
    sourceRef,
    sourceCommit,
  });
  fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2), 'utf8');
};

const installRuntimeDependencies = (runtimePython) => {
  const requirementsPath = path.join(appDir, 'requirements.txt');
  if (!fs.existsSync(requirementsPath)) {
    throw new Error(`Backend requirements file does not exist: ${requirementsPath}`);
  }

  const runPipInstall = (pipArgs) => {
    const installArgs = [
      '-m',
      'pip',
      '--disable-pip-version-check',
      'install',
      '--no-compile',
      ...pipArgs,
    ];
    return spawnSync(runtimePython.absolute, installArgs, {
      cwd: outputDir,
      stdio: 'inherit',
      env: createPythonInstallEnv(),
      windowsHide: true,
    });
  };

  const isWindowsArm64 = isWindowsArm64BundledRuntime();
  if (isWindowsArm64) {
    // Prefer prebuilt wheels and avoid compiling cryptography from source on Windows ARM64.
    // Fallback versions are configured by env var, for example:
    // ASTRBOT_DESKTOP_CRYPTOGRAPHY_FALLBACK_VERSIONS="43.0.3,42.0.8,41.0.7"
    const fallbackVersionsRaw = (
      process.env.ASTRBOT_DESKTOP_CRYPTOGRAPHY_FALLBACK_VERSIONS || ''
    ).trim();
    const cryptographyFallbackVersions = Array.from(
      new Set(
        fallbackVersionsRaw
          .split(/[,\s]+/)
          .map((value) => value.trim())
          .filter(Boolean),
      ),
    );
    const installAttempts =
      cryptographyFallbackVersions.length > 0 ? cryptographyFallbackVersions : [null];

    let installSucceeded = false;
    let lastFailureDetail = '';

    for (const version of installAttempts) {
      const pipArgs = ['--prefer-binary', '--only-binary=cryptography'];
      if (version) {
        const constraintsPath = path.join(
          outputDir,
          `constraints-win-arm64-cryptography-${version}.txt`,
        );
        fs.writeFileSync(constraintsPath, `cryptography==${version}\n`, 'utf8');
        pipArgs.push('--constraint', constraintsPath);
        console.log(
          `Installing backend dependencies on Windows ARM64 with cryptography fallback ${version} (binary only).`,
        );
      } else {
        console.log(
          'Installing backend dependencies on Windows ARM64 with cryptography binary-only mode (no fallback pin).',
        );
      }
      pipArgs.push('-r', requirementsPath);

      const installResult = runPipInstall(pipArgs);

      if (installResult.error) {
        lastFailureDetail = installResult.error.message;
        continue;
      }
      if (installResult.status === 0) {
        installSucceeded = true;
        break;
      }
      lastFailureDetail = `exit code ${installResult.status}`;
    }

    if (!installSucceeded) {
      throw new Error(
        `Backend runtime dependency installation failed on Windows ARM64 after cryptography binary/fallback attempts (${lastFailureDetail || 'unknown error'}). ` +
          'Set ASTRBOT_DESKTOP_CRYPTOGRAPHY_FALLBACK_VERSIONS to control fallback versions.',
      );
    }
  } else {
    const installResult = runPipInstall(['-r', requirementsPath]);
    if (installResult.error) {
      throw new Error(
        `Failed to install backend runtime dependencies: ${installResult.error.message}`,
      );
    }
    if (installResult.status !== 0) {
      throw new Error(
        `Backend runtime dependency installation failed with exit code ${installResult.status}.`,
      );
    }
  }

  if (process.platform === 'win32') {
    const windowsPackages = [
      { label: 'Windows MSVC runtime package', requirement: 'msvc-runtime' },
      { label: 'Windows truststore package', requirement: 'truststore>=0.10.0,<0.11' },
    ];
    for (const { label, requirement } of windowsPackages) {
      const packageResult = runPipInstall(['--only-binary=:all:', requirement]);
      if (packageResult.error) {
        throw new Error(`Failed to install ${label}: ${packageResult.error.message}`);
      }
      if (packageResult.status !== 0) {
        throw new Error(`${label} installation failed with exit code ${packageResult.status}.`);
      }
    }
  }

  const bytecodeCleanupStats = prunePythonBytecodeArtifacts(runtimeDir);
  if (
    bytecodeCleanupStats.removedCacheDirs > 0 ||
    bytecodeCleanupStats.removedBytecodeFiles > 0 ||
    bytecodeCleanupStats.removedOrphanBytecodeFiles > 0
  ) {
    console.log(
      '[build-backend] removed Python bytecode artifacts ' +
        `(${bytecodeCleanupStats.removedCacheDirs} cache dirs, ` +
        `${bytecodeCleanupStats.removedBytecodeFiles} cached files, ` +
        `${bytecodeCleanupStats.removedOrphanBytecodeFiles} orphan files).`,
    );
  }
};

// Configurable via env for slower CI environments.
const DISCORD_VALIDATION_TIMEOUT_MS =
  Number(process.env.ASTRBOT_DISCORD_VALIDATION_TIMEOUT) || 30_000;
// Protocol prefix shared with scripts/backend/tools/validate_discord.py.
const DISCORD_JSON_PREFIX = 'ASTRBOT_VALIDATE_DISCORD_JSON:';

const extractPrefixedJson = (rawStdout) => {
  if (!rawStdout) return null;
  const lines = String(rawStdout).split(/\r?\n/);
  const jsonLine = lines.find((line) => line.startsWith(DISCORD_JSON_PREFIX));
  if (!jsonLine) return null;
  try {
    return JSON.parse(jsonLine.slice(DISCORD_JSON_PREFIX.length));
  } catch {
    return null;
  }
};

const validateDiscordPackage = (runtimePython) => {
  const result = spawnSync(
    runtimePython.absolute,
    [validateDiscordScriptPath, DISCORD_JSON_PREFIX],
    {
      encoding: 'utf8',
      cwd: outputDir,
      windowsHide: true,
      timeout: DISCORD_VALIDATION_TIMEOUT_MS,
    },
  );

  if (result.error) {
    const isTimeout = result.error.code === 'ETIMEDOUT';
    const details = [
      `exit status: ${result.status ?? 'unknown'}`,
      `error code: ${result.error.code ?? 'unknown'}`,
      result.signal ? `signal: ${result.signal}` : null,
      result.stdout ? `stdout: ${String(result.stdout).trim()}` : null,
      result.stderr ? `stderr: ${String(result.stderr).trim()}` : null,
    ]
      .filter(Boolean)
      .join('; ');

    throw new Error(
      `Discord package validation could not run (interpreter: ${runtimePython.absolute}). ` +
      (isTimeout
        ? `Timed out after ${DISCORD_VALIDATION_TIMEOUT_MS}ms. `
        : 'This may indicate a Python runtime issue. ') +
      `Details: ${details}. ` +
      `Underlying error: ${result.error.message}`,
    );
  }

  if (result.status === 0) {
    console.log('[build-backend] Discord package validation passed.');
    return;
  }

  let techDetails = 'unknown error';
  const parsed = extractPrefixedJson(result.stdout);
  if (parsed && !parsed.ok) {
    const parts = [
      parsed.missing?.length && `missing: ${parsed.missing.join(', ')}`,
      parsed.file && `package file: ${parsed.file}`,
      parsed.version && `version: ${parsed.version}`,
      parsed.error && `error: ${parsed.error}`,
    ].filter(Boolean);
    if (parts.length) techDetails = parts.join('; ');
  } else {
    const stderr = result.stderr?.trim();
    const stdout = result.stdout?.trim();
    techDetails = stderr || stdout || techDetails;
  }

  throw new Error(
    `Discord package validation failed (exit code ${result.status}): ${techDetails}. ` +
    'The most common cause is the PyPI "discord" stub package being installed ' +
    'instead of "py-cord", but other mis-installs can also trigger this. ' +
    'Please clean the build environment (pip cache, virtualenv) and retry.',
  );
};

const main = () => {
  const resolvedSourceDir = requireSourceDir();

  const runtimeSourceReal = resolveAndValidateRuntimeSource({
    projectRoot,
    outputDir,
    runtimeSource,
  });
  const expectedRuntimeConstraint = resolveExpectedRuntimeVersion({
    sourceDir: resolvedSourceDir,
  });

  const sourceRuntimePython = resolveRuntimePython({
    runtimeRoot: runtimeSourceReal,
    outputDir,
  });
  if (!sourceRuntimePython) {
    throw new Error(
      `Cannot find Python executable in runtime source: ${runtimeSourceReal}. Expected python under bin/ or Scripts/.`,
    );
  }
  validateRuntimePython({
    pythonExecutable: sourceRuntimePython.absolute,
    expectedRuntimeConstraint,
    requirePipProbe,
  });

  prepareOutputDirs();
  copyAppSources(resolvedSourceDir);
  const runtimePython = prepareRuntimeExecutable(runtimeSourceReal);
  installRuntimeDependencies(runtimePython);
  validateDiscordPackage(runtimePython);
  generateRuntimeCoreLock({
    runtimePython,
    outputPath: runtimeCoreLockPath,
  });
  pruneLinuxTkinterRuntime(runtimeDir);
  patchLinuxRuntimeRpaths(runtimeDir);
  writeLauncherScript();
  writeRuntimeManifest(runtimePython, resolvedSourceDir);

  console.log(`Prepared CPython backend runtime in ${outputDir}`);
  console.log(`Runtime source: ${runtimeSourceReal}`);
  console.log(`Python executable: ${runtimePython.relative}`);
};

try {
  main();
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}
