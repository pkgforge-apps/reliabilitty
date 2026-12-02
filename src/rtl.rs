//! Finds right-to-left runs on a row of cells and splits them into pieces.

/// True for letters of right-to-left scripts (Hebrew, Arabic, Syriac, Thaana
/// and the Arabic presentation forms).
pub fn is_rtl_letter(ch: char) -> bool {
    matches!(ch as u32, 0x0590..=0x08ff | 0xfb1d..=0xfdff | 0xfe70..=0xfeff) && !is_digit(ch)
}

/// True for the Arabic script blocks, whose letters join and need shaping.
fn is_arabic(ch: char) -> bool {
    matches!(ch as u32, 0x0600..=0x06ff | 0x0750..=0x077f | 0x08a0..=0x08ff | 0xfb50..=0xfdff | 0xfe70..=0xfeff)
        && !is_digit(ch)
}

fn is_digit(ch: char) -> bool {
    ch.is_ascii_digit() || matches!(ch as u32, 0x0660..=0x0669 | 0x06f0..=0x06f9)
}

/// Appends the half-open column ranges of every run of `chars` that is laid
/// out right to left. A run starts and ends on an RTL letter; digits, spaces
/// and punctuation between letters belong to it.
pub fn runs(chars: &[char], out: &mut Vec<(usize, usize)>) {
    let mut i = 0;
    while i < chars.len() {
        if !is_rtl_letter(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i + 1;
        while i < chars.len()
            && (is_rtl_letter(chars[i]) || is_digit(chars[i]) || is_neutral(chars[i]))
        {
            i += 1;
            if is_rtl_letter(chars[i - 1]) || is_digit(chars[i - 1]) {
                end = i;
            }
        }
        out.push((start, end));
    }
}

fn is_neutral(ch: char) -> bool {
    !ch.is_alphanumeric() && ch != '\0'
}

/// Returns where the piece starting at `start` ends, and whether it is a
/// stretch of Arabic-script letters that must be shaped as one unit. Other
/// pieces are digit sequences, which keep their order, or single cells.
pub fn piece(chars: &[char], start: usize, end: usize) -> (usize, bool) {
    let kind = |ch: char| (is_arabic(ch), is_digit(ch));
    let first = kind(chars[start]);
    if !first.0 && !first.1 {
        return (start + 1, false);
    }
    let mut next = start + 1;
    while next < end && kind(chars[next]) == first {
        next += 1;
    }
    (next, first.0)
}

/// The run containing `col`, if any.
pub fn run_at(runs: &[(usize, usize)], col: usize) -> Option<(usize, usize)> {
    runs.iter()
        .copied()
        .find(|&(start, end)| (start..end).contains(&col))
}

/// Maps a logical column to the column it is drawn in: cells of a run are
/// mirrored inside the run's span.
pub fn mirror(runs: &[(usize, usize)], col: usize) -> usize {
    run_at(runs, col).map_or(col, |(start, end)| start + end - 1 - col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(text: &str) -> Vec<(usize, usize)> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        runs(&chars, &mut out);
        out
    }

    #[test]
    fn latin_text_has_no_runs() {
        assert!(find("hello 123, world").is_empty());
    }

    #[test]
    fn run_spans_words_and_trims_trailing_neutrals() {
        assert_eq!(find("ab \u{645}\u{631} \u{628}\u{627}! cd"), [(3, 8)]);
    }

    #[test]
    fn digits_inside_a_run_belong_to_it_but_leading_digits_do_not() {
        assert_eq!(find("12 \u{645} 34 \u{631}"), [(3, 9)]);
    }

    #[test]
    fn latin_letters_split_runs() {
        assert_eq!(find("\u{645}x\u{631}"), [(0, 1), (2, 3)]);
    }

    #[test]
    fn hebrew_is_a_run_but_is_not_shaped() {
        let chars: Vec<char> = "\u{5d0}\u{5d1}".chars().collect();
        assert_eq!(find("\u{5d0}\u{5d1}"), [(0, 2)]);
        assert_eq!(piece(&chars, 0, 2), (1, false));
    }

    #[test]
    fn pieces_group_arabic_letters_and_digit_sequences() {
        let chars: Vec<char> = "\u{645}\u{631}12 \u{628}".chars().collect();
        assert_eq!(piece(&chars, 0, 6), (2, true));
        assert_eq!(piece(&chars, 2, 6), (4, false));
        assert_eq!(piece(&chars, 4, 6), (5, false));
        assert_eq!(piece(&chars, 5, 6), (6, true));
    }

    #[test]
    fn mirror_reverses_columns_inside_a_run_only() {
        let runs = [(2, 6)];
        assert_eq!(mirror(&runs, 1), 1);
        assert_eq!(mirror(&runs, 2), 5);
        assert_eq!(mirror(&runs, 4), 3);
        assert_eq!(mirror(&runs, 6), 6);
    }
}
