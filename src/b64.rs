//! Standard and URL-safe base64 for fixture data and protocol payloads.
//!
//! The encoder is padded and unwrapped. The decoder is deliberately
//! lenient in the ways a written value is in the wild, and strict
//! everywhere else:
//!
//! - ASCII whitespace anywhere is ignored, so a folded vCard value or a
//!   wrapped MIME body decodes;
//! - padding is optional and its length is not checked (`Zg`, `Zg=` and
//!   `Zg==` all decode to `f`), but nothing other than `=` may follow
//!   the first `=`;
//! - unused trailing bits need not be zero (`Zh` decodes to `f`);
//! - a lone trailing character (six bits, which no byte count encodes
//!   to) is truncated input and refused.
//!
//! Three entry points differ in alphabet and whitespace handling: [`decode`]
//! (standard alphabet, any ASCII whitespace), `decode_raw_mail` (Gmail and
//! Graph raw mail: both the standard and URL-safe alphabets, CR / LF
//! folding) and `decode_sasl` (standard alphabet, optional padding).
//! `encode_url` is the unpadded URL-safe form Gmail payloads use.

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

const ENCODER: GeneralPurpose = base64::engine::general_purpose::STANDARD;

const DECODER: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

/// Padded standard base64 of `data`, no line wrapping.
pub fn encode(data: &[u8]) -> String {
    ENCODER.encode(data)
}

/// Decode standard base64 under the module's leniency rules. `None` on
/// any character outside the alphabet, anything but `=` after the first
/// `=`, or truncated input.
pub fn decode(s: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    decode_compact(&compact)
}

/// Unpadded URL-safe base64 for Gmail payloads.
pub fn encode_url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// Decode raw mail for Gmail and Graph, accepting both alphabets and CRLF folding.
pub fn decode_raw_mail(s: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = s
        .bytes()
        .filter_map(|b| match b {
            b'\r' | b'\n' => None,
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            _ => Some(b),
        })
        .collect();
    decode_compact(&compact)
}

/// Decode a SASL response with the standard alphabet and optional padding.
pub(crate) fn decode_sasl(s: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = s
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\r' | b'\n'))
        .collect();
    decode_compact(&compact)
}

fn decode_compact(compact: &[u8]) -> Option<Vec<u8>> {
    let data_len = compact
        .iter()
        .position(|&b| b == b'=')
        .unwrap_or(compact.len());
    if compact[data_len..].iter().any(|&b| b != b'=') {
        return None;
    }
    DECODER.decode(&compact[..data_len]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_known_vectors() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(raw.as_bytes()), enc);
            assert_eq!(decode(enc).as_deref(), Some(raw.as_bytes()));
        }
        assert_eq!(encode(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn decode_keeps_the_lenient_shapes() {
        assert_eq!(decode("Zg").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode("Zg=").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode("Zg====").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode("Zh").as_deref(), Some(&b"f"[..]));
        assert_eq!(decode("Zm9v\r\n YmFy").as_deref(), Some(&b"foobar"[..]));
        assert_eq!(decode("=").as_deref(), Some(&b""[..]));
    }

    #[test]
    fn raw_mail_accepts_both_alphabets_and_folding() {
        for encoded in ["+/8=", "-_8", "+_\r\n8=="] {
            assert_eq!(decode_raw_mail(encoded).as_deref(), Some(&[0xfb, 0xff][..]));
        }
        assert!(decode_raw_mail("Z g==").is_none());
    }

    #[test]
    fn raw_mail_and_sasl_reject_truncated_quanta_and_embedded_padding() {
        for decode in [decode_raw_mail, decode_sasl] {
            for bad in ["Z", "Zm9vY", "Z=g=", "Zg==!"] {
                assert!(decode(bad).is_none(), "{bad}");
            }
        }
        assert_eq!(decode_sasl("Z g=\r\n=").as_deref(), Some(&b"f"[..]));
        assert!(decode_sasl("-_8").is_none());
    }

    #[test]
    fn decode_refuses_corrupt_input() {
        for bad in ["Z", "Zm9vY", "Zg==Zg", "Zg==!", "Zm9v!", "Zm-_"] {
            assert!(decode(bad).is_none(), "{bad}");
        }
    }
}
