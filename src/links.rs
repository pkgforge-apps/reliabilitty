//! Detects clickable URLs in rendered terminal text.

/// True when `ch` can appear inside a link token.
#[inline]
pub(crate) fn is_token_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !ch.is_control()
        && !matches!(ch, '<' | '>' | '"' | '\'' | '`' | '|' | '\\')
}

#[inline]
fn is_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

#[inline]
fn is_candidate_boundary(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.' | '_' | '/' | '@' | '%' | '\\'))
}

#[inline]
fn is_www_boundary(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '@' | '%' | '\\'))
}

fn is_colon_scheme(scheme: &[u8]) -> bool {
    const SCHEMES: &[&[u8]] = &[
        b"mailto", b"file", b"magnet", b"tel", b"news", b"xmpp", b"sms", b"sip",
    ];
    SCHEMES
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
}

fn starts_www(bytes: &[u8], index: usize) -> bool {
    bytes.len() >= index + 4 && bytes[index..index + 4].eq_ignore_ascii_case(b"www.")
}

#[derive(Clone, Copy)]
struct Candidate {
    start: usize,
    content_start: usize,
}

/// Finds the byte range of the URL containing the character at offset `at`
/// within `text`. Trailing sentence punctuation and unmatched brackets are
/// excluded.
pub fn find_url_range(text: &str, at: usize) -> Option<(usize, usize)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    let clicked = text[at..].chars().next()?;
    if !is_token_char(clicked) {
        return None;
    }
    let start = text[..at]
        .char_indices()
        .rev()
        .find(|(_, ch)| !is_token_char(*ch))
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    let end = text[at..]
        .char_indices()
        .find(|(_, ch)| !is_token_char(*ch))
        .map_or(text.len(), |(index, _)| at + index);
    let token = &text[start..end];
    let at_in_token = at - start;
    let bytes = token.as_bytes();
    let mut best: Option<Candidate> = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_alphabetic() {
            let previous = (index > 0).then(|| token[..index].chars().next_back().unwrap());
            if best.is_none() && previous.is_none_or(is_candidate_boundary) && index <= at_in_token
            {
                let mut scheme_end = index + 1;
                while scheme_end < bytes.len() && is_scheme_byte(bytes[scheme_end]) {
                    scheme_end += 1;
                }
                if scheme_end < bytes.len() && bytes[scheme_end] == b':' {
                    let content_start = if bytes.get(scheme_end + 1) == Some(&b'/')
                        && bytes.get(scheme_end + 2) == Some(&b'/')
                    {
                        Some(scheme_end + 3)
                    } else if is_colon_scheme(&bytes[index..scheme_end]) {
                        Some(scheme_end + 1)
                    } else {
                        None
                    };
                    if let Some(content_start) = content_start
                        && content_start < bytes.len()
                    {
                        best = Some(Candidate {
                            start: index,
                            content_start,
                        });
                    }
                }
            }
            if best.is_none()
                && previous.is_none_or(is_www_boundary)
                && starts_www(bytes, index)
                && index + 4 < bytes.len()
                && index <= at_in_token
            {
                best = Some(Candidate {
                    start: index,
                    content_start: index + 4,
                });
            }
        }
        index += 1;
    }
    let candidate = best?;
    let mut candidate_end = token.len();
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for (offset, ch) in token[candidate.start..].char_indices() {
        let stop = match ch {
            '(' => {
                parens += 1;
                false
            }
            ')' => {
                if parens == 0 {
                    true
                } else {
                    parens -= 1;
                    false
                }
            }
            '[' => {
                brackets += 1;
                false
            }
            ']' => {
                if brackets == 0 {
                    true
                } else {
                    brackets -= 1;
                    false
                }
            }
            '{' => {
                braces += 1;
                false
            }
            '}' => {
                if braces == 0 {
                    true
                } else {
                    braces -= 1;
                    false
                }
            }
            _ => false,
        };
        if stop {
            candidate_end = candidate.start + offset;
            break;
        }
    }
    while let Some(ch) = token[..candidate_end].chars().next_back() {
        if matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | '*') {
            candidate_end -= ch.len_utf8();
        } else {
            break;
        }
    }
    if at_in_token >= candidate_end || candidate_end <= candidate.content_start {
        return None;
    }
    Some((start + candidate.start, start + candidate_end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url_at<'a>(text: &'a str, needle: &str) -> Option<&'a str> {
        let at = text.find(needle).unwrap();
        let (start, end) = find_url_range(text, at)?;
        Some(&text[start..end])
    }

    #[test]
    fn finds_http_urls_and_trims_punctuation() {
        assert_eq!(
            url_at("see https://example.com/path?q=1.", "example"),
            Some("https://example.com/path?q=1")
        );
        assert_eq!(
            url_at("(https://example.com/a_(b))", "example"),
            Some("https://example.com/a_(b)")
        );
        assert_eq!(
            url_at("<http://example.com/x>,", "example"),
            Some("http://example.com/x")
        );
        assert_eq!(
            url_at("[text](https://example.com/x)", "example"),
            Some("https://example.com/x")
        );
        assert_eq!(
            url_at("[link](https://example.com)(more)", "example"),
            Some("https://example.com")
        );
        assert_eq!(
            url_at("https://example.com]foo", "example"),
            Some("https://example.com")
        );
    }

    #[test]
    fn keeps_outer_url_and_accepts_prefix_punctuation() {
        assert_eq!(
            url_at("https://example.com/?u=www.foo.com", "foo"),
            Some("https://example.com/?u=www.foo.com")
        );
        assert_eq!(
            url_at("url:https://example.com", "example"),
            Some("https://example.com")
        );
        assert_eq!(
            url_at("...www.example.com", "example"),
            Some("www.example.com")
        );
    }

    #[test]
    fn finds_www_and_colon_schemes() {
        assert_eq!(
            url_at("visit www.example.com.", "example"),
            Some("www.example.com")
        );
        assert_eq!(
            url_at("mail mailto:user@example.com now", "user"),
            Some("mailto:user@example.com")
        );
        assert_eq!(
            url_at("file at file:///tmp/a.rs", "tmp"),
            Some("file:///tmp/a.rs")
        );
        assert_eq!(
            url_at("file at file:/tmp/a.rs", "tmp"),
            Some("file:/tmp/a.rs")
        );
    }

    #[test]
    fn ignores_non_links_and_allows_unicode_paths() {
        assert_eq!(find_url_range("hello world", 2), None);
        assert_eq!(find_url_range("foo:bar", 1), None);
        assert_eq!(find_url_range("https://", 2), None);
        assert_eq!(find_url_range("www.", 1), None);
        assert_eq!(
            url_at("https://example.com/\u{4e16}\u{754c}", "example"),
            Some("https://example.com/\u{4e16}\u{754c}")
        );
    }

    #[test]
    fn requires_click_inside_link() {
        let text = "see https://example.com now";
        assert_eq!(find_url_range(text, 0), None);
        assert_eq!(find_url_range(text, text.len() - 1), None);
        let end = text.find(" now").unwrap();
        assert_eq!(url_at(text, "example"), Some("https://example.com"));
        assert_eq!(find_url_range(text, end - 1), Some((4, end)));
        assert_eq!(find_url_range(text, end), None);
    }
}
