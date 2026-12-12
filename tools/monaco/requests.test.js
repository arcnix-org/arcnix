import test from 'node:test';
import assert from 'node:assert/strict';
import { createRequests } from './requests.js';

const limits = { ipcLimit: 512, textLimit: 8, zh: false };
test('counts UTF-8, CRLF and BOM and accepts the exact text limit', async () => {
  let sent = 0;
  const rpc = createRequests(raw => {
    const { id } = JSON.parse(raw);
    sent++;
    rpc.reply([{ id, value: 'saved' }]);
  }, Error, limits);
  const fields = { content: '字\n', crlf: true, bom: true };
  assert.equal(await rpc.request('write', '/f', fields), 'saved');
  await assert.rejects(rpc.request('write', '/f', { ...fields, content: '字\nx' }), /size limit/);
  await assert.rejects(rpc.request('write', '/f', { content: 'a'.repeat(9) }), /size limit/);
  assert.equal(sent, 1);
});

test('rejects escaped messages at the IPC boundary before posting', async () => {
  const path = '"'.repeat(40);
  const ipcLimit = Buffer.byteLength(JSON.stringify({ id: 1, op: 'stat', path }));
  const rpc = createRequests(() => assert.fail('unexpected post'), Error, { ...limits, ipcLimit });
  await assert.rejects(rpc.request('stat', path), /too large/);
});

test('send failure, host error, close, timeout and late reply settle once', async () => {
  const rpc = createRequests(() => {}, Error, limits, 15);
  const broken = createRequests(() => { throw Error('send failed'); }, Error, limits);
  await assert.rejects(broken.request('stat', '/'), /send failed/);
  const failed = rpc.request('list', '/');
  rpc.reply([{ id: 1, error: 'invalid' }]);
  await assert.rejects(failed, /invalid/);
  await assert.rejects(rpc.request('write', '/x', { content: 'x' }), /before retrying/);
  rpc.reply([{ id: 2, value: 'late' }]);
  const last = rpc.request('list', '/');
  rpc.close();
  await assert.rejects(last, /closed/);
});

test('file classifications survive localized and misleading messages', async () => {
  const rpc = createRequests(() => {}, (message, kind) => Object.assign(new Error(message), { kind }), limits);
  const missing = rpc.request('stat', '/missing');
  const unrelated = rpc.request('stat', '/other');
  rpc.reply([{ id: 1, error: '文件不存在', kind: 'notFound' },
             { id: 2, error: 'helper not found: SFTP(2)', kind: 'unknown' }]);
  await assert.rejects(missing, { kind: 'notFound', message: '文件不存在' });
  await assert.rejects(unrelated, { kind: 'unknown' });
});
