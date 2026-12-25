// Visual indicators for cache usage, resource right-sizing, and actionable
// optimization hints surfaced by the controller.

import type { CacheStatus, JobView, OptimizationHint, UsageSummary } from '../api/schemas';
import type { Tone } from '../lib/labels';
import { JobLink } from './bits';
import { Callout, Chip } from './ui';

const CACHE_BADGE: Record<string, { label: string; tone: Tone; title: string }> = {
  result_hit: {
    label: 'Cached',
    tone: 'ok',
    title: 'Reused an identical cached build result without re-running steps.',
  },
  shared_running: {
    label: 'Shared',
    tone: 'info',
    title: 'Joined an identical build that was already in flight.',
  },
  warm_cache: {
    label: 'Warm cache',
    tone: 'ok',
    title: 'Mounted an existing persistent workspace cache on the worker.',
  },
  cold_cache: {
    label: 'Cold cache',
    tone: 'info',
    title: 'Populating a declared persistent workspace cache for future runs.',
  },
  result_cacheable: {
    label: 'Cacheable',
    tone: 'info',
    title: 'Result caching is enabled for this job.',
  },
  uncached: {
    label: 'No cache',
    tone: 'warn',
    title: 'Running without a result cache key or declared workspace caches.',
  },
};

const HINT_TAG: Record<string, string> = {
  overreserved_memory: 'Over-reserved RAM',
  underreserved_memory: 'Under-reserved RAM',
  past_time_limit: 'Past time limit',
  overreserved_cpu: 'Over-reserved CPU',
  single_host_pin: 'Pinned host',
  ad_hoc_heavy_job: 'Ad-hoc heavy',
  project_queue_backlog: 'Queue backlog',
};

/** True when a job is running uncached or carries warning-level optimization advice. */
export function needsOptimization(job: JobView): boolean {
  return (
    job.cache_status === 'uncached' ||
    job.optimization_hints.some((hint) => hint.severity === 'warning')
  );
}

/** Compact visual badge showing whether a job used a cache and key optimization warnings. */
export function CacheBadge({
  status,
  hints = [],
  compact = false,
}: {
  status?: CacheStatus | null;
  hints?: OptimizationHint[];
  compact?: boolean;
}) {
  const badge = status ? (CACHE_BADGE[status] ?? { label: status, tone: 'neutral' as Tone, title: status }) : null;
  const extraWarnings = compact
    ? []
    : hints.filter((hint) => hint.severity === 'warning' && hint.code !== 'uncached_build');

  if (!badge && extraWarnings.length === 0) {
    return <span className="muted">—</span>;
  }

  return (
    <span className="chips">
      {badge ? (
        <Chip tone={badge.tone} title={badge.title}>
          {badge.label}
        </Chip>
      ) : null}
      {extraWarnings.slice(0, 1).map((hint) => (
        <Chip key={hint.code} tone="warn" title={`${hint.title}: ${hint.action ?? hint.message}`}>
          {HINT_TAG[hint.code] ?? hint.title}
        </Chip>
      ))}
      {extraWarnings.length > 1 ? (
        <Chip
          tone="neutral"
          title={extraWarnings
            .slice(1)
            .map((hint) => `${hint.title}: ${hint.action ?? hint.message}`)
            .join('\n')}
        >
          +{extraWarnings.length - 1}
        </Chip>
      ) : null}
    </span>
  );
}

/** Structured list of optimization hints with concrete action guidance and clickable related jobs. */
export function OptimizationCallout({
  hints,
  title = 'Optimization opportunities',
}: {
  hints: OptimizationHint[];
  title?: string;
}) {
  if (hints.length === 0) return null;
  const hasWarning = hints.some((hint) => hint.severity === 'warning');
  return (
    <Callout tone={hasWarning ? 'warn' : 'info'} title={title}>
      <ul className="opt-list">
        {hints.map((hint, idx) => (
          <li key={`${hint.code}-${idx}`} className="opt-item">
            <div className="opt-head">
              <Chip tone={hint.severity === 'warning' ? 'warn' : 'info'}>{hint.title}</Chip>
              <span>{hint.message}</span>
            </div>
            {hint.action ? <div className="opt-action">{hint.action}</div> : null}
            {hint.related_jobs.length > 0 ? (
              <div className="opt-related">
                <span className="muted">Older queued jobs:</span>
                {hint.related_jobs.map((jobId) => (
                  <JobLink key={jobId} id={jobId} />
                ))}
              </div>
            ) : null}
          </li>
        ))}
      </ul>
    </Callout>
  );
}

/** Mounted workspace caches reported by the worker attempt (warm hits vs cold primes). */
export function CacheMountSummary({ usage }: { usage?: UsageSummary | null }) {
  if (!usage) return null;
  const warm = usage.warm_caches ?? [];
  const cold = usage.cold_caches ?? [];
  if (warm.length === 0 && cold.length === 0) return null;
  return (
    <div className="cache-mounts" aria-label="Workspace caches">
      <span className="muted small">Workspace caches:</span>
      <span className="chips">
        {warm.map((name) => (
          <Chip key={`warm-${name}`} tone="ok" title="Reused warm cache slot on this worker">
            warm: {name}
          </Chip>
        ))}
        {cold.map((name) => (
          <Chip key={`cold-${name}`} tone="info" title="Populated fresh cache slot for future runs">
            cold: {name}
          </Chip>
        ))}
      </span>
    </div>
  );
}
