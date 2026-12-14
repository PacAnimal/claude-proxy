/// At most `max_chars` characters of `text`, cut on a character boundary.
#[must_use]
pub fn head(text: &str, max_chars: usize) -> &str {
    text.char_indices().nth(max_chars).map_or(text, |(cut, _)| &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_never_cuts_a_character_in_half() {
        assert_eq!(head("æøå", 2), "æø");
        assert_eq!(head("ab", 5), "ab");
    }
}
