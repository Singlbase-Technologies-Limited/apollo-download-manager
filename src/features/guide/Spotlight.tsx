import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { placeBubble, type Box } from './guideLogic';

/** The control to light, by its `data-tour` mark; `null` when it isn't on screen. */
function boxOf(target: string): Box | null {
  const el = document.querySelector(`[data-tour="${target}"]`);
  if (!el) return null;
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0 ? { left: r.left, top: r.top, width: r.width, height: r.height } : null;
}

const sameBox = (a: Box | null, b: Box | null) => a === b || (a !== null && b !== null && a.left === b.left && a.top === b.top && a.width === b.width && a.height === b.height);

/**
 * A spotlight on the real window (#463): the window dims, one control is lit, and a bubble beside it says what it
 * does. The guide after Get started steps through several; a "Show me" tip lights one (#546). The keyboard stays in
 * the bubble, Escape leaves, and the title takes the focus, so it is read out.
 */
export function Spotlight({ target, title, text, above, onEscape, children }: { target: string; title: string; text: string; above?: ReactNode; onEscape: () => void; children: ReactNode }) {
  const bubbleRef = useRef<HTMLDivElement>(null);
  const titleRef = useRef<HTMLHeadingElement>(null);
  const [box, setBox] = useState<Box | null>(null);
  const [place, setPlace] = useState<{ left: number; top: number } | null>(null);

  // The control can move as the window lays itself out (the sidebar shown for the guide, a resized window): measured
  // after each change, never on every frame.
  const measure = useCallback(() => {
    const next = boxOf(target);
    setBox((prev) => (sameBox(prev, next) ? prev : next));
    const b = bubbleRef.current?.getBoundingClientRect();
    setPlace(placeBubble(next, { width: b?.width || 320, height: b?.height || 180 }, { width: window.innerWidth, height: window.innerHeight }));
  }, [target]);

  useLayoutEffect(() => {
    titleRef.current?.focus();
    // In the next frame, once the bubble is drawn; once more after the sidebar has slid in for the guide.
    const frame = window.requestAnimationFrame(measure);
    const timer = window.setTimeout(measure, 250);
    return () => {
      window.cancelAnimationFrame(frame);
      window.clearTimeout(timer);
    };
  }, [measure, title]);

  useEffect(() => {
    window.addEventListener('resize', measure);
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(measure);
    observer?.observe(document.body);
    return () => {
      window.removeEventListener('resize', measure);
      observer?.disconnect();
    };
  }, [measure]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onEscape();
      return;
    }
    if (e.key !== 'Tab') return;
    const items = [...(bubbleRef.current?.querySelectorAll<HTMLElement>('button, [tabindex="-1"]') ?? [])];
    const first = items[0];
    const lastItem = items[items.length - 1];
    if (!first || !lastItem) return;
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      lastItem.focus();
    } else if (!e.shiftKey && document.activeElement === lastItem) {
      e.preventDefault();
      first.focus();
    }
  };

  return createPortal(
    <div className="fixed inset-0 z-[60]" data-testid="guide-tour">
      {/* The dim layer, with the lit control cut out of it; it takes the clicks, so the window waits for the bubble. */}
      {box ? (
        <div
          aria-hidden
          data-spotlight="light"
          className="pointer-events-none fixed rounded-lg transition-all motion-reduce:transition-none"
          // The accent ring and the dim layer are one box-shadow: a `ring-*` class is a box-shadow too, and the dim
          // layer's replaced it, so the lit control had no outline.
          style={{ left: box.left - 4, top: box.top - 4, width: box.width + 8, height: box.height + 8, boxShadow: '0 0 0 2px var(--accent), 0 0 0 9999px var(--tour-dim)' }}
        />
      ) : (
        <div aria-hidden className="fixed inset-0 bg-[var(--tour-dim)]" />
      )}
      <div
        ref={bubbleRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="guide-step-title"
        aria-describedby="guide-step-text"
        onKeyDown={onKeyDown}
        className="fixed flex w-80 max-w-[calc(100vw-1rem)] flex-col gap-2 rounded-xl border border-border bg-surface p-4 shadow-panel"
        style={place ? { left: place.left, top: place.top } : { left: '50%', top: '50%', transform: 'translate(-50%, -50%)' }}
      >
        {above}
        <h2 id="guide-step-title" ref={titleRef} tabIndex={-1} className="text-base font-semibold text-fg outline-none">
          {title}
        </h2>
        <p id="guide-step-text" className="text-[13px] leading-relaxed text-fg-muted">
          {text}
        </p>
        <div className="mt-1 flex items-center gap-2">{children}</div>
      </div>
    </div>,
    document.body,
  );
}
