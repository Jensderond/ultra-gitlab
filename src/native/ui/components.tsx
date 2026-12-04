/**
 * The shared UI kit. Screens compose these; they should rarely need to
 * restyle a control. Styles live in `components.css` (classes prefixed `ui-`).
 */

import {
  forwardRef,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type CSSProperties,
  type InputHTMLAttributes,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from 'react';
import { createPortal } from 'react-dom';
import { isMac, isTauri } from '../api/client';
import { formatKeys, useKeys } from '../app/keys';
import { SearchIcon } from './icons';
import './components.css';

const cx = (...c: (string | false | null | undefined)[]) => c.filter(Boolean).join(' ');
export { cx };

/* ------------------------------------------------------------------------ */
/* Window chrome                                                            */
/* ------------------------------------------------------------------------ */

const INTERACTIVE = 'button, a, input, textarea, select, label, [role="button"], [data-no-drag]';

/** Drag the window from empty toolbar space; double-click zooms (macOS). */
async function onToolbarMouseDown(e: ReactMouseEvent) {
  if (!isTauri || e.button !== 0) return;
  if ((e.target as HTMLElement).closest(INTERACTIVE)) return;
  const { getCurrentWindow } = await import('@tauri-apps/api/window');
  const win = getCurrentWindow();
  if (e.detail === 2) await win.toggleMaximize();
  else await win.startDragging();
}

/**
 * The unified title/toolbar. On macOS the traffic lights float over its
 * left edge, so content starts after them.
 */
export function Toolbar({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <header
      className={cx('ui-toolbar', isMac && isTauri && 'ui-toolbar--traffic', className)}
      onMouseDown={onToolbarMouseDown}
    >
      {children}
    </header>
  );
}

/** A flexible gap that pushes following toolbar items to the right. */
export const Spacer = () => <div className="ui-spacer" />;

/** Title + subtitle stack used at the start of a toolbar. */
export function ToolbarTitle({ title, subtitle }: { title: ReactNode; subtitle?: ReactNode }) {
  return (
    <div className="ui-toolbar-title">
      <span className="ui-toolbar-title__main">{title}</span>
      {subtitle && <span className="ui-toolbar-title__sub">{subtitle}</span>}
    </div>
  );
}

/* ------------------------------------------------------------------------ */
/* Controls                                                                 */
/* ------------------------------------------------------------------------ */

type ButtonVariant = 'primary' | 'secondary' | 'plain' | 'danger' | 'ghost';

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: 'sm' | 'md' | 'lg';
  icon?: ReactNode;
  /** Shown as a key hint inside the button, e.g. `enter` → ↩. */
  shortcut?: string;
  busy?: boolean;
}

export const Button = forwardRef<HTMLButtonElement, ButtonProps>(function Button(
  { variant = 'secondary', size = 'md', icon, shortcut, busy, children, className, disabled, ...rest },
  ref,
) {
  return (
    <button
      ref={ref}
      type="button"
      className={cx('ui-btn', `ui-btn--${variant}`, `ui-btn--${size}`, busy && 'is-busy', className)}
      disabled={disabled || busy}
      {...rest}
    >
      {busy ? <Spinner size={12} /> : icon}
      {children && <span className="ui-btn__label">{children}</span>}
      {shortcut && <kbd className="ui-btn__kbd">{formatKeys(shortcut)}</kbd>}
    </button>
  );
});

export function IconButton({
  label,
  children,
  className,
  active,
  ...rest
}: ButtonHTMLAttributes<HTMLButtonElement> & { label: string; active?: boolean }) {
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      className={cx('ui-icon-btn', active && 'is-active', className)}
      {...rest}
    >
      {children}
    </button>
  );
}

export interface SegmentOption<T extends string> {
  value: T;
  label: ReactNode;
  title?: string;
}

