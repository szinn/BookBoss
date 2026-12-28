/// Normalize a name string: trim edges and collapse interior whitespace runs
/// to a single space. Ensures `"A  B"` and `"A B"` resolve identically.
pub fn normalize_name(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The most bytes of an error text that are stored.
pub const MAX_ERROR_BYTES: usize = 60_000;

/// Makes an error text storable in every database. It can contain text from a
/// damaged book, and a job whose error can't be saved blocks the queue.
/// Postgres rejects NUL characters; MySQL and MariaDB reject more than 65,535
/// bytes; a database without full Unicode support rejects some non-ASCII
/// characters. NUL characters are removed and non-ASCII ones are written as
/// escapes such as `\u{65e5}`, so the result is ASCII.
pub fn storable_error(error: &str) -> String {
    let mut text = String::new();
    for c in error.chars().filter(|&c| c != '\0') {
        if c.is_ascii() {
            text.push(c);
        } else {
            text.extend(c.escape_unicode());
        }
    }
    text.truncate(MAX_ERROR_BYTES);
    text
}

#[cfg(test)]
mod tests {
    use super::{MAX_ERROR_BYTES, normalize_name, storable_error};

    #[test]
    fn normalize_name_already_normal() {
        assert_eq!(normalize_name("J.K. Rowling"), "J.K. Rowling");
    }

    #[test]
    fn normalize_name_collapses_interior_spaces() {
        assert_eq!(normalize_name("A  B"), "A B");
    }

    #[test]
    fn normalize_name_trims_leading_and_trailing() {
        assert_eq!(normalize_name("  Foo  "), "Foo");
    }

    #[test]
    fn normalize_name_empty_string() {
        assert_eq!(normalize_name(""), "");
    }

    #[test]
    fn storable_error_keeps_ascii_text() {
        let longest = "x".repeat(MAX_ERROR_BYTES);
        for text in ["", "Validation error: \"a\\b\"\r\n\tat 'c'\x7f", &longest] {
            assert_eq!(storable_error(text), text);
        }
    }

    #[test]
    fn storable_error_removes_nul_characters() {
        assert_eq!(storable_error("\0a\0\0b\0"), "ab");
    }

    #[test]
    fn storable_error_escapes_non_ascii_characters() {
        assert_eq!(storable_error("größer als 日 \u{80} 📚"), r"gr\u{f6}\u{df}er als \u{65e5} \u{80} \u{1f4da}");
    }

    #[test]
    fn storable_error_cuts_long_text() {
        let text = "x".repeat(MAX_ERROR_BYTES + 1);
        assert_eq!(storable_error(&text), "x".repeat(MAX_ERROR_BYTES));
    }

    #[test]
    fn storable_error_cuts_after_removing_and_escaping() {
        // 3 bytes each as UTF-8, 8 as an escape.
        let stored = storable_error(&format!("\0{}", "日".repeat(10_000)));
        assert_eq!(stored, r"\u{65e5}".repeat(MAX_ERROR_BYTES / 8));
    }
}
