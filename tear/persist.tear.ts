/** Draft review comments in localStorage, including when it is full or unavailable. */
import './dom';
import { choice, expect, host, test, type Choice } from '@anomaly/tear/mbt';
import { readDrafts, removeDrafts } from '../src/native/features/review/state';
import { updateJSON, writeJSON } from '../src/native/features/review/persist';

type Mode = 'ok' | 'full' | 'blocked'; // full: only removing works; blocked: nothing does
type Act = { op: 'add'; body: string } | { op: 'removeFirst' } | { op: 'storage'; mode: Mode };
type D = ReturnType<typeof readDrafts>;
let mode: Mode = 'ok';
const KEY = 'ug.review.drafts.1';
let nextId = 0;
const { setItem, removeItem } = Storage.prototype;
Storage.prototype.setItem = function (k, v) {
  if (mode !== 'ok') throw new DOMException(mode, 'QuotaExceededError');
  setItem.call(this, k, v);
};
Storage.prototype.removeItem = function (k) {
  if (mode === 'blocked') throw new DOMException(mode, 'SecurityError');
  removeItem.call(this, k);
};

const drafts = host<object, Act, { wanted: string[] }, string[]>({
  open: () => ((mode = 'ok'), localStorage.clear(), writeJSON(KEY, undefined), {}),
  act: (_, a) => {
    const now = readDrafts(1);
    let wanted = now.map((d) => d.body);
    if (a.op === 'storage') mode = a.mode;
    else if (a.op === 'add') {
      wanted = [...wanted, a.body];
      // What useDrafts().add does.
      updateJSON<D>(KEY, (p) => [...(p ?? []), { id: String(nextId++), body: a.body, createdAt: 0 }]);
    } else {
      wanted = wanted.slice(1);
      removeDrafts(1, [now[0].id]);
    }
    return { wanted };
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
    choice<Act>({ op: 'storage', mode: 'ok' }),
    choice<Act>({ op: 'storage', mode: 'full' }),
    choice<Act>({ op: 'storage', mode: 'blocked' }),
    ...(w.snapshots.drafts.length ? [choice<Act>({ op: 'removeFirst' })] : []),
  ],
  act: (w, a) => void w.hosts.drafts.send(a),
  reply(w, sent, r) {
    // Also while storage refuses writes: those are kept in memory.
    expect(w.snapshots.drafts, 'drafts-kept').toEqual((r as { wanted: string[] }).wanted);
  },
});
