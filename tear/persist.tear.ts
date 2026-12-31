/** Draft review comments in localStorage, including when it is full. */
import './dom';
import { choice, expect, host, knownBug, test, type Choice } from '@anomaly/tear/mbt';
import { readDrafts, removeDrafts } from '../src/native/features/review/state';
import { updateJSON } from '../src/native/features/review/persist';

type Act = { op: 'add'; body: string } | { op: 'removeFirst' } | { op: 'quota'; full: boolean };
type D = ReturnType<typeof readDrafts>;
let full = false;
let nextId = 0;
const set = Storage.prototype.setItem;
Storage.prototype.setItem = function (k, v) {
  if (full) throw new DOMException('full', 'QuotaExceededError');
  set.call(this, k, v);
};

const drafts = host<object, Act, { wanted: string[]; full: boolean }, string[]>({
  open: () => ((full = false), localStorage.clear(), {}),
  act: (_, a) => {
    const now = readDrafts(1);
    let wanted = now.map((d) => d.body);
    if (a.op === 'quota') full = a.full;
    else if (a.op === 'add') {
      wanted = [...wanted, a.body];
      // What useDrafts().add does.
      updateJSON<D>('ug.review.drafts.1', (p) => [...(p ?? []), { id: String(nextId++), body: a.body, createdAt: 0 }]);
    } else {
      wanted = wanted.slice(1);
      removeDrafts(1, [now[0].id]);
    }
    return { wanted, full };
  },
  observe: () => readDrafts(1).map((d) => d.body),
});

export default test<Act, null, { drafts: typeof drafts }>({
  id: 'drafts',
  maxSteps: 8,
  hosts: { drafts },
  state: () => null,
  choices: (w): Choice<Act>[] => [
    choice<Act>({ op: 'add', body: 'a' }),
    choice<Act>({ op: 'add', body: 'b' }),
    choice<Act>({ op: 'quota', full: true }),
    choice<Act>({ op: 'quota', full: false }),
    ...(w.snapshots.drafts.length ? [choice<Act>({ op: 'removeFirst' })] : []),
  ],
  act: (w, a) => void w.hosts.drafts.send(a),
  reply(w, sent, r) {
    const { wanted, full } = r as { wanted: string[]; full: boolean };
    // "storage full or unavailable — keep going in memory" doesn't: the write is dropped.
    if (full && String(w.snapshots.drafts) !== String(wanted)) knownBug('draft-lost-when-storage-full');
    expect(w.snapshots.drafts, 'drafts-kept').toEqual(wanted);
  },
});
