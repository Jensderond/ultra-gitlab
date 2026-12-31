import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import { isDraftTitle, stripDraft } from './format';

const word = gen.constantFrom('Draft', 'Drafting', 'WIP', 'Wipe', 'invoice', 'export');
const title = gen.array(word, { minLength: 1, maxLength: 3 }).map((w) => w.join(' '));

// GitLab marks drafts with `Draft:`, `[Draft]` or `(Draft)`; these titles have none.
propTest(
  'a title without a draft marker is shown as written',
  property(title, (t) => expect(stripDraft(t)).toBe(t)),
);
propTest(
  'a title without a draft marker is not a draft',
  property(title, (t) => expect(isDraftTitle(t)).toBe(false)),
);
const marker = gen.constantFrom('Draft: ', 'Draft:', '[Draft] ', '(Draft) ', 'draft: ', 'WIP: ', '[WIP] ');
propTest(
  'draft markers are stripped, repeated ones too',
  property(gen.array(marker, { minLength: 1, maxLength: 3 }), title, (m, t) => {
    expect(isDraftTitle(m.join('') + t)).toBe(true);
    expect(stripDraft(m.join('') + t)).toBe(t);
  }),
);
