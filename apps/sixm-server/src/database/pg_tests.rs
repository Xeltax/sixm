//! Against a real PostgreSQL server: `SIXM_TEST_POSTGRES` is the address of an
//! empty database and a role that may create roles. Without it those tests do
//! nothing but say so; with `SIXM_TEST_POSTGRES_REQUIRED` (CI) they fail.
use super::*;

#[test]
fn values_read_as_they_were_written() {
    for (days, want) in [(0, "2000-01-01"), (-1, "1999-12-31"), (59, "2000-02-29"), (-10957, "1970-01-01"), (36_584, "2100-03-01")] {
        assert_eq!(date(days), want);
    }
    assert_eq!(moment(0), "2000-01-01 00:00:00");
    assert_eq!(moment(-1), "1999-12-31 23:59:59.999999");
    assert_eq!(moment(1_500_000), "2000-01-01 00:00:01.5");
    let number = |parts: &[u16]| numeric(&parts.iter().flat_map(|p| p.to_be_bytes()).collect::<Vec<_>>());
    assert_eq!(number(&[0, 0, 0, 0]), Some(SqlValue::Integer(0)));
    assert_eq!(number(&[2, 1, 0, 0, 12, 34]), Some(SqlValue::Integer(120_034)));
    assert_eq!(number(&[1, 1, 0x4000, 0, 5]), Some(SqlValue::Integer(-50_000)));
    assert_eq!(number(&[2, 0, 0x4000, 2, 1, 2500]), Some(SqlValue::Real(-1.25)));
    assert_eq!(number(&[1, 0xFFFF, 0, 4, 5]), Some(SqlValue::Real(0.0005)));
    assert_eq!(number(&[1, 5, 0, 0, 1]), Some(SqlValue::Text("100000000000000000000".into())));
    assert_eq!(number(&[0, 0, 0xC000, 0]), Some(SqlValue::Text("NaN".into())));
    assert_eq!(number(&[3, 0, 0, 0, 1]), None);
}

#[test]
fn an_address_is_checked_and_never_shown() {
    let new = |url: &str| Postgres::new(&Url(url.into()), None);
    for bad in ["nonsense", "postgres://user:hunter2@host", "postgres://host/db", "postgres://user:hunter2@host:port/db", "postgres:///db?user=a"] {
        let why = new(bad).err().unwrap_or_else(|| panic!("{bad} was taken"));
        assert!(!why.contains("hunter2"), "{why}");
    }
    let mode = |url: &str| new(url).ok().unwrap().0.owner.get_ssl_mode();
    for local in ["postgres://u:p@localhost/d", "postgres://u:p@127.0.0.1/d", "host=127.0.0.1 user=u dbname=d"] {
        assert_eq!(mode(local), SslMode::Disable, "{local}");
    }
    // Over a network it is TLS, unless the owner says otherwise.
    assert_eq!(mode("postgres://u:p@db.example.com/d"), SslMode::Require);
    assert_eq!(mode("postgres://u:p@127.0.0.1,db.example.com/d"), SslMode::Require);
    assert_eq!(mode("postgres://u:p@10.0.0.2/d?sslmode=disable"), SslMode::Disable);
    let settings = Settings { url: Some(Url("postgres://u:hunter2@h/d".into())), ..Settings::default() };
    assert!(!format!("{settings:?}").contains("hunter2"));
}

#[test]
fn every_resource_and_group_has_its_own_names() {
    assert_eq!(names("shop.db", "city").unwrap(), ("res_shop".into(), "city.res_shop".into()));
    assert_eq!(names("group.shop.db", "city").unwrap(), ("group_shop".into(), "city.group_shop".into()));
    assert_ne!(names("group_shop.db", "city"), names("group.shop.db", "city"));
    // Cut short by the server, two long names could become one role.
    assert!(names(&format!("{}.db", "a".repeat(60)), "city").is_err());
}

#[test]
fn an_unusable_address_disables_the_database() {
    let settings = Settings { url: Some(Url("nonsense".into())), ..Settings::default() };
    let engine = Engine::new(PathBuf::new(), settings);
    assert!(!engine.settings.enabled, "it fell back to SQLite files");
    let settings = Settings { url: Some(Url("postgres://u:p@localhost/d".into())), ..Settings::default() };
    let engine = Engine::new(PathBuf::new(), settings);
    assert!(engine.daily.is_none());
    assert!(engine.owner_console()("db backup").contains("pg_dump"));
}

