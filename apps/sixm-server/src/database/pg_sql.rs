//! What a script's statement may be on PostgreSQL, and its parameters. The
//! `db` calls take `?`, `?3`, `:name` and `@name` as with SQLite; PostgreSQL
//! only knows `$1`. Text, quoted names and comments are left as they are.
use super::DatabaseResult;

pub(super) struct Statement {
    pub sql: String,
    /// The key of each `$n`, in order, as the script's parameters are kept.
    pub keys: Vec<String>,
}

/// The statements a script may send, by their first words: rows, and the
/// tables and indexes that hold them, as the SQLite authorizer allows. What
/// controls the transaction, the session, roles or code (`COMMIT`, `SET`,
/// `GRANT`, `DO`, `CREATE FUNCTION`, `COPY`) is not among them.
fn permitted(first: &str, second: &str) -> bool {
    match first {
        "SELECT" | "WITH" | "VALUES" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "TRUNCATE" => true,
        "CREATE" => matches!(second, "TABLE" | "INDEX" | "UNIQUE"),
        "DROP" => matches!(second, "TABLE" | "INDEX"),
        "ALTER" => second == "TABLE",
        _ => false,
    }
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The end of the quoted text that starts at `i` (its opening quote).
fn quoted(b: &[u8], i: usize, escapes: bool) -> DatabaseResult<usize> {
    let mut at = i + 1;
    while at < b.len() {
        if escapes && b[at] == b'\\' {
            at += 2;
        } else if b[at] == b[i] {
            return Ok(at + 1);
        } else {
            at += 1;
        }
    }
    Err("unfinished quote".into())
}

/// The end of the comment that starts at `i`, if one does.
fn comment(b: &[u8], i: usize) -> DatabaseResult<Option<usize>> {
    if b[i..].starts_with(b"--") {
        return Ok(Some(b[i..].iter().position(|c| *c == b'\n').map_or(b.len(), |n| i + n)));
    }
    if !b[i..].starts_with(b"/*") {
        return Ok(None);
    }
    // They nest in PostgreSQL.
    let (mut depth, mut at) = (1, i + 2);
    while depth > 0 {
        match b.get(at..at + 2) {
            Some(b"/*") => (depth, at) = (depth + 1, at + 2),
            Some(b"*/") => (depth, at) = (depth - 1, at + 2),
            Some(_) => at += 1,
            None => return Err("unfinished comment".into()),
        }
    }
    Ok(Some(at))
}

/// The end of the `$tag$ ... $tag$` that starts at `i`, if one does.
fn dollar(sql: &str, i: usize) -> DatabaseResult<Option<usize>> {
    let b = sql.as_bytes();
    let mut at = i + 1;
    while at < b.len() && b[at] != b'$' && word(b[at]) {
        at += 1;
    }
    if b.get(at) != Some(&b'$') || b[i + 1].is_ascii_digit() {
        return Ok(None);
    }
    let tag = &sql[i..=at];
    let end = sql[at + 1..].find(tag).ok_or("unfinished quote")?;
    Ok(Some(at + 1 + end + tag.len()))
}

pub(super) fn read(sql: &str) -> DatabaseResult<Statement> {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let (mut keys, mut words) = (Vec::<String>::new(), Vec::<String>::new());
    let (mut i, mut asked, mut brackets, mut native) = (0, 0usize, 0usize, 0usize);
    while i < b.len() {
        let run = |from: usize, of: fn(u8) -> bool| from + b[from..].iter().take_while(|c| of(**c)).count();
        let end = if let Some(end) = comment(b, i)? {
            end
        } else {
            match b[i] {
                b'\'' | b'"' => {
                    if words.is_empty() {
                        return Err("database action not permitted".into());
                    }
                    quoted(b, i, false)?
                }
                b'$' => match dollar(sql, i)? {
                    Some(end) => end,
                    None => {
                        let end = run(i + 1, |c| c.is_ascii_digit());
                        let n: usize = sql[i + 1..end].parse().map_err(|_| "unexpected $")?;
                        if n == 0 || n > u16::MAX as usize {
                            return Err("parameters are $1 and up".into());
                        }
                        native = native.max(n);
                        end
                    }
                },
                c if word(c) => {
                    let end = run(i, word);
                    if words.len() < 2 {
                        words.push(sql[i..end].to_ascii_uppercase());
                    }
                    // E'...' takes backslash escapes; B'', X'', N'' and U&'' don't.
                    if end == i + 1 && matches!(c, b'e' | b'E') && b.get(end) == Some(&b'\'') {
                        quoted(b, end, true)?
                    } else {
                        end
                    }
                }
                // `??` is the operator `?` of jsonb.
                b'?' if b.get(i + 1) == Some(&b'?') => {
                    out.push('?');
                    i += 2;
                    continue;
                }
                b'?' | b':' | b'@' => {
                    let numbered = b[i] == b'?';
                    let end = if numbered { run(i + 1, |c| c.is_ascii_digit()) } else { run(i + 1, word) };
                    let name = &sql[i + 1..end];
                    let key = if numbered {
                        asked = if name.is_empty() { asked + 1 } else { name.parse().map_err(|_| "bad parameter number")? };
                        Some(asked.to_string())
                    } else {
                        // Not a cast (`::`), an array's slice (`[1:n]`) or an operator (`@>`).
                        let other = b[i] == b':' && (i > 0 && b[i - 1] == b':' || brackets > 0);
                        let start = name.bytes().next().is_some_and(|c| !c.is_ascii_digit() && c != b'$');
                        (start && !other).then(|| name.to_owned())
                    };
                    if let Some(key) = key {
                        let n = keys.iter().position(|k| *k == key).unwrap_or_else(|| {
                            keys.push(key);
                            keys.len() - 1
                        });
                        out.push_str(&format!("${}", n + 1));
                        i = end;
                        continue;
                    }
                    i + 1
                }
                c => {
                    match c {
                        b'[' => brackets += 1,
                        b']' => brackets = brackets.saturating_sub(1),
                        // A statement starts with a word; `(SELECT ...)` is one too.
                        b'(' | b' ' | b'\t' | b'\r' | b'\n' => {}
                        _ if words.is_empty() => return Err("database action not permitted".into()),
                        _ => {}
                    }
                    i + 1
                }
            }
        };
        out.push_str(&sql[i..end]);
        i = end;
    }
    let at = |n: usize| words.get(n).map_or("", String::as_str);
    if !permitted(at(0), at(1)) {
        return Err("database action not permitted".into());
    }
    if native > 0 {
        if !keys.is_empty() {
            return Err("use one kind of parameter in a statement".into());
        }
        keys = (1..=native).map(|n| n.to_string()).collect();
    }
    Ok(Statement { sql: out, keys })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_are_numbered_and_text_is_left_alone() {
        for (sql, want, keys) in [
            ("SELECT ?, ?", "SELECT $1, $2", "1,2"),
            ("SELECT ?2, ?1, ?2", "SELECT $1, $2, $1", "2,1"),
            ("SELECT :a, @b, :a", "SELECT $1, $2, $1", "a,b"),
            ("SELECT $2, $1", "SELECT $2, $1", "1,2"),
            ("SELECT '?', \"a?\", ? -- ?\n, ?", "SELECT '?', \"a?\", $1 -- ?\n, $2", "1,2"),
            ("SELECT 'it''s ?', ?", "SELECT 'it''s ?', $1", "1"),
            (r"SELECT E'\'?', ?", r"SELECT E'\'?', $1", "1"),
            (r"SELECT '\', ?", r"SELECT '\', $1", "1"),
            ("SELECT /* ? /* ? */ ? */ ?", "SELECT /* ? /* ? */ ? */ $1", "1"),
            ("SELECT $$ ? $$, $q$ $$ ? $q$, ?", "SELECT $$ ? $$, $q$ $$ ? $q$, $1", "1"),
            ("SELECT x::text, ?::int", "SELECT x::text, $1::int", "1"),
            ("SELECT a[1:n], b @> ?, c ?? 'k'", "SELECT a[1:n], b @> $1, c ? 'k'", "1"),
            ("SELECT 'é', :é", "SELECT 'é', $1", "é"),
        ] {
            let got = read(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!((got.sql.as_str(), got.keys.join(",").as_str()), (want, keys), "{sql}");
        }
        for bad in [
            "SELECT 'x", "SELECT \"x", "SELECT /* x", "SELECT $q$ x", "SELECT $1, ?", "SELECT $0", "SELECT $",
            "SELECT ?99999999999999999999999", "SELECT E'x\\",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_rows_tables_and_indexes() {
        for sql in [
            "select 1", "-- note\n SELECT 1", "/* a /* b */ c */ SELECT 1", "(SELECT 1)", "WITH a AS (SELECT 1) SELECT * FROM a",
            "VALUES (1)", "insert into a values(1)", "CREATE TABLE a(b int)", "create unique index a on b(c)", "CREATE INDEX a ON b(c)",
            "DROP TABLE a", "ALTER TABLE a ADD b int", "TRUNCATE a",
        ] {
            assert!(read(sql).is_ok(), "{sql}");
        }
        for sql in [
            "", "  ", "COMMIT", "rollback", "BEGIN", "/* SELECT */ COMMIT", "--SELECT\nCOMMIT", "SAVEPOINT a", "SET ROLE x", "RESET ROLE",
            "SET search_path TO x", "SET statement_timeout = 0", "DO $$ BEGIN END $$", "COPY a TO PROGRAM 'x'",
            "CREATE FUNCTION f() RETURNS int", "CREATE ROLE x", "CREATE SCHEMA x", "CREATE EXTENSION x", "CREATE TEMP TABLE x(a int)",
            "CREATE VIEW x AS SELECT 1", "GRANT SELECT ON a TO b", "ALTER ROLE x", "ALTER SYSTEM SET x = 1", "ALTER DEFAULT PRIVILEGES",
            "DROP SCHEMA x", "LISTEN a", "NOTIFY a", "LOCK TABLE a", "CALL x()", "EXPLAIN ANALYZE DELETE FROM a", "DISCARD ALL",
            "PREPARE a AS SELECT 1", "VACUUM", "; SELECT 1", "'SELECT' COMMIT", "$$SELECT$$ COMMIT",
        ] {
            assert!(read(sql).is_err(), "{sql}");
        }
    }
}
