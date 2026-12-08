import { useCallback, useEffect, useLayoutEffect, useMemo, useRef } from 'react';
import { Splitter } from '../components/Splitter';
import { confirmAction } from '../components/confirmStore';
import type { AppearanceSettings, AppInfo } from '../contract';
import { CategoriesView } from '../features/categories/CategoriesView';
import { AddDownloadDialog } from '../features/add/AddDownloadDialog';
import { HostKeyPrompt } from '../features/add/HostKeyPrompt';
import { useAddEntryPoints } from '../features/add/useAddEntryPoints';
import { DownloadsView } from '../features/downloads/DownloadsView';
import { HistoryView } from '../features/history/HistoryView';
import { SettingsDialog } from '../features/settings/SettingsView';
import { ChooseFilesDialog } from '../features/torrents/ChooseFilesDialog';
import { commitSidebarWidth, LAYOUT, resolveLayout } from '../layout/layoutLogic';
import { ShellLayoutContext, useLayoutPersistence, useViewportWidth, type ShellLayout } from '../layout/useLayout';
import { api } from '../lib/api';
import { onQuitRequested } from '../lib/events';
import { PANEL } from '../layout/panel';
import { cn } from '../lib/cn';
import { useUiStore } from '../stores/ui';
import { quitQuestion } from './quitQuestion';
import { GuideOffer, GuideTour } from '../features/guide/GuideTour';
import { TipHost, TipSpotlight, TipsPage } from '../features/tips/TipHost';
import { useTipStore } from '../features/tips/tips';
import { useShellSettings } from '../lib/queries';
import { Sidebar } from './Sidebar';
import { StatusBar } from './StatusBar';

/** The native side asks before quitting with downloads active; the window answers. */
function useQuitRequests() {
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onQuitRequested(({ active }) => {
      void confirmAction(quitQuestion(active)).then((quit) => {
        // Quitting can't fail in a way the window could show: the app is gone.
        if (quit) void api.quit();
        // Kept open to let downloads finish: the tray would have done that by itself (#460).
        else useTipStore.getState().request('closeToTray');
      });
    }).then((u) => {
      if (disposed) u();
      else unlisten = u;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
}

/** The window once set up: navigation, the current view and the status bar (V1's Shell). */
export function Shell({ app, appearance }: { app: AppInfo; appearance: AppearanceSettings }) {
  useLayoutPersistence(appearance);
  useQuitRequests();
  useAddEntryPoints();
  const view = useUiStore((s) => s.view);
  const layout = useUiStore((s) => s.layout);
  const setLayout = useUiStore((s) => s.setLayout);
  const viewport = useViewportWidth();
  const { data: shellSettings } = useShellSettings();
  // The guide after Get started shows a hidden sidebar while it runs, without saving that (PO decision on #463).
  const touring = useUiStore((s) => s.tourStep !== null);
  const shown = useMemo(() => (touring && !layout.sidebarVisible ? { ...layout, sidebarVisible: true } : layout), [touring, layout]);
  // The details panel belongs to the download lists (#61).
  const detailsOpen = layout.detailsVisible && view !== 'categories' && view !== 'history';
  const resolved = useMemo(() => resolveLayout(shown, viewport, detailsOpen), [shown, viewport, detailsOpen]);
  const rootRef = useRef<HTMLDivElement>(null);

  // The panels' widths live in CSS variables, so a drag updates them without a React render.
  const writeVar = useCallback((name: '--sidebar-w' | '--details-w', width: number) => rootRef.current?.style.setProperty(name, `${String(width)}px`), []);
  const writeWidth = useCallback((width: number) => writeVar('--sidebar-w', width), [writeVar]);
  // Only when the widths themselves change: a render for anything else during a drag, such as the details panel
  // opening for a clicked row, would otherwise put the old width back over the drag's preview (#433).
  useLayoutEffect(() => {
    writeWidth(resolved.sidebar.width);
    writeVar('--details-w', resolved.details.width);
  }, [resolved.sidebar.width, resolved.details.width, writeWidth, writeVar]);
  const shellLayout = useMemo<ShellLayout>(() => ({ resolved, previewDetails: (w) => writeVar('--details-w', w) }), [resolved, writeVar]);

  const content = useMemo(() => {
    switch (view) {
      case 'categories':
        return <div className={cn(PANEL, 'flex min-h-0 flex-1 flex-col bg-bg')}><CategoriesView /></div>;
      case 'history':
        return <div className={cn(PANEL, 'flex min-h-0 flex-1 flex-col bg-bg')}><HistoryView /></div>;
      default:
        return <DownloadsView view={view} />;
    }
  }, [view]);
  const sidebar = resolved.sidebar;
  const rail = sidebar.mode === 'rail';
  // Collapsed by the user, a drag of its edge opens it at its own width at once (#363); a window too narrow for
  // it keeps it collapsed.
  const opensOnDrag = rail && !sidebar.autoCompact;
  const openWidth = useMemo(() => resolveLayout({ ...layout, sidebarCollapsed: false }, viewport, detailsOpen).sidebar.width, [layout, viewport, detailsOpen]);

  return (
    // Each area is its own rounded panel on the window's frame, with the splitters in the gaps (PO, #347).
    <div className="flex h-full flex-col bg-frame">
      <div ref={rootRef} className="flex min-h-0 flex-1 px-1 pb-1">
        {sidebar.mode !== 'hidden' ? (
          <>
            {/* Collapsed, it shows icons only; a drag of its edge opens it fully at once (#363). */}
            <Sidebar app={app} compact={rail} autoCompact={sidebar.autoCompact} />
            <Splitter
              label="Resize navigation"
              controls="app-sidebar"
              side="start"
              value={sidebar.width}
              min={rail ? LAYOUT.SIDEBAR_RAIL : sidebar.min}
              max={sidebar.max}
              onPreview={writeWidth}
              onCommit={(_width, raw) => {
                writeWidth(sidebar.width);
                setLayout(commitSidebarWidth(layout, raw));
              }}
              onToggle={() => { setLayout({ sidebarCollapsed: !layout.sidebarCollapsed }); }}
              onReset={() => { setLayout({ sidebarWidth: null, sidebarCollapsed: false }); }}
              openTo={opensOnDrag ? openWidth : undefined}
              onDragStart={opensOnDrag ? () => { setLayout({ sidebarCollapsed: false }); } : undefined}
            />
          </>
        ) : null}
        <main className="flex min-w-0 flex-1 flex-col overflow-hidden" aria-label="Main content">
          {shellSettings ? <GuideOffer settings={shellSettings} /> : null}
          <ShellLayoutContext.Provider value={shellLayout}>{content}</ShellLayoutContext.Provider>
        </main>
      </div>
      <StatusBar />
      <AddDownloadDialog />
      <ChooseFilesDialog />
      <HostKeyPrompt />
      <SettingsDialog />
      <GuideTour />
      <TipHost />
      <TipsPage />
      <TipSpotlight />
    </div>
  );
}
