import assert from 'node:assert/strict';
import { test } from 'node:test';
import { mkdtemp, mkdir, readFile, writeFile, truncate } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomBytes } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { createHourglassSandboxSession } from '../src/hourglass.ts';
import { fetchGitHubTarballStream } from '../src/github.ts';

async function archiveFixture() {
  const root = await mkdtemp(join(tmpdir(), 'archive-test-'));
  await mkdir(join(root, 'source', 'repo'), { recursive: true });
  const content = randomBytes(30000);
  await writeFile(join(root, 'source', 'repo', 'random.bin'), content);
  const archive = join(root, 'fixture.tar.gz');
  execFileSync('tar', ['-czf', archive, '-C', join(root, 'source'), 'repo']);
  return { root, content, bytes: await readFile(archive) };
}

async function stage(bytes: Uint8Array, corruptWrite = false) {
  const root = await mkdtemp(join(tmpdir(), 'archive-guest-'));
  const workspace = join(root, 'workspace');
  const guestArchive = join(root, 'baseline.tar.gz');
  let extractionAttempted = false;
  let corrupted = false;
  const sandbox = createHourglassSandboxSession('job', { HOURGLASS_URL: 'https://sandbox.example', HOURGLASS_API_KEY: 'example-key' } as never, 'hourglass_http', async (_url, init) => {
    const req = JSON.parse(String(init?.body));
    const cmd = req.argv[2].replaceAll('/workspace', workspace).replaceAll('/tmp/hourglass-baseline.tar.gz', guestArchive);
    if (cmd.includes('tar -xzf')) extractionAttempted = true;
    let out = '', exit = 0;
    try { out = execFileSync('/bin/sh', ['-c', cmd], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }); }
    catch (err) { exit = (err as {status?: number}).status ?? 1; }
    if (corruptWrite && !corrupted && cmd.includes('base64 -d')) {
      await truncate(guestArchive, 0);
      corrupted = true;
    }
    return Response.json({ data: { exit_code: exit, stdout: out, stderr: '' } });
  }, 'existing');
  const stream = new Response(bytes).body!;
  const run = () => sandbox.stageBaselineFromTarball!(stream);
  return { run, workspace, get extractionAttempted() { return extractionAttempted; } };
}

test('stages a real multi-chunk archive and preserves its bytes', async () => {
  const fixture = await archiveFixture();
  assert.ok(fixture.bytes.length > 8192);
  const guest = await stage(fixture.bytes);
  await guest.run();
  assert.deepEqual(await readFile(join(guest.workspace, 'random.bin')), fixture.content);
});

test('rejects empty and incomplete gzip input before extraction', async () => {
  const fixture = await archiveFixture();
  for (const bytes of [new Uint8Array(), fixture.bytes.subarray(0, 100)]) {
    const guest = await stage(bytes);
    await assert.rejects(guest.run);
    assert.equal(guest.extractionAttempted, false);
  }
});

test('rejects a guest write truncated after success before extraction', async () => {
  const fixture = await archiveFixture();
  const guest = await stage(fixture.bytes, true);
  await assert.rejects(guest.run);
  assert.equal(guest.extractionAttempted, false);
});

test('rejects a partial HTTP archive response', async () => {
  await assert.rejects(() => fetchGitHubTarballStream('example/repo', 'a'.repeat(40), {} as never,
    async () => new Response('partial', { status: 206 })));
});
