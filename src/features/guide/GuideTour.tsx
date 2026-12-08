import { useQueryClient } from '@tanstack/react-query';
import { useCallback } from 'react';
import { toast } from 'sonner';
import { Button } from '../../components/Button';
import type { ShellSettings } from '../../contract';
import { api } from '../../lib/api';
import { toApiError } from '../../lib/errors';
import { keys } from '../../lib/queries';
import { useUiStore } from '../../stores/ui';
import { TOUR_STEPS } from './guideLogic';
import { Spotlight } from './Spotlight';

/** Saves how the guide ended, the first time only: a replay from Help changes nothing. */
function useEndTour() {
  const qc = useQueryClient();
  const endTour = useUiStore((s) => s.endTour);
  return useCallback(
    (how: 'finished' | 'skipped') => {
      endTour();
      if (qc.getQueryData<ShellSettings>(keys.shellSettings)?.guide !== 'unseen') return;
      api.setGuideState(how).then(
        (settings) => { qc.setQueryData(keys.shellSettings, settings); },
        (e: unknown) => { toast.error(`The guide couldn’t be marked as seen: ${toApiError(e).message}`); },
      );
    },
    [qc, endTour],
  );
}

/**
 * The guide after Get started (#463, PO decision 2026-11-17: a spotlight on the real window): the window dims, the
 * step's control is lit, and a bubble beside it says what it does, with Skip the guide, Back and Next. The keyboard
 * stays in the bubble, Escape skips, and each step's title takes the focus, so it is read out.
 */
export function GuideTour() {
  const step = useUiStore((s) => s.tourStep);
  const setStep = useUiStore((s) => s.setTourStep);
  const end = useEndTour();
  const current = step === null ? null : TOUR_STEPS[step];
  if (step === null || !current) return null;
  const last = step === TOUR_STEPS.length - 1;
  return (
    <Spotlight
      target={current.target}
      title={current.title}
      text={current.text}
      onEscape={() => { end('skipped'); }}
      above={
        <p className="text-xs font-medium text-fg-subtle">
          Step {step + 1} of {TOUR_STEPS.length}
        </p>
      }
    >
      <Button variant="ghost" size="sm" onClick={() => { end('skipped'); }}>
        Skip the guide
      </Button>
      <span className="flex-1" />
      {step > 0 ? (
        <Button size="sm" onClick={() => { setStep(step - 1); }}>
          Back
        </Button>
      ) : null}
      <Button variant="primary" size="sm" onClick={() => { if (last) end('finished'); else setStep(step + 1); }}>
        {last ? 'Done' : 'Next'}
      </Button>
    </Spotlight>
  );
}

/**
 * The offer on the first view after Get started (#463, PO decision 2026-11-17: upgraders from 0.2.0 too, as a new
 * quick tour). It stays until the user answers: Show me around starts the guide, Skip saves that it was skipped.
 */
export function GuideOffer({ settings }: { settings: ShellSettings }) {
  const tourStep = useUiStore((s) => s.tourStep);
  const startTour = useUiStore((s) => s.startTour);
  const end = useEndTour();
  if (!settings.onboardingCompleted || settings.guide !== 'unseen' || tourStep !== null) return null;
  const title = settings.guideWelcome ? 'Welcome to Apollo Download Manager' : 'New: a quick tour of the window';
  const text = settings.guideWelcome
    ? 'Want a quick look around this window? It has 6 short steps, and you can stop at any time.'
    : 'See where everything is in 6 short steps, and stop at any time.';
  return (
    <section aria-labelledby="guide-offer-title" className="mx-1 mb-1 flex flex-wrap items-center gap-3 rounded-lg border border-accent/30 bg-accent-soft px-4 py-3">
      <div className="min-w-0 flex-1">
        <h2 id="guide-offer-title" className="text-sm font-semibold text-fg">
          {title}
        </h2>
        <p className="text-[13px] text-fg-muted">{text}</p>
      </div>
      <Button variant="ghost" onClick={() => { end('skipped'); }}>
        Skip
      </Button>
      <Button variant="primary" onClick={startTour}>
        Show me around
      </Button>
    </section>
  );
}
