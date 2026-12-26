#[test]
fn manual_removal_is_atomic_scoped_and_not_quest_spending() {
    let (mut db, user) = setup();
    let other = db.create_slot("Second", 100).unwrap();
    let session = db.begin_login(b"remove-test", DeviceClock::new(500, 0).unwrap()).unwrap();
    let call = |seq| RpcMutation {
        nonce: session.nonce, identity: user.clone(), request_seq: seq,
        rpc: "memorial.removeCurrency".into(), idempotency_key: format!("remove:{seq}"), committed_at: 500 + seq,
    };
    db.connection.execute("INSERT INTO follower_quests(usn,chain_id,stage_id,updated_at) VALUES(?1,1,8,500)", [user.usn]).unwrap();
    db.configure_guide_targets(vec![(8,3,"SpendCandyCount".into(),50.0)]).unwrap();
    db.grant_currency(user.usn, CurrencyKind::Candy, 120.0, "seed-candy", 500).unwrap();
    db.grant_currency(user.usn, CurrencyKind::Chocolate, 40.0, "seed-chocolate", 500).unwrap();
    db.grant_currency(other.usn, CurrencyKind::Candy, 70.0, "other", 500).unwrap();
    for count in [-1,0,121] {
        assert!(db.remove_currency(&call(1),CurrencyKind::Candy,count).is_err());
    }
    assert!(db.remove_currency(&call(1),CurrencyKind::Fans,1).is_err());
    for _ in 0..2 {
        assert_eq!(db.remove_currency(&call(1),CurrencyKind::Candy,50).unwrap(),(40.0,70.0));
    }
    assert_eq!(db.remove_currency(&call(2),CurrencyKind::Chocolate,40).unwrap(),(0.0,70.0));
    assert_eq!(db.remove_currency(&call(3),CurrencyKind::Candy,70).unwrap(),(0.0,0.0));
    assert_eq!(db.currency(other.usn,CurrencyKind::Candy).unwrap(),70.0);
    assert_eq!(db.player_snapshot(user.usn).unwrap().follower_quests.last().unwrap().condition_values,[0.0;3]);
}

