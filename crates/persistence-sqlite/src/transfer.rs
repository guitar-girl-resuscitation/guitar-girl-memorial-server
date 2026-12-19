//! Offline save transfer. Callers must exclude runtime startup for the entire
//! operation. SQLite's backup transaction includes committed WAL pages and
//! rolls back an incomplete restore; we never create a backup of the old save.
use std::{fs, path::Path};
use rusqlite::{Connection, OpenFlags, backup::{Backup, StepResult}};
use crate::{Database, StoreError, DATABASE_SCHEMA_VERSION};

pub const MAX_SAVE_BYTES: u64 = 256 * 1024 * 1024;

fn schema(db: &Connection) -> Result<Vec<(String, String, Option<String>)>, StoreError> {
    Ok(db.prepare("SELECT type,name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?)
}

fn validated(path: &Path) -> Result<Connection, StoreError> {
    let size = fs::metadata(path)?.len();
    if size == 0 || size > MAX_SAVE_BYTES {
        return Err(StoreError::Integrity("save size outside supported limits".into()));
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !matches!(version, 4 | 5 | DATABASE_SCHEMA_VERSION) {
        return Err(StoreError::UnsupportedSchema { actual: version, expected: DATABASE_SCHEMA_VERSION });
    }
    let expected = if version < 6 {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(crate::MIGRATION_1)?;
        if version == 5 { crate::gp::migrate_v4(&mut db)?; }
        db
    } else { Database::open_memory()?.connection };
    if schema(&db)? != schema(&expected)? {
        return Err(StoreError::Integrity("save schema does not match this build".into()));
    }
    let check: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" || db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StoreError::Integrity("save integrity or foreign key check failed".into()));
    }
    // Validate exact balances before any restore touches the destination.
    if version >= 5 {
        let mut statement = db.prepare("SELECT amount FROM gp_balances")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let amount: String = row.get(0)?;
            ggfm_domain::GpAmount::parse(&amount)?;
        }
    }
    Ok(db)
}

fn copy_transaction(source: &Connection, destination: &mut Connection) -> Result<(), StoreError> {
    destination.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")?;
    let copy = Backup::new(source, destination)?;
    // One SQLite transaction; unfinished copies are rolled back on drop.
    match copy.step(-1)? {
        StepResult::Done => Ok(()),
        _ => Err(StoreError::Integrity("save is busy; retry before starting the game".into())),
    }
}

pub fn export(source: &Path, output: &Path) -> Result<(), StoreError> {
    let source = validated(source)?;
    // Do not overwrite an existing export or follow an existing symlink.
    let reserved = fs::OpenOptions::new().write(true).create_new(true).open(output)?;
    drop(reserved);
    let mut destination = Connection::open(output)?;
    copy_transaction(&source, &mut destination)?;
    // Export one standalone file, with no journal/WAL companion required.
    destination.pragma_update(None, "journal_mode", "DELETE")?;
    drop(destination);
    fs::OpenOptions::new().write(true).open(output)?.sync_all()?;
    Ok(())
}

pub fn import(source: &Path, destination: &Path) -> Result<(), StoreError> {
    // Validate before touching the current database, never create/migrate the input.
    let source_db = validated(source)?;
    if destination.exists() && fs::canonicalize(source)? == fs::canonicalize(destination)? {
        return Err(StoreError::Integrity("source and destination must differ".into()));
    }
    // Upgrade a private copy first. The user's export stays read-only and an
    // invalid legacy amount cannot partially overwrite the current save.
    let mut upgraded = Connection::open_in_memory()?;
    copy_transaction(&source_db, &mut upgraded)?;
    upgraded.pragma_update(None, "foreign_keys", true)?;
    let version: i64 = upgraded.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 4 { crate::gp::migrate_v4(&mut upgraded)?; }
    if version < 6 { crate::slots::migrate_v5(&mut upgraded)?; }
    let mut current = Connection::open(destination)?;
    copy_transaction(&upgraded, &mut current)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn v5_import_preserves_pending_choice_and_slot_ids_through_export() {
        let root = std::env::temp_dir().join(format!("ggfm-v5-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&root).unwrap();
        let source = root.join("old.sqlite");
        let live = root.join("live.sqlite");
        let copy = root.join("copy.sqlite");
        let mut c = Connection::open(&source).unwrap();
        c.execute_batch(crate::MIGRATION_1).unwrap();
        c.pragma_update(None,"user_version",4).unwrap();
        crate::gp::migrate_v4(&mut c).unwrap();
        c.execute_batch("INSERT INTO save_slots VALUES(5,'105','Lily',1,1),(9,'109','Navi',1,1);
            UPDATE runtime_selection SET active_usn=5,pending_usn=9;
            INSERT INTO content_levels VALUES(9,'character',1,1234,0);").unwrap();
        drop(c);
        import(&source,&live).unwrap();
        let mut db=Database::open(&live).unwrap();
        let slots=db.slot_views().unwrap();
        assert!(slots[0].active && slots[1].pending);
        assert_eq!(slots[1].lily_level,1234);
        db.launcher_slots(2,9,"莉莉 🎸",2).unwrap();
        drop(db);
        export(&live,&copy).unwrap();
        let mut db=Database::open(&copy).unwrap();
        assert_eq!(db.slot_views().unwrap()[1].display_name,"莉莉 🎸");
        assert_eq!(db.create_slot("New",3).unwrap().usn,10);
        drop(db);
        assert_eq!(Connection::open(&source).unwrap().query_row("PRAGMA user_version",[],|r|r.get::<_,i64>(0)).unwrap(),5);
        // The read-only WAL snapshot can leave sidecars until the next writable open.
        drop(Connection::open(&live).unwrap().query_row("PRAGMA journal_mode=DELETE",[],|r|r.get::<_,String>(0)).unwrap());
        for path in [source,live,copy] { fs::remove_file(path).unwrap(); }
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn legacy_import_upgrades_copy_without_modifying_export_or_losing_slots() {
        let root = std::env::temp_dir().join(format!("ggfm-legacy-transfer-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&root).unwrap();
        let source = root.join("legacy.sqlite");
        let current = root.join("current.sqlite");
        let c = Connection::open(&source).unwrap();
        c.execute_batch(crate::MIGRATION_1).unwrap();
        c.pragma_update(None,"user_version",4).unwrap();
        c.execute_batch("INSERT INTO save_slots VALUES(1,'123','old',1,1); INSERT INTO currencies VALUES(1,'ch1_like',1e308); INSERT INTO currencies VALUES(1,'candy',99);").unwrap();
        drop(c);
        import(&source,&current).unwrap();
        let db=Database::open(&current).unwrap();
        assert_eq!(db.gp_balance(1,ggfm_domain::CurrencyKind::Ch1Like).unwrap(),ggfm_domain::GpAmount::from_legacy(1e308).unwrap());
        assert_eq!(db.currency(1,ggfm_domain::CurrencyKind::Candy).unwrap(),99.0);
        drop(db);
        let c=Connection::open(&source).unwrap();
        assert_eq!(c.query_row("PRAGMA user_version",[],|r|r.get::<_,i64>(0)).unwrap(),4);
        c.execute("UPDATE currencies SET amount=?1 WHERE kind='ch1_like'",[f64::INFINITY]).unwrap();
        drop(c);
        import(&source,&current).unwrap();
        let db=Database::open(&current).unwrap();
        let repaired=ggfm_domain::GpAmount::parse(&format!("1{}","0".repeat(318))).unwrap();
        assert_eq!(db.gp_balance(1,ggfm_domain::CurrencyKind::Ch1Like).unwrap(),repaired);
        drop(db);
        let c=Connection::open(&source).unwrap();
        assert_eq!(c.query_row("SELECT amount FROM currencies WHERE kind='ch1_like'",[],|r|r.get::<_,f64>(0)).unwrap(),f64::INFINITY);
        c.pragma_update(None,"ignore_check_constraints",true).unwrap();
        c.execute("UPDATE currencies SET amount=-1 WHERE kind='ch1_like'",[]).unwrap();
        drop(c);
        assert!(import(&source,&current).is_err());
        let db=Database::open(&current).unwrap();
        assert_eq!(db.gp_balance(1,ggfm_domain::CurrencyKind::Ch1Like).unwrap(),repaired);
        drop(db);
        for p in [source,current] { fs::remove_file(p).unwrap(); }
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn export_wal_and_restore_all_slots_without_old_save_backup() {
        let root = std::env::temp_dir().join(format!("ggfm-transfer-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&root).unwrap();
        let source = root.join("source.sqlite3");
        let snapshot = root.join("export.sqlite3");
        let current = root.join("current.sqlite3");
        let invalid = root.join("invalid.sqlite3");
        let mut db = Database::open(&source).unwrap();
        db.create_slot("first", 1).unwrap();
        db.create_slot("second", 2).unwrap();
        export(&source, &snapshot).unwrap(); // source WAL connection deliberately remains open
        assert!(export(&source, &snapshot).is_err());
        drop(db);
        let mut old = Database::open(&current).unwrap();
        old.create_slot("old", 0).unwrap();
        drop(old);
        fs::write(&invalid, b"not a save").unwrap();
        assert!(import(&invalid, &current).is_err());
        let before = Connection::open(&current).unwrap();
        assert_eq!(before.query_row("SELECT count(*) FROM save_slots", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        drop(before);
        import(&snapshot, &current).unwrap();
        let after = validated(&current).unwrap();
        assert_eq!(after.query_row("SELECT count(*) FROM save_slots", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert!(import(&current, &current).is_err());
        drop(after);
        assert!(!fs::read_dir(&root).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("backup")));
        for file in [source, snapshot, current, invalid] {
            for suffix in ["-wal", "-shm"] {
                let sidecar = std::path::PathBuf::from(format!("{}{suffix}", file.display()));
                if sidecar.is_file() { fs::remove_file(sidecar).unwrap(); }
            }
            fs::remove_file(file).unwrap();
        }
        // SQLite sidecars have been closed above; remove only this empty test directory.
        fs::remove_dir(root).unwrap();
    }
}
