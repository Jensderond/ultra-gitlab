/**
 * The native inbox's snooze / approve / close actions and their Undo button,
 * against a backend that keeps one MR (commands stood in for at Tauri's invoke).
 */
import './dom';
import { act as reactAct, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { assert, choice, expect, host, knownBug, test, type Choice } from '@anomaly/tear/mbt';

type Act =
  | { op: 'snooze'; until: number }
  | { op: 'unsnooze' | 'approve' | 'unapprove' | 'close' | 'reopen' | 'undo' }
  | { op: 'offline'; on: boolean };
interface Row { snoozedUntil: number | null; userHasApproved: boolean; state: string }

let backend: Row;
let offline = false;
const commands: Record<string, (a: { until: number }) => void> = {
  snooze_mr: ({ until }) => (backend.snoozedUntil = until), // upsert (db/snooze.rs)
  unsnooze_mr: () => (backend.snoozedUntil = null), // delete (db/snooze.rs)
  approve_mr: () => (backend.userHasApproved = true),
  unapprove_mr: () => (backend.userHasApproved = false),
  close_mr: () => (backend.state = 'closed'),
  reopen_mr: () => (backend.state = 'opened'),
};
(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
  invoke: async (cmd: string, args: { until: number }) => {
    if (offline) throw new Error('offline');
    commands[cmd](args);
  },
};

const { useQuery, getData } = await import('../src/native/data/query');
const actions = await import('../src/native/features/inbox/actions');
const { Toaster } = await import('../src/native/ui/components');
type MR = Parameters<typeof actions.snooze>[0];

const DAY = 86_400;
const soon = 4_000_000_000; // fixed (2096), so replays are identical
let trial = 0;
const id = () => trial;
const row = () => ({ id: id(), iid: 7, title: 'MR', ...backend }) as unknown as MR;
const pick = (m: Row | undefined): Row | null =>
  m ? { snoozedUntil: m.snoozedUntil, userHasApproved: m.userHasApproved, state: m.state } : null;

function Inbox() {
  useQuery(['mr', id()], async () => row());
  useQuery(['mrs', 'review', id()], async () => [row()]);
  return createElement(Toaster);
}

interface App { root: Root; el: HTMLElement; before: Row | null; undone: { got: Row; wanted: Row } | null }
/** The Undo of the newest toast (first in the DOM), i.e. of the last action. */
const undoButton = () => [...document.querySelectorAll('button')].find((b) => b.textContent === 'Undo');

const inbox = host<App, Act, null, { cached: Row | null; listed: Row | null; backend: Row; canUndo: boolean; undone: App['undone'] }>({
  open: async () => {
    trial++;
    offline = false;
    backend = { snoozedUntil: null, userHasApproved: false, state: 'opened' };
    document.body.innerHTML = '';
    actions.registerListKeys(id());
    const el = document.body.appendChild(document.createElement('div'));
    const root = createRoot(el);
    await reactAct(async () => root.render(createElement(Inbox)));
    return { root, el, before: null, undone: null };
  },
  act: async (app, a) => {
    const mr = getData<MR>(['mr', id()])!;
    const before = { ...backend };
    app.undone = null;
    await reactAct(async () => {
      if (a.op === 'offline') offline = a.on;
      else if (a.op === 'undo') undoButton()!.click();
      else if (a.op === 'snooze') await actions.snooze(mr, a.until);
      else if (a.op === 'unsnooze') await actions.unsnooze(mr);
      else if (a.op === 'approve' || a.op === 'unapprove') await actions.setApproved(mr, a.op === 'approve');
      else if (a.op === 'close') await actions.closeMR(mr);
      else await actions.reopenMR(mr);
      await new Promise((r) => setTimeout(r, 2)); // Undo isn't awaited, and invoke import()s
    });
    if (a.op === 'undo' && !offline) app.undone = { got: { ...backend }, wanted: app.before! };
    // Undo is only offered for the action that was just taken.
    if (a.op !== 'offline') app.before = !offline && ['snooze', 'approve', 'close'].includes(a.op) ? before : null;
    return null;
  },
  observe: (app) => ({
    cached: pick(getData<MR>(['mr', id()]) as Row | undefined),
    listed: pick(getData<MR[]>(['mrs', 'review', id()])?.[0] as Row | undefined),
    backend: { ...backend },
    canUndo: app.before !== null && !!undoButton(),
    undone: app.undone,
  }),
  close: async (app) => reactAct(async () => app.root.unmount()),
});

export default test<Act, null, { inbox: typeof inbox }>({
  id: 'inbox-actions',
  maxSteps: 8,
  hosts: { inbox },
  state: () => null,
  choices(w): Choice<Act>[] {
    const { cached, canUndo } = w.snapshots.inbox;
    if (cached!.state === 'closed')
      return [choice<Act>({ op: 'reopen' }), ...(canUndo ? [choice<Act>({ op: 'undo' }, 3)] : [])];
    return [
      choice<Act>({ op: 'offline', on: true }),
      choice<Act>({ op: 'offline', on: false }),
      choice<Act>({ op: 'snooze', until: soon }),
      choice<Act>({ op: 'snooze', until: soon + DAY }),
      choice<Act>({ op: cached!.userHasApproved ? 'unapprove' : 'approve' }),
      choice<Act>({ op: 'close' }),
      ...(cached!.snoozedUntil ? [choice<Act>({ op: 'unsnooze' })] : []),
      ...(canUndo ? [choice<Act>({ op: 'undo' }, 3)] : []),
    ];
  },
  act: (w, a) => void w.hosts.inbox.send(a),
  check(w) {
    const s = w.snapshots.inbox;
    expect(s.cached, 'detail-matches-backend').toEqual(s.backend);
    expect(s.listed, 'list-matches-backend').toEqual(s.backend);
    // Undoing "snooze until Y" on an MR already snoozed until X drops the snooze.
    if (s.undone?.wanted.snoozedUntil && !s.undone.got.snoozedUntil) knownBug('undo-resnooze');
    if (s.undone)
      assert(
        JSON.stringify(s.undone.got) === JSON.stringify(s.undone.wanted),
        'undo-restores',
        `wanted ${JSON.stringify(s.undone.wanted)}, got ${JSON.stringify(s.undone.got)}`,
      );
  },
});
