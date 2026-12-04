/** Backend tahmininin olaylar arasındaki saf saat hesabı. */
import { dateLocale, fromTurkish, t } from './i18n';

export type JobProgress = {
  percent: number; remaining_secs: number | null; label: string; phase_name: string;
  tone: string; live: boolean; slot_active: boolean; done_secs: number; phase_median_secs: number;
  future_secs: number; timeout_secs: number | null; estimated_at: string;
  queue_position: number | null; estimated_start_at: string | null;
};

export function progressAt(progress: JobProgress, phaseStartedAt: string | null | undefined, now = Date.now()): JobProgress {
  if (!progress.live) return progress;
  const start = Date.parse(phaseStartedAt ?? progress.estimated_at);
  const elapsed = Number.isFinite(start) ? Math.max(0, Math.floor((now - start) / 1000)) : 0;
  const current = Math.max(progress.phase_median_secs - elapsed, Math.ceil(progress.phase_median_secs / 10));
  const remaining = current + progress.future_secs;
  const done = progress.done_secs + elapsed;
  return { ...progress,
    percent: Math.max(1, Math.min(99, Math.floor(100 * done / (done + remaining)))),
    remaining_secs: remaining,
    label: progress.timeout_secs !== null && elapsed > progress.timeout_secs
      ? t('progress.timeExceeded') : t('progress.minutesLeft', { n: Math.max(1, Math.ceil(remaining / 60)) }),
  };
}

/** Slotu tutan iş uzarsa kuyruk başlangıcı da ileri kayar. Normal geri sayımda saat sabit kalır. */
export function queuedProgressAt(progress: JobProgress, blocker: JobProgress | undefined,
  blockerStartedAt: string | null | undefined, now = Date.now()): JobProgress {
  if (!blocker?.live || !progress.queue_position || !progress.estimated_start_at) return progress;
  const live = progressAt(blocker, blockerStartedAt, now);
  const elapsed = Math.max(0, Math.floor((now - Date.parse(blocker.estimated_at)) / 1000));
  const delay = elapsed + (live.remaining_secs ?? 0) - (blocker.remaining_secs ?? 0);
  const start = Date.parse(progress.estimated_start_at) + delay * 1000;
  if (!Number.isFinite(start)) return progress;
  const when = new Date(start).toLocaleTimeString(dateLocale(), { hour: '2-digit', minute: '2-digit' });
  return { ...progress, label: t('progress.queuedAt', { n: progress.queue_position, when }) };
}

function clock(iso: string | null | undefined): string | null {
  const at = Date.parse(iso ?? '');
  return Number.isFinite(at) ? new Date(at).toLocaleTimeString(dateLocale(), { hour: '2-digit', minute: '2-digit' }) : null;
}

/** Rust'un Türkçe ürettiği aşama adı ve durağan etiketi güncel dile çevirir. Canlı etiketi progressAt yeniden kurar. */
export function localizeProgress(progress: JobProgress, status: string, retryAt?: string | null): JobProgress {
  const phase_name = fromTurkish(progress.phase_name, 'phase.');
  if (progress.live) return { ...progress, phase_name, label: progress.label === 'süre aşıldı' ? t('progress.serverTimeExceeded') : progress.label };
  let label = progress.label;
  const queuedAt = clock(progress.estimated_start_at);
  if (status === 'queued' && progress.queue_position && queuedAt) label = t('progress.queuedAtServer', { n: progress.queue_position, when: queuedAt });
  else if (status === 'awaiting_approval') label = t('progress.awaitingApproval');
  else if (status === 'done' || status === 'mr_open') label = t('progress.done');
  else if (status === 'queued') label = t('progress.queued');
  else if (status === 'waiting_limit') { const when = clock(retryAt); label = when ? t('progress.limitAt', { when }) : t('progress.limit'); }
  else if (status === 'base_broken') label = t('progress.baseWait');
  else if (status === 'closed') label = t('progress.closed');
  else label = t('progress.stopped');
  return { ...progress, phase_name, label };
}
