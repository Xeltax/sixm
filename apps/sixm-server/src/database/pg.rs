//! An owner's PostgreSQL server instead of SQLite files (`[database] url`).
//!
//! Each resource or group has a schema and a login role of its own. The role
//! belongs to no other role, so the server itself keeps one resource out of
//! another's tables. Its password is new each time a connection is opened, and
//! is never written down. `pg_sql` keeps a script to the kinds of statement it
//! has with SQLite.
use super::*;
use bytes::BytesMut;
use futures_util::TryStreamExt;
use std::{future::Future, sync::Mutex};
use tokio_postgres::{
    Client, Config, NoTls, Row,
    config::{Host, SslMode},
    error::SqlState,
    types::{Format, FromSql, IsNull, Kind, ToSql, Type},
};
use tokio_postgres_rustls::MakeRustlsConnect;

/// How long a connection may take.
const CONNECT: Duration = Duration::from_secs(5);
/// How long a commit may take before nobody knows how it ended.
const COMMIT: Duration = Duration::from_secs(10);
/// How long to ask PostgreSQL to end a query.
const CANCEL: Duration = Duration::from_secs(1);
/// After a failed connection, requests are refused for this long at once: a
/// server that is down must not hold up everyone waiting on the worker.
const PAUSE: Duration = Duration::from_secs(3);
/// PostgreSQL cuts a longer name short without a word.
const NAME_MOST: usize = 63;
/// The connections a role may have: one, and those of a server that is stopping.
const ROLE_MOST: usize = 4;
const LOST: &str = "database connection lost";

/// The owner's address, with their password: never shown.
#[derive(Clone, serde::Deserialize)]
pub(super) struct Url(pub(super) String);
impl std::fmt::Debug for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(hidden)")
    }
}

pub(super) struct Postgres(Arc<Server>);
struct Server {
    owner: Config,
    database: String,
    tls: MakeRustlsConnect,
    failed: Mutex<Option<Instant>>,
}

/// Whether the address is this machine, where no TLS is asked for.
fn here(host: &Host) -> bool {
    match host {
        Host::Tcp(name) => name == "localhost" || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
        #[cfg(unix)]
        Host::Unix(_) => true,
    }
}

impl Postgres {
    pub(super) fn new(url: &Url, ca: Option<&Path>) -> DatabaseResult<Self> {
        // The parser's own message can quote a part of the address.
        let mut owner: Config =
            url.0.parse().map_err(|_| "url is not a PostgreSQL address (postgres://user:password@host/database)")?;
        let database = owner.get_dbname().ok_or("url names no database (postgres://user:password@host/database)")?.to_owned();
        if owner.get_user().is_none() || owner.get_hosts().is_empty() {
            return Err("url needs a user and a host (postgres://user:password@host/database)".into());
        }
        if !url.0.contains("sslmode=") {
            let local = owner.get_hosts().iter().all(here);
            owner.ssl_mode(if local { SslMode::Disable } else { SslMode::Require });
        }
        owner.connect_timeout(CONNECT).application_name("sixm-server");
        let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        if let Some(path) = ca {
            use rustls::pki_types::{CertificateDer, pem::PemObject};
            let mut added = 0;
            for cert in CertificateDer::pem_file_iter(path).map_err(|_| "cannot read the ca file")? {
                roots.add(cert.map_err(|_| "the ca file is not PEM")?).map_err(|_| "the ca file holds no usable certificate")?;
                added += 1;
            }
            if added == 0 {
                return Err("the ca file holds no certificate".into());
            }
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| "TLS unavailable")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(Arc::new(Server { owner, database, tls: MakeRustlsConnect::new(tls), failed: Mutex::new(None) })))
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The schema of a resource's or group's file name, and its role. Roles are
/// shared by every database of a PostgreSQL server, so it carries ours.
fn names(file: &str, database: &str) -> DatabaseResult<(String, String)> {
    let name = file.strip_suffix(".db").ok_or("database name")?;
    let schema = match name.strip_prefix("group.") {
        Some(group) => format!("group_{group}"),
        None => format!("res_{name}"),
    };
    let role = format!("{database}.{schema}");
    if role.len() > NAME_MOST {
        return Err(format!("{role} is too long: PostgreSQL takes {NAME_MOST} bytes for the database's and the resource's name"));
    }
    Ok((schema, role))
}

impl Server {
    async fn connect(&self, config: &Config) -> Result<Client, tokio_postgres::Error> {
        if config.get_ssl_mode() == SslMode::Disable {
            let (client, link) = config.connect(NoTls).await?;
            tokio::spawn(link);
            return Ok(client);
        }
        let (client, link) = config.connect(self.tls.clone()).await?;
        tokio::spawn(link);
        Ok(client)
    }