struct Server {
    url: String,
    engine: Engine,
}

/// A server whose resources are this test's own: each uses its own names.
fn server(change: impl FnOnce(&mut Settings)) -> Option<Server> {
    let Ok(url) = std::env::var("SIXM_TEST_POSTGRES") else {
        assert!(std::env::var_os("SIXM_TEST_POSTGRES_REQUIRED").is_none(), "SIXM_TEST_POSTGRES is not set");
        eprintln!("skipped: SIXM_TEST_POSTGRES is not set");
        return None;
    };
    let mut settings = Settings { url: Some(Url(url.clone())), ..Settings::default() };
    change(&mut settings);
    let engine = Engine::new(PathBuf::new(), settings);
    assert!(engine.settings.enabled);
    Some(Server { url, engine })
}

impl Server {
    /// As the owner, outside the engine.
    fn owner(&self, sql: &str) {
        let Postgres(server) = Postgres::new(&Url(self.url.clone()), None).ok().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let client = server.connect(&server.owner).await.unwrap();
            client.batch_execute(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        });
    }
    fn clean(&self, names: &[&str]) {
        for name in names {
            self.owner(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"));
        }
    }
    fn send(&self, name: &str, kind: &str, list: &[(&str, Vec<SqlValue>)]) -> DatabaseResult<Answer> {
        let (reply, answer) = mpsc::channel();
        self.engine.pending.fetch_add(1, Ordering::AcqRel);
        let batch = kind == "transaction";
        let queries = list
            .iter()
            .map(|(sql, values)| {
                let mut q = query(if batch { "run" } else { kind }, (*sql).into(), None, &self.engine.settings).unwrap();
                q.params = values.iter().cloned().enumerate().map(|(i, v)| ((i + 1).to_string(), v)).collect();
                q
            })
            .collect();
        let file = format!("{name}.db");
        let lane = owner::shard(&file);
        let ticket = Ticket { _admission: None, _write: None, owner: name.into(), transaction: batch, at: Instant::now(), file, queries, reply };
        self.engine.tx[lane].send(Work::Request(ticket)).ok().unwrap();
        answer.recv_timeout(Duration::from_secs(20)).unwrap()
    }
    fn ask(&self, name: &str, kind: &str, sql: &str, values: &[SqlValue]) -> DatabaseResult<Answer> {
        self.send(name, kind, &[(sql, values.to_vec())])
    }
    fn run(&self, name: &str, sql: &str) -> i64 {
        match self.ask(name, "run", sql, &[]) {
            Ok(Answer::Count(n)) => n,
            Ok(_) => panic!("{sql}: not a count"),
            Err(e) => panic!("{sql}: {e}"),
        }
    }
    fn value(&self, name: &str, sql: &str, values: &[SqlValue]) -> SqlValue {
        match self.ask(name, "scalar", sql, values) {
            Ok(Answer::Scalar(Cell::Plain(v))) => v,
            Ok(Answer::Scalar(Cell::Flag(b))) => SqlValue::Text(format!("flag {b}")),
            Ok(_) => panic!("{sql}: not a value"),
            Err(e) => panic!("{sql}: {e}"),
        }
    }
    fn refused(&self, name: &str, kind: &str, sql: &str) -> String {
        self.ask(name, kind, sql, &[]).err().unwrap_or_else(|| panic!("{kind} took {sql}"))
    }
}
fn int(n: i64) -> SqlValue {
    SqlValue::Integer(n)
}
fn str(s: &str) -> SqlValue {
    SqlValue::Text(s.into())
}

