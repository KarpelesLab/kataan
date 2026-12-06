import { test } from 'node:test';
import assert from 'node:assert/strict';

interface Case { a: number; b: number; sum: number }
const cases: Case[] = [{ a: 1, b: 2, sum: 3 }, { a: -1, b: 1, sum: 0 }];
for (const c of cases) {
  test(`sum ${c.a}+${c.b}`, (): void => {
    assert.equal(c.a + c.b!, c.sum);
  });
}
