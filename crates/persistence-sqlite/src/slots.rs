use super::*;

pub(super) fn migrate_v5(db: &mut Connection) -> Result<(), StoreError> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "ALTER TABLE runtime_selection ADD COLUMN last_usn INTEGER NOT NULL DEFAULT 0 CHECK(last_usn>=0);
         UPDATE runtime_selection SET last_usn=(SELECT COALESCE(MAX(usn),0) FROM save_slots);
         INSERT INTO schema_migrations VALUES(6,unixepoch());
         PRAGMA user_version=6;",
    )?;
    tx.commit()?;
    Ok(())
}

impl Database {
    /// Only used while the launcher holds the offline transfer/start mutex.
    pub fn launcher_slots(&mut self, action: i32, id: i64, alias: &str, now: i64) -> Result<Vec<u8>, StoreError> {
        let name = alias.trim();
        if matches!(action, 1 | 2) && (name.is_empty() || name.chars().count() > 32 || name.chars().any(char::is_control)) {
            return Err(StoreError::Integrity("invalid save alias".into()));
        }
        match action {
            0 => serde_json::to_vec(&self.slot_views()?).map_err(|e| StoreError::Integrity(e.to_string())),
            1 => {
                let tx = self.connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let user = Self::create_slot_in_transaction(&tx, name, now, &self.achievement_ids)?;
                tx.execute("UPDATE runtime_selection SET pending_usn=?1 WHERE singleton=1", [user.usn])?;
                tx.commit()?;
                Ok(vec![])
            }
            2 => {
                if self.connection.execute("UPDATE save_slots SET display_name=?1 WHERE usn=?2", params![name,id])? != 1 {
                    return Err(StoreError::MissingSlot(id));
                }
                Ok(vec![])
            }
            3 => self.request_switch(id).map(|_| vec![]),
            _ => Err(StoreError::Integrity("unknown slot action".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_selects_on_login_and_keeps_aliases_and_levels_separate() {
        let mut db = Database::open_memory().unwrap();
        let first = db.ensure_default_slot(1).unwrap();
        db.connection.execute("UPDATE runtime_selection SET active_usn=?1",[first.usn]).unwrap();
        db.connection.execute("UPDATE content_levels SET level=325 WHERE kind='character'",[]).unwrap();
        db.launcher_slots(1,0,"Navi",2).unwrap();
        db.launcher_slots(2,first.usn,"莉莉 🎸",3).unwrap();
        let slots = db.slot_views().unwrap();
        assert!(slots[0].active && slots[1].pending);
        assert_eq!(slots[0].display_name, "莉莉 🎸");
        assert_eq!((slots[0].lily_level,slots[1].lily_level),(325,1));
        assert!(db.launcher_slots(2,first.usn,"  ",4).is_err());
        db.launcher_slots(3,first.usn,"",4).unwrap();
        db.delete_inactive_slot(slots[1].usn,"Navi").unwrap();
        assert!(db.create_slot("Another",5).unwrap().usn > slots[1].usn);
    }
}
