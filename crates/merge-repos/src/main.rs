//! `merge-repos <catalog.db> <repos.json>`: adds the plugin pack's repositories
//! to an existing catalog. What the user already has stays as it is.
//! Called by `tools/install-repos.ps1`, on PCs without Python or SQLite.

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use rusqlite::types::Value as Sql;
use rusqlite::{params_from_iter, Connection, OpenFlags, TransactionBehavior};
use serde_json::Value;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [db, json] = args.as_slice() else {
        eprintln!("merge-repos <catalog.db> <repos.json>");
        std::process::exit(2);
    };
    match merge(Path::new(db), Path::new(json)) {
        Ok(added) => println!("{added}"),
        Err(e) => {
            eprintln!("merge-repos: {e}");
            std::process::exit(1);
        }
    }
}

/// `repos.json` is `{"columns": [...], "rows": [[...]]}`. All rows go in, or none.
/// Returns how many were new.
fn merge(db: &Path, json: &Path) -> Result<usize> {
    let doc: Value = serde_json::from_slice(&std::fs::read(json)?)?;
    let columns: Vec<&str> = array(&doc, "columns")?.iter().map(|c| c.as_str().ok_or("a column name is not text")).collect::<std::result::Result<_, _>>()?;
    let rows = array(&doc, "rows")?;

    // Never creates the file: a new installation gets the pack's own catalog.db.
    let mut conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    // The app may be running.
    conn.busy_timeout(Duration::from_secs(15))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS repositories (
            url TEXT PRIMARY KEY, name TEXT NOT NULL, manifest_json TEXT NOT NULL,
            icon_url TEXT, plugin_count INTEGER DEFAULT 0, added_at INTEGER NOT NULL)",
    )?;
    let known: Vec<String> = tx
        .prepare("SELECT name FROM pragma_table_info('repositories')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Only names the table has reach the SQL. An older catalog may lack some.
    let used: Vec<usize> = (0..columns.len()).filter(|&i| known.iter().any(|k| k == columns[i])).collect();
    if !used.iter().any(|&i| columns[i] == "url") {
        return Err("no url column".into());
    }
    let names: Vec<_> = used.iter().map(|&i| columns[i]).collect();
    let marks = vec!["?"; used.len()].join(",");
    let mut added = 0;
    {
        let mut insert = tx.prepare(&format!("INSERT OR IGNORE INTO repositories ({}) VALUES ({marks})", names.join(",")))?;
        for row in rows {
            let row = row.as_array().filter(|r| r.len() == columns.len()).ok_or("a row does not match the columns")?;
            let values = used.iter().map(|&i| sql(&row[i])).collect::<Result<Vec<_>>>()?;
            added += insert.execute(params_from_iter(values))?;
        }
    }
    tx.commit()?;
    Ok(added)
}

fn array<'a>(doc: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    doc[key].as_array().ok_or_else(|| format!("no {key} in the file").into())
}

fn sql(v: &Value) -> Result<Sql> {
    Ok(match v {
        Value::Null => Sql::Null,
        Value::String(s) => Sql::Text(s.clone()),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Sql::Integer(i),
            (None, Some(f)) => Sql::Real(f),
            _ => return Err("a number is out of range".into()),
        },
        _ => return Err("a value is neither text nor a number".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ts-merge-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn files(&self, schema: &str, json: &str) -> (PathBuf, PathBuf) {
            let (db, file) = (self.0.join("catalog.db"), self.0.join("repos.json"));
            Connection::open(&db).unwrap().execute_batch(schema).unwrap();
            std::fs::write(&file, json).unwrap();
            (db, file)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const PACK: &str = r#"{"columns":["url","name","manifest_json","icon_url","plugin_count","added_at"],
        "rows":[["https://a","Paket A","{}",null,3,10],["https://b","Türkçe ğüşİ","{}","https://i",0,20]]}"#;
    const FULL: &str = "CREATE TABLE repositories (url TEXT PRIMARY KEY, name TEXT NOT NULL, manifest_json TEXT NOT NULL,
        icon_url TEXT, plugin_count INTEGER DEFAULT 0, added_at INTEGER NOT NULL);";

    fn names(db: &Path) -> Vec<String> {
        let c = Connection::open(db).unwrap();
        let mut q = c.prepare("SELECT name FROM repositories ORDER BY url").unwrap();
        let v = q.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        v
    }

    #[test]
    fn new_repositories_are_added_and_the_users_own_stay() {
        let dir = Dir::new("own");
        let schema = format!("PRAGMA journal_mode=WAL; {FULL} INSERT INTO repositories VALUES ('https://a','Benim','{{}}',NULL,9,1);
            CREATE TABLE watchlist (id INTEGER); INSERT INTO watchlist VALUES (7);");
        let (db, json) = dir.files(&schema, PACK);
        assert_eq!(merge(&db, &json).unwrap(), 1);
        assert_eq!(names(&db), ["Benim", "Türkçe ğüşİ"]);
        // Twice is the same as once.
        assert_eq!(merge(&db, &json).unwrap(), 0);
        let c = Connection::open(&db).unwrap();
        assert_eq!(c.query_row("SELECT id FROM watchlist", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
        let (icon, count): (Option<String>, i64) = c.query_row("SELECT icon_url, plugin_count FROM repositories WHERE url='https://b'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((icon.as_deref(), count), (Some("https://i"), 0));
    }

    #[test]
    fn a_catalog_without_the_table_or_the_newer_columns_works() {
        let dir = Dir::new("old");
        let (db, json) = dir.files("CREATE TABLE other (x);", PACK);
        assert_eq!(merge(&db, &json).unwrap(), 2);
        let dir = Dir::new("older");
        let (db, json) = dir.files("CREATE TABLE repositories (url TEXT PRIMARY KEY, name TEXT NOT NULL, manifest_json TEXT NOT NULL, added_at INTEGER NOT NULL);", PACK);
        assert_eq!(merge(&db, &json).unwrap(), 2);
    }

    #[test]
    fn a_bad_file_changes_nothing() {
        let dir = Dir::new("bad");
        let (db, json) = dir.files(FULL, "");
        for bad in [
            "", "[]", r#"{"columns":["url"]}"#,
            // The second row is short: the first must not stay either.
            r#"{"columns":["url","name","manifest_json","added_at"],"rows":[["https://a","A","{}",1],["https://b"]]}"#,
            r#"{"columns":["name) VALUES ('x'); DROP TABLE repositories; --"],"rows":[["x"]]}"#,
        ] {
            std::fs::write(&json, bad).unwrap();
            assert!(merge(&db, &json).is_err(), "{bad}");
            assert!(names(&db).is_empty(), "{bad}");
        }
        std::fs::write(&json, PACK).unwrap();
        let missing = dir.0.join("none.db");
        assert!(merge(&missing, &json).is_err() && !missing.exists());
    }
}
