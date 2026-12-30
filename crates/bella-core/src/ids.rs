//! Stable identifiers. Paths, hostnames and account names are labels and
//! never stand in for these.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::io;
use std::str::FromStr;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("expected an id starting with `{expected}_`, got `{got}`")]
    WrongPrefix { expected: &'static str, got: String },
    #[error("malformed id `{0}`")]
    Malformed(String),
    #[error("malformed sha-256 digest `{0}`")]
    BadDigest(String),
}

#[inline]
fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name([u8; $prefix.len() + 1 + 32]);

        impl $name {
            pub const PREFIX: &'static str = $prefix;
            const LEN: usize = $prefix.len() + 1 + 32;

            #[inline]
            fn from_hex_bytes(hex_src: &[u8; 16]) -> Self {
                let mut buf = [0u8; Self::LEN];
                let p = $prefix.as_bytes();
                buf[..p.len()].copy_from_slice(p);
                buf[p.len()] = b'_';
                let _ = hex::encode_to_slice(hex_src, &mut buf[p.len() + 1..]);
                Self(buf)
            }

            /// A new time-ordered identifier.
            pub fn generate() -> Self {
                Self::from_hex_bytes(uuid::Uuid::now_v7().as_bytes())
            }

            /// A stable identifier derived from `seed`: the same seed always
            /// gives the same id.
            pub fn derive(seed: &[u8]) -> Self {
                let hash = Sha256::digest(seed);
                let mut half = [0u8; 16];
                half.copy_from_slice(&hash[..16]);
                Self::from_hex_bytes(&half)
            }

            pub fn parse(s: &str) -> Result<Self, IdError> {
                let rest = s
                    .strip_prefix(concat!($prefix, "_"))
                    .ok_or_else(|| IdError::WrongPrefix {
                        expected: $prefix,
                        got: s.to_string(),
                    })?;
                if rest.len() == 32 && is_lower_hex(rest.as_bytes()) {
                    let mut buf = [0u8; Self::LEN];
                    buf.copy_from_slice(s.as_bytes());
                    Ok(Self(buf))
                } else {
                    Err(IdError::Malformed(s.to_string()))
                }
            }

            #[inline]
            pub fn as_str(&self) -> &str {
                // Every constructor guarantees pure ASCII bytes.
                std::str::from_utf8(&self.0).unwrap_or("")
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&self.as_str())
                    .finish()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct IdVisitor;
                impl serde::de::Visitor<'_> for IdVisitor {
                    type Value = $name;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "a {} identifier string", stringify!($name))
                    }

                    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        $name::parse(v).map_err(E::custom)
                    }
                }
                deserializer.deserialize_str(IdVisitor)
            }
        }

        impl FromStr for $name {
            type Err = IdError;
            fn from_str(s: &str) -> Result<Self, IdError> {
                Self::parse(s)
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;
            fn try_from(s: String) -> Result<Self, IdError> {
                Self::parse(&s)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.as_str().to_string()
            }
        }
    };
}

id_type!(
    /// Administrative boundary of one fleet.
    FleetId,
    "flt"
);
id_type!(
    /// One worker installation. Stable across reboots; never derived from a hostname.
    MachineId,
    "mch"
);
id_type!(
    /// One boot of a machine. Process identities from another boot are invalid.
    BootId,
    "boot"
);
id_type!(
    /// A human, automation or service identity.
    PrincipalId,
    "prn"
);
id_type!(
    /// A logical project, independent of any checkout path.
    ProjectId,
    "prj"
);
id_type!(
    /// One coding session, used for attribution and fair sharing.
    SessionId,
    "ses"
);
id_type!(
    /// User intent for one snapshot and one frozen specification.
    JobId,
    "job"
);
id_type!(
    /// One execution of a job.
    AttemptId,
    "att"
);
id_type!(
    /// A running app/services/debug context that outlives its build steps.
    EnvironmentId,
    "env"
);
id_type!(
    /// A quantitative or exclusive resource allocation.
    ReservationId,
    "rsv"
);
id_type!(
    /// One output with provenance.
    ArtifactId,
    "art"
);
id_type!(
    /// One controller-to-worker command; duplicates are acknowledged idempotently.
    CommandId,
    "cmd"
);
id_type!(
    /// A durable request to create cloud capacity.
    CloudIntentId,
    "cld"
);

