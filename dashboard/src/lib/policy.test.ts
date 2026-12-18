import { describe, expect, it } from 'vitest';
import { formatDedicationRule, parseDedicationRules } from './policy';

describe('dedication rules', () => {
  it('parses and formats platform, target, capability, pool, and pinned rules', () => {
    const parsed = parseDedicationRules(
      'platform:macos, target:ios, capability:xcode, pool:apple, pinned',
    );
    expect(Array.isArray(parsed)).toBe(true);
    if (!Array.isArray(parsed)) return;
    expect(parsed).toEqual([
      { kind: 'platform', platform: { os: 'macos' } },
      { kind: 'target', target: 'ios' },
      { kind: 'capability', capability: 'xcode' },
      { kind: 'pool', pool: 'apple' },
      { kind: 'pinned_only' },
    ]);
    expect(parsed.map(formatDedicationRule)).toEqual([
      'platform:macos',
      'target:ios',
      'capability:xcode',
      'pool:apple',
      'pinned',
    ]);
  });

  it('rejects meaningless or malformed rules', () => {
    expect(typeof parseDedicationRules('platform:any')).toBe('string');
    expect(typeof parseDedicationRules('unknown:foo')).toBe('string');
    expect(typeof parseDedicationRules('target:')).toBe('string');
    expect(parseDedicationRules('   ')).toEqual([]);
  });
});
