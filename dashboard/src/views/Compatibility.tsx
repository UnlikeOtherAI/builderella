// Compatibility matrix: deterministic scheduler check showing every active or
// recent job against every enrolled machine, with the exact reason a machine
// cannot run a job (memory ceiling, missing capability, OS mismatch, machine
// pin, dedication) and one-click unpinning for pinned queued jobs.

import { useMemo } from 'react';
import { Link } from 'react-router';
import { useFleetCompatibility, useUnpinJob, useUnpinQueue, useWhoAmI } from '../api/hooks';
import type { CompatibilityCell, CompatibilityMachine, FleetCompatibility, JobCompatibility } from '../api/schemas';
import { JobLink } from '../components/bits';
import {
  Callout,
  Card,
  Chip,
  Empty,
  ErrorPanel,
  Loadable,
  PageHeader,
  StatusBadge,
} from '../components/ui';
import { formatBytes, formatCpu } from '../lib/format';
import { formatDedicationRule } from '../lib/policy';
import { phaseStatus } from '../lib/status';

function shortBlocker(cell: CompatibilityCell): { label: string; tone: 'bad' | 'warn' | 'neutral' } {
  const b = cell.blocker;
  if (!b) return { label: 'Eligible', tone: 'neutral' };
  if (!b.permanent) {
    if (b.code === 'machine_unreachable' || b.code === 'stale_telemetry') {
      return { label: 'Offline', tone: 'warn' };
    }
    if (b.code === 'memory_pressure') return { label: 'Pressure', tone: 'warn' };
    if (b.code === 'waiting_for_capacity' || b.code === 'machine_concurrency_limit') {
      return { label: 'Busy', tone: 'warn' };
    }
    return { label: 'Temp', tone: 'warn' };
  }
  switch (b.code) {
    case 'machine_too_small':
      return { label: 'Too small', tone: 'bad' };
    case 'missing_capability':
      return { label: 'Missing tool', tone: 'bad' };
    case 'wrong_platform':
      return { label: 'Wrong OS', tone: 'neutral' };
    case 'placement_constraint':
      if (b.message.includes('dedicated to')) return { label: 'Dedicated', tone: 'neutral' };
      return { label: 'Pinned', tone: 'warn' };
    case 'builds_disabled':
      return { label: 'Disabled', tone: 'neutral' };
    case 'project_not_allowed':
      return { label: 'Project blocked', tone: 'bad' };
    case 'source_lan_only':
      return { label: 'LAN only', tone: 'neutral' };
    default:
      return { label: b.code, tone: 'bad' };
  }
}

function summarizeMachine(
  machine: CompatibilityMachine,
  jobs: JobCompatibility[],
  cellsByJob: Map<string, Map<string, CompatibilityCell>>,
) {
  let eligible = 0;
  let tempBlocked = 0;
  const reasons = new Map<string, number>();
  for (const job of jobs) {
    const cell = cellsByJob.get(job.job_id)?.get(machine.id);
    if (!cell) continue;
    if (cell.eligible_now || job.running_on === machine.name) {
      eligible += 1;
      continue;
    }
    const b = cell.blocker;
    if (!b) {
      eligible += 1;
      continue;
    }
    if (!b.permanent) {
      tempBlocked += 1;
      continue;
    }
    let key: string;
    if (b.code === 'machine_too_small') {
      key = `too small (${formatBytes(machine.managed_ceiling.memory_bytes)} / ${formatCpu(machine.managed_ceiling.cpu_milli)})`;
    } else if (b.code === 'placement_constraint' && b.message.includes('dedicated to')) {
      key = 'dedicated';
    } else if (b.code === 'placement_constraint') {
      key = 'pinned elsewhere';
    } else if (b.code === 'missing_capability') {
      key = b.message;
    } else if (b.code === 'wrong_platform') {
      key = 'wrong OS/arch';
    } else {
      key = b.code;
    }
    reasons.set(key, (reasons.get(key) ?? 0) + 1);
  }
  const top = [...reasons.entries()]
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([label, count]) => `${count}× ${label}`);
  return { eligible, tempBlocked, top };
}

export function CompatibilityView() {
  const query = useFleetCompatibility();
  const who = useWhoAmI();
  const unpinAll = useUnpinQueue();
  const unpinOne = useUnpinJob();
  const isAdmin = who.data?.role === 'admin';

  const pinnedQueuedCount =
    query.data?.jobs.filter((j) => j.phase === 'queued' && j.placement.type === 'machine').length ?? 0;

  return (
    <>
      <PageHeader
        title="Compatibility"
        description="Deterministic placement check: why each machine can or cannot run active and recent jobs."
        actions={
          isAdmin && pinnedQueuedCount > 0 ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={unpinAll.isPending}
              onClick={() => unpinAll.mutate()}
            >
              {unpinAll.isPending ? 'Unpinning…' : `Unpin all queued (${pinnedQueuedCount})`}
            </button>
          ) : null
        }
      />

      {unpinAll.isSuccess ? (
        <Callout tone="ok">
          Unpinned {unpinAll.data.unpinned.length} queued job(s). The scheduler will now distribute them across
          compatible machines.
        </Callout>
      ) : null}
      {unpinAll.error ? <ErrorPanel error={unpinAll.error} /> : null}
      {unpinOne.error ? <ErrorPanel error={unpinOne.error} /> : null}

      <Loadable query={query} what="fleet compatibility" lines={8}>
        {(data) => (
          <CompatibilityBody
            data={data}
            canUnpin={who.data?.role === 'admin' || who.data?.role === 'developer'}
            unpinning={unpinOne.isPending}
            onUnpin={(id) => unpinOne.mutate(id)}
          />
        )}
      </Loadable>
    </>
  );
}

