use std::fmt;
use std::time::Duration;

use flywheel_core::store::{
    CURRENT_SCHEMA_VERSION, OLDEST_UPGRADABLE_SCHEMA_VERSION, UPGRADE_COMMAND,
};
use flywheel_core::store_postgres::{PostgresStore, describe_error};
use postgres::Client;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub fn transaction_pooler_port_hint(port: u16) -> Option<&'static str> {
    match port {
        6543 => Some("the Supabase Supavisor transaction pooler"),
        _ => None,
    }
}

const SESSION_REMEDY: &str = "use a session connection: for Supabase the Session pooler (port \
     5432) or the direct connection; never the Transaction pooler (6543)";

const CONNECTION_REMEDY: &str = "verify the host, port, and credentials; for Supabase use the \
     Session pooler (port 5432) or the direct connection, never the Transaction pooler (6543)";

const PROBE_VALUE: &str = "session-ok";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Block,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Ok => "ok",
            CheckStatus::Warn => "warn",
            CheckStatus::Block => "block",
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            CheckStatus::Ok => "OK  ",
            CheckStatus::Warn => "WARN",
            CheckStatus::Block => "BLOCK",
        }
    }
}

impl fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    pub remedy: Option<String>,
}

impl PreflightCheck {
    pub fn new(name: impl Into<String>, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status,
            detail: detail.into(),
            remedy: None,
        }
    }

    pub fn with_remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreflightOutcome {
    pub checks: Vec<PreflightCheck>,
    pub provisioned: bool,
}

impl PreflightOutcome {
    fn from_checks(checks: Vec<PreflightCheck>) -> Self {
        Self {
            checks,
            provisioned: false,
        }
    }

