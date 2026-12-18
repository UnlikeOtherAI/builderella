// The static managed ceiling of a machine, computed the same way as
// `MachinePolicy::managed_ceiling` in `bella-core`. The administration view
// uses it to show the result of a policy edit before it is saved; the
// controller's own answer replaces it once the change is applied.

import type { DedicationRule, Hardware, MachinePolicy, PlatformSelector } from '../api/schemas';
import { isUnlimited } from './format';

export interface Ceiling {
  cpu_milli: number;
  memory_bytes: number;
  /** `null` when the policy sets no disk cap. */
  disk_bytes: number | null;
}

/** What the policy withholds for the foreground and the OS. */
export interface ForegroundShare {
  cpu_milli: number;
  memory_bytes: number;
}

const clampPercent = (percent: number) => Math.min(Math.max(Math.trunc(percent), 0), 100);

export function foregroundShare(
  policy: Pick<
    MachinePolicy,
    'foreground_cpu_percent' | 'foreground_memory_percent' | 'foreground_memory_min_bytes'
  >,
  hardware: Pick<Hardware, 'logical_cpus' | 'memory_bytes'>,
): ForegroundShare {
  const totalCpu = hardware.logical_cpus * 1000;
  const managedCpu = Math.floor((totalCpu * (100 - clampPercent(policy.foreground_cpu_percent))) / 100);
  // Integer division first, as the controller does.
  const byPercent =
    Math.floor(hardware.memory_bytes / 100) * clampPercent(policy.foreground_memory_percent);
  const memory = Math.min(
    Math.max(byPercent, policy.foreground_memory_min_bytes),
    hardware.memory_bytes,
  );
  return { cpu_milli: totalCpu - managedCpu, memory_bytes: memory };
}

export function managedCeiling(
  policy: Pick<
    MachinePolicy,
    | 'foreground_cpu_percent'
    | 'foreground_memory_percent'
    | 'foreground_memory_min_bytes'
    | 'max_managed'
  >,
  hardware: Pick<Hardware, 'logical_cpus' | 'memory_bytes'>,
): Ceiling {
  const share = foregroundShare(policy, hardware);
  const ceiling: Ceiling = {
    cpu_milli: hardware.logical_cpus * 1000 - share.cpu_milli,
    memory_bytes: hardware.memory_bytes - share.memory_bytes,
    disk_bytes: null,
  };
  const cap = policy.max_managed;
  if (cap) {
    ceiling.cpu_milli = Math.min(ceiling.cpu_milli, cap.cpu_milli);
    ceiling.memory_bytes = Math.min(ceiling.memory_bytes, cap.memory_bytes);
    if (cap.disk_bytes > 0 && !isUnlimited(cap.disk_bytes)) ceiling.disk_bytes = cap.disk_bytes;
  }
  return ceiling;
}

/** Bytes that must stay free on a work volume of the given size. */
export function diskFloorBytes(
  policy: Pick<MachinePolicy, 'disk_free_floor_percent' | 'disk_free_floor_min_bytes'>,
  volumeTotalBytes: number,
): number {
  return Math.max(
    Math.floor(volumeTotalBytes / 100) * clampPercent(policy.disk_free_floor_percent),
    policy.disk_free_floor_min_bytes,
  );
}

function formatSelector(platform: PlatformSelector): string {
  if (platform.os && !platform.arch && !platform.os_version) return platform.os;
  if (platform.os && platform.arch && !platform.os_version) return `${platform.os}-${platform.arch}`;
  const base = `${platform.os ?? 'any'}-${platform.arch ?? 'any'}`;
  return platform.os_version ? `${base} (${platform.os_version})` : base;
}

export function formatDedicationRule(rule: DedicationRule): string {
  switch (rule.kind) {
    case 'platform':
      return `platform:${formatSelector((rule as { kind: 'platform'; platform: PlatformSelector }).platform)}`;
    case 'target':
      return `target:${(rule as { kind: 'target'; target: string }).target}`;
    case 'capability':
      return `capability:${(rule as { kind: 'capability'; capability: string }).capability}`;
    case 'pool':
      return `pool:${(rule as { kind: 'pool'; pool: string }).pool}`;
    case 'pinned_only':
      return 'pinned';
    default:
      return rule.kind;
  }
}

const KNOWN_OS: Record<string, string> = { linux: 'linux', windows: 'windows', macos: 'macos', darwin: 'macos' };
const KNOWN_ARCH: Record<string, string> = {
  x86_64: 'x86_64',
  amd64: 'x86_64',
  x64: 'x86_64',
  aarch64: 'aarch64',
  arm64: 'aarch64',
};

/** Parse comma- or newline-separated dedication rules, or return an error string. */
export function parseDedicationRules(text: string): DedicationRule[] | string {
  const items = text
    .split(/[\n,]/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
  const rules: DedicationRule[] = [];
  for (const raw of items) {
    const lower = raw.toLowerCase();
    if (lower === 'pinned' || lower === 'pinned-only' || lower === 'pinned_only') {
      rules.push({ kind: 'pinned_only' });
      continue;
    }
    const colon = raw.indexOf(':');
    if (colon < 0) {
      return `Invalid dedication rule "${raw}". Use platform:<os>, target:<name>, capability:<name>, pool:<name>, or pinned.`;
    }
    const kind = raw.slice(0, colon).trim().toLowerCase();
    const value = raw.slice(colon + 1).trim();
    if (!value) return `Dedication rule "${raw}" is missing a value.`;
    if (kind === 'platform' || kind === 'os') {
      const v = value.toLowerCase();
      if (v === 'any' || v === 'any-any') {
        return 'Platform dedication must name a specific OS or architecture, not "any".';
      }
      if (KNOWN_OS[v]) {
        rules.push({ kind: 'platform', platform: { os: KNOWN_OS[v] } });
      } else if (KNOWN_ARCH[v]) {
        rules.push({ kind: 'platform', platform: { arch: KNOWN_ARCH[v] } });
      } else if (v.includes('-')) {
        const [osPart, archPart] = v.split('-', 2);
        const os = osPart === 'any' ? undefined : KNOWN_OS[osPart ?? ''];
        const arch = archPart === 'any' ? undefined : KNOWN_ARCH[archPart ?? ''];
        if ((osPart !== 'any' && !os) || (archPart !== 'any' && !arch) || (!os && !arch)) {
          return `Unknown platform "${value}". Use e.g. macos, macos-aarch64, linux, or windows.`;
        }
        rules.push({ kind: 'platform', platform: { ...(os ? { os } : {}), ...(arch ? { arch } : {}) } });
      } else {
        return `Unknown platform "${value}". Use e.g. macos, macos-aarch64, linux, or windows.`;
      }
    } else if (kind === 'target') {
      rules.push({ kind: 'target', target: value.toLowerCase() });
    } else if (kind === 'capability' || kind === 'cap') {
      rules.push({ kind: 'capability', capability: value.toLowerCase() });
    } else if (kind === 'pool') {
      rules.push({ kind: 'pool', pool: value });
    } else {
      return `Unknown dedication kind "${kind}". Use platform, target, capability, pool, or pinned.`;
    }
  }
  return rules;
}
