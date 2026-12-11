import { useQuery } from '@tanstack/react-query';
import { Lightbulb, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { Button } from '../../components/Button';
import { useConfirmStore } from '../../components/confirmStore';
import { Dialog } from '../../components/Dialog';
import { ColumnIdSchema } from '../../contract';
import { Spotlight } from '../guide/Spotlight';
import { Toggle } from '../settings/fields';
import { api } from '../../lib/api';
import { useSettings, useShellSettings } from '../../lib/queries';
import { useDownloadsStore } from '../../stores/downloads';
import { useUiStore, type SpotlightId } from '../../stores/ui';
import { mayShow, nextTip, TIPS, tipOf, useTipActions, useTipStore } from './tips';
import { tipsFor } from './triggers';

/** Something else holds the user's attention: a dialog, the guide, a question, or a download asking for something. */
function useTipBlocked(): boolean {
  const ui = useUiStore((s) => s.addDialog.open || s.settingsOpen || s.guide !== null || s.tourStep !== null || s.spotlight !== null || s.loginRequest !== null || s.chooseFilesId !== null || s.startAtId !== null || s.newLinkId !== null);
  const asking = useConfirmStore((s) => s.options !== null);
  const page = useTipStore((s) => s.pageOpen);
  return ui || asking || page;
}

const useTray = () => useQuery({ queryKey: ['has-tray'], queryFn: api.hasTray, staleTime: Infinity, retry: false });

/**
 * Shows a tip asked for by what just happened, once nothing else is in the way (#460): in a card in the bottom right,
 * above the status bar, with the notifications moved above it (PO decision: "card in the corner"). It is read out
 * politely and never takes the focus.
 */
export function TipHost() {
  const { data: shell } = useShellSettings();
  const { data: settings } = useSettings();
  const { data: tray = false } = useTray();
  const blocked = useTipBlocked();
  const { pending, current, sessionUsed, show, drop, close } = useTipStore();
  const actions = useTipActions();

  // What the download list asks for (#460, #546): the first tip that may show is asked for, so a dismissed one never
  // keeps the others away.
  const snapshot = useDownloadsStore((s) => s.snapshot);
  const [startedAtMs] = useState(() => Date.now());
  const completedAtStart = useRef<ReadonlySet<string> | null>(null);
  const settled = useSettled();
  const columnsHidden = (shell?.appearance.visibleColumns.length ?? ColumnIdSchema.options.length) < ColumnIdSchema.options.length && window.innerWidth >= WIDE_WINDOW;
  useEffect(() => {
    if (!snapshot || !shell || !settings) return;
    completedAtStart.current ??= new Set(snapshot.downloads.filter((d) => d.status === 'completed').map((d) => d.id));
    const tips = useTipStore.getState();
    if (tips.pending !== null || tips.current !== null || tips.sessionUsed) return;
    const ctx = { guide: shell.guide, tips: shell.tips, settings, tray, sessionUsed: false };
    const wanted = tipsFor(snapshot.downloads, { startedAtMs, completedAtStart: completedAtStart.current, settled, columnsHidden }).find((id) => mayShow(id, ctx));
    if (wanted) tips.request(wanted);
  }, [snapshot, shell, settings, tray, settled, columnsHidden, startedAtMs]);

  useEffect(() => {
    if (pending === null || blocked || !shell || !settings) return;
    if (mayShow(pending, { guide: shell.guide, tips: shell.tips, settings, tray, sessionUsed })) {
      show(pending);
      void actions.markShown(pending);
    } else {
      drop();
    }
  }, [pending, blocked, shell, settings, tray, sessionUsed, show, drop, actions]);

  const tip = current !== null && !blocked ? tipOf(current) : null;
  // The next tip that may show (#608): the button is there only while there is one (PO decision).
  const next = tip && shell && settings ? nextTip(tip.id, { guide: shell.guide, tips: shell.tips, settings, tray, sessionUsed }) : null;
  return (
    // The live region is always there, so the tip is announced when it appears.
    <div role="status" aria-live="polite" className="pointer-events-none fixed bottom-10 right-4 z-40 w-[360px] max-w-[calc(100vw-2rem)]">
      {tip ? (
        <section aria-label="Tip" className="pointer-events-auto flex flex-col gap-2.5 rounded-xl border border-border bg-surface p-3.5 text-[13px] shadow-panel">
          <div className="flex items-center gap-2">
            <Lightbulb className="size-4 text-accent" aria-hidden />
            <span className="flex-1 text-xs font-semibold text-accent">Tip</span>
            <Button variant="ghost" size="icon-sm" aria-label="Dismiss tip" onClick={() => { close(); void actions.dismiss(tip.id); }}>
              <X className="size-4" aria-hidden />
            </Button>
          </div>
          <p className="leading-relaxed text-fg">{tip.text}</p>
          <div className="flex justify-end gap-2">
            {next !== null ? (
              // The tip shown stays undismissed, so it can come round again (PO decision on #608).
              <Button variant="ghost" size="sm" className="mr-auto" onClick={() => { show(next); void actions.markShown(next); }}>
                Next tip
              </Button>
            ) : null}
            <Button size="sm" onClick={() => { close(); void actions.dismiss(tip.id); }}>
              Dismiss
            </Button>
            <Button variant="primary" size="sm" onClick={() => { close(); void actions.turnOn(tip.id); }}>
              {tip.action}
            </Button>
          </div>
        </section>
      ) : null}
    </div>
  );
}

/** A window wide enough that more columns would fit. */
const WIDE_WINDOW = 1280;
/** How long the window is open before a tip about the window itself may show (#546). */
const SETTLE_MS = 5 * 60 * 1000;

/** Whether the window has been open a few minutes. */
function useSettled(): boolean {
  const [settled, setSettled] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => { setSettled(true); }, SETTLE_MS);
    return () => { window.clearTimeout(timer); };
  }, []);
  return settled;
}

