const { test, it, describe, suite } = require('node:test');
const ran = [];
test('plain top', () => { ran.push('plain top'); });
test.only('only top', () => { ran.push('only top'); });
test('option only', { only: true }, async (t) => {
  ran.push('option only');
  await t.test('sub a', () => { ran.push('sub a'); });
  await t.test('sub b', () => { ran.push('sub b'); });
});
describe.only('only suite', () => {
  it('all run 1', () => { ran.push('all run 1'); });
  it('all run 2', () => { ran.push('all run 2'); });
});
describe.only('narrowed suite', () => {
  it('not this', () => { ran.push('not this'); });
  it.only('just this', () => { ran.push('just this'); });
});
suite('plain suite', () => {
  it('skipped inside', () => { ran.push('skipped inside'); });
  it.only('only inside', () => { ran.push('only inside'); });
});
describe('ignored suite', () => {
  it('nope', () => { ran.push('nope'); });
});
test.only('run only', async (t) => {
  t.runOnly(true);
  await t.test('dropped', () => { ran.push('dropped'); });
  await t.test('kept', { only: true }, () => { ran.push('kept'); });
});
test.after(() => console.log('ran: ' + ran.join(', ')));
