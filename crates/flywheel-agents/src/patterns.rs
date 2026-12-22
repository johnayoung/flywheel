use regex::Regex;
use std::sync::OnceLock;

pub(crate) fn static_regex(cell: &'static OnceLock<Regex>, source: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(source).expect("static regex"))
}
