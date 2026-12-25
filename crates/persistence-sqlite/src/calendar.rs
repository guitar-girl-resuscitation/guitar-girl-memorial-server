//! Calendar progress uses the existing per-slot event ledger. A manual advance
//! permits one next claim; it never modifies the device clock or other systems.
use super::*;
use serde::Deserialize;

#[derive(Clone, Copy, Debug)]
pub enum Control {
    Enable(bool),
    Select(i64),
    Advance(i64),
    Restore,
}

#[derive(Default, Debug)]
pub struct Calendar {
    pub enabled: bool,
    pub selected: i64,
    pub window: Option<(i64, i64)>,
    days: BTreeMap<i64, i64>,
    advances: BTreeMap<i64, i64>,
}

impl Calendar {
    fn read(db: &Connection, usn: Usn) -> Result<Self, StoreError> {
        let mut result = Self::default();
        let mut q=db.prepare("SELECT event_type,data_id,points,step FROM event_points
            WHERE usn=?1 AND version=1 AND event_type IN ('calendar','daily_reward','calendar_next','calendar_window')")?;
        let mut rows = q.query([usn])?;
        while let Some(row) = rows.next()? {
            let id = row.get(1)?;
            let points: i64 = row.get(2)?;
            match row.get::<_, String>(0)?.as_str() {
                "calendar" => {
                    result.enabled = points != 0;
                    result.selected = row.get(3)?;
                }
                "daily_reward" if points > 0 => {
                    result.days.insert(id, row.get(3)?);
                }
                "calendar_window" => result.window = Some((points, row.get(3)?)),
                "calendar_next" => {
                    result.advances.insert(id, points);
                }
                _ => {}
            }
        }
        Ok(result)
    }

    pub fn selected_on(&self, today: i64) -> i64 {
        if self.enabled
            && self
                .window
                .is_some_and(|(start, end)| (start..=end).contains(&today))
        {
            self.selected
        } else {
            0
        }
    }

    pub fn active(&self, group: i64, scheduled: bool, today: i64) -> bool {
        self.enabled && (self.selected_on(today) == group || scheduled)
    }

    pub fn progress(&self, group: i64, ids: &[i64], today: i64) -> Progress {
        let advanced = self.advances.get(&group) == Some(&today);
        let mut days: BTreeMap<_, _> = ids
            .iter()
            .filter_map(|id| self.days.get(id).map(|day| (*id, *day)))
            .collect();
        let claimed_today = days.values().any(|d| *d == today);
        let complete = days.len() == ids.len();
        let can_advance = claimed_today && !advanced && (!complete || group == 3);
        let cycle = group == 3 && complete && (!claimed_today || advanced);
        if cycle {
            days.clear();
        }
        let next = if claimed_today && !advanced {
            None
        } else {
            ids.iter().find(|id| !days.contains_key(id)).copied()
        };
        // The client identifies the last tile by maximum Get_date. Give
        // accelerated days distinct display dates, keeping the real ledger.
        let mut ceiling = today - i64::from(advanced);
        for id in ids.iter().rev() {
            if let Some(day) = days.get_mut(id) {
                *day = (*day).min(ceiling);
                ceiling = *day - 1;
            }
        }
        Progress {
            days,
            next,
            can_advance,
            cycle,
        }
    }
}

pub struct Progress {
    pub days: BTreeMap<i64, i64>,
    pub next: Option<i64>,
    pub can_advance: bool,
    cycle: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub reward: RewardGrant,
    pub bundle: Vec<RewardGrant>,
    pub chocolate: i64,
    pub candy: f64,
    pub likes: f64,
    pub fans: i64,
}

pub struct CalendarGroup {
    pub id: i64,
    pub scheduled: bool,
    pub rows: Vec<(i64, RewardGrant)>,
}

impl CalendarGroup {
    pub fn ids(&self) -> Vec<i64> {
        self.rows.iter().map(|(id, _)| *id).collect()
    }
}

impl Database {
    pub fn calendar(&self, usn: Usn) -> Result<Calendar, StoreError> {
        Calendar::read(&self.connection, usn)
    }

