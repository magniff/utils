//! The todos: a few lines of text pinned to a day, kept in a SQLite database
//! (`$XDG_DATA_HOME/calendar/todos.db`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use utils::paths;

use crate::date::Date;

#[derive(Clone, Debug, PartialEq)]
pub struct Todo {
    pub id: i64,
    pub text: String,
    pub done: bool,
}

/// How many todos a day has, and how many of them are done.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    pub total: u32,
    pub done: u32,
}

impl Tally {
    pub fn open(self) -> u32 {
        self.total - self.done
    }
}

pub struct Store {
    db: Connection,
}

/// The database's layout, one entry per version (`PRAGMA user_version`).
const MIGRATIONS: &[&str] = &["
    CREATE TABLE todos (
        id      INTEGER PRIMARY KEY,
        day     TEXT    NOT NULL,             -- 2026-12-06
        text    TEXT    NOT NULL,
        done    INTEGER NOT NULL DEFAULT 0,
        created INTEGER NOT NULL DEFAULT (unixepoch())
    );
    CREATE INDEX todos_day ON todos (day);
"];

impl Store {
    pub fn default_path() -> PathBuf {
        paths::data_dir().join(crate::PROGRAM.name).join("todos.db")
    }

    pub fn open(path: &Path) -> anyhow::Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Store::new(db)
    }

    #[cfg(test)]
    pub fn in_memory() -> Store {
        Store::new(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn new(db: Connection) -> anyhow::Result<Store> {
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
            tx.commit()?;
        }
        Ok(Store { db })
    }

    /// The day's todos, open ones first, each lot in the order they were added.
    pub fn day(&self, day: Date) -> anyhow::Result<Vec<Todo>> {
        let mut q = self
            .db
            .prepare_cached("SELECT id, text, done FROM todos WHERE day = ?1 ORDER BY done, id")?;
        let rows = q.query_map([day.to_string()], |r| {
            Ok(Todo {
                id: r.get(0)?,
                text: r.get(1)?,
                done: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every day from `from` to `to` (both included) that has todos.
    pub fn tallies(&self, from: Date, to: Date) -> anyhow::Result<HashMap<Date, Tally>> {
        let mut q = self
            .db
            .prepare_cached("SELECT day, count(*), sum(done) FROM todos WHERE day BETWEEN ?1 AND ?2 GROUP BY day")?;
        let rows = q.query_map([from.to_string(), to.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (day, total, done) = row?;
            if let Some(day) = Date::parse(&day) {
                out.insert(day, Tally { total, done });
            }
        }
        Ok(out)
    }

    /// The latest day before `day` with a todo still open, if any.
    pub fn open_before(&self, day: Date) -> anyhow::Result<Option<Date>> {
        let mut q = self
            .db
            .prepare_cached("SELECT max(day) FROM todos WHERE day < ?1 AND NOT done")?;
        let found: Option<String> = q.query_row([day.to_string()], |r| r.get(0)).optional()?.flatten();
        Ok(found.as_deref().and_then(Date::parse))
    }

    pub fn add(&self, day: Date, text: &str) -> anyhow::Result<i64> {
        self.db.execute(
            "INSERT INTO todos (day, text) VALUES (?1, ?2)",
            params![day.to_string(), text],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn set_done(&self, id: i64, done: bool) -> anyhow::Result<()> {
        self.db
            .execute("UPDATE todos SET done = ?2 WHERE id = ?1", params![id, done])?;
        Ok(())
    }

    pub fn set_text(&self, id: i64, text: &str) -> anyhow::Result<()> {
        self.db
            .execute("UPDATE todos SET text = ?2 WHERE id = ?1", params![id, text])?;
        Ok(())
    }

    pub fn remove(&self, id: i64) -> anyhow::Result<()> {
        self.db.execute("DELETE FROM todos WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> Date {
        Date::new(y, m, day).unwrap()
    }

    #[test]
    fn add_toggle_remove() {
        let s = Store::in_memory();
        let today = d(2026, 12, 6);
        let a = s.add(today, "buy milk").unwrap();
        let b = s.add(today, "call mum").unwrap();
        s.add(d(2026, 12, 7), "tomorrow's").unwrap();
        assert_eq!(s.day(today).unwrap().len(), 2);

        // Done ones sink to the bottom.
        s.set_done(a, true).unwrap();
        let day = s.day(today).unwrap();
        assert_eq!((day[0].id, day[0].done), (b, false));
        assert_eq!((day[1].id, day[1].done), (a, true));

        s.set_text(b, "call mum back").unwrap();
        assert_eq!(s.day(today).unwrap()[0].text, "call mum back");

        s.remove(b).unwrap();
        assert_eq!(s.day(today).unwrap().len(), 1);
        assert!(s.day(d(2026, 12, 8)).unwrap().is_empty());
    }

    #[test]
    fn tallies_and_open_before() {
        let s = Store::in_memory();
        let a = s.add(d(2026, 11, 30), "a").unwrap();
        s.add(d(2026, 11, 30), "b").unwrap();
        s.add(d(2026, 12, 6), "c").unwrap();
        s.add(d(2027, 1, 20), "out of range").unwrap();
        s.set_done(a, true).unwrap();

        let t = s.tallies(d(2026, 11, 30), d(2027, 1, 10)).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[&d(2026, 11, 30)], Tally { total: 2, done: 1 });
        assert_eq!(t[&d(2026, 11, 30)].open(), 1);
        assert_eq!(t[&d(2026, 12, 6)], Tally { total: 1, done: 0 });

        assert_eq!(s.open_before(d(2026, 12, 6)).unwrap(), Some(d(2026, 11, 30)));
        assert_eq!(s.open_before(d(2026, 11, 30)).unwrap(), None);
    }

    #[test]
    fn reopens_without_migrating_again() {
        let dir = std::env::temp_dir().join(format!("calendar-test-{}", std::process::id()));
        let path = dir.join("todos.db");
        Store::open(&path).unwrap().add(d(2026, 12, 6), "kept").unwrap();
        let again = Store::open(&path).unwrap();
        assert_eq!(again.day(d(2026, 12, 6)).unwrap()[0].text, "kept");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
