const { describe, it, test, before, after, beforeEach, afterEach } = require('node:test');
const assert = require('node:assert');

const log = [];
before(() => log.push('root before'));
after(() => console.log('hook order: ' + log.join(', ')));

describe('arith', () => {
  before(() => log.push('suite before'));
  beforeEach((t) => log.push('each ' + t.name));
  afterEach(() => log.push('after each'));
  after(() => log.push('suite after'));
  it('adds', () => { assert.strictEqual(1 + 1, 2); });
  it('async', async () => { await new Promise((r) => setTimeout(r, 5)); assert.ok(true); });
  it('callback', (t, done) => { setTimeout(done, 1); });
  it.skip('skipped', () => { throw new Error('never'); });
  it.todo('todo later');
  describe('nested', () => {
    it('deep', () => assert.deepStrictEqual({ a: [1] }, { a: [1] }));
  });
});

test('subtests', async (t) => {
  await t.test('one', () => {});
  await t.test('two', (t2) => { t2.diagnostic('note from two'); });
});
test('runtime skip', (t) => { t.skip('not today'); throw new Error('ignored'); });
test('options skip', { skip: 'reason' }, () => { throw new Error('never'); });
test('plan', (t) => { t.plan(2); t.assert.ok(true); t.assert.equal(1, 1); });
test('mock', (t) => {
  const obj = { v() { return 1; } };
  const m = t.mock.method(obj, 'v', () => 2);
  assert.strictEqual(obj.v(), 2);
  assert.strictEqual(m.mock.callCount(), 1);
  m.mock.restore();
  assert.strictEqual(obj.v(), 1);
});
