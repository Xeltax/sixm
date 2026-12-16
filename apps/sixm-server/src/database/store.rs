//! What the workers need from a database: open the one of a resource or group,
//! and run a request in it. Queues, quotas, quarantine and the answers to
//! scripts are the same whatever is behind this.
use super::*;

/// The databases a worker keeps open, with when each was last used.
pub(super) type Pool = BTreeMap<String, (Instant, Box<dyn Store>)>;

pub(super) trait Backend: Send + Sync {
    /// Opens the database `ticket.file` names, and makes it when it is new.
    /// Called on the worker that will use it; it never leaves that thread.
    fn open(&self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Box<dyn Store>>;
}

pub(super) trait Store {
    /// Runs the request's statements in one transaction, within the limits of
    /// `settings`. An error that starts with `database commit` (nobody knows
    /// whether it was saved) or `database corrupt` quarantines the database
    /// until the server restarts: nothing is ever tried again by itself.
    fn perform(&mut self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Answer>;
    /// Whether no transaction is open, so that the next request may use it.
    fn idle(&self) -> bool;
    /// Rolls back what a failed request left open. It is closed right after.
    fn abandon(&mut self);
}

/// A SQLite file for each resource or group, in `db` under the data folder.
pub(super) struct Sqlite {
    root: PathBuf,
}

impl Sqlite {
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl Backend for Sqlite {
    fn open(&self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Box<dyn Store>> {
        Ok(Box::new(open(&self.root, settings, ticket)?))
    }
}

impl Store for Connection {
    fn perform(&mut self, settings: &Settings, ticket: &Ticket) -> DatabaseResult<Answer> {
        perform(self, settings, ticket)
    }
    fn idle(&self) -> bool {
        self.is_autocommit()
    }
    fn abandon(&mut self) {
        let _ = self.progress_handler(0, None::<fn() -> bool>);
        let _ = self.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        if !self.is_autocommit() {
            let _ = self.execute_batch("ROLLBACK");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A backend without a database: it notes what the worker asks of it, and
    /// a request's SQL says how it ends.
    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<Vec<String>>>);
    struct FakeStore {
        log: Fake,
        file: String,
        idle: bool,
    }
    impl Fake {
        fn note(&self, what: &str, file: &str) {
            self.0.lock().unwrap().push(format!("{what} {file}"));
        }
        fn taken(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }
    impl Backend for Fake {
        fn open(&self, _: &Settings, ticket: &Ticket) -> DatabaseResult<Box<dyn Store>> {
            self.note("open", &ticket.file);
            Ok(Box::new(FakeStore { log: self.clone(), file: ticket.file.clone(), idle: true }))
        }
    }
    impl Store for FakeStore {
        fn perform(&mut self, _: &Settings, ticket: &Ticket) -> DatabaseResult<Answer> {
            self.log.note("perform", &self.file);
            match ticket.queries[0].sql.as_str() {
                "ok" => Ok(Answer::Count(1)),
                "left open" => {
                    self.idle = false;
                    Ok(Answer::Count(1))
                }
                why => Err(why.into()),
            }
        }
        fn idle(&self) -> bool {
            self.idle
        }
        fn abandon(&mut self) {
            self.log.note("abandon", &self.file);
        }
    }
    impl Drop for FakeStore {
        fn drop(&mut self) {
            self.log.note("close", &self.file);
        }
    }

    fn ask(engine: &Engine, file: &str, sql: &str) -> DatabaseResult<Answer> {
        let (reply, answer) = mpsc::channel();
        engine.pending.fetch_add(1, Ordering::AcqRel);
        let ticket = Ticket {
            _admission: None,
            _write: None,
            owner: "test".into(),
            transaction: false,
            at: Instant::now(),
            file: file.into(),
            queries: vec![query("run", sql.into(), None, &engine.settings).unwrap()],
            reply,
        };
        engine.tx[owner::shard(file)].send(Work::Request(ticket)).ok().unwrap();
        answer.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn a_worker_reuses_only_a_database_that_is_sure() {
        let fake = Fake::default();
        let engine = Engine::with(Arc::new(fake.clone()), PathBuf::new(), Settings::default());
        // Kept open from one request to the next.
        assert!(ask(&engine, "a.db", "ok").is_ok());
        assert!(ask(&engine, "a.db", "ok").is_ok());
        assert_eq!(fake.taken(), ["open a.db", "perform a.db", "perform a.db"]);
        // A failed request, or one that left a transaction open, closes it.
        assert!(ask(&engine, "a.db", "no such table").is_err());
        assert_eq!(fake.taken(), ["perform a.db", "abandon a.db", "close a.db"]);
        assert!(ask(&engine, "a.db", "left open").is_ok());
        assert_eq!(fake.taken(), ["open a.db", "perform a.db", "abandon a.db", "close a.db"]);
        assert!(ask(&engine, "a.db", "ok").is_ok());
        assert_eq!(fake.taken(), ["open a.db", "perform a.db"]);
    }

    #[test]
    fn an_uncertain_commit_is_never_tried_again() {
        for why in ["database commit outcome unknown", "database corrupt"] {
            let fake = Fake::default();
            let engine = Engine::with(Arc::new(fake.clone()), PathBuf::new(), Settings::default());
            assert!(ask(&engine, "a.db", why).is_err());
            assert_eq!(fake.taken(), ["open a.db", "perform a.db", "abandon a.db", "close a.db"]);
            let refused = ask(&engine, "a.db", "ok").err().unwrap();
            assert_eq!(refused, "database quarantined until restart");
            assert!(fake.taken().is_empty(), "a quarantined database was touched");
            // The others go on.
            assert!(ask(&engine, "b.db", "ok").is_ok());
        }
    }
}
