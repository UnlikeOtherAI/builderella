// Queries and mutations, one per API operation the views use.

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useCallback, useRef, useSyncExternalStore } from 'react';
import { api, getToken, subscribeToken, type ListJobsQuery } from './client';
import { usePollInterval } from './live';
import type {
  CreatePairingCodeRequest,
  CreateReservationRequest,
  CreateTokenRequest,
  ProjectPolicy,
  RenewReservationRequest,
  UpdateMachineRequest,
} from './schemas';
import { serverNow, setServerTime } from '../lib/clock';

export const useToken = () => useSyncExternalStore(subscribeToken, getToken, () => null);

// ------------------------------------------------------------ shared clock
// One timer per cadence across the entire dashboard, paused automatically
// while the browser tab is hidden.

interface SharedClock {
  subscribe: (listener: () => void) => () => void;
  getSnapshot: () => number;
}

const clocks = new Map<number, SharedClock>();

function getSharedClock(intervalMs: number): SharedClock {
  let clock = clocks.get(intervalMs);
  if (clock) return clock;

  const listeners = new Set<() => void>();
  let snapshot = serverNow();
  let timer: ReturnType<typeof setInterval> | null = null;

  const emit = () => {
    snapshot = serverNow();
    for (const listener of listeners) listener();
  };

  const startTimer = () => {
    if (timer !== null || listeners.size === 0) return;
    if (typeof document !== 'undefined' && document.hidden) return;
    timer = setInterval(emit, intervalMs);
  };

  const stopTimer = () => {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  };

  const onVisibility = () => {
    if (typeof document !== 'undefined' && document.hidden) {
      stopTimer();
    } else if (listeners.size > 0) {
      emit();
      startTimer();
    }
  };

  clock = {
    subscribe(listener: () => void) {
      if (listeners.size === 0) {
        snapshot = serverNow();
        if (typeof document !== 'undefined') {
          document.addEventListener('visibilitychange', onVisibility);
        }
      }
      listeners.add(listener);
      startTimer();
      return () => {
        listeners.delete(listener);
        if (listeners.size === 0) {
          stopTimer();
          if (typeof document !== 'undefined') {
            document.removeEventListener('visibilitychange', onVisibility);
          }
        }
      };
    },
    getSnapshot: () => snapshot,
  };
  clocks.set(intervalMs, clock);
  return clock;
}

const noopSubscribe = () => () => undefined;

/** The controller's current time, backed by a single shared timer per cadence. */
export function useNow(intervalMs = 1000, active = true): number {
  const clock = getSharedClock(intervalMs);
  const frozenRef = useRef<number | null>(null);
  if (active) {
    frozenRef.current = null;
  } else if (frozenRef.current === null) {
    frozenRef.current = serverNow();
  }
  const getFrozenSnapshot = useCallback(() => frozenRef.current ?? clock.getSnapshot(), [clock]);
  return useSyncExternalStore(
    active ? clock.subscribe : noopSubscribe,
    active ? clock.getSnapshot : getFrozenSnapshot,
    active ? clock.getSnapshot : getFrozenSnapshot,
  );
}

/**
 * Adaptive relative-time clock: ticks every 1 s within the first minute of `at`,
 * every 30 s within the first hour, and every 60 s afterwards.
 */
export function useAdaptiveNow(at: number, active = true): number {
  const age = Math.abs(serverNow() - at);
  const intervalMs = age < 60_000 ? 1000 : age < 3_600_000 ? 30_000 : 60_000;
  return useNow(intervalMs, active);
}

export function useWhoAmI() {
  return useQuery({
    queryKey: ['whoami'],
    queryFn: ({ signal }) => api.whoami(signal),
    staleTime: 60_000,
  });
}

export function useFleet() {
  const refetchInterval = usePollInterval();
  return useQuery({
    queryKey: ['fleet'],
    queryFn: async ({ signal }) => {
      const fleet = await api.fleet(signal);
      setServerTime(fleet.server_time);
      return fleet;
    },
    refetchInterval,
  });
}

export function useQueue() {
  const refetchInterval = usePollInterval();
  return useQuery({ queryKey: ['queue'], queryFn: ({ signal }) => api.queue(signal), refetchInterval });
}

export function useFleetCompatibility() {
  const refetchInterval = usePollInterval();
  return useQuery({
    queryKey: ['fleet-compatibility'],
    queryFn: ({ signal }) => api.fleetCompatibility(signal),
    refetchInterval,
  });
}

