use super::{chars, is_rule};

pub(super) fn unsent(rows: &[&str]) -> Option<usize> {
    let bottom = rows.iter().rposition(|r| is_rule(r))?;
    let top = rows[..bottom].iter().rposition(|r| is_rule(r))?;
    let body = &rows[top + 1..bottom];
    let first = body.first()?.strip_prefix('❯')?;
    Some(chars(
        std::iter::once(first).chain(body[1..].iter().copied()),
    ))
}