    /// As the owner: the role and schema, made when they are new, and a
    /// password for this one connection.
    async fn provide(&self, schema: &str, role: &str, secret: &str) -> Result<(), String> {
        let mut client = self.connect(&self.owner).await.map_err(err)?;
        let work = client.transaction().await.map_err(err)?;
        // Two workers must not change the same catalogue rows at once.
        work.batch_execute("SELECT pg_advisory_xact_lock(7381926450)").await.map_err(err)?;
        let found = work
            .query_opt(
                "SELECT rolsuper OR rolcreaterole OR rolcreatedb OR rolreplication OR rolbypassrls \
                 OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member = r.oid) FROM pg_roles r WHERE rolname = $1",
                &[&role],
            )
            .await
            .map_err(err)?;
        let (role, schema) = (quote(role), quote(schema));
        match found {
            Some(row) if row.get::<_, bool>(0) => return Err(format!("the role {role} has rights a resource must not have")),
            Some(_) => {}
            None => work.batch_execute(&format!("CREATE ROLE {role} LOGIN NOINHERIT")).await.map_err(err)?,
        }
        // Only the verifier is sent: the password stays out of the server's log.
        let verifier = postgres_protocol::password::scram_sha_256(secret.as_bytes());
        work.batch_execute(&format!(
            "ALTER ROLE {role} LOGIN CONNECTION LIMIT {ROLE_MOST} PASSWORD '{verifier}'; \
             CREATE SCHEMA IF NOT EXISTS {schema}; GRANT USAGE, CREATE ON SCHEMA {schema} TO {role}"
        ))
        .await
        .map_err(err)?;
        // So that the owner reads the tables too (pg_dump); a superuser does anyway.
        let superuser: bool =
            work.query_one("SELECT rolsuper FROM pg_roles WHERE rolname = current_user", &[]).await.map_err(err)?.get(0);
        if !superuser {
            work.batch_execute(&format!("GRANT {role} TO CURRENT_USER")).await.map_err(err)?;
        }
        work.commit().await.map_err(err)
    }

    /// Ends what the connection is running: closing it wouldn't, and a script
    /// can lift the limit PostgreSQL itself keeps.
    async fn cancel(&self, client: &Client) {
        let token = client.cancel_token();
        let asked = async {
            if self.owner.get_ssl_mode() == SslMode::Disable { token.cancel_query(NoTls).await } else { token.cancel_query(self.tls.clone()).await }
        };
        if !matches!(tokio::time::timeout(CANCEL, asked).await, Ok(Ok(()))) {
            eprintln!("database: a query past its time could not be ended; PostgreSQL may still be running it");
        }
    }

    async fn enter(&self, settings: &Settings, file: &str) -> DatabaseResult<Client> {
        let (schema, role) = names(file, &self.database)?;
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).map_err(|_| "no random numbers")?;
        let secret: String = secret.iter().map(|b| format!("{b:02x}")).collect();
        self.provide(&schema, &role, &secret).await?;
        let mut config = self.owner.clone();
        let run = settings.run_ms;
        // `RESET ALL` before each request comes back to these.
        config.user(&role).password(&secret).options(format!(
            "-c search_path={} -c statement_timeout={run} -c idle_in_transaction_session_timeout={} \
             -c standard_conforming_strings=on -c timezone=UTC",
            quote(&schema),
            run + COMMIT.as_millis() as u64,
        ));
        self.connect(&config).await.map_err(err)
    }

