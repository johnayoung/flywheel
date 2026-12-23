use super::{chars, is_rule};

const MODE_HINT: [&str; 3] = ["(shift+tab", "to", "cycle)"];
const CUT: &str = "...";
const CUT_SLACK: usize = 4;
const DIALOG_FOOTER: &str = "↑/↓ Navigate";
const COMPLETION_FOOTER: &str = "tab Complete";

pub(super) fn menu(rows: &[&str]) -> bool {
    let mut foot = rows.iter().rev().filter(|r| !r.trim().is_empty()).take(4);
    foot.any(|r| r.contains(DIALOG_FOOTER) && !r.contains(COMPLETION_FOOTER))
}

fn typed<'a>(rows: &[&'a str]) -> Option<Vec<&'a str>> {
    if menu(rows) {
        return None;
    }
    let rules: Vec<usize> = (0..rows.len()).filter(|&i| is_rule(rows[i])).collect();
    let (top, bottom) =
        rules
            .windows(2)
            .rev()
            .map(|pair| (pair[0], pair[1]))
            .find(|(top, bottom)| {
                bottom - top > 1
                    && rows[top + 1].starts_with('>')
                    && rows[*top].chars().count() == rows[*bottom].chars().count()
            })?;
    let first = rows[top + 1].strip_prefix('>')?;
    let typed: Vec<&str> = std::iter::once(first)
        .chain(rows[top + 2..bottom].iter().copied())
        .collect();
    let words: Vec<&str> = typed.iter().flat_map(|r| r.split_whitespace()).collect();
    let cut = bottom - top == 2
        && first.ends_with(CUT)
        && rows[top + 1].chars().count() + CUT_SLACK >= rows[top].chars().count();
    let hint = words.get(1) == Some(&"mode:") && (cut || words.ends_with(&MODE_HINT));
    Some(if hint { Vec::new() } else { typed })
}

pub(super) fn unsent(rows: &[&str]) -> Option<usize> {
    typed(rows).map(chars)
}

pub(super) fn text(rows: &[&str]) -> Option<String> {
    typed(rows).map(|typed| typed.concat().trim().to_owned())
}
