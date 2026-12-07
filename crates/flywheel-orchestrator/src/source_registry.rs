use crate::sources::{DirectoryWorkSource, LogSink, StopEventSink, WorkSource, WorkSourceError};
use flywheel_core::task::Grader;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

pub const SOURCE_FAMILY: &str = "work source";

pub const DIRECTORY_KIND: &str = "directory";
pub const GITHUB_KIND: &str = "github";
pub const GITHUB_CI_KIND: &str = "github_ci";
pub const GITHUB_REVIEW_KIND: &str = "github_review";

pub const BUILTIN_SOURCE_KINDS: [&str; 4] = [
    DIRECTORY_KIND,
    GITHUB_KIND,
    GITHUB_CI_KIND,
    GITHUB_REVIEW_KIND,
];

pub const DEFAULT_TASKS_DIR: &str = ".flywheel/tasks";

#[derive(Clone, Default)]
pub struct SourceBuildContext {
    pub settings: toml::Table,
    pub default_graders: Vec<Grader>,
    pub stop_sink: Option<StopEventSink>,
    pub log: Option<LogSink>,
}

impl fmt::Debug for SourceBuildContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceBuildContext")
            .field("settings", &self.settings)
            .field("default_graders", &self.default_graders)
            .field("stop_sink", &self.stop_sink.is_some())
            .field("log", &self.log.is_some())
            .finish()
    }
}

impl SourceBuildContext {
    pub fn new(settings: toml::Table) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    pub fn for_directory(tasks_dir: impl Into<PathBuf>) -> Self {
        let mut settings = toml::Table::new();
        settings.insert("kind".into(), toml::Value::String(DIRECTORY_KIND.into()));
        settings.insert(
            "tasks_dir".into(),
            toml::Value::String(tasks_dir.into().to_string_lossy().into_owned()),
        );
        Self::new(settings)
    }

    pub fn with_default_graders(mut self, graders: Vec<Grader>) -> Self {
        self.default_graders = graders;
        self
    }

    pub fn with_stop_sink(mut self, sink: StopEventSink) -> Self {
        self.stop_sink = Some(sink);
        self
    }

    pub fn with_log(mut self, log: LogSink) -> Self {
        self.log = Some(log);
        self
    }

    pub fn kind(&self) -> Option<&str> {
        self.string("kind")
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        self.settings.get(key).and_then(toml::Value::as_str)
    }

    pub fn boolean(&self, key: &str) -> Option<bool> {
        self.settings.get(key).and_then(toml::Value::as_bool)
    }

    pub fn required_string(&self, kind: &str, key: &str) -> Result<&str, SourceRegistryError> {
        match self.settings.get(key) {
            Some(toml::Value::String(value)) => Ok(value),
            Some(other) => Err(SourceRegistryError::Config {
                kind: kind.to_string(),
                detail: format!("[source] {key} must be a string, got {}", other.type_str()),
            }),
            None => Err(SourceRegistryError::Config {
                kind: kind.to_string(),
                detail: format!("[source] {key} is required"),
            }),
        }
    }