    /// The stock CH2 gate checks CH1 fan grade and Happy Bakery's level.
    /// Ignore the level-one CH2 placeholder present even in locked saves.
    pub fn holiday_groups(&self, usn: Usn) -> Result<u16, StoreError> {
        let ch2: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM area_state a JOIN content_levels c ON c.usn=a.usn
             WHERE a.usn=?1 AND a.area=1 AND a.area_level>=4 AND c.kind='follower'
             AND c.content_id=12 AND c.level>=15)",
            [usn],
            |r| r.get(0),
        )?;
        if !ch2 {
            return Ok(0);
        }
        let mut rooms = self.connection.prepare(
            "SELECT room_id,unlock_group_list FROM messenger_rooms
            WHERE usn=?1 AND room_id IN (1,5,6,204,205)",
        )?;
        let mut known = std::collections::BTreeSet::new();
        let mut rows = rooms.query([usn])?;
        while let Some(r) = rows.next()? {
            let groups: String = r.get(1)?;
            if groups
                .split(|c: char| !c.is_ascii_digit())
                .any(|s| s.parse::<i64>().is_ok_and(|id| id > 0))
            {
                known.insert(r.get::<_, i64>(0)?);
            }
        }
        // Memorial-only continuity fix. Stock 8.0 checks the calendar and
        // region but can drop a brand-new player into a group of strangers.
        // Require the contacts in each EventMessenger room for automatic
        // playback only. Explicit replays may still preview the whole story.
        let mut mask = 0;
        for (id, cast) in [
            (1, &[1, 5, 204, 205][..]),
            (2, &[1, 5]),
            (3, &[1, 5, 204, 205]),
            (4, &[6]),
            (5, &[1]),
            (6, &[5]),
            (7, &[1, 5, 204, 205]),
            (8, &[1, 5, 204, 205]),
            (9, &[1, 5]),
        ] {
            if cast.iter().all(|id| known.contains(id)) {
                mask |= 1 << id;
            }
        }
        Ok(mask)
    }

    pub fn control_calendar(
        &mut self,
        mutation: &RpcMutation,
        today: i64,
        action: Control,
        group: Option<CalendarGroup>,
    ) -> Result<(), StoreError> {
        self.commit_rpc_mutation(mutation, |tx| {
            let usn=mutation.identity.usn;
            let mut state=Calendar::read(tx,usn)?;
            match action {
                Control::Enable(value)=>{
                    if state.enabled==value { return Ok(()); }
                    state.enabled=value;
                }
                Control::Restore=>{
                    state.selected=0;
                    tx.execute("DELETE FROM event_points WHERE usn=?1 AND event_type IN ('calendar_next','calendar_window')",[usn])?;
                }
                Control::Select(id)=>{
                    let group=group.filter(|g|g.id==id && !g.rows.is_empty()).ok_or(DomainError::Locked)?;
                    if !state.enabled {return Err(DomainError::Locked.into());}
                    state.selected=id;
                    let end=today+group.rows.len() as i64-1;
                    tx.execute("INSERT INTO event_points(usn,event_type,data_id,points,step)
                        VALUES(?1,'calendar_window',0,?2,?3) ON CONFLICT(usn,event_type,data_id,version)
                        DO UPDATE SET points=excluded.points,step=excluded.step",params![usn,today,end])?;
                }
                Control::Advance(id)=>{
                    let group=group.filter(|g|g.id==id).ok_or(DomainError::Locked)?;
                    if !state.active(id,group.scheduled,today) || !state.progress(id,&group.ids(),today).can_advance {
                        return Err(DomainError::Locked.into());
                    }
                    tx.execute("INSERT INTO event_points(usn,event_type,data_id,points)
                        VALUES(?1,'calendar_next',?2,?3) ON CONFLICT(usn,event_type,data_id,version)
                        DO UPDATE SET points=excluded.points",params![usn,id,today])?;
                    // Only the player snapshot changes, not the multi-MB master tables.
                    return Ok(());
                }
            }
            tx.execute("INSERT INTO event_points(usn,event_type,data_id,points,step) VALUES(?1,'calendar',0,?2,?3)
                ON CONFLICT(usn,event_type,data_id,version) DO UPDATE SET points=excluded.points,step=excluded.step",
                params![usn,state.enabled,state.selected])?;
            tx.execute("INSERT INTO state_revisions(usn,partition,revision,last_request_seq,updated_at)
                VALUES(?1,'master-data',1,0,?2) ON CONFLICT(usn,partition) DO UPDATE SET revision=revision+1,updated_at=excluded.updated_at",
                params![usn,mutation.committed_at])?;
            Ok(())
        })
    }

    pub fn claim_calendar(
        &mut self,
        mutation: &RpcMutation,
        today: i64,
        group: CalendarGroup,
        bundles: BTreeMap<i64, Vec<RewardGrant>>,
    ) -> Result<Receipt, StoreError> {
        self.commit_reward_mutation(mutation,|tx,rules|{
            let usn=mutation.identity.usn;
            let now=mutation.committed_at;
            let state=Calendar::read(tx,usn)?;
            if !state.active(group.id,group.scheduled,today){return Err(DomainError::Locked.into());}
            let ids=group.ids();
            let progress=state.progress(group.id,&ids,today);
            let id=progress.next.ok_or(DomainError::AlreadyClaimed)?;
            let (_,reward)=group.rows.into_iter().find(|(k,_)|*k==id).ok_or(DomainError::Locked)?;
            let mut bundle=Vec::new();
            match reward.reward_type {
                0=>{} // stamp only
                13=>{
                    let (choice,alt):(i64,i64)=tx.query_row(
                        "SELECT reward_group_id,alternate_reward_group_id FROM selected_rewards WHERE usn=?1 AND group_id=?2",
                        params![usn,reward.reward_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(DomainError::Locked)?;
                    for key in [choice,alt] {
                        for item in bundles.get(&key).ok_or(DomainError::Locked)? {
                            if apply_reward_grant(tx,rules,usn,item,now,"daily-reward")?{bundle.push(item.clone());}
                        }
                        if !bundle.is_empty(){break;}
                    }
                    if bundle.is_empty(){return Err(DomainError::Locked.into());}
                }
                _=>{apply_reward_grant(tx,rules,usn,&reward,now,"daily-reward")?;}
            }
            if progress.cycle {
                for old in ids {
                    tx.execute("UPDATE event_points SET points=0 WHERE usn=?1 AND event_type='daily_reward' AND data_id=?2 AND version=1",params![usn,old])?;
                }
            }
            tx.execute("INSERT INTO event_points(usn,event_type,data_id,points,step) VALUES(?1,'daily_reward',?2,1,?3)
                ON CONFLICT(usn,event_type,data_id,version) DO UPDATE SET points=1,step=excluded.step",params![usn,id,today])?;
            tx.execute("DELETE FROM event_points WHERE usn=?1 AND event_type='calendar_next' AND data_id=?2",params![usn,group.id])?;
            let amount=|kind:&str|tx.query_row("SELECT amount FROM currencies WHERE usn=?1 AND kind=?2",params![usn,kind],|r|r.get::<_,f64>(0));
            let result=Receipt{reward,bundle,chocolate:amount("chocolate")? as i64,candy:amount("candy")?,
                likes:gp::read(tx,usn,CurrencyKind::Ch1Like)?.legacy_wire_double(),fans:amount("fans")? as i64};
            Ok((result.clone(),Some(result)))
        })
    }
}
