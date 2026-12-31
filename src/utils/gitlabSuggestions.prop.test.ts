import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { buildGitLabSuggestionBlock, computeEditedRegion } from './gitlabSuggestions';

/** What GitLab does when the suggestion is applied: swap the lines for the block's body. */
function applySuggestion(original: string, endLine: number, block: string): string {
  const lines = original.split('\n');
  const [fence, ...rest] = block.trimEnd().split('\n');
  const above = Number(/^```suggestion:-(\d+)\+0$/.exec(fence)![1]);
  lines.splice(endLine - above - 1, above + 1, ...rest.slice(0, -1));
  return lines.join('\n');
}

const text = gen.array(gen.constantFrom('', 'a', 'b'), { minLength: 1, maxLength: 5 }).map((l) => l.join('\n'));

propTest(
  'applying the suggestion yields the edited file',
  property(text, text, (original, edited) => {
    const region = computeEditedRegion(original, edited);
    if (!region) return expect(edited).toBe(original);
    const block = buildGitLabSuggestionBlock({ ...region, text: region.replacement });
    expect(applySuggestion(original, region.endLine, block)).toBe(edited);
  }),
);

propTest(
  'no line of the replacement closes the fence',
  property(gen.array(gen.constantFrom('a', '```', '```sh', '  ````'), { minLength: 1, maxLength: 5 }), (lines) => {
    const [open, ...rest] = buildGitLabSuggestionBlock({ startLine: 1, endLine: 1, text: lines.join('\n') })
      .trimEnd()
      .split('\n');
    const fence = /^`{3,}/.exec(open)![0];
    const closes = (l: string) => /^ {0,3}`+\s*$/.test(l) && l.trim().length >= fence.length;
    expect(rest.findIndex(closes)).toBe(rest.length - 1);
  }),
);
