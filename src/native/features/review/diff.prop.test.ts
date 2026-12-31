import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { buildDiff, newLineAt, orderPoints, suggestionSource } from './diff';

const file = gen
  .array(gen.constantFrom('a', 'b', 'c', 'd', 'e'), { minLength: 1, maxLength: 24 })
  .map((l) => l.join('\n') + '\n');

propTest(
  'an unchanged old line maps to the same text on the new side',
  property(file, file, (before, after) => {
    const model = buildDiff('f.txt', before, after, `${before}|${after}`);
    const o = before.split('\n');
    const n = after.split('\n');
    for (let line = 1; line < o.length; line++) {
      if (model.deleted.has(line)) continue;
      expect(n[newLineAt(model, { side: 'old', line }) - 1]).toBe(o[line - 1]);
    }
  }),
);

propTest(
  'a suggestion quotes the new lines it replaces, and ordering is symmetric',
  property(file, file, gen.int({ min: 1, max: 24 }), gen.int({ min: 1, max: 24 }), gen.bool(), (before, after, x, y, old, cx) => {
    const o = before.split('\n');
    const n = after.split('\n');
    cx.assume(y < n.length && x < (old ? o.length : n.length));
    const model = buildDiff('f.txt', before, after, `${before}|${after}`);
    const a = { side: old ? ('old' as const) : ('new' as const), line: x };
    const b = { side: 'new' as const, line: y };
    expect(orderPoints(model, a, b)).toEqual(orderPoints(model, b, a));
    const [from, to] = orderPoints(model, a, b);
    const src = suggestionSource(model, from, to);
    if (to.side !== 'new') return expect(src).toBeNull();
    expect(src).not.toBeNull();
    expect(src!.text).toBe(n.slice(to.line - 1 - src!.above, to.line).join('\n'));
  }),
);