    pub fn tasks_dir(&self) -> Option<PathBuf> {
        self.string("tasks_dir").map(PathBuf::from)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SourceRegistryError {
    #[error("unknown {family} {name:?}; registered: {}", format_known(known))]
    Unknown {
        family: &'static str,
        name: String,
        known: Vec<String>,
    },
    #[error("cannot build {kind} source: {detail}")]
    Config { kind: String, detail: String },
    #[error("cannot build {kind} source: {source}")]
    Build {
        kind: String,
        #[source]
        source: WorkSourceError,
    },
}

fn format_known(known: &[String]) -> String {
    if known.is_empty() {
        return "(none)".to_string();
    }
    known
        .iter()
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub type SourceFactory = Arc<
    dyn Fn(&SourceBuildContext) -> Result<Box<dyn WorkSource>, SourceRegistryError> + Send + Sync,
>;

#[derive(Clone)]
pub struct SourceSpec {
    pub name: String,
    pub summary: String,
    pub factory: SourceFactory,
}

impl fmt::Debug for SourceSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceSpec")
            .field("name", &self.name)
            .field("summary", &self.summary)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct SourceRegistry {
    specs: Vec<SourceSpec>,
}

impl SourceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        name: impl Into<String>,
        summary: impl Into<String>,
        factory: SourceFactory,
    ) {
        let spec = SourceSpec {
            name: name.into(),
            summary: summary.into(),
            factory,
        };
        match self.specs.iter_mut().find(|s| s.name == spec.name) {
            Some(existing) => *existing = spec,
            None => self.specs.push(spec),
        }
    }

    pub fn register_if_absent(
        &mut self,
        name: impl Into<String>,
        summary: impl Into<String>,
        factory: SourceFactory,
    ) -> bool {
        let name = name.into();
        if self.contains(&name) {
            return false;
        }
        self.register(name, summary, factory);
        true
    }

    pub fn contains(&self, name: &str) -> bool {
        self.specs.iter().any(|s| s.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.specs.iter().map(|s| s.name.as_str()).collect()
    }

    pub fn specs(&self) -> &[SourceSpec] {
        &self.specs
    }

    pub fn resolve(&self, name: &str) -> Result<&SourceSpec, SourceRegistryError> {
        self.specs
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| SourceRegistryError::Unknown {
                family: SOURCE_FAMILY,
                name: name.to_string(),
                known: self.specs.iter().map(|s| s.name.clone()).collect(),
            })
    }

    pub fn build(
        &self,
        name: &str,
        context: &SourceBuildContext,
    ) -> Result<Box<dyn WorkSource>, SourceRegistryError> {
        (self.resolve(name)?.factory)(context)
    }

    pub fn build_from_context(
        &self,
        context: &SourceBuildContext,
    ) -> Result<Box<dyn WorkSource>, SourceRegistryError> {
        self.build(context.kind().unwrap_or(DIRECTORY_KIND), context)
    }
}

pub fn build_directory_source(
    context: &SourceBuildContext,
) -> Result<Box<dyn WorkSource>, SourceRegistryError> {
    let tasks_dir = match context.settings.get("tasks_dir") {
        Some(toml::Value::String(value)) => PathBuf::from(value),
        Some(other) => {
            return Err(SourceRegistryError::Config {
                kind: DIRECTORY_KIND.to_string(),
                detail: format!(
                    "[source] tasks_dir must be a string, got {}",
                    other.type_str()
                ),
            });
        }
        None => PathBuf::from(DEFAULT_TASKS_DIR),
    };
    let mut source = DirectoryWorkSource::new(tasks_dir);
    if let Some(log) = &context.log {
        source = source.with_log(Arc::clone(log));
    }
    Ok(Box::new(source))
}

pub fn default_registry() -> SourceRegistry {
    let mut registry = SourceRegistry::new();
    registry.register(
        DIRECTORY_KIND,
        "local directory of task JSON files (default)",
        Arc::new(build_directory_source),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{WorkItem, WorkReport};
    use flywheel_core::task::Task;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct MemorySource {
        items: Vec<WorkItem>,
    }

    impl WorkSource for MemorySource {
        fn source_kind(&self) -> &str {
            "memory"
        }
        fn source_name(&self) -> String {
            "mem".into()
        }
        fn list_work(&self) -> Result<Vec<WorkItem>, WorkSourceError> {
            Ok(self.items.clone())
        }
        fn report(&self, _report: &WorkReport) -> Result<(), WorkSourceError> {
            Ok(())
        }
    }

    fn memory_factory(id: &'static str) -> SourceFactory {
        Arc::new(move |_ctx: &SourceBuildContext| {
            let task = Task::new("Goal.", vec![]).with_id(id);
            Ok(Box::new(MemorySource {
                items: vec![WorkItem::new(task, format!("mem://{id}"))],
            }) as Box<dyn WorkSource>)
        })
    }

    #[test]
    fn default_registry_names_the_directory_kind() {
        let registry = default_registry();
        assert_eq!(registry.names(), ["directory"]);
        assert!(registry.contains("directory"));
        assert_eq!(
            registry.specs()[0].summary,
            "local directory of task JSON files (default)"
        );
        assert_eq!(BUILTIN_SOURCE_KINDS[0], DIRECTORY_KIND);
    }

    #[test]
    fn build_directory_returns_directory_source_bound_to_tasks_dir() {
        let registry = default_registry();
        let source = registry
            .build("directory", &SourceBuildContext::for_directory("queue"))
            .unwrap();
        assert_eq!(source.source_kind(), "directory");
        assert_eq!(source.source_name(), "queue");
    }

    #[test]
    fn build_directory_defaults_tasks_dir_and_rejects_wrong_type() {
        let registry = default_registry();
        let source = registry
            .build_from_context(&SourceBuildContext::default())
            .unwrap();
        assert_eq!(source.source_name(), DEFAULT_TASKS_DIR);

        let mut settings = toml::Table::new();
        settings.insert("tasks_dir".into(), toml::Value::Integer(3));
        let err = registry
            .build("directory", &SourceBuildContext::new(settings))
            .err()
            .expect("build must fail");
        assert!(matches!(err, SourceRegistryError::Config { .. }));
        assert!(err.to_string().contains("tasks_dir must be a string"));
    }

    #[test]
    fn build_directory_wires_log_sink_through() {
        let tmp = TempDir::new().unwrap();
        let phase = tmp.path().join("tasks/active/01");
        std::fs::create_dir_all(&phase).unwrap();
        std::fs::write(phase.join("bad.json"), "{").unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let log: LogSink =
            Arc::new(move |line: &str| sink_lines.lock().unwrap().push(line.to_string()));

        let source = default_registry()
            .build(
                "directory",
                &SourceBuildContext::for_directory(tmp.path().join("tasks")).with_log(log),
            )
            .unwrap();
        assert!(source.list_work().unwrap().is_empty());
        assert_eq!(lines.lock().unwrap().len(), 1);
    }

    #[test]
    fn unknown_kind_lists_known_names_and_family() {
        let mut registry = default_registry();
        registry.register("github", "labeled GitHub issues", memory_factory("gh-1"));
        let err = registry
            .build("nope", &SourceBuildContext::default())
            .err()
            .expect("build must fail");
        let message = err.to_string();
        assert_eq!(
            message,
            "unknown work source \"nope\"; registered: \"directory\", \"github\""
        );
        assert!(matches!(err, SourceRegistryError::Unknown { .. }));

        let empty = SourceRegistry::new().resolve("x").unwrap_err();
        assert_eq!(
            empty.to_string(),
            "unknown work source \"x\"; registered: (none)"
        );
    }

    #[test]
    fn register_replaces_in_place_and_register_if_absent_keeps_builtin() {
        let mut registry = default_registry();
        registry.register("github_ci", "ci", memory_factory("ci-1"));
        registry.register("github", "issues", memory_factory("gh-1"));
        registry.register("github_ci", "ci (replaced)", memory_factory("ci-2"));
        assert_eq!(registry.names(), ["directory", "github_ci", "github"]);
        let items = registry
            .build("github_ci", &SourceBuildContext::default())
            .unwrap()
            .list_work()
            .unwrap();
        assert_eq!(items[0].id(), "ci-2");

        assert!(!registry.register_if_absent("directory", "plugin", memory_factory("x")));
        assert!(registry.register_if_absent("jira", "plugin", memory_factory("j-1")));
        assert_eq!(
            registry.resolve("directory").unwrap().summary,
            "local directory of task JSON files (default)"
        );
        assert_eq!(registry.names().len(), 4);
    }

    #[test]
    fn source_kind_alone_selects_the_factory() {
        let mut registry = default_registry();
        registry.register("github", "issues", memory_factory("gh-1"));
        let mut settings = toml::Table::new();
        settings.insert("kind".into(), toml::Value::String("github".into()));
        settings.insert("tasks_dir".into(), toml::Value::String("queue".into()));
        let ctx = SourceBuildContext::new(settings);
        assert_eq!(ctx.kind(), Some("github"));
        let source = registry.build_from_context(&ctx).unwrap();
        assert_eq!(source.source_kind(), "memory");
    }

    #[test]
    fn required_string_reports_missing_and_mistyped_keys() {
        let mut settings = toml::Table::new();
        settings.insert("repo".into(), toml::Value::Boolean(true));
        let ctx = SourceBuildContext::new(settings);
        let err = ctx.required_string("github", "label").unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot build github source: [source] label is required"
        );
        let err = ctx.required_string("github", "repo").unwrap_err();
        assert!(
            err.to_string()
                .contains("repo must be a string, got boolean")
        );
        assert_eq!(ctx.boolean("repo"), Some(true));
        assert_eq!(ctx.tasks_dir(), None);
    }
}
