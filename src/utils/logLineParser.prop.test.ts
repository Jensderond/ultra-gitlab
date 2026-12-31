import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { parseLog, type LogLine } from './logLineParser';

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
const textOf = (l: LogLine) => l.segments.map((s) => s.text).join('');

propTest(
  'every piece of output shows up once, in order',
  property(trace, (t) => {
    const shown = parseLog(t)
      .entries.flatMap((e) =>
        e.type === 'line' ? [textOf(e.data)] : [textOf(e.data.headerLine), ...e.data.lines.map(textOf)],
      )
      .flatMap((s) => s.match(/out\d+/g) ?? []);
    expect(shown).toEqual(t.match(/out\d+/g) ?? []);
  }),
);