#[test]
fn postgres_saves_and_reads_what_scripts_use() {
    let Some(s) = server(|_| {}) else { return };
    s.clean(&["res_t-values"]);
    let n = "t-values";
    s.run(n, "CREATE TABLE a(id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name TEXT UNIQUE, cash BIGINT, part REAL, on_duty BOOLEAN, at TIMESTAMPTZ, data JSONB, rate NUMERIC(10,2))");
    let row = [str("é'; DROP TABLE a; --"), int(250), SqlValue::Real(0.5), int(1), str("2026-12-16 03:00:00"), str("{\"k\": [1]}"), SqlValue::Real(1.25)];
    let sql = "INSERT INTO a(name, cash, part, on_duty, at, data, rate) VALUES(?, ?, ?, ?, ?, ?, ?)";
    assert!(matches!(s.ask(n, "insert", sql, &row), Ok(Answer::Count(1))));
    for (column, want) in [
        ("name", row[0].clone()),
        ("cash", int(250)),
        ("part", SqlValue::Real(0.5)),
        ("on_duty", str("flag true")),
        ("at", str("2026-12-16 03:00:00")),
        ("data", str("{\"k\": [1]}")),
        ("rate", SqlValue::Real(1.25)),
        ("sum(cash)", int(250)),
        ("count(*)", int(1)),
        ("NULL::text", SqlValue::Null),
        ("gen_random_uuid() IS NOT NULL", str("flag true")),
    ] {
        let group = if column.contains('(') { "" } else { " LIMIT 1" };
        assert_eq!(s.value(n, &format!("SELECT {column} FROM a{group}"), &[]), want, "{column}");
    }
    // A whole Lua number that arrives as a float still fits a whole column.
    assert!(s.ask(n, "run", "UPDATE a SET cash = cash + ? WHERE name = ?", &[SqlValue::Real(50.0), row[0].clone()]).is_ok());
    assert_eq!(s.value(n, "SELECT cash FROM a WHERE id = ?", &[int(1)]), int(300));
    let Ok(Answer::One(Some(line))) = s.ask(n, "one", "SELECT id, cash FROM a", &[]) else { panic!() };
    assert_eq!(line.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["id", "cash"]);
    assert!(matches!(s.ask(n, "one", "SELECT id FROM a WHERE id = 9", &[]), Ok(Answer::One(None))));
    assert_eq!(s.value(n, "SELECT id FROM a WHERE id = 9", &[]), SqlValue::Null);
}

#[test]
fn postgres_inserts_answer_the_new_id() {
    let Some(s) = server(|_| {}) else { return };
    s.clean(&["res_t-insert"]);
    let n = "t-insert";
    s.run(n, "CREATE TABLE a(id SERIAL PRIMARY KEY, v TEXT UNIQUE)");
    s.run(n, "CREATE TABLE plain(v TEXT)");
    let id = |sql: &str| match s.ask(n, "insert", sql, &[]) {
        Ok(Answer::Count(id)) => Ok(id),
        Ok(_) => panic!(),
        Err(e) => Err(e),
    };
    assert_eq!(id("INSERT INTO a(v) VALUES('x')"), Ok(1));
    assert_eq!(id("INSERT INTO a(v) VALUES('y') RETURNING id"), Ok(2));
    // Not the id of an earlier save.
    assert_eq!(id("INSERT INTO plain VALUES('x')"), Ok(0));
    assert_eq!(id("INSERT INTO a(v) VALUES('x') ON CONFLICT DO NOTHING"), Ok(0));
    assert!(id("INSERT INTO a(v) VALUES('p'),('q')").is_err());
    assert_eq!(s.value(n, "SELECT count(*) FROM a", &[]), int(2), "a refused save was kept");
    assert!(id("INSERT INTO a(v) VALUES('p'),('q') RETURNING id").is_ok_and(|id| id > 2));
    assert!(id("INSERT INTO a(v) VALUES('z') RETURNING v").is_err());
}

#[test]
fn postgres_keeps_resources_apart() {
    let Some(s) = server(|c| drop(c.groups.insert("t-eco".into(), vec!["t-bank".into(), "t-shops".into()]))) else { return };
    s.clean(&["res_t-one", "res_t-two", "group_t-eco"]);
    s.run("t-one", "CREATE TABLE secret(v TEXT)");
    s.run("t-one", "INSERT INTO secret VALUES('mine')");
    s.run("t-two", "CREATE TABLE own(v TEXT)");
    let not = "database action not permitted";
    for sql in ["SELECT v FROM \"res_t-one\".secret", "SELECT rolpassword FROM pg_authid", "SELECT pg_read_file('PG_VERSION')"] {
        assert!(s.refused("t-two", "scalar", sql).starts_with(not), "{sql}");
    }
    for sql in [
        "UPDATE \"res_t-one\".secret SET v = 'x'",
        "DROP TABLE \"res_t-one\".secret",
        "CREATE TABLE \"res_t-one\".a(b INT)",
        "SET ROLE NONE",
        "GRANT ALL ON own TO PUBLIC",
        "COMMIT",
        "DO $$ BEGIN END $$",
    ] {
        let why = s.refused("t-two", "run", sql);
        assert!(why.starts_with(not) || why.starts_with("must be owner"), "{sql}: {why}");
    }
    // It can't take another's role, and the name of a table there finds none.
    let database = s.engine.settings.url.as_ref().unwrap().0.parse::<Config>().unwrap().get_dbname().unwrap().to_owned();
    assert!(s.ask("t-two", "run", "SELECT set_config('role', ?, false)", &[str(&format!("{database}.res_t-one"))]).is_err());
    assert!(s.refused("t-two", "all", "SELECT * FROM secret").contains("does not exist"));
    assert!(s.refused("t-two", "run", "SELECT 1; DROP TABLE own").contains("multiple commands"));
    assert_eq!(s.value("t-one", "SELECT v FROM secret", &[]), str("mine"));
    // The members of a group share one.
    assert_eq!(s.engine.settings.file("t-bank"), Ok("group.t-eco.db".into()));
    assert_eq!(s.engine.settings.file("t-bank"), s.engine.settings.file("t-shops"));
    s.run("group.t-eco", "CREATE TABLE IF NOT EXISTS ledger(v INT)");
    // What one request changes in its session is gone for the next.
    s.run("t-two", "SELECT set_config('search_path', 'nowhere', false)");
    assert_eq!(s.value("t-two", "SELECT count(*) FROM own", &[]), int(0));
}

