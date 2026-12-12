import test from 'node:test';
import assert from 'node:assert/strict';
import { build } from 'esbuild';
import { runInNewContext } from 'node:vm';

test('search returns readable files and separates unsupported names from failed listings', async () => {
  const { outputFiles } = await build({
    entryPoints: ['search-worker.js'], bundle: true, write: false,
  });
  const matches = [];
  const done = await new Promise((resolve, reject) => {
    const self = {
      postMessage(message) {
        if (message.kind === 'done') return resolve(message);
        if (message.kind === 'error') return reject(new Error(message.message));
        if (message.kind === 'match') return matches.push(message.path);
        const data = message.path === '/'
          ? { value: { skipped: 3, entries: [['ok', false], ['dir', true], ['denied', true]] } }
          : message.path === '/dir'
            ? { value: { skipped: 1, entries: [['file', false]] } }
            : { error: 'denied' };
        self.onmessage({ data });
      },
    };
    runInNewContext(outputFiles[0].text, {
      self, console, queueMicrotask, performance, navigator: { userAgent: 'Node', language: 'en' }, setTimeout, clearTimeout, URL, TextEncoder, TextDecoder,
    });
    self.onmessage({ data: { root: '/', query: {
      folderQueries: [{ folder: { scheme: 'sftp', path: '/' } }],
    } } });
  });
  assert.deepEqual(matches, ['/ok', '/dir/file']);
  assert.equal(done.skipped, 1);
  assert.equal(done.unsupported, 4);
});
