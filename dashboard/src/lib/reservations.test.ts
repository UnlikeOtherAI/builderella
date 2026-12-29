import { describe, expect, it } from 'vitest';
import { FleetOverview } from '../api/schemas';
import { rawFixtures } from '../test/fixtures';
import {
  baselineReserveText,
  effectiveRemainingCapacity,
  fleetReservations,
  formatExpiry,
  reservationSummaryText,
} from './reservations';

const GIB = 1024 ** 3;

describe('reservations helpers', () => {
  it('computes baseline foreground reserve and effective remaining capacity for partial and exclusive leases', () => {
    const fleet = FleetOverview.parse(rawFixtures().fleet);
    const builder = fleet.machines.find((m) => m.name === 'builder-1')!;
    const base = {
      ...builder,
      policy: {
        ...builder.policy,
        foreground_cpu_percent: 15,
        foreground_memory_percent: 20,
        foreground_memory_min_bytes: 4 * GIB,
      },
      inventory: {
        ...builder.inventory,
        hardware: { ...builder.inventory.hardware, logical_cpus: 16, memory_bytes: 64 * GIB },
      },
      managed_ceiling: { cpu_milli: 13_600, memory_bytes: 51 * GIB, disk_bytes: 0 },
      effective_budget: { cpu_milli: 12_000, memory_bytes: 48 * GIB, disk_bytes: 0 },
      reserved: { cpu_milli: 2000, memory_bytes: 8 * GIB, disk_bytes: 0 },
      external_exclusive: false,
      external_reserved: { cpu_milli: 4000, memory_bytes: 16 * GIB, disk_bytes: 0 },
      external_reservations: [],
    };
    expect(baselineReserveText(base)).toBe('15% CPU, 20% mem (min 4 GiB)');
    const partial = effectiveRemainingCapacity(base);
    expect(partial.effectiveCeilingCpu).toBe(9600);
    expect(partial.effectiveCeilingMem).toBe(35 * GIB);
    // min(9600, 12000) - 2000 = 7600
    expect(partial.remainingCpu).toBe(7600);
    // min(35 GiB, 48 GiB) - 8 GiB = 27 GiB
    expect(partial.remainingMem).toBe(27 * GIB);

    const exclusive = effectiveRemainingCapacity({ ...base, external_exclusive: true });
    expect(exclusive.effectiveCeilingCpu).toBe(0);
    expect(exclusive.remainingCpu).toBe(0);
    expect(exclusive.remainingMem).toBe(0);
  });

  it('formats expiry countdowns, indefinite leases, and sorts fleet reservations soonest-first', () => {
    const now = 1_700_000_000_000;
    expect(formatExpiry(null, now)).toEqual({ text: 'Indefinite', indefinite: true, expiring: false });
    expect(formatExpiry(now + 3_720_000, now).text).toBe('in 1:02:00');
    expect(formatExpiry(now - 500, now).expiring).toBe(true);

    const fleet = FleetOverview.parse(rawFixtures().fleet);
    const m0 = fleet.machines[0]!;
    const m1 = fleet.machines[1]!;
    m0.external_reservations = [
      {
        id: 'rsv_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
        machine_id: m0.id,
        machine_name: m0.name,
        owner_id: 'prn_11111111111111111111111111111111',
        owner_name: 'ondrej',
        share: { kind: 'whole' },
        exclusive: true,
        resources: { cpu_milli: 0, memory_bytes: 0, disk_bytes: 0 },
        reason: 'DeepTest2',
        created_at: now - 1000,
        expires_at: null,
      },
    ];
    m1.external_reservations = [
      {
        id: 'rsv_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        machine_id: m1.id,
        machine_name: m1.name,
        owner_id: 'prn_11111111111111111111111111111111',
        owner_name: 'ondrej',
        share: { kind: 'percent', cpu_percent: 50, memory_percent: 50, disk_bytes: 0 },
        exclusive: false,
        resources: { cpu_milli: 8000, memory_bytes: 32 * GIB, disk_bytes: 0 },
        reason: 'Local dev',
        created_at: now - 1000,
        expires_at: now + 3600_000,
      },
    ];
    const rows = fleetReservations(fleet);
    expect(rows.map((r) => r.reservation.id)).toEqual([
      'rsv_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
      'rsv_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
    ]);
    expect(reservationSummaryText(m0.external_reservations[0]!, now)).toBe('Whole machine · DeepTest2 · indefinite');
    expect(reservationSummaryText(m1.external_reservations[0]!, now)).toContain('50% CPU & memory · Local dev · expires in');
  });
});
