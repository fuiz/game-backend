//! Telling apart what people typed by what it looks like.

/// Characters that show nothing, or turn around the text after them.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{34F}'
            | '\u{61C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    ) || (c.is_control() && !c.is_whitespace())
}

/// `text` without invisible characters, and with one plain space for every run
/// of spaces of any kind.
pub(crate) fn tidy(text: &str) -> String {
    let mut visible = String::with_capacity(text.len());
    for c in text.chars().filter(|&c| !is_invisible(c)) {
        // The two joiners shape emoji and Arabic, Persian and Indic letters.
        // After a Latin, Greek or Cyrillic letter they show nothing.
        let joins = visible.chars().next_back().is_some_and(|before| before >= '\u{590}');
        if joins || !matches!(c, '\u{200C}' | '\u{200D}') {
            visible.push(c);
        }
    }
    let mut tidied = String::with_capacity(visible.len());
    for word in visible.split_whitespace() {
        if !tidied.is_empty() {
            tidied.push(' ');
        }
        tidied.push_str(word);
    }
    tidied
}

/// [`tidy`], with one kind of dash. Word turns a typed "-5" into "–5", and
/// some keyboards write a real minus sign.
pub(crate) fn tidy_dashes(text: &str) -> String {
    tidy(text).replace(
        |c| {
            matches!(
                c,
                '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FE58}' | '\u{FE63}' | '\u{FF0D}'
            )
        },
        "-",
    )
}

/// [`tidy_dashes`], with straight apostrophes. Phones type the curly one and
/// most keyboards the straight one, so which it was says nothing.
pub(crate) fn plain(text: &str) -> String {
    tidy_dashes(text).replace(['\u{2018}', '\u{2019}', '\u{2BC}'], "'")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn what_looks_alike_is_alike() {
        for (typed, meant) in [
            ("  New\u{A0} \t York\n", "New York"),
            ("New\u{202F}York", "New York"),
            ("\u{FEFF}Par\u{AD}is\u{200B}", "Paris"),
            ("\u{202E}Ann", "Ann"),
            ("An\u{200C}n\u{200D}", "Ann"),
            ("\u{2212}5", "-5"),
            ("1914\u{2013}18", "1914-18"),
            ("don\u{2019}t", "don't"),
            ("\u{200B}\u{2060}", ""),
        ] {
            assert_eq!(plain(typed), meant, "{typed:?}");
        }
    }

    #[test]
    fn joiners_that_shape_what_is_shown_stay() {
        for shown in [
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645}",
            "\u{2764}\u{FE0F}\u{200D}\u{1F525}",
        ] {
            assert_eq!(plain(shown), shown);
        }
    }
}