    fn reach(&self, runtime: &tokio::runtime::Runtime, settings: &Settings, file: &str) -> DatabaseResult<Client> {
        let failed = || self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if failed().is_some_and(|at| at.elapsed() < PAUSE) {
            return Err(format!("{LOST}: PostgreSQL could not be reached a moment ago"));
        }
        let reached = runtime
            .block_on(async { tokio::time::timeout(CONNECT * 2, self.enter(settings, file)).await })
            .unwrap_or_else(|_| Err(LOST.into()));
        *failed() = reached.as_ref().is_err_and(|e| e.starts_with(LOST)).then(Instant::now);
        reached
    }
}

impl store::Backend for Postgres {
    fn open(&self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Box<dyn store::Store>> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| "database runtime")?;
        let client = self.0.reach(&runtime, settings, &ticket.file)?;
        Ok(Box::new(Link { server: self.0.clone(), client, open: false, runtime }))
    }
}

fn err(e: tokio_postgres::Error) -> String {
    let Some(db) = e.as_db_error() else {
        // A value that can't be sent or read, or else the connection.
        let cause = std::error::Error::source(&e).map_or_else(String::new, |s| format!(": {s}"));
        return if e.to_string().contains("serializ") { format!("{e}{cause}") } else { format!("{LOST}{cause}") };
    };
    let code = db.code();
    if *code == SqlState::QUERY_CANCELED {
        "database query timeout".into()
    } else if *code == SqlState::INSUFFICIENT_PRIVILEGE {
        "database action not permitted".into()
    } else if *code == SqlState::READ_ONLY_SQL_TRANSACTION {
        "use db.run for writes".into()
    } else if *code == SqlState::DISK_FULL {
        "database disk or quota full".into()
    } else if *code == SqlState::DATA_CORRUPTED || *code == SqlState::INDEX_CORRUPTED {
        "database corrupt: preserve it for the owner".into()
    } else if code.code().starts_with("57P") || code.code().starts_with("08") {
        format!("{LOST}: {}", db.message())
    } else {
        db.message().chars().filter(|c| !c.is_control()).take(240).collect()
    }
}

struct Link {
    server: Arc<Server>,
    client: Client,
    /// A transaction was begun and its end not seen.
    open: bool,
    /// The connection itself runs here, while a request waits for it.
    runtime: tokio::runtime::Runtime,
}

fn within<T>(
    runtime: &tokio::runtime::Runtime,
    time: Duration,
    work: impl Future<Output = Result<T, tokio_postgres::Error>>,
) -> DatabaseResult<T> {
    runtime
        .block_on(async { tokio::time::timeout(time, work).await })
        .map_or_else(|_| Err(LOST.into()), |done| done.map_err(err))
}

fn reads(kind: &str) -> bool {
    matches!(kind, "all" | "one" | "scalar")
}

