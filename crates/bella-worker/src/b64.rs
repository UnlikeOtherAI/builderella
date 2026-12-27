//! Standard base64 (RFC 4648 §4, with padding) for log chunk payloads.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `bytes` as padded standard base64.
pub(crate) fn encode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for &[b0, b1, b2] in chunks {
        out.extend_from_slice(&[
            ALPHABET[usize::from(b0 >> 2)],
            ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
            ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
            ALPHABET[usize::from(b2 & 0x3f)],
        ]);
    }
    match rem {
        [b0] => {
            out.extend_from_slice(&[
                ALPHABET[usize::from(b0 >> 2)],
                ALPHABET[usize::from((b0 & 0x03) << 4)],
                b'=',
                b'=',
            ]);
        }
        [b0, b1] => {
            out.extend_from_slice(&[
                ALPHABET[usize::from(b0 >> 2)],
                ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
                ALPHABET[usize::from((b1 & 0x0f) << 2)],
                b'=',
            ]);
        }
        _ => {}
    }
    // Only ASCII bytes were pushed.
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::encode;

    #[test]
    fn matches_the_rfc_vectors() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, encoded) in vectors {
            assert_eq!(encode(plain.as_bytes()), encoded);
        }
        assert_eq!(encode(&[0xff, 0xfe, 0xfd]), "//79");
    }
}
