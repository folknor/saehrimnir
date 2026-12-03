//! Standard (RFC 4648 section 4) base64, the one codec every surface
//! that speaks the standard alphabet goes through: contact photos (vCard
//! `PHOTO`, `data:` URIs, People `photoBytes`, Graph contact photos),
//! fixture-authored inline bytes and the Gmail Pub/Sub envelope.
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
    fn decode_refuses_corrupt_input() {
        for bad in ["Z", "Zm9vY", "Zg==Zg", "Zg==!", "Zm9v!", "Zm-_"] {
            assert!(decode(bad).is_none(), "{bad}");
        }
    }
}
