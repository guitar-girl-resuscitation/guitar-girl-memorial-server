use super::*;

// Connection-local catalog: a save contains progress, never a copy of the rules.
pub(super) fn init(db: &Connection) -> Result<(), StoreError> {
    db.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS guide_targets(
        stage INTEGER NOT NULL, slot INTEGER NOT NULL CHECK(slot BETWEEN 1 AND 3),
        event TEXT NOT NULL, goal REAL NOT NULL, PRIMARY KEY(stage,slot))",
    )?;
    Ok(())
}

impl Database {
    /// None outside the unclaimed Master Pack objective, otherwise its readiness.
    pub fn master_pack_guide(&self, usn: Usn) -> Result<Option<bool>, StoreError> {
        pack_progress(&self.connection, usn)
    }

    pub fn assist_master_pack(&mut self, mutation: &RpcMutation) -> Result<(), StoreError> {
        self.commit_rpc_mutation(mutation, |tx| {
            let usn = mutation.identity.usn;
            pack_progress(tx, usn)?.ok_or(DomainError::Locked)?;
            record(tx, usn, "CheckMasterPackage", 1.0)
        })
    }

    pub fn configure_guide_targets(
        &mut self,
        targets: Vec<(i64, i64, String, f64)>,
    ) -> Result<(), StoreError> {
        let tx = self.connection.transaction()?;
        tx.execute("DELETE FROM temp.guide_targets", [])?;
        for (stage, slot, event, goal) in targets {
            tx.execute(
                "INSERT INTO temp.guide_targets VALUES(?1,?2,?3,?4)",
                params![stage, slot, event, goal],
            )?;
        }
        // Older builds sold a replacement pack without notifying the guide.
        let players = {
            let mut stmt =
                tx.prepare("SELECT DISTINCT usn FROM follower_quests WHERE completed=0")?;
            stmt.query_map([], |r| r.get::<_, Usn>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for usn in players {
            on_enter(&tx, usn)?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn pack_progress(db: &Connection, usn: Usn) -> Result<Option<bool>, StoreError> {
    Ok(db.query_row(
        "SELECT COALESCE(c.quantity,0)>=t.goal FROM follower_quests q
         JOIN temp.guide_targets t ON t.stage=q.stage_id AND t.slot=1 AND t.event='CheckMasterPackage'
         LEFT JOIN quest_conditions c ON c.usn=q.usn AND c.chain_id=q.chain_id
             AND c.stage_id=q.stage_id AND c.condition_id=t.slot
         WHERE q.usn=?1 AND q.chain_id=1 AND q.stage_id=14 AND q.completed=0
             AND COALESCE(c.claimed,0)=0
             AND q.stage_id=(SELECT MAX(stage_id) FROM follower_quests WHERE usn=?1 AND chain_id=1)",
        [usn], |row| row.get(0),
    ).optional()?)
}

pub(super) fn on_enter(tx: &Connection, usn: Usn) -> Result<(), StoreError> {
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM purchase_transactions WHERE usn=?1
        AND purchase_kind='shop' AND target_id IN (6,50006) AND status='complete')",
        [usn],
        |r| r.get::<_, bool>(0),
    )? {
        record(tx, usn, "CheckMasterPackage", 1.0)?;
    }
    Ok(())
}

// Called inside the originating transaction, after validation and replay checks.
// Only advance the current stage. Claims remain explicit and userSave merges by MAX.
pub(super) fn record(
    tx: &Connection,
    usn: Usn,
    event: &str,
    amount: f64,
) -> Result<(), StoreError> {
    let target = tx
        .query_row(
            "SELECT q.stage_id,t.slot,t.goal
        FROM follower_quests q JOIN temp.guide_targets t ON t.stage=q.stage_id
        WHERE q.usn=?1 AND q.chain_id=1 AND q.completed=0 AND t.event=?2 AND t.goal>0
          AND q.stage_id=(SELECT MAX(stage_id) FROM follower_quests WHERE usn=?1 AND chain_id=1)",
            params![usn, event],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((stage, slot, goal)) = target {
        tx.execute(
            "INSERT INTO quest_conditions(usn,chain_id,stage_id,condition_id,quantity,claimed)
            VALUES(?1,1,?2,?3,MIN(?4,?5),0)
            ON CONFLICT(usn,chain_id,stage_id,condition_id) DO UPDATE SET
              quantity=MIN(quantity+?4,?5) WHERE claimed=0 AND quantity<?5",
            params![usn, stage, slot, amount, goal],
        )?;
    }
    Ok(())
}

pub(super) fn rewarded_ad(tx: &Connection, usn: Usn, group: Option<i64>) -> Result<(), StoreError> {
    record(tx, usn, "ADViewCount", 1.0)?;
    let event = match group {
        Some(200010) => "GetADChocoCount",
        Some(210010) => "GetADLikeCount",
        Some(220010) => "GetADHeartCount",
        _ => return Ok(()),
    };
    record(tx, usn, event, 1.0)
}
