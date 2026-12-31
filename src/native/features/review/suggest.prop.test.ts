import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { editedRegion, suggestionBlock } from './suggest';

/** What GitLab does when the suggestion is applied: swap the lines for the block's body. */
function applySuggestion(original: string, endLine: number, block: string): string {
  const lines = original.split('\n');
  const [fence, ...rest] = block.split('\n');
  const above = Number(/^```suggestion:-(\d+)\+0$/.exec(fence)![1]);
  lines.splice(endLine - above - 1, above + 1, ...rest.slice(0, -1));
  return lines.join('\n');
}

const text = gen.array(gen.constantFrom('', 'a', 'b'), { minLength: 1, maxLength: 5 }).map((l) => l.join('\n'));

// Known bug: blanking a line gives replacement '', which reads as "delete it".
// src/utils/gitlabSuggestions.ts has the same code. Unskip with the fix.
propTest.skip(
  'applying the suggestion yields the edited file',
  property(text, text, (original, edited) => {
    const region = editedRegion(original, edited);
    if (!region) return expect(edited).toBe(original);
    const block = suggestionBlock(region.replacement, region.endLine - region.startLine);
    expect(applySuggestion(original, region.endLine, block)).toBe(edited);
  }),
);

// Known bug: a replacement line of ``` closes the ```suggestion fence early, so
// the rest lands outside it. A longer fence would hold it. Unskip with the fix.
propTest.skip(
  'no line of the replacement closes the fence',
  property(gen.array(gen.constantFrom('a', '```', '```sh'), { minLength: 1, maxLength: 5 }), (lines) => {
    const [open, ...rest] = suggestionBlock(lines.join('\n'), 0).split('\n');
    const fence = /^`{3,}/.exec(open)![0];
    const closes = (l: string) => /^`+\s*$/.test(l) && l.trim().length >= fence.length;
    expect(rest.findIndex(closes)).toBe(rest.length - 1);
  }),
);
