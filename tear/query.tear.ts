/**
 * Two on-screen components reading `['mr', id]` through the native query
 * cache, like the inbox preview does while you arrow through the list.
 * The "backend" answers with the MR it was asked for, whenever the test says.
 */
import './dom';
import { act as reactAct, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { assert, choice, host, knownBug, test, type Choice } from '@anomaly/tear/mbt';
import { getData, invalidate, useQuery } from '../src/native/data/query';

interface MR { id: number; version: number }
type Act =
  | { op: 'show'; pane: 0 | 1; mr: number }
  | { op: 'change'; mr: number }
  | { op: 'answer' };

const MRS = [1, 2, 3];
let trial = 0;

class App {
  t = ++trial; // the cache is a module singleton: give each trial its own keys
  server = new Map(MRS.map((id) => [id, 1]));
  pending: (() => void)[] = [];
  panes: { root: Root; mr: number }[] = [];
  key = (id: number) => ['mr', this.t, id];

  // Reads the backend when the request is made, delivers when answered.
  fetchMR = (id: number) => {
    const answer: MR = { id, version: this.server.get(id)! };
    return new Promise<MR>((resolve) => this.pending.push(() => resolve(answer)));
  };

  Pane = ({ mr }: { mr: number }) => {
    // Same shape as `useMR(mrId)` in data/hooks.ts.
    useQuery(this.key(mr), () => this.fetchMR(mr));
    return null;
  };

  async show(pane: number, mr: number) {
    await reactAct(async () => {
      const el = createElement(this.Pane, { mr });
      this.panes[pane] ??= { root: createRoot(document.createElement('div')), mr };
      this.panes[pane].root.render(el);
    });
    this.panes[pane].mr = mr;
  }
}

const ui = host<App, Act, null, { pending: number; panes: number[]; cached: (MR | null)[] }>({
  open: async () => {
    const app = new App();
    await app.show(0, 1);
    await app.show(1, 1);
    return app;
  },
  act: async (app, a) => {
    if (a.op === 'show') await app.show(a.pane, a.mr);
    else
      await reactAct(async () => {
        if (a.op === 'answer') app.pending.shift()?.();
        else {
          app.server.set(a.mr, app.server.get(a.mr)! + 1);
          void invalidate(app.key(a.mr)); // what `mr-updated` does
        }
      });
    return null;
  },
  observe: (app) => ({
    pending: app.pending.length,
    panes: app.panes.map((p) => p.mr),
    cached: MRS.map((id) => getData<MR>(app.key(id)) ?? null),
  }),
  close: async (app) => {
    await reactAct(async () => app.panes.forEach((p) => p.root.unmount()));
  },
});

export default test<Act, null, { ui: typeof ui }>({
  id: 'native-query-cache',
  maxSteps: 12,
  hosts: { ui },
  state: () => null,
  choices(w): Choice<Act>[] {
    const out: Choice<Act>[] = [];
    if (w.snapshots.ui.pending) out.push(choice<Act>({ op: 'answer' }, 4));
    for (const mr of MRS) {
      out.push(choice<Act>({ op: 'show', pane: 0, mr }), choice<Act>({ op: 'show', pane: 1, mr }));
      out.push(choice<Act>({ op: 'change', mr }));
    }
    return out;
  },
  act: (w, a) => void w.hosts.ui.send(a),
  check(w) {
    const { cached, panes, pending } = w.snapshots.ui;
    MRS.forEach((id, i) => {
      const got = cached[i];
      // `e.fetcher = () => fetcherRef.current()`: once a component moves to
      // another key, the old entry refetches with the *new* key's fetcher.
      if (got && got.id !== id) knownBug('key-holds-its-own-mr');
    });
    if (pending) return;
    for (const id of panes)
      assert(
        cached[id - 1]?.version === w.apps.ui.server.get(id),
        'on-screen-is-fresh-at-rest',
        `MR ${id}: cached v${cached[id - 1]?.version}, backend v${w.apps.ui.server.get(id)}`,
      );
  },
});