/// SHA-256 content digest, lowercase hex.
///
/// Backed by `Arc<[u8; 64]>` so every `Digest` and `SnapshotId` is an 8-byte
/// thin pointer: `Clone` is an atomic refcount bump with zero heap allocation,
/// `Entry::File` in large manifests saves 56 bytes per file, and `StoreError`
/// stays compact (32 bytes).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest(Arc<[u8; 64]>);

impl Digest {
    pub fn parse(s: &str) -> Result<Self, IdError> {
        if s.len() == 64 && is_lower_hex(s.as_bytes()) {
            let mut buf = [0u8; 64];
            buf.copy_from_slice(s.as_bytes());
            Ok(Self(Arc::new(buf)))
        } else {
            Err(IdError::BadDigest(s.to_string()))
        }
    }

    pub fn of_bytes(bytes: &[u8]) -> Self {
        let mut buf = [0u8; 64];
        let _ = hex::encode_to_slice(Sha256::digest(bytes), &mut buf);
        Self(Arc::new(buf))
    }

    /// Construct a digest from its raw 32-byte SHA-256 value.
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let mut buf = [0u8; 64];
        let _ = hex::encode_to_slice(bytes, &mut buf);
        Self(Arc::new(buf))
    }

    /// Decode the digest to its raw 32-byte SHA-256 value.
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        // Every constructor guarantees 64 lowercase hex bytes.
        let _ = hex::decode_to_slice(self.0.as_slice(), &mut out);
        out
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        // Every constructor guarantees pure ASCII hex bytes.
        std::str::from_utf8(self.0.as_slice()).unwrap_or("")
    }

    /// First two hex characters, used as a fan-out directory name.
    #[inline]
    pub fn shard(&self) -> &str {
        &self.as_str()[..2]
    }

    /// Abbreviated form for display only.
    #[inline]
    pub fn short(&self) -> &str {
        &self.as_str()[..12]
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Digest").field(&self.as_str()).finish()
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DigestVisitor;
        impl serde::de::Visitor<'_> for DigestVisitor {
            type Value = Digest;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 64-character lowercase hex SHA-256 digest")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Digest::parse(v).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(DigestVisitor)
    }
}

impl FromStr for Digest {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, IdError> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Digest {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, IdError> {
        Self::parse(&s)
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> String {
        d.as_str().to_string()
    }
}

/// Incremental SHA-256. Hash the bytes that are actually retained or sent,
/// never a second read of a mutable file.
#[derive(Default)]
pub struct DigestWriter {
    hasher: Sha256,
    len: u64,
}

impl DigestWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.len += bytes.len() as u64;
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn finish(self) -> (Digest, u64) {
        let mut buf = [0u8; 64];
        let _ = hex::encode_to_slice(self.hasher.finalize(), &mut buf);
        (Digest(Arc::new(buf)), self.len)
    }
}

impl io::Write for DigestWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Identity of an immutable source snapshot: the digest of its canonical manifest.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(pub Digest);

impl SnapshotId {
    pub fn digest(&self) -> &Digest {
        &self.0
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_reject_foreign_prefixes() {
        let job = JobId::generate();
        assert_eq!(JobId::parse(job.as_str()).unwrap(), job);
        assert!(matches!(
            AttemptId::parse(job.as_str()),
            Err(IdError::WrongPrefix { .. })
        ));
        assert!(JobId::parse("job_xyz").is_err());
        let json = serde_json::to_string(&job).unwrap();
        assert_eq!(serde_json::from_str::<JobId>(&json).unwrap(), job);
        assert!(serde_json::from_str::<JobId>("\"job_nope\"").is_err());
        assert_eq!(BootId::derive(b"x"), BootId::derive(b"x"));
        assert_ne!(BootId::derive(b"x"), BootId::derive(b"y"));
        assert!(BootId::parse(BootId::derive(b"x").as_str()).is_ok());
    }

    #[test]
    fn digest_matches_known_vector() {
        let d = Digest::of_bytes(b"abc");
        assert_eq!(
            d.as_str(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut w = DigestWriter::new();
        w.update(b"a");
        w.update(b"bc");
        assert_eq!(w.finish(), (d.clone(), 3));
        assert_eq!(Digest::from_bytes(&d.to_bytes()), d);
        assert!(Digest::parse("ABC").is_err());
    }
}