#[test]
fn postgres_transactions_are_all_or_nothing() {
    let Some(s) = server(|_| {}) else { return };
    s.clean(&["res_t-batch"]);
    let n = "t-batch";
    s.run(n, "CREATE TABLE a(v INT UNIQUE DEFERRABLE INITIALLY DEFERRED)");
    let add = |values: &[i64]| s.send(n, "transaction", &values.iter().map(|v| ("INSERT INTO a VALUES(?)", vec![int(*v)])).collect::<Vec<_>>());
    assert!(matches!(add(&[1, 2]), Ok(Answer::Committed)));
    assert!(s.send(n, "transaction", &[("INSERT INTO a VALUES(3)", vec![]), ("INSERT INTO missing VALUES(1)", vec![])]).is_err());
    // Refused only at the commit: an answer, not an uncertain end.
    let why = add(&[4, 4]).err().unwrap();
    assert!(why.contains("unique"), "{why}");
    assert_eq!(s.value(n, "SELECT count(*) FROM a", &[]), int(2));
    assert!(s.refused(n, "all", "INSERT INTO a VALUES(9) RETURNING v").starts_with("use db.run for writes"));
    assert!(s.refused(n, "all", "INSERT INTO a VALUES(9)").starts_with("use db.run for writes"));
}

#[test]
fn postgres_requests_keep_their_limits() {
    let Some(s) = server(|c| (c.rows, c.bytes, c.run_ms) = (3, 4096, 400)) else { return };
    s.clean(&["res_t-limits"]);
    let n = "t-limits";
    assert!(matches!(s.ask(n, "all", "SELECT * FROM generate_series(1, 3) AS v", &[]), Ok(Answer::Rows(r)) if r.len() == 3));
    assert!(s.refused(n, "all", "SELECT * FROM generate_series(1, 4) AS v").starts_with("too many rows"));
    assert!(s.refused(n, "one", "SELECT * FROM generate_series(1, 2) AS v").starts_with("too many rows"));
    assert!(s.refused(n, "scalar", "SELECT repeat('x', 5000)").starts_with("answer too large"));
    assert!(s.refused(n, "scalar", "SELECT 1, 2").starts_with("use distinct"));
    assert!(s.refused(n, "scalar", "SELECT 1 AS a, 2 AS b").starts_with("scalar expects"));
    assert!(s.refused(n, "scalar", "SELECT 'x'::bytea").starts_with("no blobs"));
    assert!(s.refused(n, "scalar", "SELECT '{1}'::int[]").starts_with("cast the"));
    assert!(s.refused(n, "scalar", "SELECT ?::int").starts_with("database parameter count"));
    let start = Instant::now();
    assert!(s.refused(n, "all", "SELECT pg_sleep(30)::text").starts_with("database query timeout"));
    // Lifting the server's own limit doesn't lift ours.
    let sql = [("SELECT set_config('statement_timeout', '0', false)", vec![]), ("SELECT pg_sleep(30)", vec![])];
    assert!(s.send(n, "transaction", &sql).err().unwrap().starts_with("database query timeout"));
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    // Nor does it go on in PostgreSQL after we gave up: a role has few
    // connections, so one left running each time would lock the script out.
    for _ in 0..ROLE_MOST + 2 {
        assert!(s.send(n, "transaction", &sql).err().unwrap().starts_with("database query timeout"));
    }
    assert_eq!(s.value(n, "SELECT count(*) FROM pg_stat_activity WHERE usename = current_user AND pid <> pg_backend_pid() AND state = 'active'", &[]), int(0));
}

