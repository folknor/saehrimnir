//! Registered string collations used by DAV matching and JMAP sorting.

use std::cmp::Ordering;

#[derive(Clone, Copy)]
pub(crate) enum Collation {
    Ascii,
    Octet,
    Unicode,
}

pub(crate) const NAMED_COLLATIONS: [(&str, Collation); 3] = [
    ("i;ascii-casemap", Collation::Ascii),
    ("i;octet", Collation::Octet),
    ("i;unicode-casemap", Collation::Unicode),
];

impl Collation {
    pub(crate) fn key(self, value: &str) -> String {
        match self {
            Self::Octet => value.to_owned(),
            Self::Ascii => value.to_ascii_uppercase(),
            Self::Unicode => {
                // RFC 5051 applies simple titlecase before compatibility
                // decomposition and permits an NFKD library routine.
                let case = icu_casemap::CaseMapperBorrowed::new();
                let titlecased: String =
                    value.chars().map(|ch| case.simple_titlecase(ch)).collect();
                icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd()
                    .normalize(&titlecased)
                    .into_owned()
            }
        }
    }

    pub(crate) fn compare(self, a: &str, b: &str) -> Ordering {
        match self {
            Self::Octet => a.cmp(b),
            Self::Ascii => a
                .bytes()
                .map(|byte| byte.to_ascii_uppercase())
                .cmp(b.bytes().map(|byte| byte.to_ascii_uppercase())),
            Self::Unicode => self.key(a).cmp(&self.key(b)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Collation;

    #[test]
    fn ascii_casemap_uppercases_only_ascii_before_ordering() {
        let ascii = Collation::Ascii;
        assert!(ascii.compare("a", "_").is_lt());
        assert!(ascii.compare("A", "a").is_eq());
        assert!(ascii.compare("\u{c9}", "\u{e9}").is_lt());
    }
}
