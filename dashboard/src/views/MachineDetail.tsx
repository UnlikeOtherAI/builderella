// One machine in full: whether it takes jobs and why not, its load split into
// its parts, what runs on it, its health, its policy and its hardware.

import { useState, type FormEvent } from 'react';
import { Link, useParams } from 'react-router';
import {
  useCreateReservation,
  useFleet,
  useNow,
  useReleaseReservation,
  useRenewReservation,
  useWhoAmI,
} from '../api/hooks';
import type { CreateReservationRequest, MachineView, WhoAmI } from '../api/schemas';
import { JobLink, Platform } from '../components/bits';
import { Icon } from '../components/icons';
import { LoadBreakdown } from '../components/LoadBar';
import {
  Callout,
  Card,
  Chip,
  Empty,
  ErrorPanel,
  Fact,
  Facts,
  Field,
  FlagSummary,
  Help,
  Ident,
  Loadable,
  NumberField,
  PageHeader,
  StatusBadge,
} from '../components/ui';
import { machineCapacity } from '../lib/capacity';
import {
  formatBytes,
  formatCpu,
  formatDuration,
  formatResources,
  formatTimestamp,
  isUnlimited,
} from '../lib/format';
import {
  formatReservationShare,
  lastSeenText,
  lifecycleLabel,
  notAdmittingReasons,
  osLabel,
  powerText,
  profileDetail,
  profileLabel,
} from '../lib/labels';
import { formatCountdown } from '../lib/lease';
import { diskFloorBytes, formatDedicationRule } from '../lib/policy';
import { baselineReserveText, effectiveRemainingCapacity } from '../lib/reservations';
import { machineFlags, machineStatus, phaseStatus } from '../lib/status';

const GIB = 1024 ** 3;

/** Telemetry older than this is no longer fresh (`TELEMETRY_STALE_AFTER` in bella-core). */
const STALE_AFTER_MS = 15_000;

export function MachineDetailView() {
  const { id = '' } = useParams();
  const fleet = useFleet();
  return (
    <>
      <nav className="crumb" aria-label="Breadcrumb">
        <Link to="/machines">Machines</Link>
        <Icon name="chevronRight" size={14} />
      </nav>
      <Loadable query={fleet} what="the machine" lines={8}>
        {(data) => {
          const machine = data.machines.find((m) => m.id === id || m.name === id);
          if (!machine) {
            return (
              <Card>
                <Empty title="No such machine" icon="machines" action={<Link to="/machines">All machines</Link>}>
                  The fleet has no machine <code>{id}</code>. It may have been removed.
                </Empty>
              </Card>
            );
          }
          return <MachineBody machine={machine} />;
        }}
      </Loadable>
    </>
  );
}