/** What a "Show me" tip's spotlight says about the control it lights (#546). */
const SPOTLIGHTS: Record<SpotlightId, { title: string; text: string }> = {
  whenFinished: { title: 'When downloads finish', text: 'Choose what happens once every download is done: sleep, shut down, or close Apollo DM. You get a minute to change your mind.' },
  columns: { title: 'Choose columns', text: 'Choose the columns the list shows, such as the folder, the average speed, or when a download started and finished.' },
};

/** The control a "Show me" tip lights, with the guide's spotlight (#546); Got it or Escape puts the window back. */
export function TipSpotlight() {
  const id = useUiStore((s) => s.spotlight);
  const closeSpotlight = useUiStore((s) => s.closeSpotlight);
  if (id === null) return null;
  const { title, text } = SPOTLIGHTS[id];
  return (
    <Spotlight target={id} title={title} text={text} onEscape={closeSpotlight}>
      <span className="flex-1" />
      <Button variant="primary" size="sm" onClick={closeSpotlight}>
        Got it
      </Button>
    </Spotlight>
  );
}

/** "Show tips" (#460): in Settings, General, and on the Tips page. Saved with the tips, never by the Settings form. */
export function ShowTipsToggle() {
  const { data: shell } = useShellSettings();
  const { setEnabled } = useTipActions();
  return (
    <Toggle
      title="Show tips"
      description="Now and then, a short tip about a feature, at the moment it helps. Help, then Tips, lists them all."
      checked={shell?.tips.enabled ?? true}
      disabled={!shell}
      onChange={(v) => { void setEnabled(v); }}
    />
  );
}

/** Help, then Tips (#460, PO decision: "Add a tips page"): every tip, dismissed ones too, with its action. */
export function TipsPage() {
  const open = useTipStore((s) => s.pageOpen);
  const closePage = useTipStore((s) => s.closePage);
  const { data: shell } = useShellSettings();
  const { data: settings } = useSettings();
  const { data: tray = false } = useTray();
  const { turnOn } = useTipActions();
  if (!open) return null;
  // A "Show me" tip shows a place on the window or in the guide, so the page closes first (#546).
  const act = (t: (typeof TIPS)[number]) => {
    if (t.kind === 'show') closePage();
    void turnOn(t.id);
  };
  const state = (id: (typeof TIPS)[number]['id']) => (shell?.tips.dismissed.includes(id) ? 'Dismissed' : shell?.tips.shown.includes(id) ? 'Shown' : 'Not shown yet');
  return (
    <Dialog open onOpenChange={(o) => { if (!o) closePage(); }} title="Tips" description="A tip shows at the moment it helps, at most one a session, until you dismiss it, turn its feature on or look at it. Here they all are.">
      <div className="flex flex-col gap-3">
        <ShowTipsToggle />
        <ul className="flex flex-col gap-2">
          {TIPS.filter((t) => !t.needsTray || tray).map((t) => {
            const on = t.kind === 'setting' && settings !== undefined && !t.helps(settings);
            return (
              <li key={t.id} className="flex flex-col gap-1.5 rounded-lg border border-border bg-surface-2 p-3">
                <div className="flex items-baseline gap-2">
                  <h3 className="flex-1 text-[13px] font-semibold text-fg">{t.title}</h3>
                  <span className="text-xs text-fg-subtle">{state(t.id)}</span>
                </div>
                <p className="text-[13px] text-fg-muted">{t.text}</p>
                <div>
                  <Button size="sm" disabled={on || settings === undefined} onClick={() => { act(t); }}>
                    {on ? 'Already on' : t.action}
                  </Button>
                </div>
              </li>
            );
          })}
        </ul>
      </div>
    </Dialog>
  );
}