impl store::Store for Link {
    fn perform(&mut self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Answer> {
        if ticket.queries.iter().any(|q| q.mysql) {
            return Err("MySQL names work with SQLite, not with PostgreSQL yet: use db.run, db.all and the others".into());
        }
        let only_reads = !ticket.transaction && ticket.queries.iter().all(|q| reads(&q.kind));
        let begin = if only_reads {
            "RESET ALL; DISCARD SEQUENCES; BEGIN READ ONLY"
        } else {
            "RESET ALL; DISCARD SEQUENCES; BEGIN"
        };
        let run = Duration::from_millis(settings.run_ms);
        let Self { server, client, open, runtime } = self;
        // Nothing of the request has been sent before this: a connection that
        // died while it waited (PostgreSQL was restarted) is made again.
        if let Err(e) = within(runtime, run, client.batch_execute(begin)) {
            if !e.starts_with(LOST) {
                return Err(e);
            }
            *client = server.reach(runtime, settings, &ticket.file)?;
            within(runtime, run, client.batch_execute(begin))?;
        }
        *open = true;
        // The time is the statements': making a connection again is not theirs.
        let start = Instant::now();
        let mut result = Answer::Count(0);
        for query in &ticket.queries {
            let left = run.saturating_sub(start.elapsed());
            let done = runtime.block_on(async {
                match tokio::time::timeout(left, execute(client, settings, query)).await {
                    Ok(done) => done,
                    Err(_) => {
                        server.cancel(client).await;
                        Err("database query timeout".into())
                    }
                }
            });
            result = done.map_err(|why| {
                let said: String = query.sql.chars().take(80).map(|c| if c.is_control() { ' ' } else { c }).collect();
                format!("{why} [{said}]")
            })?;
        }
        match runtime.block_on(async { tokio::time::timeout(COMMIT, client.batch_execute("COMMIT")).await }) {
            Ok(Ok(())) => *open = false,
            // It answered that it refused: a deferred constraint, a conflict.
            // The transaction is rolled back.
            Ok(Err(e)) if e.code().is_some_and(|c| c.code().starts_with("23") || matches!(c.code(), "40001" | "40P01")) => {
                *open = false;
                return Err(err(e));
            }
            _ => return Err("database commit outcome unknown; reconcile before retry".into()),
        }
        Ok(if ticket.transaction { Answer::Committed } else { result })
    }
    fn idle(&self) -> bool {
        !self.open
    }
    fn abandon(&mut self) {
        if self.open && !self.client.is_closed() {
            let _ = within(&self.runtime, Duration::from_millis(250), self.client.batch_execute("ROLLBACK"));
        }
    }
}

/// A parameter, sent as text: PostgreSQL reads it as the type it needs there.
#[derive(Debug)]
struct Param<'a>(&'a SqlValue);
impl ToSql for Param<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let text = match self.0 {
            SqlValue::Null => return Ok(IsNull::Yes),
            SqlValue::Integer(n) => n.to_string(),
            SqlValue::Real(n) => n.to_string(),
            SqlValue::Text(s) => s.clone(),
            SqlValue::Blob(_) => return Err("no blobs".into()),
        };
        out.extend_from_slice(text.as_bytes());
        Ok(IsNull::No)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }
    tokio_postgres::types::to_sql_checked!();
}

async fn execute(client: &Client, settings: &Settings, query: &Query) -> DatabaseResult<Answer> {
    let read = pg_sql::read(&query.sql)?;
    if read.keys.len() != query.params.len() {
        return Err("database parameter count".into());
    }
    let params = read
        .keys
        .iter()
        .map(|key| query.params.get(key).map(Param).ok_or("missing database parameter"))
        .collect::<Result<Vec<_>, _>>()?;
    let kind = query.kind.as_str();
    let statement = client.prepare(&read.sql).await.map_err(err)?;
    let columns = statement.columns();
    if reads(kind) {
        if columns.is_empty() {
            return Err("use db.run for writes".into());
        }
        if columns.iter().map(|c| c.name()).collect::<std::collections::BTreeSet<_>>().len() != columns.len() {
            return Err("use distinct column aliases".into());
        }
        if kind == "scalar" && columns.len() != 1 {
            return Err("scalar expects one column".into());
        }
    }
    let rows = client.query_raw(&statement, params).await.map_err(err)?;
    let mut rows = std::pin::pin!(rows);
    if !reads(kind) {
        let mut id = None;
        while let Some(row) = rows.try_next().await.map_err(err)? {
            if id.is_none() && kind == "insert" {
                id = Some(cell(&row, 0)?.0);
            }
        }
        let changed = rows.rows_affected().unwrap_or(0) as i64;
        return Ok(Answer::Count(match id {
            Some(Cell::Plain(SqlValue::Integer(id))) => id,
            Some(_) => return Err("db.insert answers a whole number: put the id first in RETURNING, or use db.run".into()),
            None if kind == "insert" => new_id(client, changed).await?,
            None => changed,
        }));
    }
    let mut left = settings.bytes;
    let mut out: Vec<Vec<(String, Cell)>> = vec![];
    while let Some(row) = rows.try_next().await.map_err(err)? {
        if out.len() >= settings.rows || (!out.is_empty() && kind != "all") {
            return Err("too many rows".into());
        }
        let mut line = Vec::with_capacity(columns.len());
        for (i, column) in columns.iter().enumerate() {
            let (value, size) = cell(&row, i)?;
            left = left.checked_sub(size + column.name().len() + 8).ok_or("answer too large")?;
            line.push((column.name().to_owned(), value));
        }
        out.push(line);
    }
    Ok(match kind {
        "scalar" => Answer::Scalar(out.pop().and_then(|mut r| r.pop()).map_or(Cell::Plain(SqlValue::Null), |(_, v)| v)),
        "one" => Answer::One(out.pop()),
        _ => Answer::Rows(out),
    })
}

