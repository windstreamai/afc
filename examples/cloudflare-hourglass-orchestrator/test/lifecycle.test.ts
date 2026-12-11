import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MultiProviderCompleter } from '../src/providers.ts';
import { createHourglassSandboxSession } from '../src/hourglass.ts';
import { runAfcStageLoop } from '../src/afc-loop.ts';
import { SecretRedactor } from '../src/auth.ts';

const ctx = { sessionId: 'job:builder:r1', workloadId: 'job', model: 'model', maxSteps: 1, maxOutputTokens: 100 };
const valid = { run_id: 'run1', state: 'completed', receipt_sha256: 'a'.repeat(64) };
const json = (v: unknown, status = 200) => new Response(JSON.stringify(v), { status });

function gateway(close: () => Promise<Response>) {
  return new MultiProviderCompleter({
    env: { AFC_GATEWAY_URL: 'https://gateway.example', AFC_GATEWAY_TOKEN: 'example-key' } as never,
    maxRetries: 1, baseBackoffMs: 0, sleep: async () => {},
    fetchImpl: async (url) => String(url).endsWith('/v1/runs')
      ? json({ run_id: 'run1', run_token: 'run-token' }) : close(),
  });
}

test('rejects unbound, nonterminal and malformed gateway receipts without losing the lease', async () => {
  for (const bad of [{}, { ...valid, run_id: 'other' }, { ...valid, state: 'aborted' }, { ...valid, receipt_sha256: 'bad' }]) {
    let response: unknown = bad;
    const client = gateway(async () => json(response));
    await client.openStageRun(ctx);
    await assert.rejects(() => client.closeStageRun(ctx.sessionId, 'completed'));
    response = valid;
    assert.equal((await client.closeStageRun(ctx.sessionId, 'completed'))?.run_id, 'run1');
  }
});

test('retries a transient close without rerunning a model turn', async () => {
  let calls = 0;
  const client = gateway(async () => ++calls === 1 ? json({}, 503) : json(valid));
  await client.openStageRun(ctx);
  assert.equal((await client.closeStageRun(ctx.sessionId, 'completed'))?.run_id, 'run1');
  assert.equal(calls, 2);
});

test('a conflict response does not prove Hourglass stopped', async () => {
  const sandbox = createHourglassSandboxSession('job', { HOURGLASS_URL: 'https://sandbox.example', HOURGLASS_API_KEY: 'example-key' } as never, 'hourglass_http', async (_url, init) => init?.method === 'DELETE' ? json({}) : json({}, 409), 'sandbox1');
  await assert.rejects(() => sandbox.teardownWithProof(), /did not confirm/);
});

test('aborted stage reports a close failure as well as its original error', async () => {
  const closeError = new Error('settlement unavailable');
  await assert.rejects(() => runAfcStageLoop({
    jobId: 'job', stage: 'builder', round: 1, spec: { provider: 'gateway', model: 'model' },
    rolePrompt: '', userPrompt: '', authority: { tenant_id: 't', actor_id: 'a' }, charter: {} as never,
    completer: { openStageRun: async () => {}, closeStageRun: async () => { throw closeError; } } as never,
    sandbox: {} as never, redactor: new SecretRedactor(), checkActive: async () => { throw new Error('original failure'); }, onTurnUsage: async () => {},
  }), (err: Error) => err.message.includes('settlement unavailable') && String(err.cause).includes('original failure'));
});

test('redacts common encodings of active secrets', () => {
  const secret = 'neutral+/=value';
  const bytes = new TextEncoder().encode(secret);
  const base64 = btoa(String.fromCharCode(...bytes));
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  const variants = [secret, base64, base64.replace(/=+$/, ''), base64.replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, ''), encodeURIComponent(secret), Array.from(bytes, (b) => `%${b.toString(16).padStart(2, '0').toUpperCase()}`).join(''), hex, hex.toUpperCase()];
  const redactor = new SecretRedactor([secret]);
  for (const variant of variants) assert.equal(redactor.redact(variant), '[REDACTED]', variant);
});