    pub fn blocked(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Block)
    }

    pub fn check(&self, name: &str) -> Option<&PreflightCheck> {
        self.checks.iter().find(|c| c.name == name)
    }

    pub fn status_of(&self, name: &str) -> Option<CheckStatus> {
        self.check(name).map(|c| c.status)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreflightOptions {
    pub provision: bool,
    pub allow_unverified: bool,
}

pub fn sanitize(message: &str, dsn: &str, password: Option<&str>) -> String {
    let mut out = message.replace(dsn, "<dsn>");
    if let Some(password) = password.filter(|p| !p.is_empty()) {
        out = out.replace(password, "<password>");
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn dsn_port(dsn: &str) -> Option<u16> {
    flywheel_core::pg_tls::parse_config(dsn)
        .ok()
        .and_then(|config| config.get_ports().first().copied())
}

pub fn dsn_target(dsn: &str) -> Option<String> {
    let config = flywheel_core::pg_tls::parse_config(dsn).ok()?;
    let host = config
        .get_hosts()
        .first()
        .map(|host| match host {
            postgres::config::Host::Tcp(name) => name.clone(),
            #[cfg(unix)]
            postgres::config::Host::Unix(dir) => dir.display().to_string(),
        })
        .unwrap_or_default();
    let mut out = host;
    if let Some(port) = config.get_ports().first() {
        out.push_str(&format!(":{port}"));
    }
    if let Some(db) = config.get_dbname() {
        out.push('/');
        out.push_str(db);
    }
    Some(out)
}

pub fn dsn_password(dsn: &str) -> Option<String> {
    flywheel_core::pg_tls::parse_config(dsn)
        .ok()
        .and_then(|config| {
            config
                .get_password()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        })
}

pub fn run_postgres_preflight(
    dsn: &str,
    schema: &str,
    options: PreflightOptions,
) -> PreflightOutcome {
    let mut checks = Vec::new();
    let password = dsn_password(dsn);

    let mut client = match connect(dsn) {
        Ok(client) => client,
        Err(message) => {
            checks.push(
                PreflightCheck::new(
                    "connection",
                    CheckStatus::Block,
                    format!(
                        "could not connect: {}",
                        sanitize(&message, dsn, password.as_deref())
                    ),
                )
                .with_remedy(CONNECTION_REMEDY),
            );
            return PreflightOutcome::from_checks(checks);
        }
    };
    checks.push(PreflightCheck::new(
        "connection",
        CheckStatus::Ok,
        "reached the server",
    ));

    checks.push(check_pooler_mode(&mut client, dsn, password.as_deref()));
    checks.push(check_privileges(
        &mut client,
        schema,
        dsn,
        password.as_deref(),
    ));
    checks.push(check_schema_version(
        &mut client,
        schema,
        dsn,
        password.as_deref(),
    ));
    drop(client);

    let outcome = PreflightOutcome::from_checks(checks);
    if options.provision && (!outcome.blocked() || options.allow_unverified) {
        let prov = provision(dsn, schema, password.as_deref());
        let provisioned = prov.status == CheckStatus::Ok;
        let mut checks = outcome.checks;
        checks.push(prov);
        return PreflightOutcome {
            checks,
            provisioned,
        };
    }
    outcome
}

fn connect(dsn: &str) -> Result<Client, String> {
    let (mut config, tls) = flywheel_core::pg_tls::configure(dsn).map_err(|err| err.to_string())?;
    config.connect_timeout(CONNECT_TIMEOUT);
    config.connect(tls).map_err(|err| describe_error(&err))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionProbe {
    Observed(Option<String>),
    Failed(String),
}

pub fn pooler_mode_verdict(dsn: &str, probe: &SessionProbe) -> PreflightCheck {
    let port = dsn_port(dsn);
    let port_hint = port.and_then(transaction_pooler_port_hint);

    let (state_lost, probe_error) = match probe {
        SessionProbe::Observed(value) => (value.as_deref() != Some(PROBE_VALUE), None),
        SessionProbe::Failed(message) => (false, Some(message.as_str())),
    };

    if state_lost {
        return PreflightCheck::new(
            "pooler mode",
            CheckStatus::Block,
            "session state did NOT persist across statements -- a transaction-mode pooler; \
             prepared statements and LISTEN/NOTIFY will fail at runtime",
        )
        .with_remedy(SESSION_REMEDY);
    }

    if let (Some(port), Some(hint)) = (port, port_hint) {
        return PreflightCheck::new(
            "pooler mode",
            CheckStatus::Block,
            format!(
                "port {port} is {hint}; flywheel needs a session connection (prepared \
                 statements and LISTEN/NOTIFY will fail)"
            ),
        )
        .with_remedy(SESSION_REMEDY);
    }

    if let Some(error) = probe_error {
        return PreflightCheck::new(
            "pooler mode",
            CheckStatus::Warn,
            format!(
                "could not verify session mode: {error}; ensure this is a session or direct \
                 connection, not a transaction-mode pooler"
            ),
        );
    }

    PreflightCheck::new(
        "pooler mode",
        CheckStatus::Ok,
        "session state persisted and the port is not a known transaction-pooler port",
    )
}

fn check_pooler_mode(client: &mut Client, dsn: &str, password: Option<&str>) -> PreflightCheck {
    let probe = (|| -> Result<Option<String>, postgres::Error> {
        client.execute(
            "SELECT set_config('flywheel.preflight_probe', $1, false)",
            &[&PROBE_VALUE],
        )?;
        let row = client.query_one(
            "SELECT current_setting('flywheel.preflight_probe', true)",
            &[],
        )?;
        row.try_get(0)
    })();
    let probe = match probe {
        Ok(value) => SessionProbe::Observed(value),
        Err(err) => SessionProbe::Failed(sanitize(&describe_error(&err), dsn, password)),
    };
    pooler_mode_verdict(dsn, &probe)
}

pub fn provisioning_sql(schema: &str, role: &str) -> String {
    format!(
        "CREATE SCHEMA IF NOT EXISTS \"{schema}\";\nGRANT ALL ON SCHEMA \"{schema}\" TO \"{role}\";"
    )
}

fn check_privileges(
    client: &mut Client,
    schema: &str,
    dsn: &str,
    password: Option<&str>,
) -> PreflightCheck {
    match privileges_verdict(client, schema) {
        Ok(check) => check,
        Err(err) => PreflightCheck::new(
            "privileges",
            CheckStatus::Block,
            format!(
                "could not verify privileges: {}",
                sanitize(&describe_error(&err), dsn, password)
            ),
        ),
    }
}

fn privileges_verdict(
    client: &mut Client,
    schema: &str,
) -> Result<PreflightCheck, postgres::Error> {
    let identity = client.query_one("SELECT current_user, current_database()", &[])?;
    let role: String = identity.try_get(0)?;
    let database: String = identity.try_get(1)?;

    let schema_exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1::text)",
            &[&schema],
        )?
        .try_get(0)?;

    if schema_exists {
        let row = client.query_one(
            "SELECT has_schema_privilege($1::name, 'CREATE'), has_schema_privilege($1::name, 'USAGE')",
            &[&schema],
        )?;
        let can_create: bool = row.try_get(0)?;
        let can_use: bool = row.try_get(1)?;
        if can_create && can_use {
            return Ok(PreflightCheck::new(
                "privileges",
                CheckStatus::Ok,
                format!("role '{role}' can create objects in schema '{schema}'"),
            ));
        }
        return Ok(PreflightCheck::new(
            "privileges",
            CheckStatus::Block,
            format!("role '{role}' lacks CREATE/USAGE on existing schema '{schema}'"),
        )
        .with_remedy(format!(
            "run as a privileged role:\n{}",
            provisioning_sql(schema, &role)
        )));
    }

    let can_create_schema: bool = client
        .query_one(
            "SELECT has_database_privilege($1::name, 'CREATE')",
            &[&database],
        )?
        .try_get(0)?;
    if can_create_schema {
        return Ok(PreflightCheck::new(
            "privileges",
            CheckStatus::Ok,
            format!("role '{role}' can CREATE SCHEMA '{schema}' in '{database}'"),
        ));
    }
    Ok(PreflightCheck::new(
        "privileges",
        CheckStatus::Block,
        format!(
            "role '{role}' cannot CREATE SCHEMA in database '{database}' and schema '{schema}' \
             does not exist"
        ),
    )
    .with_remedy(format!(
        "run as a privileged role (e.g. Supabase 'postgres'):\n{}",
        provisioning_sql(schema, &role)
    )))
}

fn check_schema_version(
    client: &mut Client,
    schema: &str,
    dsn: &str,
    password: Option<&str>,
) -> PreflightCheck {
    match schema_version_verdict(client, schema) {
        Ok(check) => check,
        Err(err) => PreflightCheck::new(
            "schema version",
            CheckStatus::Block,
            format!(
                "could not read the schema version: {}",
                sanitize(&describe_error(&err), dsn, password)
            ),
        ),
    }
}

fn schema_version_verdict(
    client: &mut Client,
    schema: &str,
) -> Result<PreflightCheck, postgres::Error> {
    let initialized: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
             WHERE table_schema = $1::text AND table_name = 'schema_version')",
            &[&schema],
        )?
        .try_get(0)?;
    if !initialized {
        return Ok(PreflightCheck::new(
            "schema version",
            CheckStatus::Ok,
            format!(
                "schema '{schema}' is not yet initialized; it will be created at version \
                 {CURRENT_SCHEMA_VERSION} on first use"
            ),
        ));
    }

    let row = client.query_opt(
        &format!("SELECT version FROM \"{schema}\".schema_version WHERE id = 1"),
        &[],
    )?;
    let observed: Option<i32> = match row {
        Some(row) => Some(row.try_get(0)?),
        None => None,
    };
    let observed_text = observed.map_or_else(|| "None".to_owned(), |v| v.to_string());

    let observed_version = observed.and_then(|v| u32::try_from(v).ok());
    if observed_version == Some(CURRENT_SCHEMA_VERSION) {
        return Ok(PreflightCheck::new(
            "schema version",
            CheckStatus::Ok,
            format!("schema '{schema}' is at version {observed_text} (current)"),
        ));
    }
    if observed_version
        .is_some_and(|v| (OLDEST_UPGRADABLE_SCHEMA_VERSION..CURRENT_SCHEMA_VERSION).contains(&v))
    {
        return Ok(PreflightCheck::new(
            "schema version",
            CheckStatus::Block,
            format!(
                "schema '{schema}' is at version {observed_text}, behind the store's \
                 {CURRENT_SCHEMA_VERSION}; the store refuses to open it until it is upgraded"
            ),
        )
        .with_remedy(format!(
            "{UPGRADE_COMMAND}  -- migrates the schema in place, keeping every row"
        )));
    }
    Ok(PreflightCheck::new(
        "schema version",
        CheckStatus::Block,
        format!(
            "schema '{schema}' is at version {observed_text}, which the store (version \
             {CURRENT_SCHEMA_VERSION}) will refuse to open"
        ),
    )
    .with_remedy(format!(
        "DROP SCHEMA \"{schema}\" CASCADE;  -- destroys existing flywheel run history in this \
         schema, then re-init"
    )))
}