function MachineBody({ machine }: { machine: MachineView }) {
  const now = useNow(machine.connected ? 5000 : 15_000);
  const who = useWhoAmI();
  const status = machineStatus(machine);
  const reasons = notAdmittingReasons(machine);
  return (
    <>
      <PageHeader
        title={machine.name}
        actions={
          who.data?.role === 'admin' ? (
            <Link to={`/settings?machine=${machine.id}`} className="btn">
              <Icon name="settings" size={16} /> Edit policy
            </Link>
          ) : null
        }
      >
        <StatusBadge status={status} />
        {status.precise !== status.label ? <span className="muted">{status.precise}</span> : null}
        <span className="meta-sep" aria-hidden="true" />
        <Platform machine={machine} />
        <span className="meta-sep" aria-hidden="true" />
        <span>{profileLabel(machine.policy.profile)}</span>
        <span className="meta-sep" aria-hidden="true" />
        <span className="muted">{lastSeenText(machine, now)}</span>
        <FlagSummary flags={machineFlags(machine, status)} max={4} />
      </PageHeader>

      {reasons.length === 0 ? (
        <Callout tone="ok" title="Taking new jobs" />
      ) : (
        <Callout tone={status.tone === 'bad' ? 'bad' : 'warn'} title="Not taking new jobs">
          <ul className="plain-list">
            {reasons.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
        </Callout>
      )}

      <LoadCard machine={machine} now={now} />
      <ExternalReservationsCard machine={machine} now={now} who={who.data} />
      <RunningCard machine={machine} />
      <div className="grid-2">
        <HealthCard machine={machine} now={now} />
        <PolicyCard machine={machine} />
      </div>
      <HardwareCard machine={machine} />
    </>
  );
}

function LoadCard({ machine, now }: { machine: MachineView; now: number }) {
  const capacity = machineCapacity(machine);
  const telemetry = machine.telemetry ?? null;
  const levels = [machine.enforcement.cpu, machine.enforcement.memory];
  // Anything that is neither a kernel limit nor a bounded guest is treated
  // as policy only, including a level this dashboard does not know.
  const policyOnly = levels.some((level) => level !== 'hard' && level !== 'bounded_guest');
  const guest = !policyOnly && levels.includes('bounded_guest');
  const budget = machine.effective_budget ?? null;
  const sampleAge = telemetry ? Math.max(now - telemetry.sampled_at, 0) : null;
  return (
    <Card
      title="Load"
      description="What the machine's CPU and memory are doing. Jobs only ever get the part not protected for the owner."
    >
      {policyOnly ? (
        <p className="note note-warn">
          Limits here are advisory: jobs are kept within their share by policy, not by the operating system.{' '}
          <Help label="What advisory limits mean">
            The worker keeps jobs within their share by scheduling priority and by reacting to pressure. The
            operating system does not enforce a hard cap, so a job can briefly use more before the worker reacts.
          </Help>
        </p>
      ) : null}
      {guest ? (
        <p className="note note-warn">
          The worker runs inside a guest. Its limits hold inside the guest; what the host itself uses is outside
          them.
        </p>
      ) : null}
      {sampleAge !== null && sampleAge > STALE_AFTER_MS ? (
        <p className="note note-warn">
          These are the last measurements received, {formatDuration(sampleAge)} ago. Use may have changed since.
        </p>
      ) : null}
      {machine.adaptive && machine.adaptive.cpu_scale_bps < 10_000 ? (
        <p className="note note-warn">
          Adaptive load cap at {Math.floor(machine.adaptive.cpu_scale_bps / 100)}% (rolling live CPU{' '}
          {machine.adaptive.avg_cpu_percent}%, {machine.adaptive.clean_runs} clean run
          {machine.adaptive.clean_runs === 1 ? '' : 's'} toward next recovery step
          {machine.adaptive.last_distress_reason ? `; last distress: ${machine.adaptive.last_distress_reason}` : ''}).
        </p>
      ) : null}
      <div className="grid-2 grid-tight">
        <LoadBreakdown
          label="CPU"
          capacity={capacity.cpu}
          format={formatCpu}
          enforcement={machine.enforcement.cpu}
          verified={machine.enforcement.verified}
        />
        <LoadBreakdown
          label="Memory"
          capacity={capacity.memory}
          format={formatBytes}
          enforcement={machine.enforcement.memory}
          verified={machine.enforcement.verified}
        />
      </div>
      <Facts columns>
        <Fact
          label={
            <>
              Jobs may use at most{' '}
              <Help label="What the managed ceiling is">
                The managed ceiling: everything the machine has, minus the share protected for its owner, and
                capped by its policy.
              </Help>
            </>
          }
        >
          {formatCpu(machine.managed_ceiling.cpu_milli)}, {formatBytes(machine.managed_ceiling.memory_bytes)}
          {isUnlimited(machine.managed_ceiling.disk_bytes) ? '' : `, ${formatBytes(machine.managed_ceiling.disk_bytes)} disk`}
        </Fact>
        <Fact label="Granted right now">
          {budget ? `${formatCpu(budget.cpu_milli)}, ${formatBytes(budget.memory_bytes)}` : 'not reported'}
        </Fact>
        <Fact label="Reserved by jobs">{formatResources(machine.reserved)}</Fact>
        {machine.external_exclusive ||
        (machine.external_reserved &&
          (machine.external_reserved.cpu_milli > 0 ||
            machine.external_reserved.memory_bytes > 0 ||
            machine.external_reserved.disk_bytes > 0)) ? (
          <Fact label="Reserved externally">
            {machine.external_exclusive
              ? 'Whole machine'
              : formatResources(machine.external_reserved!)}
          </Fact>
        ) : null}
        <Fact label="Measured">
          {telemetry && sampleAge !== null
            ? `${formatDuration(sampleAge)} ago, quality ${telemetry.quality}`
            : 'no measurements received'}
        </Fact>
      </Facts>
      <details className="disclosure">
        <summary>Enforcement details from the worker's self-test</summary>
        <Facts columns>
          <Fact label="CPU">{machine.enforcement.cpu}</Fact>
          <Fact label="Memory">{machine.enforcement.memory}</Fact>
          <Fact label="Process tree">{machine.enforcement.process_tree}</Fact>
          <Fact label="Process count">{machine.enforcement.process_count}</Fact>
          <Fact label="Disk">{machine.enforcement.disk}</Fact>
          <Fact label="Self-tested">{machine.enforcement.verified ? 'yes' : 'no'}</Fact>
        </Facts>
        {machine.enforcement.notes.length > 0 ? (
          <ul className="plain-list">
            {machine.enforcement.notes.map((note) => (
              <li key={note}>{note}</li>
            ))}
          </ul>
        ) : null}
      </details>
    </Card>
  );
}

type ReservationMode = 'percent' | 'whole' | 'resources';

const DURATION_CHOICES: { value: string; label: string; secs: number | null }[] = [
  { value: '1800', label: '30 minutes', secs: 1800 },
  { value: '3600', label: '1 hour', secs: 3600 },
  { value: '7200', label: '2 hours', secs: 7200 },
  { value: '14400', label: '4 hours', secs: 14400 },
  { value: '28800', label: '8 hours', secs: 28800 },
  { value: '86400', label: '24 hours', secs: 86400 },
];

function ExternalReservationsCard({
  machine,
  now,
  who,
}: {
  machine: MachineView;
  now: number;
  who: WhoAmI | undefined;
}) {
  const create = useCreateReservation(machine.id);
  const renew = useRenewReservation();
  const release = useReleaseReservation();
  const [showForm, setShowForm] = useState(false);
  const [mode, setMode] = useState<ReservationMode>('percent');
  const [cpuPercent, setCpuPercent] = useState<number | null>(50);
  const [memoryPercent, setMemoryPercent] = useState<number | null>(50);
  const [cpus, setCpus] = useState<number | null>(4);
  const [memoryGib, setMemoryGib] = useState<number | null>(16);
  const [diskGib, setDiskGib] = useState<number | null>(null);
  const [duration, setDuration] = useState<string>('7200');
  const [reason, setReason] = useState('');

  const canReserve = who?.role === 'developer' || who?.role === 'admin';
  const isAdmin = who?.role === 'admin';
  const retired = machine.lifecycle === 'retired' || machine.lifecycle === 'revoked';
  const hw = machine.inventory.hardware;

  const buildRequest = (): CreateReservationRequest | string => {
    const diskBytes = diskGib !== null && diskGib > 0 ? Math.round(diskGib * GIB) : 0;
    let share: CreateReservationRequest['share'];
    if (mode === 'whole') {
      share = { kind: 'whole' };
    } else if (mode === 'percent') {
      const cpu = cpuPercent ?? 0;
      const mem = memoryPercent ?? 0;
      if (!Number.isInteger(cpu) || cpu < 0 || cpu > 100) {
        return 'CPU percentage must be a whole number from 0 to 100.';
      }
      if (!Number.isInteger(mem) || mem < 0 || mem > 100) {
        return 'Memory percentage must be a whole number from 0 to 100.';
      }
      if (cpu === 0 && mem === 0 && diskBytes === 0) {
        return 'Reserve at least one of CPU %, memory %, or disk.';
      }
      share = { kind: 'percent', cpu_percent: cpu, memory_percent: mem, disk_bytes: diskBytes };
    } else {
      const cpuMilli = Math.round((cpus ?? 0) * 1000);
      const memBytes = Math.round((memoryGib ?? 0) * GIB);
      if (cpuMilli < 0 || memBytes < 0 || diskBytes < 0) {
        return 'Resource values must be zero or more.';
      }
      if (cpuMilli === 0 && memBytes === 0 && diskBytes === 0) {
        return 'Reserve at least one of CPU, memory, or disk.';
      }
      share = { kind: 'resources', cpu_milli: cpuMilli, memory_bytes: memBytes, disk_bytes: diskBytes };
    }
    const indefinite = duration === 'indefinite';
    const durationSecs = indefinite ? undefined : Number(duration);
    return {
      share,
      ...(indefinite ? { indefinite: true } : { duration_secs: durationSecs }),
      ...(reason.trim() ? { reason: reason.trim() } : {}),
    };
  };

  const requestOrError = buildRequest();
  const preview = (() => {
    if (typeof requestOrError === 'string') return null;
    const { share } = requestOrError;
    if (share.kind === 'whole') {
      return {
        exclusive: true,
        cpu: hw.logical_cpus * 1000,
        mem: hw.memory_bytes,
      };
    }
    if (share.kind === 'percent') {
      return {
        exclusive: share.cpu_percent >= 100 && share.memory_percent >= 100,
        cpu: Math.floor((hw.logical_cpus * 1000 * share.cpu_percent) / 100),
        mem: Math.floor(hw.memory_bytes / 100) * share.memory_percent,
      };
    }
    return {
      exclusive: false,
      cpu: share.cpu_milli,
      mem: share.memory_bytes,
    };
  })();

  const existingCpu = machine.external_reserved?.cpu_milli ?? 0;
  const existingMem = machine.external_reserved?.memory_bytes ?? 0;
  const remainingCpu = preview
    ? preview.exclusive || machine.external_exclusive
      ? 0
      : Math.max(machine.managed_ceiling.cpu_milli - existingCpu - preview.cpu, 0)
    : null;
  const remainingMem = preview
    ? preview.exclusive || machine.external_exclusive
      ? 0
      : Math.max(machine.managed_ceiling.memory_bytes - existingMem - preview.mem, 0)
    : null;

  const remaining = effectiveRemainingCapacity(machine);
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (typeof requestOrError === 'string') return;
    create.mutate(requestOrError, {
      onSuccess: () => {
        setReason('');
        setShowForm(false);
      },
    });
  };

  return (
    <Card
      title="External reservations"
      description="Capacity withheld from Builderella for workloads running outside the fleet (local dev, containers, fuzzing, DeepTest)."
      actions={
        canReserve && !retired ? (
          <button
            type="button"
            className={showForm ? 'btn btn-small' : 'btn btn-small btn-primary'}
            onClick={() => {
              create.reset();
              setShowForm((open) => !open);
            }}
          >
            {showForm ? 'Close' : 'Reserve capacity'}
          </button>
        ) : null
      }
    >
      {showForm ? (
        <form onSubmit={submit} className="form" style={{ marginBottom: machine.external_reservations.length > 0 ? '16px' : 0 }}>
          <fieldset disabled={create.isPending}>
            <legend className="sr-only">Reserve capacity on {machine.name} for external work</legend>
            <div className="actions actions-start" role="group" aria-label="Reservation mode">
              <button
                type="button"
                className={mode === 'percent' ? 'btn btn-small btn-primary' : 'btn btn-small'}
                onClick={() => setMode('percent')}
              >
                Percentage share
              </button>
              <button
                type="button"
                className={mode === 'whole' ? 'btn btn-small btn-primary' : 'btn btn-small'}
                onClick={() => setMode('whole')}
              >
                Whole machine
              </button>
              <button
                type="button"
                className={mode === 'resources' ? 'btn btn-small btn-primary' : 'btn btn-small'}
                onClick={() => setMode('resources')}
              >
                Exact CPU / RAM
              </button>
            </div>

            {mode === 'percent' ? (
              <>
                <div className="actions actions-start" aria-label="Quick percentage presets">
                  {[25, 50, 75].map((pct) => (
                    <button
                      key={pct}
                      type="button"
                      className="btn btn-small"
                      onClick={() => {
                        setCpuPercent(pct);
                        setMemoryPercent(pct);
                      }}
                    >
                      {pct}%
                    </button>
                  ))}
                </div>
                <div className="form-grid">
                  <NumberField
                    label="CPU share"
                    unit="%"
                    min={0}
                    max={100}
                    value={cpuPercent}
                    onChange={setCpuPercent}
                  />
                  <NumberField
                    label="Memory share"
                    unit="%"
                    min={0}
                    max={100}
                    value={memoryPercent}
                    onChange={setMemoryPercent}
                  />
                  <NumberField
                    label="Scratch disk (optional)"
                    unit="GiB"
                    min={0}
                    placeholder="0"
                    value={diskGib}
                    onChange={setDiskGib}
                  />
                </div>
              </>
            ) : null}

            {mode === 'resources' ? (
              <div className="form-grid">
                <NumberField
                  label="CPUs"
                  min={0}
                  step={0.5}
                  value={cpus}
                  onChange={setCpus}
                />
                <NumberField
                  label="Memory"
                  unit="GiB"
                  min={0}
                  step={1}
                  value={memoryGib}
                  onChange={setMemoryGib}
                />
                <NumberField
                  label="Scratch disk (optional)"
                  unit="GiB"
                  min={0}
                  placeholder="0"
                  value={diskGib}
                  onChange={setDiskGib}
                />
              </div>
            ) : null}

            {mode === 'whole' ? (
              <p className="note note-warn">
                Withholds all of {machine.name} from new Builderella jobs until released or expired. Any job already
                running finishes normally.
              </p>
            ) : null}

            <div className="form-grid">
              <Field label="Duration">
                {(id) => (
                  <select id={id} value={duration} onChange={(event) => setDuration(event.target.value)}>
                    {DURATION_CHOICES.map((choice) => (
                      <option key={choice.value} value={choice.value}>
                        {choice.label}
                      </option>
                    ))}
                    {isAdmin ? <option value="indefinite">Indefinite (until released)</option> : null}
                  </select>
                )}
              </Field>
              <Field label="Reason" hint="Shown in fleet status and queue explanations.">
                {(id, hintId) => (
                  <input
                    id={id}
                    aria-describedby={hintId}
                    value={reason}
                    placeholder="e.g. DeepTest2 session, local dev, fuzzing"
                    onChange={(event) => setReason(event.target.value)}
                    autoComplete="off"
                  />
                )}
              </Field>
            </div>

            {preview && remainingCpu !== null && remainingMem !== null ? (
              <div className="ceiling" aria-live="polite">
                <p>
                  Withholding{' '}
                  <strong>
                    {preview.exclusive
                      ? 'the whole machine'
                      : `${formatCpu(preview.cpu)}, ${formatBytes(preview.mem)}`}
                  </strong>
                  .{' '}
                  {preview.exclusive || machine.external_exclusive ? (
                    <>No new Builderella jobs will start while active.</>
                  ) : (
                    <>
                      Builderella ceiling left: <strong>{formatCpu(remainingCpu)}</strong> and{' '}
                      <strong>{formatBytes(remainingMem)}</strong>.
                    </>
                  )}
                </p>
              </div>
            ) : null}

            {typeof requestOrError === 'string' ? <p className="note note-bad">{requestOrError}</p> : null}
            {create.error ? <ErrorPanel error={create.error} /> : null}
            <div className="actions actions-start">
              <button
                type="submit"
                className="btn btn-primary"
                disabled={typeof requestOrError === 'string' || create.isPending}
              >
                {create.isPending ? 'Reserving…' : mode === 'whole' ? 'Reserve whole machine' : 'Reserve share'}
              </button>
            </div>
          </fieldset>
        </form>
      ) : null}

      {renew.error ? <ErrorPanel error={renew.error} /> : null}
      {release.error ? <ErrorPanel error={release.error} /> : null}

      <Facts columns>
        <Fact label="Baseline foreground reserve">
          {baselineReserveText(machine)} ({formatCpu(remaining.baselineShare.cpu_milli)},{' '}
          {formatBytes(remaining.baselineShare.memory_bytes)})
        </Fact>
        <Fact label="Active external reserve">
          {machine.external_exclusive
            ? 'Whole machine'
            : machine.external_reserved &&
                (machine.external_reserved.cpu_milli > 0 ||
                  machine.external_reserved.memory_bytes > 0 ||
                  machine.external_reserved.disk_bytes > 0)
              ? formatResources(machine.external_reserved)
              : 'None'}
        </Fact>
        <Fact label="Remaining for Builderella">
          {machine.external_exclusive
            ? '0 (reserved exclusively)'
            : `${formatCpu(remaining.remainingCpu)}, ${formatBytes(remaining.remainingMem)} free (ceiling ${formatCpu(remaining.effectiveCeilingCpu)}, ${formatBytes(remaining.effectiveCeilingMem)})`}
        </Fact>
      </Facts>

      {machine.external_reservations.length === 0 ? (
        <p className="muted">
          No external reservations active.
          {who && !canReserve ? ' Creating reservations requires the developer or admin role.' : ''}
        </p>
      ) : (
        <div className="table-wrap">
          <table className="table table-stack">
            <thead>
              <tr>
                <th scope="col">Share</th>
                <th scope="col">Withholds</th>
                <th scope="col">Owner</th>
                <th scope="col">Reason</th>
                <th scope="col">Expires</th>
                <th scope="col">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {machine.external_reservations.map((r) => {
                const canManage = isAdmin || (canReserve && who?.principal_id === r.owner_id);
                const remainingMs = r.expires_at ? r.expires_at - now : null;
                return (
                  <tr key={r.id}>
                    <th scope="row" data-label="Share">
                      <span className="status-cell">
                        <Chip tone="warn">{formatReservationShare(r.share)}</Chip>
                      </span>
                    </th>
                    <td data-label="Withholds">
                      {r.exclusive ? 'Whole machine' : formatResources(r.resources)}
                    </td>
                    <td data-label="Owner">{r.owner_name}</td>
                    <td data-label="Reason">
                      {r.reason ? r.reason : <span className="muted">none</span>}
                    </td>
                    <td data-label="Expires">
                      {remainingMs === null ? (
                        <span className="muted">Indefinite</span>
                      ) : remainingMs > 0 ? (
                        <span title={formatTimestamp(r.expires_at!)}>
                          in {formatCountdown(remainingMs)}
                        </span>
                      ) : (
                        <span className="muted">Expiring…</span>
                      )}
                    </td>
                    <td data-label="Actions" className="cell-actions">
                      {canManage ? (
                        <span className="actions">
                          {r.expires_at ? (
                            <button
                              type="button"
                              className="btn btn-small"
                              disabled={renew.isPending || release.isPending}
                              onClick={() => renew.mutate({ id: r.id, body: { duration_secs: 7200 } })}
                            >
                              Renew (+2h)
                            </button>
                          ) : null}
                          <button
                            type="button"
                            className="btn btn-small btn-danger"
                            disabled={renew.isPending || release.isPending}
                            onClick={() => release.mutate(r.id)}
                          >
                            Release
                          </button>
                        </span>
                      ) : null}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}

function RunningCard({ machine }: { machine: MachineView }) {
  return (
    <Card title="Running here" description="Jobs holding a reservation on this machine." flush>
      {machine.attempts.length === 0 ? (
        <Empty title="Nothing running" icon="activity">
          No job holds a reservation on this machine.
        </Empty>
      ) : (
        <div className="table-wrap">
          <table className="table table-stack">
            <thead>
              <tr>
                <th scope="col">Status</th>
                <th scope="col">Job</th>
                <th scope="col">Project</th>
                <th scope="col">Holds</th>
              </tr>
            </thead>
            <tbody>
              {machine.attempts.map((attempt) => (
                <tr key={attempt.attempt_id}>
                  <td data-label="Status">
                    <span className="status-cell">
                      <StatusBadge status={phaseStatus(attempt.phase)} live />
                      {attempt.phase === 'quarantined' ? (
                        <Chip tone="bad" title="Cleanup could not be verified; the reservation stays held.">
                          Stuck cleanup
                        </Chip>
                      ) : null}
                      {attempt.uncertain ? (
                        <Chip
                          tone="warn"
                          title="The worker is out of contact. The job may still be running, so its reservation stays held."
                        >
                          Out of contact
                        </Chip>
                      ) : null}
                    </span>
                  </td>
                  <td data-label="Job">
                    <JobLink id={attempt.job_id} recipe={attempt.recipe} />
                  </td>
                  <td data-label="Project">{attempt.project_name}</td>
                  <td data-label="Holds">{formatResources(attempt.reserved)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}

function HealthCard({ machine, now }: { machine: MachineView; now: number }) {
  const telemetry = machine.telemetry ?? null;
  const none = 'unknown (no measurements)';
  return (
    <Card title="Health">
      <Facts>
        <Fact label="Connection">
          {machine.connected ? 'Connected' : 'Not connected'}, {lastSeenText(machine, now)}
        </Fact>
        <Fact label="Power">{powerText(machine)}</Fact>
        <Fact label="Temperature">{telemetry ? telemetry.thermal : none}</Fact>
        <Fact label="Memory pressure">{telemetry ? telemetry.memory_pressure : none}</Fact>
        <Fact label="Swap in use">{telemetry ? formatBytes(telemetry.swap_used_bytes) : none}</Fact>
        <Fact label="Work disk">
          {telemetry
            ? `${formatBytes(telemetry.disk_free_bytes)} free of ${formatBytes(telemetry.disk_total_bytes)}; keeps at least ${formatBytes(diskFloorBytes(machine.policy, telemetry.disk_total_bytes))} free`
            : none}
        </Fact>
        <Fact label="Owner controls">
          {machine.local_control.paused ? 'paused' : 'not paused'},{' '}
          {machine.local_control.draining ? 'draining' : 'not draining'}
          {machine.local_control.boost_until ? `, boosted for ${formatDuration(machine.local_control.boost_until - now)}` : ''}
        </Fact>
        <Fact label="Lifecycle">{lifecycleLabel(machine.lifecycle)}</Fact>
      </Facts>
    </Card>
  );
}

function PolicyCard({ machine }: { machine: MachineView }) {
  const p = machine.policy;
  return (
    <Card title="Policy" description={profileDetail(p.profile)}>
      <Facts>
        <Fact label="Profile">{profileLabel(p.profile)}</Fact>
        <Fact label="Takes builds">{p.accept_builds ? 'yes' : 'no'}</Fact>
        <Fact
          label={
            <>
              Protected for the owner{' '}
              <Help label="What the protected share is">
                A share of the machine that jobs never get, so whoever works on it keeps a responsive computer.
              </Help>
            </>
          }
        >
          {p.foreground_cpu_percent}% of CPU, {p.foreground_memory_percent}% of memory (at least{' '}
          {formatBytes(p.foreground_memory_min_bytes)})
        </Fact>
        <Fact label="Free memory floor">{formatBytes(p.available_memory_floor_bytes)}</Fact>
        <Fact label="Free disk floor">
          {p.disk_free_floor_percent > 0
            ? `${formatBytes(p.disk_free_floor_min_bytes)} or ${p.disk_free_floor_percent}% of the volume, whichever is more`
            : `${formatBytes(p.disk_free_floor_min_bytes)} kept free`}
        </Fact>
        <Fact label="Jobs at once">{p.max_concurrent_attempts ?? 'no limit'}</Fact>
        <Fact label="Power">{p.require_ac_power ? 'new jobs only on external power' : 'any'}</Fact>
        {p.min_battery_percent !== null && p.min_battery_percent !== undefined ? (
          <Fact label="Minimum battery">{p.min_battery_percent}%</Fact>
        ) : null}
        <Fact label="Dedicated to">
          {p.dedicated_to.length > 0 ? p.dedicated_to.map(formatDedicationRule).join(', ') : 'general purpose'}
        </Fact>
        <Fact label="Pools">{p.pools.length > 0 ? p.pools.join(', ') : 'none'}</Fact>
        <Fact label="Projects">
          {p.allowed_projects && p.allowed_projects.length > 0 ? `${p.allowed_projects.length} allowed` : 'all'}
        </Fact>
        <Fact label="Revision">{p.revision}</Fact>
      </Facts>
    </Card>
  );
}

function HardwareCard({ machine }: { machine: MachineView }) {
  const { hardware, os, capabilities, executors, worker_version } = machine.inventory;
  return (
    <Card title="Hardware and software">
      <Facts columns>
        <Fact label="Processor">
          {hardware.cpu_model || 'unknown model'}, {hardware.logical_cpus} logical
          {hardware.physical_cpus ? ` / ${hardware.physical_cpus} physical` : ''} CPUs
        </Fact>
        <Fact label="Memory">{formatBytes(hardware.memory_bytes)}</Fact>
        <Fact label="System">
          {osLabel(os.platform.os)} {os.os_version}, {os.platform.arch}
          {os.kernel ? <span className="muted"> (kernel {os.kernel})</span> : null}
        </Fact>
        <Fact label="Host name">{os.hostname || 'not reported'}</Fact>
        <Fact label="Worker">{worker_version}</Fact>
        <Fact label="Machine id">
          <Ident value={machine.id} copy />
        </Fact>
        <Fact label="Disks">
          {hardware.disks.length === 0
            ? 'none reported'
            : hardware.disks.map((d) => `${d.mount} ${formatBytes(d.total_bytes)}${d.filesystem ? ` (${d.filesystem})` : ''}`).join('; ')}
        </Fact>
        <Fact label="GPUs">{hardware.gpus.length > 0 ? hardware.gpus.join(', ') : 'none'}</Fact>
        <Fact label="Isolation">
          {executors.length > 0 ? executors.map((e) => `${e.isolation} (${e.mechanism})`).join(', ') : 'none reported'}
        </Fact>
      </Facts>
      {capabilities.length > 0 ? (
        <>
          <h3 className="subhead">Tools and SDKs</h3>
          <ul className="chips chips-wrap" aria-label="Tools and SDKs">
            {capabilities.map((capability) => (
              <li key={`${capability.name}/${capability.version ?? ''}`}>
                <Chip tone={capability.state === 'installed' ? 'neutral' : 'warn'} title={capability.state}>
                  {capability.name}
                  {capability.version ? ` ${capability.version}` : ''}
                  {capability.state === 'installed' ? '' : ` (${capability.state})`}
                </Chip>
              </li>
            ))}
          </ul>
        </>
      ) : null}
    </Card>
  );
}