/// The id a save without RETURNING made: the last number a counter gave, 0
/// without a new row or a counter. `DISCARD SEQUENCES` at the start of the
/// request has forgotten those of earlier ones.
async fn new_id(client: &Client, changed: i64) -> DatabaseResult<i64> {
    match changed {
        0 => return Ok(0),
        1 => {}
        _ => return Err("db.insert with several rows needs RETURNING and the id's column".into()),
    }
    client.batch_execute("SAVEPOINT sixm_id").await.map_err(err)?;
    match client.query_one("SELECT lastval()", &[]).await {
        Ok(row) => Ok(row.get(0)),
        Err(e) if e.code() == Some(&SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE) => {
            client.batch_execute("ROLLBACK TO SAVEPOINT sixm_id").await.map_err(err)?;
            Ok(0)
        }
        Err(e) => Err(err(e)),
    }
}

/// A column as PostgreSQL sent it, in its binary form.
struct Raw<'a>(&'a [u8]);
impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Raw(raw))
    }
    fn accepts(_: &Type) -> bool {
        true
    }
}

fn cell(row: &Row, i: usize) -> DatabaseResult<(Cell, usize)> {
    let Some(Raw(raw)) = row.try_get::<_, Option<Raw>>(i).map_err(err)? else {
        return Ok((Cell::Plain(SqlValue::Null), 8));
    };
    let value = decode(row.columns()[i].type_(), raw)?;
    let size = match &value {
        Cell::Plain(SqlValue::Text(s)) => s.len(),
        _ => 8,
    };
    Ok((value, size))
}

const ODD: &str = "unexpected database value";
fn fixed<const N: usize>(raw: &[u8]) -> DatabaseResult<[u8; N]> {
    raw.try_into().map_err(|_| ODD.into())
}
fn text(raw: &[u8]) -> DatabaseResult<SqlValue> {
    std::str::from_utf8(raw).map(|s| SqlValue::Text(s.to_owned())).map_err(|_| ODD.into())
}

