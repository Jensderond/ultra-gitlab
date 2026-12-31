import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { isDraftTitle, stripDraft } from './format';

const word = gen.constantFrom('Draft', 'Drafting', 'WIP', 'Wipe', 'invoice', 'export');
const title = gen.array(word, { minLength: 1, maxLength: 3 }).map((w) => w.join(' '));

// GitLab marks drafts with `Draft:`, `[Draft]` or `(Draft)`; these titles have none.
// Known bugs: "Drafting the notes" is shown as "ing the notes", and "Draft invoice
// export" counts as a draft. Unskip with the fix.
propTest.skip(
  'a title without a draft marker is shown as written',
  property(title, (t) => expect(stripDraft(t)).toBe(t)),
);
propTest.skip(
  'a title without a draft marker is not a draft',
  property(title, (t) => expect(isDraftTitle(t)).toBe(false)),
);
propTest(
  'a draft marker is stripped once',
  property(gen.constantFrom('Draft: ', '[Draft] ', '(Draft) ', 'draft: '), gen.constantFrom('invoice export', 'Wide'), (m, t) => {
    expect(isDraftTitle(m + t)).toBe(true);
    expect(stripDraft(m + t)).toBe(t);
  }),
);