export function useJobs(query: ListJobsQuery, enabled = true) {
  const refetchInterval = usePollInterval();
  return useQuery({
    queryKey: ['jobs', query],
    queryFn: ({ signal }) => api.jobs(query, signal),
    enabled,
    refetchInterval,
  });
}

export function useJob(id: string | undefined) {
  const pollMs = usePollInterval();
  return useQuery({
    queryKey: ['job', id],
    queryFn: ({ signal }) => api.job(id as string, signal),
    enabled: id !== undefined,
    refetchInterval: (query) => {
      const data = query.state.data;
      if (data && data.phase === 'finished' && data.cleanup === 'released') return false;
      return pollMs;
    },
  });
}

/**
 * A job's frozen specification. Lists do not carry it, and it never changes
 * once the job exists, so it is fetched once per job and kept.
 */
export function useJobSpec(id: string, enabled = true) {
  return useQuery({
    queryKey: ['job-spec', id],
    queryFn: async ({ signal }) => (await api.job(id, signal)).spec ?? null,
    enabled,
    staleTime: Number.POSITIVE_INFINITY,
    gcTime: 30 * 60_000,
  });
}

export function useArtifacts(id: string | undefined, settled = false) {
  const pollMs = usePollInterval();
  return useQuery({
    queryKey: ['artifacts', id],
    queryFn: ({ signal }) => api.artifacts(id as string, signal),
    enabled: id !== undefined,
    staleTime: settled ? Number.POSITIVE_INFINITY : undefined,
    refetchInterval: settled ? false : pollMs,
  });
}

export function useEnvironments() {
  const refetchInterval = usePollInterval();
  return useQuery({
    queryKey: ['environments'],
    queryFn: ({ signal }) => api.environments(signal),
    refetchInterval,
  });
}

export function useEnvironment(id: string | undefined) {
  const pollMs = usePollInterval();
  return useQuery({
    queryKey: ['environment', id],
    queryFn: ({ signal }) => api.environment(id as string, signal),
    enabled: id !== undefined,
    refetchInterval: (query) => (query.state.data?.state === 'ended' ? false : pollMs),
  });
}

export function useProjects() {
  const refetchInterval = usePollInterval();
  return useQuery({
    queryKey: ['projects'],
    queryFn: ({ signal }) => api.projects(signal),
    refetchInterval,
  });
}

// --------------------------------------------------------------- mutations

export function useCancelJob(id: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.cancelJob(id),
    onSuccess: (job) => {
      queryClient.setQueryData(['job', id], (previous: typeof job | undefined) => ({
        ...job,
        spec: job.spec ?? previous?.spec,
      }));
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
      void queryClient.invalidateQueries({ queryKey: ['jobs'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
    },
  });
}

export function useEnvironmentAction(id: string, action: 'renew' | 'finish') {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => (action === 'renew' ? api.renewEnvironment(id) : api.finishEnvironment(id)),
    onSuccess: (environment) => {
      queryClient.setQueryData(['environment', id], environment);
      void queryClient.invalidateQueries({ queryKey: ['environments'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
    },
  });
}

export function useUpdateMachine(id: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (body: UpdateMachineRequest) => api.updateMachine(id, body),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ['fleet'] }),
  });
}

export function useCreateReservation(machineId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (body: CreateReservationRequest) => api.createReservation(machineId, body),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet-compatibility'] });
    },
  });
}

export function useRenewReservation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, body }: { id: string; body?: RenewReservationRequest }) =>
      api.renewReservation(id, body),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
    },
  });
}

export function useReleaseReservation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.releaseReservation(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet-compatibility'] });
    },
  });
}

export function useCreatePairingCode() {
  return useMutation({ mutationFn: (body: CreatePairingCodeRequest) => api.createPairingCode(body) });
}

export function usePutProject(name: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (policy: ProjectPolicy) => api.putProject(name, policy),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['projects'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
    },
  });
}

export function useCreateToken() {
  return useMutation({ mutationFn: (body: CreateTokenRequest) => api.createToken(body) });
}

export function useUnpinJob() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.unpinJob(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['fleet-compatibility'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
      void queryClient.invalidateQueries({ queryKey: ['jobs'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
    },
  });
}

export function useUnpinQueue() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.unpinQueue(),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['fleet-compatibility'] });
      void queryClient.invalidateQueries({ queryKey: ['queue'] });
      void queryClient.invalidateQueries({ queryKey: ['jobs'] });
      void queryClient.invalidateQueries({ queryKey: ['fleet'] });
    },
  });
}