fn decode(kind: &Type, raw: &[u8]) -> DatabaseResult<Cell> {
    match kind.kind() {
        Kind::Domain(inner) => return decode(inner, raw),
        Kind::Enum(_) => return Ok(Cell::Plain(text(raw)?)),
        _ => {}
    }
    Ok(Cell::Plain(match *kind {
        Type::BOOL => return Ok(Cell::Flag(raw == [1])),
        Type::INT2 => SqlValue::Integer(i16::from_be_bytes(fixed(raw)?).into()),
        Type::INT4 => SqlValue::Integer(i32::from_be_bytes(fixed(raw)?).into()),
        Type::INT8 => SqlValue::Integer(i64::from_be_bytes(fixed(raw)?)),
        Type::FLOAT4 => SqlValue::Real(f32::from_be_bytes(fixed(raw)?).into()),
        Type::FLOAT8 => SqlValue::Real(f64::from_be_bytes(fixed(raw)?)),
        Type::NUMERIC => numeric(raw).ok_or(ODD)?,
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN | Type::JSON => text(raw)?,
        // One byte of version, then the text.
        Type::JSONB => text(raw.get(1..).ok_or(ODD)?)?,
        Type::TIMESTAMP | Type::TIMESTAMPTZ => SqlValue::Text(moment(i64::from_be_bytes(fixed(raw)?))),
        Type::DATE => SqlValue::Text(match i32::from_be_bytes(fixed(raw)?) {
            i32::MAX => "infinity".into(),
            i32::MIN => "-infinity".into(),
            days => date(days.into()),
        }),
        Type::UUID => {
            let hex: String = fixed::<16>(raw)?.iter().map(|b| format!("{b:02x}")).collect();
            SqlValue::Text([&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-"))
        }
        Type::BYTEA => return Err("no blobs".into()),
        _ => return Err(format!("cast the {} column to text", kind.name())),
    }))
}

/// `numeric`, which `SUM` of whole numbers also answers: a whole number when it
/// is one, else the nearest float. A whole one too large for that is text.
fn numeric(raw: &[u8]) -> Option<SqlValue> {
    let mut parts = raw.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]]));
    let (count, weight, sign, _scale) = (parts.next()?, i32::from(parts.next()?), parts.next()? as u16, parts.next()?);
    let minus = match sign {
        0 => "",
        0x4000 => "-",
        0xC000 => return Some(SqlValue::Text("NaN".into())),
        0xD000 => return Some(SqlValue::Text("Infinity".into())),
        0xF000 => return Some(SqlValue::Text("-Infinity".into())),
        _ => return None,
    };
    let digits: Vec<i16> = parts.collect();
    if digits.len() != usize::try_from(count).ok()? {
        return None;
    }
    // Digits of base 10000; the first is worth 10000 to the power `weight`.
    let digit = |power: i32| {
        let at = usize::try_from(weight - power).ok();
        format!("{:04}", at.and_then(|i| digits.get(i)).copied().unwrap_or(0))
    };
    let whole: String = (0..=weight.max(0)).rev().map(digit).collect();
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let part: String = (weight - i32::from(count) + 1..0).rev().map(digit).collect();
    if part.bytes().any(|b| b != b'0') {
        return format!("{minus}{whole}.{part}").parse().ok().map(SqlValue::Real);
    }
    let text = format!("{minus}{whole}");
    Some(text.parse().map_or(SqlValue::Text(text), SqlValue::Integer))
}

/// Days since 2000-01-01 as a date (the proleptic Gregorian calendar).
fn date(days: i64) -> String {
    let z = days + 730_425; // from 0000-03-01
    let (era, day) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let left = day - (365 * year + year / 4 - year / 100);
    let from_march = (5 * left + 2) / 153;
    let month = if from_march < 10 { from_march + 3 } else { from_march - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{:02}", left - (153 * from_march + 2) / 5 + 1)
}

/// Microseconds since 2000-01-01, written as SQLite does: UTC.
fn moment(us: i64) -> String {
    match us {
        i64::MAX => return "infinity".into(),
        i64::MIN => return "-infinity".into(),
        _ => {}
    }
    const DAY: i64 = 86_400_000_000;
    let (days, rest) = (us.div_euclid(DAY), us.rem_euclid(DAY));
    let (s, us) = (rest / 1_000_000, rest % 1_000_000);
    let mut text = format!("{} {:02}:{:02}:{:02}", date(days), s / 3600, s / 60 % 60, s % 60);
    if us != 0 {
        text.push_str(format!(".{us:06}").trim_end_matches('0'));
    }
    text
}

#[cfg(test)]
#[path = "pg_tests.rs"]
mod tests;
