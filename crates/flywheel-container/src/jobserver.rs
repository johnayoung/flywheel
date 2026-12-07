use std::path::{Path, PathBuf};

pub const JOBSERVER_VARS: [&str; 2] = ["CARGO_MAKEFLAGS", "MAKEFLAGS"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jobserver {
    pub fifo: PathBuf,
    pub env: Vec<(String, String)>,
}

pub fn fifo_of(flags: &str) -> Option<PathBuf> {
    flags.split_whitespace().find_map(|word| {
        word.strip_prefix("--jobserver-auth=fifo:")
            .filter(|path| Path::new(path).is_absolute())
            .map(PathBuf::from)
    })
}

impl Jobserver {
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let env: Vec<(String, String)> = JOBSERVER_VARS
            .iter()
            .filter_map(|key| var(key).map(|value| ((*key).to_owned(), value)))
            .collect();
        let fifo = env.iter().find_map(|(_, value)| fifo_of(value))?;
        Some(Self { fifo, env })
    }

    pub fn from_env() -> Option<Self> {
        Self::from_vars(|key| std::env::var(key).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(list: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = list
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn a_fifo_jobserver_is_found_in_either_variable() {
        let flags = "-j8 --jobserver-auth=fifo:/s/build-jobserver.fifo";
        let both = Jobserver::from_vars(vars(&[("MAKEFLAGS", flags), ("CARGO_MAKEFLAGS", flags)]))
            .unwrap();
        assert_eq!(both.fifo, PathBuf::from("/s/build-jobserver.fifo"));
        assert_eq!(
            both.env,
            vec![
                ("CARGO_MAKEFLAGS".to_owned(), flags.to_owned()),
                ("MAKEFLAGS".to_owned(), flags.to_owned())
            ]
        );
        let make_only = Jobserver::from_vars(vars(&[("MAKEFLAGS", flags)])).unwrap();
        assert_eq!(make_only.env.len(), 1);
    }

    #[test]
    fn no_fifo_no_jobserver() {
        assert_eq!(Jobserver::from_vars(vars(&[])), None);
        assert_eq!(
            Jobserver::from_vars(vars(&[("MAKEFLAGS", "-j4 --jobserver-auth=3,4")])),
            None
        );
        assert_eq!(Jobserver::from_vars(vars(&[("MAKEFLAGS", "-j4")])), None);
        assert_eq!(fifo_of("--jobserver-auth=fifo:relative/p"), None);
    }
}
