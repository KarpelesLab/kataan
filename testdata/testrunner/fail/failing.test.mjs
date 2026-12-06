import { test, describe, it } from 'node:test';
import assert from 'node:assert';
describe('group', () => {
  it('passes', () => {});
  it('fails', () => { assert.strictEqual(1 + 1, 3); });
});
test('rejects', async () => { throw new TypeError('async boom'); });
test('times out', { timeout: 20 }, () => new Promise((r) => setTimeout(r, 300)));
