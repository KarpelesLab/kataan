const { test, describe, it } = require('node:test');
const assert = require('node:assert');
describe('group', () => {
  it('passes', () => {});
  it('fails', () => { assert.strictEqual(1, 2); });
});
test('skipped', { skip: 'not now' }, () => {});
test('todo', { todo: true }, () => {});
test('parent', async (t) => {
  t.diagnostic('a note');
  await t.test('child', () => {});
});
