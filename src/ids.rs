//! IDs that scripts use to name things (cards, locations): letters, digits,
//! `_` and `-`, so they're easy to write and stay the same when what they
//! name is renamed.

/// Whether `id` is a valid ID.
pub fn valid(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// An ID made from a name: lower case, letters such as æ, ø and å made
/// plain, and the rest `_` (`Bad 1.etg` → `bad_1_etg`). `fallback` if
/// nothing is left.
pub fn suggested(text: &str, fallback: &str) -> String {
    let mut id = String::new();
    for c in text.trim().chars().flat_map(char::to_lowercase) {
        let plain = match c {
            'æ' | 'ä' => "ae",
            'ø' | 'ö' => "o",
            'å' | 'à' | 'á' | 'â' => "a",
            'é' | 'è' | 'ê' | 'ë' => "e",
            'ü' | 'ú' => "u",
            _ => "",
        };
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !plain.is_empty() {
            id.push_str(plain);
        } else if !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_matches('_').to_string();
    if id.is_empty() { fallback.into() } else { id }
}

/// [`suggested`], made unique (ignoring case) among `taken` with `_2`, `_3`, ….
pub fn suggested_unique<'a>(
    text: &str,
    fallback: &str,
    taken: impl Iterator<Item = &'a str> + Clone,
) -> String {
    let base = suggested(text, fallback);
    let free = |id: &str| !taken.clone().any(|t| t.eq_ignore_ascii_case(id));
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}_{n}"))
        .find(|id| free(id))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_suggested_from_names() {
        assert_eq!(suggested("Bad 1.etg", "x"), "bad_1_etg");
        assert_eq!(suggested("Kjøkken", "x"), "kjokken");
        assert_eq!(suggested("Vær +12h", "x"), "vaer_12h");
        assert_eq!(suggested("  ", "location"), "location");
        let taken = ["stue", "Stue_2"];
        assert_eq!(
            suggested_unique("Stue", "x", taken.iter().copied()),
            "stue_3"
        );
        assert_eq!(suggested_unique("Bad", "x", taken.iter().copied()), "bad");
        assert!(valid("bad_1-etg") && !valid("Bad 1") && !valid(""));
    }
}
