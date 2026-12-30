//! The scheduler and read-only advice use the same headroom, floor and
//! units. Callers decide how much evidence they require before acting.
use bella_core::defaults::MIB;

const MEMORY_QUANTUM: u64 = 256 * MIB;
const CPU_QUANTUM: u64 = 500;

fn with_margin(used: u64, percent: u64, floor: u64, quantum: u64) -> u64 {
    let padded = (u128::from(used) * u128::from(100 + percent)).div_ceil(100);
    let rounded = padded.max(u128::from(floor)).div_ceil(u128::from(quantum)) * u128::from(quantum);
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

/// Preserve at least 512 MiB and a quarter of the reservation.
pub fn reduced_memory(used: u64, reserved: u64) -> Option<u64> {
    let target = with_margin(used, 30, (reserved / 4).max(512 * MIB), MEMORY_QUANTUM);
    (used > 0 && target < reserved).then_some(target)
}

/// Leave burst capacity above average use, at least a core and a third
/// of the reservation.
pub fn reduced_cpu(used: u64, reserved: u64) -> Option<u64> {
    let target = with_margin(used, 50, (reserved / 3).max(1000), CPU_QUANTUM);
    (used > 0 && target < reserved).then_some(target)
}

/// A measured excess warrants protective growth even on an unsuccessful run.
pub fn grown_memory(used: u64) -> u64 {
    with_margin(used, 10, 0, MEMORY_QUANTUM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::defaults::GIB;

    #[test]
    fn shared_targets_respect_floors_headroom_and_overflow() {
        assert_eq!(reduced_memory(GIB, 16 * GIB), Some(4 * GIB));
        assert_eq!(reduced_memory(2 * GIB, 8 * GIB), Some(2816 * MIB));
        assert_eq!(reduced_cpu(1000, 8000), Some(3000));
        assert_eq!(reduced_cpu(1200, 4000), Some(2000));
        for used in [0, u64::MAX] {
            assert_eq!(reduced_cpu(used, u64::MAX), None);
            assert_eq!(reduced_memory(used, u64::MAX), None);
        }
        assert_eq!(grown_memory(u64::MAX), u64::MAX);
    }
}