#[test]
fn direct_master_pack_purchase_is_visible_before_relogin() {
    let (mut db, player) = setup();
    db.configure_guide_targets(vec![(14,1,"CheckMasterPackage".into(),1.)]).unwrap();
    let session = db.begin_login(b"direct-pack", DeviceClock::new(100, 0).unwrap()).unwrap();
    let usn = player.usn;
    db.connection.execute("INSERT INTO follower_quests(usn,chain_id,stage_id,updated_at)
        VALUES(?1,1,14,100)", [usn]).unwrap();
    let call = RpcMutation {
        nonce: session.nonce, identity: player, request_seq: 1,
        rpc: "buyShop".into(), idempotency_key: "direct-pack:1".into(), committed_at: 101,
    };
    assert_eq!(db.master_pack_guide(usn).unwrap(), Some(false));
    db.purchase_rewards(&call, RewardPurchaseCommand {
        transaction_id: "direct-pack".into(), purchase_kind: "shop".into(), target_id: 50006,
        cost: None, rewards: vec![RewardGrant { reward_type: 1, reward_id: 1, amount: 1.0 }],
        ad_progression: None,
    }).unwrap();
    assert_eq!(db.master_pack_guide(usn).unwrap(), Some(true));
    assert_eq!(db.player_snapshot(usn).unwrap().follower_quests.last().unwrap().condition_values,
        [1.,0.,0.]);
}

#[test]
fn master_pack_assist_only_marks_the_current_unclaimed_objective() {
    let (mut db, player) = setup();
    let session = db.begin_login(b"master-pack", DeviceClock::new(100, 0).unwrap()).unwrap();
    let usn = player.usn;
    let call = |seq| RpcMutation {
        nonce: session.nonce, identity: player.clone(), request_seq: seq,
        rpc: "memorial.masterPack".into(), idempotency_key: format!("pack:{seq}"), committed_at: 100 + seq,
    };
    db.configure_guide_targets(vec![(14,1,"CheckMasterPackage".into(),1.)]).unwrap();
    assert!(db.assist_master_pack(&call(1)).is_err());
    db.connection.execute("INSERT INTO follower_quests(usn,chain_id,stage_id,updated_at)
        VALUES(?1,1,14,100)", [usn]).unwrap();
    assert_eq!(db.master_pack_guide(usn).unwrap(), Some(false));
    let balance = db.currency(usn, CurrencyKind::Chocolate).unwrap();
    for seq in [2,2,3] { db.assist_master_pack(&call(seq)).unwrap(); }
    assert_eq!(db.master_pack_guide(usn).unwrap(), Some(true));
    let snapshot = db.player_snapshot(usn).unwrap();
    let quest = snapshot.follower_quests.last().unwrap();
    assert_eq!(quest.condition_values, [1.,0.,0.]);
    assert_eq!(quest.claimed, [false;3]);
    assert_eq!(db.currency(usn, CurrencyKind::Chocolate).unwrap(), balance);
    assert_eq!(db.connection.query_row("SELECT COUNT(*) FROM purchase_transactions WHERE usn=?1",
        [usn], |r| r.get::<_,i64>(0)).unwrap(), 0);
    db.connection.execute("UPDATE quest_conditions SET claimed=1 WHERE usn=?1 AND stage_id=14", [usn]).unwrap();
    assert_eq!(db.master_pack_guide(usn).unwrap(), None);
    assert!(db.assist_master_pack(&call(4)).is_err());
}

#[test]
fn late_guide_events_are_scoped_capped_and_recover_prior_pack_orders() {
    let (mut db, player) = setup();
    let other = db.create_slot("Other", 100).unwrap();
    let session = db.begin_login(b"late-guide", DeviceClock::new(100, 0).unwrap()).unwrap();
    let call = |seq| RpcMutation {
        nonce: session.nonce, identity: player.clone(), request_seq: seq,
        rpc: "buyShop".into(), idempotency_key: format!("late:{seq}"), committed_at: 100 + seq,
    };
    let buy = |seq, id, group: Option<i64>| RewardPurchaseCommand {
        transaction_id: format!("order:{seq}"), purchase_kind: "shop".into(), target_id: id,
        cost: None, rewards: vec![RewardGrant { reward_type: 1, reward_id: 1, amount: 1.0 }],
        ad_progression: group.map(|group_id| AdLevelProgression { group_id, thresholds: vec![(1,0)] }),
    };
    let enter = |db: &Database, usn, stage: i64| {
        db.connection.execute("INSERT INTO follower_quests(usn,chain_id,stage_id,updated_at)
            VALUES(?1,1,?2,100)", params![usn,stage]).unwrap();
    };
    let progress = |db: &Database, usn| db.player_snapshot(usn).unwrap()
        .follower_quests.last().unwrap().condition_values;
    enter(&db, player.usn, 14);
    enter(&db, other.usn, 14);
    db.purchase_rewards(&call(1), buy(1,50006,None)).unwrap();
    let targets = vec![
        (14,1,"CheckMasterPackage".into(),1.0), (14,2,"ADViewCount".into(),2.0),
        (22,1,"BuyFeverTime".into(),2.0), (24,3,"GetADHeartCount".into(),3.0),
    ];
    for _ in 0..2 { db.configure_guide_targets(targets.clone()).unwrap(); }
    assert_eq!(progress(&db, player.usn), [1.,0.,0.]);
    assert_eq!(db.master_pack_guide(player.usn).unwrap(), Some(true));
    assert_eq!(db.master_pack_guide(other.usn).unwrap(), Some(false));
    // This slot has never logged in, so it has no session snapshot.
    assert_eq!(db.connection.query_row("SELECT COUNT(*) FROM quest_conditions WHERE usn=?1",
        [other.usn], |r| r.get::<_,i64>(0)).unwrap(), 0);
    for _ in 0..2 { db.purchase_rewards(&call(2), buy(2,3,Some(200010))).unwrap(); }
    assert_eq!(progress(&db, player.usn), [1.,1.,0.]);
    for seq in 3..=4 { db.purchase_rewards(&call(seq), buy(seq,2,Some(210010))).unwrap(); }
    assert_eq!(progress(&db, player.usn), [1.,2.,0.]);
    enter(&db, player.usn, 22);
    db.purchase_rewards(&call(5), buy(5,10012,None)).unwrap();
    assert_eq!(progress(&db, player.usn), [1.,0.,0.]);
    enter(&db, player.usn, 24);
    db.purchase_rewards(&call(6), buy(6,3,Some(200010))).unwrap();
    assert_eq!(progress(&db, player.usn), [0.;3]);
    for seq in 7..=10 { db.purchase_rewards(&call(seq), buy(seq,18,Some(220010))).unwrap(); }
    assert_eq!(progress(&db, player.usn), [0.,0.,3.]);
}

#[test]
fn memorial_exchange_advances_only_the_current_spend_task_and_can_be_claimed() {
    let (mut db, identity) = setup();
    let clock = DeviceClock::new(500, 0).unwrap();
    let session = db.begin_login(b"exchange", clock).unwrap();
    let make = |seq, name: &str| RpcMutation {
        nonce: session.nonce, identity: identity.clone(), request_seq: seq,
        rpc: name.into(), idempotency_key: format!("exchange:{seq}:{name}"), committed_at: 500 + seq,
    };
    let usn = identity.usn;
    db.connection.execute("INSERT INTO follower_quests(usn,chain_id,stage_id,updated_at) VALUES(?1,1,8,500)", [usn]).unwrap();
    db.configure_guide_targets(vec![
        (8,3,"SpendCandyCount".into(),50.0), (18,3,"SpendCandyCount".into(),100.0),
        (2,2,"SpendChochoCount".into(),100.0),
    ]).unwrap();
    db.grant_currency(usn, CurrencyKind::Chocolate, 50.0, "seed", 500).unwrap();
    assert!(matches!(db.exchange_currency(&make(1,"candy"), CurrencyKind::Candy),
        Err(StoreError::Domain(DomainError::InsufficientBalance))));
    assert_eq!(db.exchange_currency(&make(1,"choc"), CurrencyKind::Chocolate).unwrap(), (0.0,1.0));
    assert_eq!(db.player_snapshot(usn).unwrap().follower_quests.last().unwrap().condition_values, [0.0;3]);
    db.grant_currency(usn, CurrencyKind::Candy, 49.0, "top-up", 501).unwrap();
    for _ in 0..2 {
        assert_eq!(db.exchange_currency(&make(2,"candy"), CurrencyKind::Candy).unwrap(), (1.0,0.0));
    }
    let snapshot = db.player_snapshot(usn).unwrap();
    let quest = snapshot.follower_quests.last().unwrap();
    assert_eq!(quest.condition_values, [0.0,0.0,50.0]);
    assert_eq!(quest.claimed, [false;3]);
    assert_eq!(snapshot.currency(CurrencyKind::Chocolate), 1.0);
    let claimed = db.advance_follower_quest(&make(3,"claim"), 8, 3, 0.0, [4.0,900.0,50.0],
        vec![RewardGrant {reward_type:1,reward_id:1,amount:10.0}], Some(9)).unwrap();
    assert_eq!(claimed.quest.claimed, [false,false,true]);
    assert_eq!(db.currency(usn,CurrencyKind::Chocolate).unwrap(),11.0);
}

#[test]
fn guide_unclaimed_progress_claims_and_stages_survive_restart() {
    let path = std::env::temp_dir().join(format!("ggfm-guide-save-{}.sqlite",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    let mut db = Database::open(&path).unwrap();
    let first = db.create_slot("First", 100).unwrap();
    let second = db.create_slot("Other", 100).unwrap();
    let session = db.begin_login(b"guide-save", DeviceClock::new(100, 0).unwrap()).unwrap();
    let make = |seq, rpc: &str| RpcMutation {
        nonce: session.nonce.clone(), identity: first.clone(), request_seq: seq,
        rpc: rpc.into(), idempotency_key: format!("guide-save:{seq}"), committed_at: 100 + seq,
    };
    let patch = |stage, quantities| UserSavePatch {
        follower_quests: vec![ggfm_domain::FollowerQuestSavePatch {
            current_id: stage, condition_values: quantities,
        }], ..Default::default()
    };
    db.merge_user_save(&make(1, "userSave"), &patch(1, [2.0, 3.0, 4.0]), "phone", 10, &[]).unwrap();
    let snapshot = db.player_snapshot(first.usn).unwrap();
    assert_eq!(snapshot.follower_quests[0].condition_values, [2.0, 3.0, 4.0]);
    assert_eq!(snapshot.follower_quests[0].claimed, [false; 3]);
    // Lower, malformed, absent and wrong-stage snapshots cannot erase progress.
    db.merge_user_save(&make(2, "userSave"), &patch(1, [0.0, f64::NAN, -1.0]), "phone", 10, &[]).unwrap();
    db.merge_user_save(&make(3, "userSave"), &patch(2, [99.0; 3]), "phone", 10, &[]).unwrap();
    db.merge_user_save(&make(4, "userSave"), &UserSavePatch::default(), "phone", 10, &[]).unwrap();
    assert_eq!(db.player_snapshot(first.usn).unwrap().follower_quests, snapshot.follower_quests);
    assert_eq!(db.connection.query_row("SELECT COUNT(*) FROM follower_quests WHERE usn=?1", [second.usn], |r| r.get::<_, i64>(0)).unwrap(), 0);
    // Saved progress can satisfy a claim even if the request carries zero.
    let claim = db.advance_follower_quest(&make(5, "setUserFollowerQuest"), 1, 1, 0.0,
        [2.0, 3.0, 4.0], Vec::new(), Some(2)).unwrap();
    assert_eq!(claim.quest.claimed, [true, false, false]);
    assert!(!claim.next);
    let replay = db.advance_follower_quest(&make(5, "setUserFollowerQuest"), 1, 1, 0.0,
        [2.0, 3.0, 4.0], Vec::new(), Some(2)).unwrap();
    assert!(replay.rewards.is_empty());
    let stale = RpcMutation { idempotency_key: "late-save".into(), ..make(3, "userSave") };
    assert!(matches!(db.merge_user_save(&stale, &patch(1, [0.0; 3]), "phone", 10, &[]),
        Err(StoreError::Domain(DomainError::StaleRequest))));
    let expected = db.player_snapshot(first.usn).unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.player_snapshot(first.usn).unwrap(), expected);
    let session = db.begin_login(b"guide-restart", DeviceClock::new(200, -300).unwrap()).unwrap();
    let make = |seq, rpc: &str| RpcMutation {
        nonce: session.nonce.clone(), identity: first.clone(), request_seq: seq,
        rpc: rpc.into(), idempotency_key: format!("guide-restart:{seq}"), committed_at: 200 + seq,
    };
    db.advance_follower_quest(&make(1, "setUserFollowerQuest"), 1, 2, 0.0,
        [2.0, 3.0, 4.0], Vec::new(), Some(2)).unwrap();
    let complete = db.advance_follower_quest(&make(2, "setUserFollowerQuest"), 1, 3, 0.0,
        [2.0, 3.0, 4.0], Vec::new(), Some(2)).unwrap();
    assert!(complete.next);
    assert_eq!(complete.quest.current_id, 2);
    assert_eq!(complete.quest.condition_values, [0.0; 3]);
    assert_eq!(complete.quest.claimed, [false; 3]);
    // Late prior-stage data cannot be relabeled as progress for the new stage.
    db.merge_user_save(&make(3, "userSave"), &patch(1, [99.0; 3]), "phone", 10, &[]).unwrap();
    db.merge_user_save(&make(4, "userSave"), &patch(2, [1.0, 0.0, 0.0]), "phone", 10, &[]).unwrap();
    let repeated = db.advance_follower_quest(&make(5, "setUserFollowerQuest"), 1, 3, 99.0,
        [2.0, 3.0, 4.0], Vec::new(), Some(2)).unwrap();
    assert!(!repeated.next);
    assert!(repeated.rewards.is_empty());
    assert_eq!(repeated.quest.condition_values, [1.0, 0.0, 0.0]);
    let expected = db.player_snapshot(first.usn).unwrap();
    assert_eq!(expected.follower_quests[0].claimed, [true; 3]);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.player_snapshot(first.usn).unwrap(), expected);
    assert_eq!(db.connection.query_row("SELECT COUNT(*) FROM follower_quests WHERE usn=?1", [second.usn], |r| r.get::<_, i64>(0)).unwrap(), 0);
    drop(db);
    std::fs::remove_file(path).unwrap();
}
