use super::*;
use crate::calendar::*;

fn group(id: i64) -> CalendarGroup {
    CalendarGroup {
        id,
        scheduled: id == 3,
        rows: (1..=7)
            .map(|day| {
                (
                    id * 100 + day,
                    RewardGrant {
                        reward_type: 1,
                        reward_id: 2,
                        amount: day as f64,
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn calendar_rollover_restore_replay_and_isolation() {
    let mut db = Database::open_memory().unwrap();
    let user = db.ensure_default_slot(100).unwrap();
    let other = db.create_slot("Other", 101).unwrap();
    let clock = DeviceClock::new(1700000000, -360).unwrap();
    let session = db.begin_login(b"calendar", clock).unwrap();
    let day = clock.local_epoch_day();
    let op = |n| RpcMutation {
        nonce: session.nonce,
        identity: user.clone(),
        request_seq: n,
        rpc: "test".into(),
        idempotency_key: format!("calendar:{n}"),
        committed_at: clock.unix_seconds,
    };
    let status = |db: &Database| db.calendar(user.usn).unwrap();
    assert!(!status(&db).enabled);
    db.control_calendar(&op(1), day, Control::Enable(true), None)
        .unwrap();
    assert!(
        db.claim_calendar(&op(2), day, group(2), BTreeMap::new())
            .is_err()
    );
    db.control_calendar(&op(3), day, Control::Select(2), Some(group(2)))
        .unwrap();
    assert_eq!(status(&db).selected_on(day), 2);
    assert_eq!(status(&db).selected_on(day + 7), 0);
    for _ in 0..2 {
        assert_eq!(
            db.claim_calendar(&op(4), day, group(2), BTreeMap::new())
                .unwrap()
                .candy,
            1.
        );
    }
    assert!(
        db.claim_calendar(&op(5), day, group(2), BTreeMap::new())
            .is_err()
    );
    db.control_calendar(&op(6), day, Control::Advance(2), Some(group(2)))
        .unwrap();
    assert_eq!(
        db.claim_calendar(&op(7), day, group(2), BTreeMap::new())
            .unwrap()
            .candy,
        3.
    );
    let p = status(&db).progress(2, &group(2).ids(), day);
    assert_eq!(p.days[&201], day - 1);
    assert_eq!(p.days[&202], day);
    db.control_calendar(&op(8), day, Control::Restore, None)
        .unwrap();
    assert_eq!(status(&db).selected_on(day), 0);
    assert!(
        db.claim_calendar(&op(9), day, group(2), BTreeMap::new())
            .is_err()
    );
    for n in 0..8 {
        let result = db
            .claim_calendar(&op(10 + n), day + n, group(3), BTreeMap::new())
            .unwrap();
        assert_eq!(result.reward.amount, (n % 7 + 1) as f64);
    }
    assert_eq!(db.currency(user.usn, CurrencyKind::Candy).unwrap(), 32.);
    assert_eq!(db.currency(other.usn, CurrencyKind::Candy).unwrap(), 0.);
    assert!(!db.calendar(other.usn).unwrap().enabled);
    db.control_calendar(&op(19), day + 7, Control::Enable(false), None)
        .unwrap();
    assert!(
        db.claim_calendar(&op(20), day + 8, group(3), BTreeMap::new())
            .is_err()
    );
    assert_eq!(
        status(&db).progress(2, &group(2).ids(), day + 7).days.len(),
        2
    );
    assert_eq!(
        db.connection
            .query_row("SELECT count(*) FROM attendance_days", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn holiday_cast_requires_ch2_and_each_contact_on_the_same_slot() {
    let mut db = Database::open_memory().unwrap();
    let u = db.ensure_default_slot(100).unwrap().usn;
    let other = db.create_slot("Other", 101).unwrap().usn;
    for (owner, id, groups) in [
        (u, 1, "1"),
        (u, 5, "13,14"),
        (u, 204, "127"),
        (u, 205, ""),
        (other, 205, "138"),
    ] {
        db.connection.execute("INSERT INTO messenger_rooms(usn,room_id,unlock_group_list,updated_at) VALUES(?1,?2,?3,100)",params![owner,id,groups]).unwrap();
    }
    assert_eq!(db.holiday_groups(u).unwrap(), 0);
    db.connection
        .execute(
            "UPDATE area_state SET area_level=4 WHERE usn=?1 AND area=1",
            [u],
        )
        .unwrap();
    db.connection
        .execute(
            "INSERT INTO content_levels(usn,kind,content_id,level) VALUES(?1,'follower',12,14)",
            [u],
        )
        .unwrap();
    assert_eq!(db.holiday_groups(u).unwrap(), 0);
    db.connection
        .execute(
            "UPDATE content_levels SET level=15 WHERE usn=?1 AND kind='follower'",
            [u],
        )
        .unwrap();
    assert_eq!(
        db.holiday_groups(u).unwrap(),
        (1 << 2) | (1 << 5) | (1 << 6) | (1 << 9)
    );
    db.connection
        .execute(
            "UPDATE messenger_rooms SET unlock_group_list='138' WHERE usn=?1 AND room_id=205",
            [u],
        )
        .unwrap();
    assert_eq!(db.holiday_groups(u).unwrap(), 0x3fe & !(1 << 4));
    assert_eq!(db.holiday_groups(other).unwrap(), 0);
}
