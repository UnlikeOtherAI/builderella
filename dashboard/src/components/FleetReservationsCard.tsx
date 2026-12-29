// Fleet-wide summary table of active external machine reservations, shared by
// Overview (read-only), Machines, and Settings / Admin.

import { Link } from 'react-router';
import { useNow, useReleaseReservation, useRenewReservation, useWhoAmI } from '../api/hooks';
import type { FleetOverview } from '../api/schemas';
import { MachineLink } from './bits';
import { Card, Chip, Empty, ErrorPanel } from './ui';
import { formatBytes, formatCpu, formatResources } from '../lib/format';
import { formatReservationShare } from '../lib/labels';
import { effectiveRemainingCapacity, fleetReservations, formatExpiry } from '../lib/reservations';

export function FleetReservationsCard({
  fleet,
  interactive = false,
  showEmpty = false,
  title = 'Active external reservations',
  description = 'Capacity currently withheld from Builderella for external workloads.',
}: {
  fleet: FleetOverview;
  /** When true, shows Renew (+2h) and Release controls for authorized principals. */
  interactive?: boolean;
  /** When false, renders nothing if no external reservations are active. */
  showEmpty?: boolean;
  title?: string;
  description?: string;
}) {
  const rows = fleetReservations(fleet);
  const now = useNow(5000, rows.length > 0);
  const who = useWhoAmI();
  const renew = useRenewReservation();
  const release = useReleaseReservation();

  if (rows.length === 0 && !showEmpty) return null;

  const isAdmin = who.data?.role === 'admin';
  const canReserve = who.data?.role === 'developer' || isAdmin;

  return (
    <Card
      title={rows.length > 0 ? `${title} (${rows.length})` : title}
      description={description}
      actions={
        !interactive && rows.length > 0 ? (
          <Link to="/settings#reservations" className="card-link">
            Manage in Settings
          </Link>
        ) : null
      }
      flush={rows.length > 0}
    >
      {interactive && renew.error ? <ErrorPanel error={renew.error} /> : null}
      {interactive && release.error ? <ErrorPanel error={release.error} /> : null}
      {rows.length === 0 ? (
        <Empty title="No active external reservations" icon="machines">
          Open any machine on the <Link to="/machines">Machines</Link> page (or run{' '}
          <code>bella reserve create</code>) to withhold a share or whole host for external workloads.
        </Empty>
      ) : (
        <div className="table-wrap">
          <table className="table table-stack">
            <thead>
              <tr>
                <th scope="col">Machine</th>
                <th scope="col">Share</th>
                <th scope="col">Withholds</th>
                <th scope="col">Remaining for Bella</th>
                <th scope="col">Owner</th>
                <th scope="col">Reason</th>
                <th scope="col">Expires</th>
                <th scope="col">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map(({ machine, reservation: r }) => {
                const rem = effectiveRemainingCapacity(machine);
                const expiry = formatExpiry(r.expires_at, now);
                const canManage = interactive && (isAdmin || (canReserve && who.data?.principal_id === r.owner_id));
                return (
                  <tr key={r.id}>
                    <th scope="row" data-label="Machine">
                      <MachineLink id={machine.id} name={machine.name} />
                    </th>
                    <td data-label="Share">
                      <span className="status-cell">
                        <Chip tone="warn">{formatReservationShare(r.share)}</Chip>
                      </span>
                    </td>
                    <td data-label="Withholds">
                      {r.exclusive ? 'Whole machine' : formatResources(r.resources)}
                    </td>
                    <td data-label="Remaining for Bella">
                      {machine.external_exclusive ? (
                        <span className="muted">0 (exclusive)</span>
                      ) : (
                        <span className="cell-main">
                          <span>
                            {formatCpu(rem.remainingCpu)}, {formatBytes(rem.remainingMem)} free
                          </span>
                          <span className="cell-sub">
                            ceiling {formatCpu(rem.effectiveCeilingCpu)}, {formatBytes(rem.effectiveCeilingMem)}
                          </span>
                        </span>
                      )}
                    </td>
                    <td data-label="Owner">{r.owner_name}</td>
                    <td data-label="Reason">
                      {r.reason ? r.reason : <span className="muted">none</span>}
                    </td>
                    <td data-label="Expires">
                      {expiry.indefinite || expiry.expiring ? (
                        <span className="muted" title={expiry.title}>
                          {expiry.text}
                        </span>
                      ) : (
                        <span title={expiry.title}>{expiry.text}</span>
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
                      ) : (
                        <Link to={`/machines/${machine.id}`} className="btn btn-small">
                          Open
                        </Link>
                      )}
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
