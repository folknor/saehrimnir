//! The modified UTF-7 wire spelling of an IMAP4rev1 mailbox (RFC 3501
//! section 5.1.3). The input to the encoder is the projected path.

use base64::Engine as _;
use base64::alphabet::Alphabet;
use base64::engine::general_purpose::{GeneralPurpose, NO_PAD};

const ALPHABET: Alphabet =
    match Alphabet::new("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,") {
        Ok(alphabet) => alphabet,
        Err(_) => panic!("invalid modified base64 alphabet"),
    };
const BASE64: GeneralPurpose = GeneralPurpose::new(&ALPHABET, NO_PAD);

pub(super) fn encode(path: &str) -> String {
    let mut wire = String::with_capacity(path.len());
    let mut shifted = Vec::new();
    for c in path.chars() {
        if (' '..='~').contains(&c) {
            end_shift(&mut wire, &mut shifted);
            if c == '&' {
                wire.push_str("&-");
            } else {
                wire.push(c);
            }
        } else {
            shifted.extend(
                c.encode_utf16(&mut [0; 2])
                    .iter()
                    .flat_map(|u| u.to_be_bytes()),
            );
        }
    }
    end_shift(&mut wire, &mut shifted);
    wire
}

fn end_shift(wire: &mut String, shifted: &mut Vec<u8>) {
    if !shifted.is_empty() {
        wire.push('&');
        BASE64.encode_string(&*shifted, wire);
        wire.push('-');
        shifted.clear();
    }
}

pub(super) fn decode(mut wire: &str) -> Option<String> {
    if !wire.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return None;
    }
    let original = wire;
    let mut path = String::with_capacity(wire.len());
    while let Some((plain, shift)) = wire.split_once('&') {
        path.push_str(plain);
        let (encoded, rest) = shift.split_once('-')?;
        if encoded.is_empty() {
            path.push('&');
        } else {
            let bytes = BASE64.decode(encoded).ok()?;
            let (pairs, remainder) = bytes.as_chunks::<2>();
            if !remainder.is_empty() {
                return None;
            }
            let units = pairs.iter().copied().map(u16::from_be_bytes);
            for c in char::decode_utf16(units) {
                path.push(c.ok()?);
            }
        }
        wire = rest;
    }
    path.push_str(wire);
    // Reject alternate spellings, including superfluous shifts and
    // printable ASCII in shifted runs. Compare before any path folding.
    (!original.contains('&') || encode(&path) == original).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn canonical_mailbox_spellings() {
        for (path, wire) in [
            ("", ""),
            ("R&D", "R&-D"),
            ("\u{e9}/\u{1f600}", "&AOk-/&2D3eAA-"),
            (
                "~peter/mail/\u{53f0}\u{5317}/\u{65e5}\u{672c}\u{8a9e}",
                "~peter/mail/&U,BTFw-/&ZeVnLIqe-",
            ),
            ("\r\n", "&AA0ACg-"),
            ("\u{6a89}", "&aok-"),
        ] {
            assert_eq!(encode(path), wire);
            assert_eq!(decode(wire).as_deref(), Some(path));
        }
    }

    #[test]
    fn refuses_malformed_or_noncanonical_spellings() {
        for wire in [
            "\u{e9}",
            "&",
            "&AOk",
            "&AOk=-",
            "&AOl-",
            "&AA-",
            "&2D0-",
            "&AGE-",
            "&ACY-",
            "&AOk-&AOk-",
            "&A*Ok-",
            "&U/BTFw-",
        ] {
            assert_eq!(decode(wire), None, "{wire:?}");
        }
    }
}
