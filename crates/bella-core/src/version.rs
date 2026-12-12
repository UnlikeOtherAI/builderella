//! Loose version matching for toolchain capabilities.
//!
//! Toolchain versions are not strict semver (`16.2`, `21.0.4+7`,
//! `1.89.0-nightly`), so this compares dotted numeric prefixes and ignores
//! any suffix after the first character that is neither a digit nor a dot.
//!
//! Requirement grammar, comma separated, all terms must hold:
//! `>=1.80`, `>1.80`, `<=17`, `<18`, `=16.2`, or a bare prefix such as `17`
//! (matches `17`, `17.0.9`, not `170`).

use std::cmp::Ordering;

/// Zero-allocation iterator over the dotted numeric prefix of a version string.
struct Parts<'a> {
    rest: &'a str,
}

impl<'a> Parts<'a> {
    fn new(version: &'a str) -> Self {
        let bytes = version.as_bytes();
        let mut end = 0;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        Self {
            rest: &version[..end],
        }
    }
}

impl Iterator for Parts<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let (part, next_rest) = match self.rest.split_once('.') {
                Some((p, r)) => (p, r),
                None => (self.rest, ""),
            };
            self.rest = next_rest;
            if !part.is_empty() {
                return Some(part.parse::<u64>().unwrap_or(u64::MAX));
            }
        }
    }
}

/// Compare two versions numerically; missing components count as zero.
pub fn compare(a: &str, b: &str) -> Ordering {
    let mut ia = Parts::new(a);
    let mut ib = Parts::new(b);
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return Ordering::Equal,
            (x, y) => {
                let cmp = x.unwrap_or(0).cmp(&y.unwrap_or(0));
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
        }
    }
}

fn has_prefix(version: &str, prefix: &str) -> bool {
    let mut iv = Parts::new(version);
    let mut ip = Parts::new(prefix);
    let Some(first_p) = ip.next() else {
        return false;
    };
    if iv.next() != Some(first_p) {
        return false;
    }
    for p in ip {
        if iv.next() != Some(p) {
            return false;
        }
    }
    true
}

/// Does `version` satisfy `requirement`? An empty requirement always holds.
pub fn satisfies(version: &str, requirement: &str) -> bool {
    requirement
        .split(',')
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .all(|term| {
            type Accept = fn(Ordering) -> bool;
            let ops: [(&str, Accept); 5] = [
                (">=", |o| o != Ordering::Less),
                ("<=", |o| o != Ordering::Greater),
                (">", |o| o == Ordering::Greater),
                ("<", |o| o == Ordering::Less),
                ("=", |o| o == Ordering::Equal),
            ];
            for (op, accept) in ops {
                if let Some(rest) = term.strip_prefix(op) {
                    return accept(compare(version, rest.trim()));
                }
            }
            has_prefix(version, term)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparisons() {
        assert!(satisfies("1.89.0", ">=1.85"));
        assert!(!satisfies("1.84.1", ">=1.85"));
        assert!(satisfies("21.0.4+7", "21"));
        assert!(!satisfies("170.1", "17"));
        assert!(satisfies("16.2", ">=16, <17"));
        assert!(!satisfies("17.0", ">=16, <17"));
        assert!(satisfies("14.2", "=14.2.0"));
        assert!(satisfies("anything", ""));
        assert!(!satisfies("", "17"));
    }
}
