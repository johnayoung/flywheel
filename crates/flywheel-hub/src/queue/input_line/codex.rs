use super::chars;

pub(super) fn unsent(rows: &[&str]) -> Option<usize> {
    let text = rows.iter().rev().find_map(|r| r.strip_prefix('›'))?.trim();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && text[digits..].starts_with(". ") {
        return None;
    }
    Some(chars([text]))
}