/** macOS-style segmented control. */
export function Segmented<T extends string>({
  options,
  value,
  onChange,
  label,
  size = 'md',
}: {
  options: SegmentOption<T>[];
  value: T;
  onChange: (value: T) => void;
  label: string;
  size?: 'sm' | 'md';
}) {
  return (
    <div role="group" aria-label={label} className={cx('ui-segmented', `ui-segmented--${size}`)}>
      {options.map((o) => (
        <button
          key={o.value}
          type="button"
          title={o.title}
          data-label={typeof o.label === 'string' ? o.label : undefined}
          aria-pressed={o.value === value}
          className={cx('ui-segmented__item', o.value === value && 'is-on')}
          onClick={() => onChange(o.value)}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

export const SearchField = forwardRef<
  HTMLInputElement,
  InputHTMLAttributes<HTMLInputElement> & { label: string; hint?: string; tone?: 'light' | 'dark' }
>(function SearchField({ label, hint, tone = 'light', className, ...rest }, ref) {
  return (
    <label className={cx('ui-search', tone === 'dark' && 'ui-search--dark', className)}>
      <SearchIcon size={14} />
      <span className="visually-hidden">{label}</span>
      <input ref={ref} type="search" spellCheck={false} autoComplete="off" {...rest} />
      {hint && <kbd className="ui-search__hint">{hint}</kbd>}
    </label>
  );
});

export function Checkbox({
  checked,
  onChange,
  label,
  id,
}: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label?: string;
  id?: string;
}) {
  return (
    <input
      id={id}
      type="checkbox"
      className="ui-checkbox"
      aria-label={label}
      checked={checked}
      onChange={(e) => onChange(e.target.checked)}
    />
  );
}

export function Switch({
  checked,
  onChange,
  label,
}: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      className={cx('ui-switch', checked && 'is-on')}
      onClick={() => onChange(!checked)}
    >
      <span className="ui-switch__knob" />
    </button>
  );
}

/* ------------------------------------------------------------------------ */
/* Display                                                                  */
/* ------------------------------------------------------------------------ */

export type Tone = 'accent' | 'warn' | 'neutral' | 'fail' | 'ok';

export function Tag({ tone = 'neutral', children }: { tone?: Tone; children: ReactNode }) {
  return <span className={cx('ui-tag', `ui-tag--${tone}`)}>{children}</span>;
}

export function Kbd({ combo, children }: { combo?: string; children?: ReactNode }) {
  return <kbd className="ui-kbd">{combo ? formatKeys(combo) : children}</kbd>;
}

/** Small uppercase-free section label, as used across the design ("Reviewers"). */
export function Label({ children, className }: { children: ReactNode; className?: string }) {
  return <span className={cx('ui-label', className)}>{children}</span>;
}

export function Card({
  children,
  className,
  dashed,
  tone,
}: {
  children: ReactNode;
  className?: string;
  dashed?: boolean;
  tone?: 'fail';
}) {
  return (
    <div className={cx('ui-card', dashed && 'ui-card--dashed', tone && `ui-card--${tone}`, className)}>
      {children}
    </div>
  );
}

export function Progress({ value, max, label }: { value: number; max: number; label: string }) {
  const pct = max > 0 ? Math.min(100, Math.round((value / max) * 100)) : 0;
  return (
    <div
      className="ui-progress"
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={max}
      aria-valuenow={value}
    >
      <div className="ui-progress__bar" style={{ width: `${Math.max(pct, value > 0 ? 2 : 0)}%` }} />
    </div>
  );
}

export function Spinner({ size = 14 }: { size?: number }) {
  return (
    <svg className="ui-spinner" width={size} height={size} viewBox="0 0 16 16" aria-hidden="true">
      <circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" strokeWidth="2" opacity="0.25" />
      <path d="M14 8a6 6 0 0 0-6-6" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
    </svg>
  );
}

export function EmptyState({
  title,
  message,
  action,
  icon,
}: {
  title: string;
  message?: ReactNode;
  action?: ReactNode;
  icon?: ReactNode;
}) {
  return (
    <div className="ui-empty">
      {icon && <div className="ui-empty__icon">{icon}</div>}
      <p className="ui-empty__title">{title}</p>
      {message && <p className="ui-empty__message">{message}</p>}
      {action && <div className="ui-empty__action">{action}</div>}
    </div>
  );
}

const AVATAR_COLORS = ['#3B5BA9', '#7A4FB0', '#1E7A34', '#A35A00', '#B42318', '#0E7490', '#5E5E66', '#9D174D'];

export function colorFor(seed: string) {
  let h = 0;
  for (let i = 0; i < seed.length; i++) h = (h * 31 + seed.charCodeAt(i)) | 0;
  return AVATAR_COLORS[Math.abs(h) % AVATAR_COLORS.length];
}

export function initials(name: string) {
  const parts = name.replace(/[._-]+/g, ' ').trim().split(/\s+/);
  if (parts.length === 1) return parts[0].slice(0, 2).toUpperCase();
  return (parts[0][0] + parts[parts.length - 1][0]).toUpperCase();
}

export function Avatar({
  username,
  src,
  size = 22,
  title,
}: {
  username: string;
  src?: string | null;
  size?: number;
  title?: string;
}) {
  const [failed, setFailed] = useState(false);
  const style = { width: size, height: size, fontSize: Math.round(size * 0.45) };
  if (src && !failed) {
    return (
      <img
        className="ui-avatar"
        src={src}
        alt=""
        title={title ?? username}
        style={style}
        onError={() => setFailed(true)}
        draggable={false}
      />
    );
  }
  return (
    <span
      className="ui-avatar"
      aria-hidden="true"
      title={title ?? username}
      style={{ ...style, background: colorFor(username) }}
    >
      {initials(username)}
    </span>
  );
}

/* ------------------------------------------------------------------------ */
/* Status                                                                   */
/* ------------------------------------------------------------------------ */

export type PipelineState =
  | 'success'
  | 'failed'
  | 'running'
  | 'pending'
  | 'canceled'
  | 'skipped'
  | 'manual'
  | 'created'
  | 'waiting_for_resource'
  | 'preparing'
  | 'scheduled'
  | string;

export function pipelineTone(status: PipelineState | null | undefined): Tone {
  switch (status) {
    case 'success':
      return 'ok';
    case 'failed':
      return 'fail';
    case 'running':
    case 'pending':
    case 'preparing':
    case 'waiting_for_resource':
      return 'accent';
    case 'manual':
    case 'scheduled':
      return 'warn';
    default:
      return 'neutral';
  }
}

export function pipelineLabel(status: PipelineState | null | undefined): string {
  switch (status) {
    case 'success':
      return 'Passed';
    case 'failed':
      return 'Failed';
    case 'running':
      return 'Running';
    case 'pending':
    case 'created':
    case 'preparing':
    case 'waiting_for_resource':
      return 'Pending';
    case 'canceled':
      return 'Canceled';
    case 'skipped':
      return 'Skipped';
    case 'manual':
      return 'Manual';
    case 'scheduled':
      return 'Scheduled';
    default:
      return 'No pipeline';
  }
}

/** Circular status glyph from the design: ✓ passed, ✕ failed, dashed ring running. */
export function StatusIcon({ status, size = 16 }: { status: PipelineState | null | undefined; size?: number }) {
  const label = `Pipeline ${pipelineLabel(status).toLowerCase()}`;
  const common = {
    role: 'img' as const,
    'aria-label': label,
    width: size,
    height: size,
    viewBox: '0 0 24 24',
    fill: 'none',
    strokeWidth: 2.4,
    strokeLinecap: 'round' as const,
    strokeLinejoin: 'round' as const,
    className: 'ui-status',
  };
  switch (pipelineTone(status)) {
    case 'ok':
      return (
        <svg {...common} stroke="var(--ok)">
          <circle cx="12" cy="12" r="9" />
          <path d="M8 12.5l3 3 5-6" />
        </svg>
      );
    case 'fail':
      return (
        <svg {...common} stroke="var(--fail)">
          <circle cx="12" cy="12" r="9" />
          <path d="M9 9l6 6M15 9l-6 6" />
        </svg>
      );
    case 'accent':
      return (
        <svg {...common} stroke="var(--running)" className="ui-status ui-status--running">
          <circle cx="12" cy="12" r="9" strokeDasharray="4 3" />
        </svg>
      );
    case 'warn':
      return (
        <svg {...common} stroke="var(--warn)">
          <circle cx="12" cy="12" r="9" />
          <path d="M10 8.5l5 3.5-5 3.5z" />
        </svg>
      );
    default:
      return (
        <svg {...common} stroke="var(--text-ghost)">
          <circle cx="12" cy="12" r="9" />
          {status && <path d="M8 12h8" />}
        </svg>
      );
  }
}

/* ------------------------------------------------------------------------ */
/* Overlays                                                                 */
/* ------------------------------------------------------------------------ */

/**
 * Keep something mounted while it animates away. Spread `ref` and
 * `data-state` on the element whose CSS transitions between
 * `[data-state='closed']` and `[data-state='open']`; render it while
 * `present`. It mounts closed and opens on the next style pass, and stays
 * `exitMs` after `open` turns false. Reopening during the exit reverses the
 * transition from where it is. `appear: false` skips the entrance for
 * something that is already open when its screen first shows.
 */
export function usePresence<T extends HTMLElement>(open: boolean, exitMs: number, { appear = true } = {}) {
  const ref = useRef<T>(null);
  const [wasOpen, setWasOpen] = useState(open);
  const [exiting, setExiting] = useState(false);
  if (open !== wasOpen) {
    setWasOpen(open);
    setExiting(!open);
  }
  useEffect(() => {
    if (!exiting) return;
    const t = setTimeout(() => setExiting(false), exitMs);
    return () => clearTimeout(t);
  }, [exiting, exitMs]);
  const present = open || exiting;

  const mounted = useRef(false);
  const first = useRef(true);
  useLayoutEffect(() => {
    const el = ref.current;
    const entering = open && !mounted.current && (appear || !first.current);
    mounted.current = present;
    first.current = false;
    if (!entering || !el) return;
    // Commit the closed styles first, so the browser has something to transition from.
    el.dataset.state = 'closed';
    void el.offsetHeight;
    el.dataset.state = 'open';
  });
  return { ref, present, state: open ? ('open' as const) : ('closed' as const) };
}

/** How long a sheet takes to leave; matches --dur-exit. */
const SHEET_EXIT_MS = 140;

/**
 * A sheet: a modal that drops from the toolbar like a macOS sheet and goes
 * back the way it came. Esc closes; keyboard shortcuts underneath are blocked
 * while it's open, and released the moment it starts closing.
 */
export function Sheet({
  open,
  onClose,
  title,
  children,
  footer,
  width = 520,
}: {
  open: boolean;
  onClose: () => void;
  title?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
  width?: number;
}) {
  const panel = useRef<HTMLDivElement>(null);
  const { ref, present, state } = usePresence<HTMLDivElement>(open, SHEET_EXIT_MS);
  useKeys({ escape: () => onClose() }, { modal: true, enabled: open });
  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement as HTMLElement | null;
    const first = panel.current?.querySelector<HTMLElement>(
      'input, textarea, select, button:not([data-autofocus-skip])',
    );
    (panel.current?.querySelector<HTMLElement>('[autofocus]') ?? first)?.focus();
    return () => previous?.focus?.();
  }, [open]);
  if (!present) return null;
  return createPortal(
    <div
      ref={ref}
      className="ui-sheet-backdrop"
      data-state={state}
      onMouseDown={(e) => e.target === e.currentTarget && onClose()}
    >
      <div
        ref={panel}
        className="ui-sheet"
        role="dialog"
        aria-modal="true"
        aria-hidden={open ? undefined : true}
        inert={!open}
        style={{ width }}
      >
        {title && <h2 className="ui-sheet__title">{title}</h2>}
        <div className="ui-sheet__body">{children}</div>
        {footer && <div className="ui-sheet__footer">{footer}</div>}
      </div>
    </div>,
    document.body,
  );
}

/* Toasts ------------------------------------------------------------------ */

/*
 * Toasts stack like a deck: the newest sits in front, up to two more peek out
 * behind it. Hovering (or tabbing into) the stack fans it out so every toast
 * can be read, acted on or dismissed. Timers pause while the stack is open or
 * the window is hidden, so a burst of notifications can't vanish unread.
 */

interface ToastItem {
  id: number;
  message: ReactNode;
  tone: 'info' | 'error' | 'success';
  action?: { label: string; run: () => void };
  leaving: boolean;
}

/** Toasts peeking out behind the front one while collapsed. */
const TOAST_PEEK = 3;
/** Older toasts are dropped beyond this many. */
const TOAST_MAX = 20;
const TOAST_GAP = 8;
/** Matches the exit transition in components.css. */
const TOAST_EXIT_MS = 200;

let toastId = 0;
const toastListeners = new Set<(items: ToastItem[]) => void>();
let toasts: ToastItem[] = [];
const toastTimers = new Map<number, { remaining: number; started: number; timer?: ReturnType<typeof setTimeout> }>();
let toastsPaused = false;

function emitToasts() {
  toastListeners.forEach((l) => l(toasts));
}

function startToastTimer(id: number) {
  const t = toastTimers.get(id);
  if (!t || t.timer) return;
  t.started = Date.now();
  t.timer = setTimeout(() => dismissToast(id), t.remaining);
}

function pauseToasts() {
  if (toastsPaused) return;
  toastsPaused = true;
  const now = Date.now();
  for (const t of toastTimers.values()) {
    if (!t.timer) continue;
    clearTimeout(t.timer);
    t.timer = undefined;
    t.remaining = Math.max(1000, t.remaining - (now - t.started));
  }
}

function resumeToasts() {
  if (!toastsPaused) return;
  toastsPaused = false;
  toastTimers.forEach((_, id) => startToastTimer(id));
}

export function dismissToast(id: number) {
  const t = toastTimers.get(id);
  if (t?.timer) clearTimeout(t.timer);
  toastTimers.delete(id);
  if (!toasts.some((x) => x.id === id && !x.leaving)) return;
  toasts = toasts.map((x) => (x.id === id ? { ...x, leaving: true } : x));
  emitToasts();
  setTimeout(() => {
    toasts = toasts.filter((x) => x.id !== id);
    emitToasts();
  }, TOAST_EXIT_MS);
}

export function toast(
  message: ReactNode,
  options: { tone?: ToastItem['tone']; action?: ToastItem['action']; duration?: number } = {},
) {
  const tone = options.tone ?? 'info';
  const item: ToastItem = { id: ++toastId, message, tone, action: options.action, leaving: false };
  toasts = [...toasts, item];
  toastTimers.set(item.id, { remaining: options.duration ?? (tone === 'error' ? 6000 : 3200), started: 0 });
  if (!toastsPaused) startToastTimer(item.id);
  const live = toasts.filter((x) => !x.leaving);
  live.slice(0, Math.max(0, live.length - TOAST_MAX)).forEach((x) => dismissToast(x.id));
  emitToasts();
}

export function Toaster() {
  const [items, setItems] = useState<ToastItem[]>(toasts);
  const [hovered, setHovered] = useState(false);
  const [focused, setFocused] = useState(false);
  const [heights, setHeights] = useState<Record<number, number>>({});
  const collapseTimer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const live = items.filter((t) => !t.leaving);
  const expanded = (hovered || focused) && live.length > 0;

  useEffect(() => {
    const onChange = (next: ToastItem[]) => {
      setItems(next);
      // The stack can empty under the pointer, with no mouseleave to follow.
      if (!next.some((t) => !t.leaving)) {
        setHovered(false);
        setFocused(false);
      }
    };
    toastListeners.add(onChange);
    return () => {
      toastListeners.delete(onChange);
      clearTimeout(collapseTimer.current);
    };
  }, []);

  useEffect(() => {
    const update = () => (expanded || document.hidden ? pauseToasts() : resumeToasts());
    update();
    document.addEventListener('visibilitychange', update);
    return () => document.removeEventListener('visibilitychange', update);
  }, [expanded]);

  const measure = useCallback((id: number, height: number) => {
    setHeights((prev) => (prev[id] === height ? prev : { ...prev, [id]: height }));
  }, []);

  // Newest first. Leaving toasts keep the slot they had, so they fade in place.
  const newestFirst = [...items].reverse();
  const frontHeight = heights[live[live.length - 1]?.id];
  const maxStack = window.innerHeight - 96;
  let offset = 0;
  let slot = 0;
  let stackHeight = 0;
  const layout = newestFirst.map((t) => {
    const index = slot;
    const top = offset;
    const height = heights[t.id];
    if (!t.leaving) {
      slot += 1;
      offset += (height ?? 0) + TOAST_GAP;
    }
    const fits = top + (height ?? 0) <= maxStack;
    if (!t.leaving && fits) stackHeight = top + (height ?? 0);
    const visible = expanded ? fits : index < TOAST_PEEK;
    const style = {
      zIndex: live.length - index,
      height: expanded || index === 0 ? height : frontHeight,
      '--toast-y': expanded ? `${-top}px` : `${-index * 10}px`,
      '--toast-scale': expanded ? 1 : 1 - index * 0.05,
      opacity: visible && !t.leaving ? 1 : 0,
    } as CSSProperties;
    return { t, index, style, visible, front: index === 0 };
  });

  return createPortal(
    <div
      className={cx('ui-toaster', expanded && 'is-expanded')}
      role="status"
      aria-live="polite"
      onMouseEnter={() => {
        clearTimeout(collapseTimer.current);
        setHovered(true);
      }}
      onMouseLeave={() => {
        // A dismissed toast reflows the stack under the pointer; give it a
        // moment to land before folding the deck away.
        clearTimeout(collapseTimer.current);
        collapseTimer.current = setTimeout(() => setHovered(false), 300);
      }}
      onFocus={() => setFocused(true)}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setFocused(false);
      }}
    >
      {layout.map(({ t, style, visible, front }) => (
        <ToastView
          key={t.id}
          item={t}
          style={style}
          inert={!visible && !t.leaving}
          contentHidden={!expanded && !front}
          onMeasure={measure}
        />
      ))}
      {expanded && live.length > 1 && (
        <button
          type="button"
          className="ui-toaster__clear"
          style={{ bottom: stackHeight }}
          onClick={() => live.forEach((t) => dismissToast(t.id))}
        >
          Clear all
        </button>
      )}
    </div>,
    document.body,
  );
}

