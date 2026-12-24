import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const buildBackendPath = fileURLToPath(new URL('./build-backend.mjs', import.meta.url));

test('backend build includes the STT health-check audio in the packaged app', async () => {
  const source = await readFile(buildBackendPath, 'utf8');

  assert.match(
    source,
    /requiredSourceEntries\s*=\s*\[[^\]]*['"]samples\/stt_health_check\.wav['"]/s,
    'the STT provider test loads this audio from the packaged AstrBot source tree',
  );
});

test('backend build installs truststore into the packaged Windows runtime', async () => {
  const source = await readFile(buildBackendPath, 'utf8');

  assert.match(
    source,
    /if\s*\(\s*process\.platform\s*===\s*['"]win32['"]\s*\)\s*\{[\s\S]*?['"]truststore>=0\.10\.0['"]/s,
    'the packaged Windows runtime must include truststore so system CA roots work out of the box',
  );
});
