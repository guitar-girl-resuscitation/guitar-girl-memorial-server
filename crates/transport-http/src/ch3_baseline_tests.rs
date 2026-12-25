// The original master stays private. The tested Rust crate is a development
// oracle, not a production dependency or a source of shipped game resources.

#[tokio::test]
#[ignore = "requires GGFM_ORIGINAL_MASTER extracted from v8"]
async fn broadcast_drop_quantities_scale_once_for_every_star_and_gift() {
    let path = std::path::PathBuf::from(std::env::var_os("GGFM_ORIGINAL_MASTER").unwrap());
    let master = ggfm_master_data::MasterData::open_read_only(&path).unwrap().load_catalog().unwrap();
    let state = AppState {
        database: DatabaseActor::open(":memory:".into()).unwrap(),
        master: master.into(), session: Default::default(), capability: "test".into(),
        capability_hash: Vec::new().into(), endpoint: "http://127.0.0.1:1".into(),
        asset_source: None, startup_notice_emitted: Default::default(),
    };
    let mut checked = 0;
    for stage in state.master.ch3_stages.iter().filter(|s| s.active && !is_story(s)) {
        let groups: Vec<i64> = stage.percent_reward_groups.split(',')
            .map(|s| s.trim().parse().unwrap()).collect();
        let gift = state.master.percent_rewards(groups[1]).find(|r| r.quantity > 0.0).unwrap();
        assert_eq!(gift.percent, 50);
        for star in 1..=3 {
            let base = state.master.percent_rewards(groups[0]).nth(star).unwrap();
            let mut outcomes = [false; 2];
            for seed in 0..32 {
                let drops = ch3_rewards(&state, stage, star as i32, &seed.to_string());
                assert_eq!((drops[0].reward_id, drops[0].amount), (1, base.quantity * 10.0));
                outcomes[drops.len()-1] = true;
                if let Some(extra) = drops.get(1) {
                    assert_eq!((extra.reward_id, extra.amount), (gift.reward_id, gift.quantity * 10.0));
                }
            }
            assert_eq!(outcomes, [true, true]);
            checked += 1;
        }
    }
    assert_eq!(checked, 60);
}

#[test]
fn stage_music_preserves_an_encore_waiting_for_claim() {
    let mut db = ggfm_persistence_sqlite::Database::open_memory().unwrap();
    let user = db.ensure_default_slot(100).unwrap();
    db.begin_login(b"music", DeviceClock::new(100,0).unwrap()).unwrap();
    let mut snapshot = db.player_snapshot(user.usn).unwrap();
    snapshot.music_states = vec![ggfm_domain::MusicStateSnapshot {
        music_id:1, encore_appears:true, encore_ready_at:123, encore_follower_id:Some(5), ch3_active_until:456,
    }];
    let fields = music_fields(&snapshot,1,20,2);
    assert_eq!(fields.into_iter().map(|(_,v)| v).collect::<Vec<_>>(),
        [1,20,2,1,123,5,456].map(Value::I64));
}

#[test]
fn ch3_wire_reports_completed_history_not_the_unplayed_frontier() {
    let row = |id, completed, stars| ggfm_domain::Ch3StageSnapshot {
        stage_id: id, chapter: 1, stage_index: (id - 1000) as i32,
        completed, best_star: stars, best_score: 0,
    };
    assert!(ch3_completed_stage_values(&[row(1001, false, 0)]).unwrap().is_empty());
    let first_clear = ch3_completed_stage_values(&[row(1001, true, 0), row(1002, false, 0)]).unwrap();
    assert_eq!(first_clear, vec![ch3_stage_wire_value(&row(1001, true, 0)).unwrap()]);
    let second_clear = ch3_completed_stage_values(&[row(1001, true, 0), row(1002, true, 1), row(1003, false, 0)]).unwrap();
    assert_eq!(second_clear.len(), 2);
    assert_eq!(nested_field(&second_clear[1], 1), Some(&Value::I32(1002)));
}


#[test]
fn ch3_energy_projects_an_absolute_full_deadline_not_remaining_seconds() {
    for (amount, expected) in [
        (160, 1_788_360_001),
        (100, 1_788_360_001),
        (95, 1_788_360_300),
        (0, 1_788_366_000),
    ] {
        let value = ch3_energy_wire_value(&ggfm_domain::Ch3EnergySnapshot {
            amount,
            cap: 100,
            calculated_at: 1_788_360_000,
        })
        .unwrap();
        assert_eq!(nested_field(&value, 1), Some(&Value::I32(amount)));
        assert_eq!(nested_field(&value, 2), Some(&Value::I32(expected)));
        assert_eq!(nested_field(&value, 3), Some(&Value::I32(100)));
    }
}
