import { act, cleanup, render, screen } from '@testing-library/react';
import { StrictMode } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { useNow } from './hooks';

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function ClockProbe({ intervalMs, active }: { intervalMs: number; active: boolean }) {
  const now = useNow(intervalMs, active);
  return <output data-testid="now">{now}</output>;
}

describe('useNow', () => {
  it('returns a stable snapshot while inactive even as the wall clock advances', () => {
    let tick = 1_700_000_000_000;
    vi.spyOn(Date, 'now').mockImplementation(() => {
      tick += 5;
      return tick;
    });

    const { rerender } = render(
      <StrictMode>
        <ClockProbe intervalMs={1000} active={false} />
      </StrictMode>,
    );
    const first = screen.getByTestId('now').textContent;
    expect(first).toBeTruthy();

    rerender(
      <StrictMode>
        <ClockProbe intervalMs={1000} active={false} />
      </StrictMode>,
    );
    expect(screen.getByTestId('now').textContent).toBe(first);
  });

  it('keeps the shared clock snapshot stable before first subscription and ticks once active', () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_700_000_010_000);

    render(
      <StrictMode>
        <ClockProbe intervalMs={1234} active={true} />
      </StrictMode>,
    );
    const initial = Number(screen.getByTestId('now').textContent);
    expect(initial).toBe(1_700_000_010_000);

    act(() => {
      vi.advanceTimersByTime(1234);
    });
    expect(Number(screen.getByTestId('now').textContent)).toBe(1_700_000_011_234);
  });
});
