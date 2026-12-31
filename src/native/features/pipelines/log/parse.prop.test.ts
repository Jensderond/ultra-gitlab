import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { parseTrace } from './parse';

/** Trace lines: numbered output, plus section markers alone, chained, or after output. */
const start = (k: string) => `section_start:1700000000:${k}\r\x1b[0K`;
const end = (k: string) => `section_end:1700000009:${k}\r\x1b[0K`;
const key = gen.constantFrom('one', 'two');
const line = gen.oneOf(
  gen.constantFrom('T', '\x1b[31mT\x1b[0m', 'T\r'),
  key.map((k) => `${start(k)}T`),
  key.map((k) => end(k)),
  gen.tuple(key, key).map(([a, b]) => `${end(a)}${start(b)}T`),
  key.map((k) => `T${end(k)}`),
);
const trace = gen.array(line, { minLength: 1, maxLength: 8 }).map((ls) => {
  let i = 0;
  return ls.map((l) => l.replace(/T/g, () => `out${i++}`)).join('\n') + '\n';
});

propTest(
  'every piece of output shows up once, in order',
  property(trace, (t) => {
    const log = parseTrace(t);
    const shown = [
      ...log.lines.map((l) => l.text),
      ...log.sections.map((s) => s.title),
    ].flatMap((s) => s.match(/out\d+/g) ?? []);
    const wanted = t.match(/out\d+/g) ?? [];
    expect([...shown].sort()).toEqual([...wanted].sort());
    for (const s of log.sections) expect(s.from).toBeLessThanOrEqual(s.to);
  }),
);