fn provision(dsn: &str, schema: &str, password: Option<&str>) -> PreflightCheck {
    let result = PostgresStore::connect(dsn, schema).and_then(PostgresStore::close);
    match result {
        Ok(()) => PreflightCheck::new(
            "provision",
            CheckStatus::Ok,
            format!("schema '{schema}' provisioned at version {CURRENT_SCHEMA_VERSION}"),
        ),
        Err(err) => PreflightCheck::new(
            "provision",
            CheckStatus::Block,
            format!(
                "bootstrap failed: {}",
                sanitize(&err.to_string(), dsn, password)
            ),
        ),
    }
}

pub fn format_report(checks: &[PreflightCheck]) -> String {
    let mut lines = vec!["Postgres preflight:".to_owned()];
    for check in checks {
        lines.push(format!(
            "  [{}] {}: {}",
            check.status.glyph(),
            check.name,
            check.detail
        ));
        if let Some(remedy) = &check.remedy {
            let mut remedy_lines = remedy.lines();
            lines.push(format!(
                "         fix: {}",
                remedy_lines.next().unwrap_or("")
            ));
            for extra in remedy_lines {
                lines.push(format!("              {extra}"));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_status_wire_strings_are_pinned() {
        assert_eq!(CheckStatus::Ok.as_str(), "ok");
        assert_eq!(CheckStatus::Warn.to_string(), "warn");
        assert_eq!(CheckStatus::Block.as_str(), "block");
    }

    #[test]
    fn sanitize_masks_dsn_and_password_and_collapses_whitespace() {
        let dsn = "postgresql://u:hunter2@h:5432/db";
        assert_eq!(
            sanitize(
                "failed  for postgresql://u:hunter2@h:5432/db\n with hunter2",
                dsn,
                Some("hunter2")
            ),
            "failed for <dsn> with <password>"
        );
        assert_eq!(sanitize("x  y", dsn, Some("")), "x y");
    }

    #[test]
    fn outcome_blocked_when_any_check_blocks() {
        let mut outcome =
            PreflightOutcome::from_checks(vec![PreflightCheck::new("a", CheckStatus::Warn, "w")]);
        assert!(!outcome.blocked());
        outcome
            .checks
            .push(PreflightCheck::new("b", CheckStatus::Block, "b"));
        assert!(outcome.blocked());
        assert_eq!(outcome.status_of("b"), Some(CheckStatus::Block));
        assert_eq!(outcome.status_of("zzz"), None);
    }

    #[test]
    fn dsn_password_is_extracted_only_when_present() {
        assert_eq!(
            dsn_password("postgresql://u:hunter2@h:5432/db").as_deref(),
            Some("hunter2")
        );
        assert_eq!(dsn_password("postgresql://u@h:5432/db"), None);
        assert_eq!(dsn_password("not a dsn at all"), None);
    }

    #[test]
    fn dsn_target_names_host_port_and_db_but_never_credentials() {
        let target = dsn_target("postgresql://u:hunter2@db.local:6543/flywheel").unwrap();
        assert_eq!(target, "db.local:6543/flywheel");
        assert_eq!(
            dsn_target("host=h port=5433 dbname=loop user=u password=hunter2").as_deref(),
            Some("h:5433/loop")
        );
        assert_eq!(dsn_target("not a dsn at all"), None);
    }
}