#[test]
fn postgres_connections_that_end_are_made_again() {
    let Some(s) = server(|_| {}) else { return };
    s.clean(&["res_t-lost"]);
    let n = "t-lost";
    s.run(n, "CREATE TABLE a(v INT)");
    let end = "SELECT pg_terminate_backend(pid, 2000) FROM pg_stat_activity WHERE usename LIKE '%.res_t-lost'";
    // Between two requests: the next one doesn't notice.
    s.owner(end);
    assert_eq!(s.run(n, "INSERT INTO a VALUES(1)"), 1);
    // During one: it failed and nothing was saved, and the next one works.
    std::thread::scope(|scope| {
        let cut = scope.spawn(|| s.send(n, "transaction", &[("INSERT INTO a VALUES(2)", vec![]), ("SELECT pg_sleep(1)", vec![])]));
        std::thread::sleep(Duration::from_millis(400));
        s.owner(end);
        assert!(cut.join().unwrap().err().unwrap().starts_with(LOST));
    });
    assert_eq!(s.value(n, "SELECT sum(v) FROM a", &[]), int(1));
}

#[test]
fn postgres_out_of_reach_fails_fast() {
    // Nothing listens on this port.
    let settings = Settings { url: Some(Url("postgres://u:p@127.0.0.1:1/d".into())), ..Settings::default() };
    let s = Server { url: String::new(), engine: Engine::new(PathBuf::new(), settings) };
    assert!(s.refused("a", "scalar", "SELECT 1").starts_with(LOST));
    let start = Instant::now();
    for _ in 0..20 {
        assert!(s.refused("a", "scalar", "SELECT 1").starts_with(LOST));
    }
    assert!(start.elapsed() < Duration::from_millis(500), "each request tried to connect");
}

#[test]
fn postgres_refuses_mysql_names_with_a_reason() {
    let Some(s) = server(|_| {}) else { return };
    let vm = Vm::new("t-mysql", sixm_script::Limits::SERVER, |_| {}).unwrap();
    let session = s.engine.bind(&vm).unwrap();
    vm.load("mysql", include_str!("../mysql.luau")).unwrap();
    vm.load(
        "probe",
        "assert(db.dialect == 'postgres'); said = {}
         db._mysql = nil
         db.mysql_query('SELECT 1', nil, function(v, e) said.mysql = e end)
         db.scalar('SELECT ?::int + 1', {1}, function(v, e) said.value = v; said.why = e end)",
    )
    .unwrap();
    session.activate();
    let until = Instant::now() + Duration::from_secs(10);
    while vm.eval("return said.value ~= nil or said.why ~= nil").unwrap() != serde_json::json!(true) {
        assert!(Instant::now() < until, "no answer");
        session.pump_until(&vm, Instant::now() + Duration::from_millis(2)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    vm.load("check", "assert(said.value == 2, tostring(said.why)); assert(said.mysql:find('not with PostgreSQL yet'), said.mysql)").unwrap();
}

#[test]
fn postgres_over_tls_checks_who_answers() {
    // A server with TLS, its authority's certificate, and one of another.
    let (Ok(url), Ok(ca), Ok(other)) = (std::env::var("SIXM_TEST_POSTGRES_TLS"), std::env::var("SIXM_TEST_POSTGRES_CA"), std::env::var("SIXM_TEST_POSTGRES_OTHER_CA")) else {
        eprintln!("skipped: no TLS server to test with");
        return;
    };
    let reach = |ca: Option<&str>| {
        let settings = Settings { url: Some(Url(url.clone())), ca: ca.map(PathBuf::from), ..Settings::default() };
        let s = Server { url: url.clone(), engine: Engine::new(PathBuf::new(), settings) };
        s.ask("t-tls", "scalar", "SELECT ssl::text FROM pg_stat_ssl WHERE pid = pg_backend_pid()", &[])
    };
    assert!(matches!(reach(Some(&ca)), Ok(Answer::Scalar(Cell::Plain(SqlValue::Text(on)))) if on == "true"));
    for wrong in [Some(other.as_str()), None] {
        let why = reach(wrong).err().expect("an unknown server was trusted");
        assert!(why.contains("certificate"), "{why}");
    }
}
