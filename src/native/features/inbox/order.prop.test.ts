import { expect } from 'vitest';
import { gen, property } from '@anomaly/tear/pbt';
import { propTest } from '@anomaly/tear/pbt/vitest';
import type { MergeRequest } from '../../api/types';
import { applyListOrder, buildGroups, type GroupBy, type MRGroup, type SortBy } from './model';

const mr = (id: number, project: string, createdAt: number, updatedAt: number) =>
  ({ id, iid: id, title: 't', projectName: project, webUrl: `https://g/${project}/-/merge_requests/${id}`, createdAt, updatedAt }) as MergeRequest;
const list = gen.uniqueArray(gen.int({ min: 1, max: 8 }), { maxLength: 7 });
const seeds = gen.array(gen.int({ min: 0, max: 5 }), { minLength: 32, maxLength: 32 });
const build = (ids: number[], s: number[], shift: number, group: GroupBy, sort: SortBy) =>
  buildGroups(ids.map((id) => mr(id, ['a/x', 'a/y', 'b/x'][id % 3], s[id], s[id + 8 + shift])), [], { group, sort });
const flat = (gs: MRGroup[]) => gs.flatMap((g) => g.items.map((m) => m.id));

propTest(
  'coming back to the inbox keeps every row you saw where it was',
  property(
    list, list, seeds, gen.constantFrom<GroupBy>('client', 'project', 'none'), gen.constantFrom<SortBy>('oldest', 'newest', 'updated'),
    (before, after, s, group, sort) => {
      const seen = build(before, s, 0, group, sort);
      const now = build(after, s, 8, group, sort);
      const order = { groups: seen.map((g) => g.key), items: flat(seen) };
      const shown = applyListOrder(now, order);
      expect(flat(shown).sort()).toEqual([...after].sort());
      const kept = (ids: number[]) => ids.filter((id) => before.includes(id) && after.includes(id));
      expect(kept(flat(shown))).toEqual(kept(flat(seen)));
      expect(applyListOrder(seen, order)).toEqual(seen);
    },
  ),
);