function CompatibilityBody({
  data,
  canUnpin,
  unpinning,
  onUnpin,
}: {
  data: FleetCompatibility;
  canUnpin: boolean;
  unpinning: boolean;
  onUnpin: (id: string) => void;
}) {
  const { cellsByJob, summaries } = useMemo(() => {
    const byJob = new Map<string, Map<string, CompatibilityCell>>();
    for (const job of data.jobs) {
      byJob.set(job.job_id, new Map(job.cells.map((c) => [c.machine_id, c])));
    }
    const byMachine = new Map<string, ReturnType<typeof summarizeMachine>>();
    for (const machine of data.machines) {
      byMachine.set(machine.id, summarizeMachine(machine, data.jobs, byJob));
    }
    return { cellsByJob: byJob, summaries: byMachine };
  }, [data.jobs, data.machines]);

  if (data.machines.length === 0) {
    return (
      <Card>
        <Empty title="No machines enrolled" icon="machines">
          Enroll a machine to see placement compatibility.
        </Empty>
      </Card>
    );
  }

  return (
    <>
      <Card
        title="By machine"
        description="How many of the active and recent jobs each machine can take, and what permanently excludes it from the rest."
        flush
      >
        <div className="table-wrap">
          <table className="table table-stack">
            <thead>
              <tr>
                <th scope="col">Machine</th>
                <th scope="col">Platform</th>
                <th scope="col">Ceiling</th>
                <th scope="col">Dedicated to</th>
                <th scope="col">Can run</th>
                <th scope="col">Why excluded from others</th>
              </tr>
            </thead>
            <tbody>
              {data.machines.map((m) => {
                const summary = summaries.get(m.id)!;
                return (
                  <tr key={m.id}>
                    <th scope="row" data-label="Machine">
                      <Link to={`/machines/${m.id}`}>{m.name}</Link>
                      {!m.connected ? (
                        <>
                          {' '}
                          <Chip tone="warn">Offline</Chip>
                        </>
                      ) : null}
                    </th>
                    <td data-label="Platform">
                      {m.platform.os}-{m.platform.arch}
                    </td>
                    <td data-label="Ceiling">
                      {formatCpu(m.managed_ceiling.cpu_milli)}, {formatBytes(m.managed_ceiling.memory_bytes)}
                    </td>
                    <td data-label="Dedicated to">
                      {m.dedicated_to.length > 0 ? m.dedicated_to.map(formatDedicationRule).join(', ') : 'general'}
                    </td>
                    <td data-label="Can run">
                      {summary.eligible} / {data.jobs.length}
                      {summary.tempBlocked > 0 ? (
                        <span className="muted"> (+{summary.tempBlocked} temp)</span>
                      ) : null}
                    </td>
                    <td data-label="Why excluded">
                      {summary.top.length > 0 ? summary.top.join(' · ') : <span className="muted">nothing</span>}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      <Card
        title="Jobs × machines"
        description="Every active and recent job evaluated against every machine by the scheduler. Hover a chip for the full reason."
        flush
      >
        {data.jobs.length === 0 ? (
          <Empty title="No jobs yet" icon="jobs">
            Submit a job to see which machines can run it.
          </Empty>
        ) : (
          <div className="table-wrap">
            <table className="table">
              <thead>
                <tr>
                  <th scope="col">Job</th>
                  <th scope="col">Needs</th>
                  <th scope="col">Placement</th>
                  {data.machines.map((m) => (
                    <th key={m.id} scope="col">
                      <Link to={`/machines/${m.id}`}>{m.name}</Link>
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {data.jobs.map((job) => {
                  const pinned = job.placement.type === 'machine';
                  const byMachine = cellsByJob.get(job.job_id);
                  return (
                    <tr key={job.job_id}>
                      <td>
                        <div>
                          <JobLink id={job.job_id} recipe={job.recipe} />
                        </div>
                        <div className="muted">
                          {job.project} · <StatusBadge status={phaseStatus(job.phase)} />
                        </div>
                      </td>
                      <td>
                        {formatCpu(job.peak.cpu_milli)}, {formatBytes(job.peak.memory_bytes)}
                      </td>
                      <td>
                        {pinned ? (
                          <div>
                            <Chip tone="warn">
                              pinned: {(job.placement as { type: 'machine'; machine: string }).machine}
                            </Chip>
                            {canUnpin && job.phase === 'queued' ? (
                              <div style={{ marginTop: 4 }}>
                                <button
                                  type="button"
                                  className="btn btn-small"
                                  disabled={unpinning}
                                  onClick={() => onUnpin(job.job_id)}
                                >
                                  Unpin
                                </button>
                              </div>
                            ) : null}
                          </div>
                        ) : job.placement.type === 'require' ? (
                          <span>require platform</span>
                        ) : job.placement.type === 'pool' ? (
                          <span>pool {(job.placement as { type: 'pool'; pool: string }).pool}</span>
                        ) : (
                          <span className="muted">any</span>
                        )}
                      </td>
                      {data.machines.map((m) => {
                        const cell = byMachine?.get(m.id);
                        if (job.running_on === m.name) {
                          return (
                            <td key={m.id}>
                              <Chip tone="ok">Running</Chip>
                            </td>
                          );
                        }
                        if (!cell) {
                          return (
                            <td key={m.id}>
                              <span className="muted">—</span>
                            </td>
                          );
                        }
                        if (cell.eligible_now) {
                          return (
                            <td key={m.id}>
                              <Chip tone="ok">Eligible</Chip>
                            </td>
                          );
                        }
                        const badge = shortBlocker(cell);
                        return (
                          <td key={m.id} title={cell.blocker?.message}>
                            <Chip tone={badge.tone} title={cell.blocker?.message}>
                              {badge.label}
                            </Chip>
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
    </>
  );
}