function ToastView({
  item,
  style,
  inert,
  contentHidden,
  onMeasure,
}: {
  item: ToastItem;
  style: CSSProperties;
  inert: boolean;
  contentHidden: boolean;
  onMeasure: (id: number, height: number) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  // Measured once, while it's the front toast at its natural height.
  useLayoutEffect(() => {
    if (ref.current) onMeasure(item.id, ref.current.offsetHeight);
  }, [item.id, onMeasure]);
  return (
    <div
      ref={ref}
      className={cx('ui-toast', `ui-toast--${item.tone}`, item.leaving && 'is-leaving', contentHidden && 'is-behind')}
      style={style}
      inert={inert}
    >
      <span className="ui-toast__message">{item.message}</span>
      {item.action && (
        <button
          type="button"
          className="ui-toast__action"
          onClick={() => {
            if (item.leaving) return;
            item.action?.run();
            dismissToast(item.id);
          }}
        >
          {item.action.label}
        </button>
      )}
      <button type="button" className="ui-toast__close" aria-label="Dismiss" onClick={() => dismissToast(item.id)}>
        ×
      </button>
    </div>
  );
}

/* Native context menus ------------------------------------------------------ */

export type MenuEntry =
  | { label: string; action: () => void; enabled?: boolean; shortcut?: string }
  | { separator: true };

/**
 * Show a native context menu at the pointer (real NSMenu in the app).
 * Usage: `onContextMenu={(e) => showContextMenu(e, [...])}`.
 * Outside Tauri (browser previews) the browser menu is left alone.
 */
export async function showContextMenu(e: ReactMouseEvent | MouseEvent, entries: MenuEntry[]) {
  if (!isTauri) return;
  e.preventDefault();
  const { Menu, MenuItem, PredefinedMenuItem } = await import('@tauri-apps/api/menu');
  const items = await Promise.all(
    entries.map((entry) =>
      'separator' in entry
        ? PredefinedMenuItem.new({ item: 'Separator' })
        : MenuItem.new({
            text: entry.label,
            enabled: entry.enabled ?? true,
            accelerator: entry.shortcut,
            action: () => entry.action(),
          }),
    ),
  );
  const menu = await Menu.new({ items });
  await menu.popup();
}

/** Copy text and confirm with a toast. */
export async function copyText(text: string, what = 'Copied') {
  try {
    await navigator.clipboard.writeText(text);
    toast(what);
  } catch {
    toast('Could not copy to the clipboard', { tone: 'error' });
  }
}
