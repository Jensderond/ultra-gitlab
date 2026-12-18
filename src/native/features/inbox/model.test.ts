import { describe, expect, it } from 'vitest';
import type { MergeRequest } from '../../api/types';
import { applyListOrder, buildGroups, clientKey, clientLabel, clientName, projectTitle } from './model';

/** `projectName` is the bare path until the backend caches the project, then GitLab's display name. */
const mr = (path: string, displayName?: string, id = 1) =>
  ({
    id,
    projectName: displayName ?? path,
    webUrl: `https://gitlab.example.com/${path}/-/merge_requests/${id}`,
    createdAt: id,
    updatedAt: id,
  }) as MergeRequest;

const utrecht = mr('customers/gemeente-utrecht/website', 'Customers / Gemeente Utrecht / Website Utrecht.nl');
const infra = mr('infrastructure/terraform/sst', 'Infrastructure and Platform Management / Terraform / SST');

describe('clientKey', () => {
  it('uses the group below customers, and the top-level group elsewhere', () => {
    expect(clientKey(utrecht)).toBe('customers/gemeente-utrecht');
    expect(clientKey(infra)).toBe('infrastructure');
    expect(clientKey(mr('templates/blocksmith-astro'))).toBe('templates');
  });

  it('keeps customers/redkiwi apart from the top-level redkiwi group', () => {
    expect(clientKey(mr('customers/redkiwi/gripp'))).not.toBe(clientKey(mr('redkiwi/gitlab/gitlab-api-rs')));
  });

  it('is the same whether or not the project name is cached', () => {
    expect(clientKey(mr('customers/gemeente-utrecht/website'))).toBe(clientKey(utrecht));
  });
});

describe('display names', () => {
  it("uses GitLab's names once cached", () => {
    expect(clientName(utrecht)).toBe('Gemeente Utrecht');
    expect(clientName(infra)).toBe('Infrastructure and Platform Management');
    expect(projectTitle(utrecht)).toBe('Website Utrecht.nl');
  });

  it('falls back to the path before the project is cached', () => {
    const bare = mr('customers/gemeente-utrecht/website');
    expect(clientName(bare)).toBe('Gemeente utrecht');
    expect(projectTitle(bare)).toBe('website');
  });

  it('labels a client key from any MR under it', () => {
    expect(clientLabel('customers/gemeente-utrecht', [infra, utrecht])).toBe('Gemeente Utrecht');
    expect(clientLabel('customers/gone', [utrecht])).toBe('Gone');
  });
});

describe('buildGroups', () => {
  it('leads project groups with the project and its client', () => {
    const [g] = buildGroups([utrecht], [], { group: 'project', sort: 'oldest' });
    expect(g).toMatchObject({ title: 'Website Utrecht.nl', detail: 'Gemeente Utrecht' });
  });

  it('groups clients by display name across projects', () => {
    const disc = mr('customers/normec/disc', 'Customers / Normec / DISC', 2);
    const site = mr('customers/normec/website', 'Customers / Normec / Normec Website', 3);
    const groups = buildGroups([disc, site, utrecht], [], { group: 'client', sort: 'oldest' });
    expect(groups.map((g) => g.title)).toEqual(['Gemeente Utrecht', 'Normec']);
    expect(groups[1]).toMatchObject({ detail: '2 projects', showProject: true });
  });
});

describe('applyListOrder', () => {
  const at = (path: string, id: number, updatedAt: number) => ({ ...mr(path, undefined, id), updatedAt });
  const ids = (groups: ReturnType<typeof buildGroups>) => groups.map((g) => [g.key, g.items.map((m) => m.id)]);
  const prefs = { group: 'project', sort: 'updated' } as const;

  // As seen before opening a review: a (3, 1) above b (2).
  const before = buildGroups([at('x/a', 1, 10), at('x/a', 3, 30), at('x/b', 2, 20)], [], prefs);
  const order = { groups: before.map((g) => g.key), items: before.flatMap((g) => g.items.map((m) => m.id)) };

  it('keeps groups in place when their newest MR leaves', () => {
    // Approving !3 removes it; a fresh sort would put b above a.
    const after = buildGroups([at('x/a', 1, 10), at('x/b', 2, 20)], [], prefs);
    expect(ids(after)).toEqual([['x/b', [2]], ['x/a', [1]]]);
    expect(ids(applyListOrder(after, order))).toEqual([['x/a', [1]], ['x/b', [2]]]);
  });

  it('keeps a row in place when the review bumps its updatedAt', () => {
    const after = buildGroups([at('x/a', 1, 99), at('x/a', 3, 30), at('x/b', 2, 20)], [], prefs);
    expect(ids(applyListOrder(after, order))).toEqual([['x/a', [3, 1]], ['x/b', [2]]]);
  });

  it('slots new rows and groups in at their sorted place', () => {
    const after = buildGroups(
      [at('x/a', 1, 10), at('x/a', 3, 30), at('x/b', 2, 20), at('x/a', 4, 40), at('x/c', 5, 50)],
      [],
      prefs,
    );
    expect(ids(applyListOrder(after, order))).toEqual([['x/c', [5]], ['x/a', [4, 3, 1]], ['x/b', [2]]]);
  });
});
