//! The injected runtime as the edition of the crate under test spells it.

use std::borrow::Cow;

/// What the runtime says in edition 2024, and what every compiler takes before it.
const OLDER_SPELLING: [(&str, &str); 3] = [
    ("unsafe extern \"C\" {", "extern \"C\" {"),
    (
        "unsafe(link_section = \"__DATA,__mod_init_func\")",
        "link_section = \"__DATA,__mod_init_func\"",
    ),
    (
        "unsafe(link_section = \".init_array\")",
        "link_section = \".init_array\"",
    ),
];

/// The runtime for a crate of `edition`.
///
/// Edition 2024 requires `unsafe extern` and `#[unsafe(link_section)]`. The earlier ones
/// accept both only from Rust 1.82 on, and a crate is built with whatever compiler it has.
pub(crate) fn runtime_source(edition: &str) -> Cow<'static, str> {
    if !matches!(edition, "2015" | "2018" | "2021") {
        return crate::RUNTIME_SOURCE.into();
    }
    OLDER_SPELLING
        .iter()
        .fold(crate::RUNTIME_SOURCE.to_owned(), |source, (new, old)| {
            source.replace(new, old)
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_that_an_older_edition_needs_changed_is_in_the_runtime() {
        for (new, old) in OLDER_SPELLING {
            assert_eq!(crate::RUNTIME_SOURCE.matches(new).count(), 1, "{new}");
            for edition in ["2015", "2018", "2021"] {
                let source = runtime_source(edition);
                assert!(!source.contains(new), "{edition}: {new}");
                assert!(source.contains(old), "{edition}: {old}");
            }
        }
        assert_eq!(runtime_source("2024"), crate::RUNTIME_SOURCE);
        // An edition this version does not know is a later one.
        assert_eq!(runtime_source("2027"), crate::RUNTIME_SOURCE);
    }
}
