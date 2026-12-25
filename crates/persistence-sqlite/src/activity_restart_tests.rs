#[test]
fn fever_reward_seconds_extend_once_and_expired_timer_restarts_from_device_time() {
    let (mut db, user) = setup();
    let other = db.create_slot("Other fever", 100).unwrap();
    let session = db
        .begin_login(b"fever", DeviceClock::new(200, 600).unwrap())
        .unwrap();
    for (seq, now, seconds, expected_end) in [
        (1, 200, 300.0, 500),
        (2, 250, 600.0, 1100),
        (3, 2000, 60.0, 2060),
    ] {
        let mutation = RpcMutation {
            nonce: session.nonce,
            identity: user.clone(),
            request_seq: seq,
            rpc: "buyShop".into(),
            idempotency_key: format!("fever:{seq}"),
            committed_at: now,
        };
        let command = RewardPurchaseCommand {
            transaction_id: format!("fever-purchase:{seq}"),
            purchase_kind: "shop".into(),
            target_id: 9,
            cost: None,
            rewards: vec![RewardGrant {
                reward_type: 6,
                reward_id: 2,
                amount: seconds,
            }],
            ad_progression: None,
        };
        assert_eq!(
            db.purchase_rewards(&mutation, command.clone())
                .unwrap()
                .rewards
                .len(),
            1
        );
        assert!(
            db.purchase_rewards(&mutation, command)
                .unwrap()
                .rewards
                .is_empty()
        );
        let snapshot = db.player_snapshot(user.usn).unwrap();
        assert_eq!(
            snapshot.buff_timers,
            vec![ggfm_domain::BuffTimerSnapshot {
                buff_id: 2,
                active_at: now,
                expires_at: expected_end,
            }]
        );
        assert_eq!(
            snapshot
                .owned_content
                .iter()
                .filter(|row| row.kind == ContentKind::Buff)
                .count(),
            1
        );
    }
    let path = std::env::temp_dir().join(format!(
        "ggfm-fever-restart-{}.sqlite",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    db.backup_to(&path).unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    db.begin_login(b"fever-reopened", DeviceClock::new(10000, -480).unwrap())
        .unwrap();
    // Restart/timezone changes do not refresh expired Fever or add 900 seconds.
    assert_eq!(
        db.player_snapshot(user.usn).unwrap().buff_timers[0].expires_at,
        2060
    );
    assert!(
        db.connection
            .prepare("SELECT 1 FROM buff_timers WHERE usn=?1")
            .unwrap()
            .query_row([other.usn], |_| Ok(()))
            .optional()
            .unwrap()
            .is_none()
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn fan_multipliers_share_shop_pass_and_mail_settlement_with_owned_bonuses() {
    let (mut db, user) = setup();
    let other = db.create_slot("Other fans", 101).unwrap();
    db.configure_reward_rules(ggfm_domain::RewardRules {
        costume_fan_bonuses: [
            (1, (1, 0.0)),
            (2, (1, 0.3)),
            (201, (2, 0.0)),
            (202, (2, 0.5)),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    })
    .unwrap();
    for (area, id) in [(1, 2), (2, 202)] {
        db.connection.execute("INSERT INTO owned_content(usn,kind,area,content_id,acquired_at,source) VALUES(?1,'costume',?2,?3,101,'fixture')",
            params![user.usn, area, id]).unwrap();
    }
    let session = db
        .begin_login(b"fan-paths", DeviceClock::new(200, 0).unwrap())
        .unwrap();
    let make = |seq, rpc: &str| RpcMutation {
        nonce: session.nonce,
        identity: user.clone(),
        request_seq: seq,
        rpc: rpc.into(),
        idempotency_key: format!("fan:{seq}:{rpc}"),
        committed_at: 200 + seq,
    };
    for (index, id) in [8, 9].into_iter().enumerate() {
        let reward = RewardGrant {
            reward_type: 1,
            reward_id: id,
            amount: 1000.0,
        };
        let seq = index as i64 * 3;
        let command = || RewardPurchaseCommand {
            transaction_id: format!("fan-shop:{id}"),
            purchase_kind: "shop".into(),
            target_id: i64::from(id),
            cost: None,
            rewards: vec![reward.clone()],
            ad_progression: None,
        };
        let mutation = make(seq + 1, "buyShop");
        assert_eq!(
            db.purchase_rewards(&mutation, command()).unwrap().rewards,
            vec![reward.clone()]
        );
        assert!(
            db.purchase_rewards(&mutation, command())
                .unwrap()
                .rewards
                .is_empty()
        );
        let mutation = make(seq + 2, "provideSubscribePassReward");
        db.claim_pass_reward(
            &mutation,
            1,
            0,
            0,
            id,
            0,
            std::slice::from_ref(&reward),
            1,
            0,
        )
        .unwrap();
        assert!(
            db.claim_pass_reward(
                &mutation,
                1,
                0,
                0,
                id,
                0,
                std::slice::from_ref(&reward),
                1,
                0
            )
            .unwrap()
            .rewards
            .is_empty()
        );
        let tx = db.connection.transaction().unwrap();
        queue_reward_mail_tx(&tx, user.usn, i64::from(id), "s", "b", &reward, 200).unwrap();
        tx.commit().unwrap();
        let mutation = make(seq + 3, "providePost");
        db.claim_mail_rpc(&mutation, i64::from(id)).unwrap();
        db.claim_mail_rpc(&mutation, i64::from(id)).unwrap();
    }
    let snapshot = db.player_snapshot(user.usn).unwrap();
    // CH1 1.3f32 * 1000 truncates to 1299, CH2 1.5f32 * 1000 to 1500.
    assert_eq!(snapshot.currency(CurrencyKind::Fans), 3897.0);
    assert_eq!(
        snapshot
            .areas
            .iter()
            .find(|row| row.area == 1)
            .unwrap()
            .fans,
        3897.0
    );
    assert_eq!(
        snapshot
            .areas
            .iter()
            .find(|row| row.area == 2)
            .unwrap()
            .fans,
        4500.0
    );
    assert_eq!(db.currency(other.usn, CurrencyKind::Fans).unwrap(), 0.0);
}

#[test]
fn guide_each_task_and_reward_remain_independent_through_four_stage_restarts() {
    let (mut initial, user) = setup();
    let other = initial.create_slot("Other guide", 101).unwrap();
    initial
        .begin_login(b"guide-initial", DeviceClock::new(200, 0).unwrap())
        .unwrap();
    let path = std::env::temp_dir().join(format!(
        "ggfm-guide-restart-{}.sqlite",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    initial.backup_to(&path).unwrap();
    drop(initial);
    for stage in 1..=4 {
        for task in 1..=3 {
            // Actually close/reopen the database between individual tasks,
            // not only between stages or after the whole chain is complete.
            let mut db = Database::open(&path).unwrap();
            let session = db
                .begin_login(
                    format!("guide:{stage}:{task}").as_bytes(),
                    DeviceClock::new(200 + stage * 10 + task, 0).unwrap(),
                )
                .unwrap();
            let mutation = RpcMutation {
                nonce: session.nonce,
                identity: user.clone(),
                request_seq: 1,
                rpc: "setUserFollowerQuest".into(),
                idempotency_key: format!("guide:{stage}:{task}"),
                committed_at: session.clock.unix_seconds,
            };
            let run = |db: &mut Database, mutation: &RpcMutation| {
                db.advance_follower_quest(
                    mutation,
                    stage,
                    task,
                    task as f64,
                    [1.0, 2.0, 3.0],
                    vec![RewardGrant {
                        reward_type: 1,
                        reward_id: 1,
                        amount: 1.0,
                    }],
                    Some(stage + 1),
                )
            };
            let result = run(&mut db, &mutation).unwrap();
            assert_eq!(result.next, task == 3);
            assert_eq!(
                result.complete_id,
                if task == 3 { stage } else { stage - 1 }
            );
            assert_eq!(result.rewards.len(), 1);
            assert!(run(&mut db, &mutation).unwrap().rewards.is_empty());
            assert!(!run(&mut db, &mutation).unwrap().next);
            // A new transport request for the same claimed task is also safe.
            let duplicate = RpcMutation {
                request_seq: 2,
                idempotency_key: format!("duplicate:{stage}:{task}"),
                ..mutation
            };
            assert!(run(&mut db, &duplicate).unwrap().rewards.is_empty());
            let snapshot = db.player_snapshot(user.usn).unwrap();
            assert_eq!(
                snapshot.follower_quests.last().unwrap().complete_id,
                result.complete_id
            );
            for previous in 1..stage {
                let row = snapshot
                    .follower_quests
                    .iter()
                    .find(|row| row.current_id == previous)
                    .unwrap();
                assert!(row.completed);
                assert_eq!(row.claimed, [true; 3]);
            }
            let row = snapshot
                .follower_quests
                .iter()
                .find(|row| row.current_id == stage)
                .unwrap();
            assert_eq!(row.claimed, [true, task >= 2, task == 3]);
            assert_eq!(
                row.condition_values,
                [
                    1.0,
                    if task >= 2 { 2.0 } else { 0.0 },
                    if task == 3 { 3.0 } else { 0.0 }
                ]
            );
            if task == 3 {
                let next = snapshot
                    .follower_quests
                    .iter()
                    .find(|row| row.current_id == stage + 1)
                    .unwrap();
                assert_eq!(next.claimed, [false; 3]);
                assert_eq!(next.condition_values, [0.0; 3]);
            }
            assert_eq!(
                db.currency(user.usn, CurrencyKind::Chocolate).unwrap(),
                ((stage - 1) * 3 + task) as f64
            );
            assert_eq!(
                db.currency(other.usn, CurrencyKind::Chocolate).unwrap(),
                0.0
            );
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn production_snapshot_credits_mail_shop_and_pass_once_without_changing_the_wire() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"gp", DeviceClock::new(200, 0).unwrap()).unwrap();
    db.production = Some(std::sync::Arc::new(ggfm_domain::Production::parse("37,63,123,456").unwrap()));
    let make = |seq| RpcMutation {
        nonce: session.nonce, identity: user.clone(), request_seq: seq, rpc: "reward".into(),
        idempotency_key: format!("reward:{seq}"), committed_at: 200 + seq,
    };
    for (id, currency, basis) in [
        (4, CurrencyKind::Ch1Like, 100), (7, CurrencyKind::Ch2Like, 123),
        (10, CurrencyKind::Ch2Note, 456),
    ] {
        let grant = RewardGrant { reward_type: 1, reward_id: id, amount: 1000.0 };
        let seq = i64::from(id) * 3;
        let command = RewardPurchaseCommand {
            transaction_id: format!("purchase:{id}"), purchase_kind: "shop".into(),
            target_id: i64::from(id), cost: None, rewards: vec![grant.clone()], ad_progression: None,
        };
        let tx = db.connection.transaction().unwrap();
        queue_reward_mail_tx(&tx, user.usn, seq, "s", "b", &grant, 200).unwrap();
        tx.commit().unwrap();
        for n in 0..2 {
            let shop = db.purchase_rewards(&make(seq), command.clone()).unwrap();
            let pass = db.claim_pass_reward(&make(seq+1),1,0,0,id,0,std::slice::from_ref(&grant),1,0).unwrap();
            let mail = db.claim_mail_rpc(&make(seq+2),seq).unwrap();
            if n == 0 {
                assert_eq!(shop.rewards, vec![grant.clone()]);
                assert_eq!(pass.rewards, vec![grant.clone()]);
                assert_eq!(mail, Some(grant.clone()));
            } else {
                assert!(shop.rewards.is_empty() && pass.rewards.is_empty() && mail.is_none());
            }
            assert_eq!(db.currency(user.usn,currency).unwrap(), f64::from(basis * 3000));
        }
    }
}

#[test]
fn memories_ad_applies_the_displayed_level_width_inside_the_transaction() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"memories", DeviceClock::new(200, 0).unwrap()).unwrap();
    let grant = ggfm_domain::AdProfileGrant {
        profile_id: 5, min_exp: 100, max_exp: 300,
        level_thresholds: vec![(1,0,0),(2,50,0),(7,2550,0),(8,4150,0),(9,6350,0),(10,9350,0),(11,13350,0)],
    };
    assert_eq!(grant.experience_at(1), 100);
    assert_eq!(grant.experience_at(7), 160);
    assert_eq!(grant.experience_at(8), 220);
    assert_eq!(grant.experience_at(10), 300);
    db.connection.execute("INSERT INTO affection(usn,follower_id,experience,level) VALUES(?1,5,4100,7)", [user.usn]).unwrap();
    for (seq, xp) in [(1,4260),(2,4480)] {
        let mutation = RpcMutation { nonce: session.nonce, identity: user.clone(), request_seq: seq,
            rpc:"setAdReward".into(), idempotency_key:format!("memories:{seq}"), committed_at: 200+seq*600 };
        let result = db.grant_ad_reward(&mutation,1,0,vec![],Some(grant.clone())).unwrap();
        let profile = result.profile.unwrap();
        assert_eq!((profile.profile_id,profile.level,profile.experience), (5,8,xp));
    }
}

#[test]
fn daily_missions_roll_at_local_midnight_and_do_not_reuse_yesterdays_claims() {
    let (mut db, user) = setup();
    let clock = DeviceClock::new(6 * 3600 - 1, -360).unwrap();
    let session = db.begin_login(b"daily",clock).unwrap();
    let daily = |db: &mut Database, clock| db.player_snapshot_at(user.usn,clock).unwrap()
        .daily_missions.into_iter().map(|p|(p.quantity as i64,p.level)).collect::<Vec<_>>();
    let fresh = vec![(1,1),(0,1),(0,1),(0,1),(0,1),(0,1)];
    assert_eq!(daily(&mut db, clock),fresh);
    let claim = |db: &mut Database, seq, time:DeviceClock, level, quantity| {
        let m = RpcMutation { nonce:session.nonce, identity:user.clone(), request_seq:seq,
            rpc:"setGameReward".into(), idempotency_key:format!("daily:{seq}"), committed_at:time.unix_seconds };
        db.claim_game_reward(&m,GameRewardClaimCommand {
            kind:"daily_mission".into(),id:2,level,quantity,threshold:2000.,
            local_day:time.local_epoch_day(),
            reward:Some(RewardGrant {reward_type:1,reward_id:1,amount:10.}),
        })
    };
    claim(&mut db,1,clock,1,2000.).unwrap();
    assert!(claim(&mut db,2,clock,2,2000.).is_err());
    assert_eq!(daily(&mut db,clock)[1],(2000,2));
    let next = DeviceClock::new(clock.unix_seconds+1,-360).unwrap();
    assert_eq!(daily(&mut db,next),fresh);
    assert!(claim(&mut db,3,next,1,0.).is_err());
    claim(&mut db,4,next,1,2000.).unwrap();
    db.begin_login(b"daily-reload",next).unwrap();
    assert_eq!(daily(&mut db,next)[1],(2000,2));
    assert_eq!(db.currency(user.usn,CurrencyKind::Chocolate).unwrap(),20.);
}

#[test]
fn daily_autosave_rebases_only_stale_counters_across_local_midnight() {
    let (mut db, user) = setup();
    let clock = |time| DeviceClock::new(time, -360).unwrap();
    let session = db.begin_login(b"overnight",clock(21590)).unwrap();
    let save = |db: &mut Database, nonce, seq, time, raw| {
        let m = RpcMutation { nonce, identity:user.clone(), request_seq:seq,
            rpc:"userSave".into(), idempotency_key:format!("save:{time}"), committed_at:time };
        let patch = ggfm_domain::UserSavePatch {
            mission_local_day:Some(clock(time).local_epoch_day()),
            daily_missions:vec![ggfm_domain::ProgressSavePatch {id:2,quantity:raw,quantity_text:None}],
            ..Default::default()
        };
        db.merge_user_save(&m,&patch,"",10,&[]).unwrap();
        db.player_snapshot(user.usn).unwrap().daily_missions[1].quantity
    };
    assert_eq!(save(&mut db,session.nonce,1,21599,2000.),2000.);
    db.player_snapshot_at(user.usn,clock(21600)).unwrap();
    assert_eq!(save(&mut db,session.nonce,2,21601,2000.),0.);
    assert_eq!(save(&mut db,session.nonce,3,21602,2003.),3.);
    assert_eq!(save(&mut db,session.nonce,4,21603,4.),4.);
    assert_eq!(save(&mut db,session.nonce,5,21604,2000.),2000.);
    assert_eq!(save(&mut db,session.nonce,6,108000,2000.),0.);
    let next = db.begin_login(b"next",clock(108001)).unwrap();
    assert_eq!(save(&mut db,next.nonce,1,108002,2000.),2000.);
}

#[test]
fn ch3_gifts_match_receipts_across_the_original_inventory_limit() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"gift-cap",DeviceClock::new(101,0).unwrap()).unwrap();
    db.connection.execute("INSERT INTO gifts(usn,gift_id,quantity) VALUES(?1,1,999995),(?1,2,1000001)",[user.usn]).unwrap();
    let m = RpcMutation { nonce:session.nonce,identity:user.clone(),request_seq:1,rpc:"chThirdStage".into(),
        idempotency_key:"gift-cap".into(),committed_at:102 };
    let stage = Ch3StageDefinition { stage_id:1001,chapter:1,stage_index:1,story:false };
    let drops = [1,2].into_iter().map(|reward_id| RewardGrant { reward_type:11,reward_id,amount:40. }).collect();
    let out = db.settle_ch3_stage(&m,stage,None,3,500,5,200,drops,0,vec![]).unwrap();
    assert_eq!(out.rewards.len(),2);
    assert!(out.rewards.iter().all(|r| r.amount == 40.));
    let amount = |id: i64| db.connection.query_row("SELECT quantity FROM gifts WHERE usn=?1 AND gift_id=?2",
        params![user.usn,id], |r| r.get::<_,i64>(0)).unwrap();
    assert_eq!((amount(1),amount(2)),(1000035,1000041));
}

#[test]
fn ad_callbacks_allow_new_actions_but_not_replays_and_reset_daily() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"ad", DeviceClock::new(200, 0).unwrap()).unwrap();

    for (seq, now, count, total, issued) in [
        (1,200,1,1,true), (2,201,2,2,true), (3,202,3,3,true),
        (4,203,4,4,true), (5,204,5,5,true), (6,205,6,6,true),
        (7,86410,1,7,true),
    ] {
        let mutation = RpcMutation {
            nonce: session.nonce, identity: user.clone(), request_seq: seq, rpc: "setAdReward".into(),
            idempotency_key: format!("ad:{seq}"), committed_at: now,
        };
        for replay in [false,true] {
            let out = db.grant_ad_reward(&mutation,1,now/86400,
                vec![RewardGrant { reward_type: 1, reward_id: 2, amount: 1.0 }],None).unwrap();
            assert_eq!((out.day_count,out.total_count), (count,total));
            assert_eq!(!out.rewards.is_empty(), issued && !replay);
            assert_eq!(db.currency(user.usn,CurrencyKind::Candy).unwrap(), f64::from(total));
        }
    }
}

#[test]
fn ch3_refills_settle_elapsed_minutes_once_and_keep_partial_ticks() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"ap", DeviceClock::new(1000, 0).unwrap()).unwrap();
    db.connection.execute(
        "UPDATE ch3_energy SET amount=50,cap=200,calculated_at=1000 WHERE usn=?1",
        [user.usn],
    ).unwrap();
    for (seq, now, amount, expected, anchor) in [
        (1, 1119, 25.0, 76, 1060),
        (2, 1120, 60.0, 137, 1120),
        (3, 1175, 100.0, 237, 1175),
    ] {
        let mutation = RpcMutation {
            nonce: session.nonce, identity: user.clone(), request_seq: seq,
            rpc: "setAdReward".into(), idempotency_key: format!("ap:{seq}"), committed_at: now,
        };
        for _ in 0..2 {
            db.grant_ad_reward(&mutation, 2, 0, vec![
                RewardGrant { reward_type: 1, reward_id: 11, amount }
            ], None).unwrap();
            let value = db.ch3_snapshot_raw(user.usn).unwrap().energy;
            assert_eq!((value.amount, value.calculated_at), (expected, anchor));
        }
    }
    assert_eq!(db.ch3_snapshot_at(user.usn,9000,200).unwrap().energy.amount,237);
    let m = RpcMutation { nonce:session.nonce,identity:user.clone(),request_seq:4,rpc:"chThirdStage".into(),
        idempotency_key:"spend-excess".into(),committed_at:9200 };
    let stage = Ch3StageDefinition { stage_id:1001,chapter:1,stage_index:1,story:false };
    db.settle_ch3_stage(&m,stage,None,3,500,40,200,vec![],0,vec![]).unwrap();
    for (now, expected) in [(9259,197),(9260,198),(9600,200)] {
        assert_eq!(db.ch3_snapshot_at(user.usn,now,200).unwrap().energy.amount,expected);
    }
}

#[test]
fn ordinary_currency_saturation_preserves_spending_and_exchange_funds() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"currency-limit",DeviceClock::new(100,0).unwrap()).unwrap();
    let cap = gp::MAX_SAFE_UNITS;
    for kind in [CurrencyKind::Candy, CurrencyKind::Chocolate, CurrencyKind::Fans] {
        for (index, amount) in [cap-1., 20., 1.].into_iter().enumerate() {
            db.grant_currency(user.usn, kind, amount, &format!("{}-{index}",kind.key()),101).unwrap();
        }
        assert_eq!(db.currency(user.usn,kind).unwrap(),cap);
    }
    let m = |seq| RpcMutation { nonce:session.nonce, identity:user.clone(),request_seq:seq,
        rpc:"exchange".into(), idempotency_key:format!("exchange-{seq}"), committed_at:102 };
    assert!(db.exchange_currency(&m(1),CurrencyKind::Candy).is_err());
    assert_eq!(db.currency(user.usn,CurrencyKind::Candy).unwrap(),cap);
    let tx = db.connection.transaction().unwrap();
    deduct_currency(&tx,user.usn,CurrencyKind::Chocolate,1.).unwrap();
    tx.commit().unwrap();
    assert_eq!(db.exchange_currency(&m(2),CurrencyKind::Candy).unwrap(),(cap,cap-50.));
}

#[test]
fn oversized_rewards_roll_back_the_entire_grant() {
    let (mut db, user) = setup();
    let session = db.begin_login(b"overflow",DeviceClock::new(100,0).unwrap()).unwrap();
    for (seq,kind,id) in [(1,11,1),(2,1,11)] {
        let m = RpcMutation { nonce:session.nonce,identity:user.clone(),request_seq:seq,rpc:"setAdReward".into(),
            idempotency_key:format!("oversized:{seq}"),committed_at:101 };
        let reward = |amount| RewardGrant { reward_type:kind,reward_id:id,amount };
        assert!(db.grant_ad_reward(&m,2,0,vec![reward(1.),reward(f64::from(i32::MAX))],None).is_err());
        assert_eq!(db.ch3_snapshot_raw(user.usn).unwrap().energy.amount,200);
        assert!(db.player_snapshot(user.usn).unwrap().gifts.is_empty());
    }
}

#[test]
fn ch3_energy_recovers_while_server_is_closed_without_login_date_side_effects() {
    let (mut db, user) = setup();
    let other = db.create_slot("Other energy", 100).unwrap();
    db.connection
        .execute(
            "UPDATE ch3_energy SET amount=3,cap=25,calculated_at=200 WHERE usn=?1",
            [user.usn],
        )
        .unwrap();
    let path = std::env::temp_dir().join(format!(
        "ggfm-energy-restart-{}.sqlite",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    db.backup_to(&path).unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    // Offline recovery and repeated reads retain the 59-second remainder.
    let partial = reopened.ch3_snapshot_at(user.usn, 679, 25).unwrap().energy;
    assert_eq!((partial.amount, partial.calculated_at), (10, 620));
    assert_eq!(
        reopened
            .ch3_snapshot_at(user.usn, 679, 25)
            .unwrap()
            .energy
            .amount,
        10
    );
    assert_eq!(
        reopened
            .ch3_snapshot_at(user.usn, 680, 25)
            .unwrap()
            .energy
            .amount,
        11
    );
    assert_eq!(
        reopened
            .ch3_snapshot_at(user.usn, 190, 25)
            .unwrap()
            .energy
            .amount,
        11
    );
    assert_eq!(
        reopened
            .ch3_snapshot_at(user.usn, 310, 25)
            .unwrap()
            .energy
            .amount,
        13
    );
    assert_eq!(
        reopened
            .ch3_snapshot_at(user.usn, 100000, 25)
            .unwrap()
            .energy
            .amount,
        25
    );
    assert_eq!(
        reopened
            .ch3_snapshot_raw(other.usn)
            .unwrap()
            .energy
            .calculated_at,
        100
    );
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn samseck_completion_survives_relogin_reopen_and_does_not_resend_mail() {
    let (mut db, user) = setup();
    let other = db.create_slot("Other", 101).unwrap();
    db.select_pass_season(other.usn, DeviceClock::new(101, 0).unwrap(), 1)
        .unwrap();
    // Fixture eligibility, not an alternate implementation of the activity.
    db.connection.execute(
        "UPDATE content_levels SET level=200 WHERE usn=?1 AND kind='character' AND content_id=1",
        [user.usn],
    ).unwrap();
    let session = db
        .begin_login(b"samseck-first", DeviceClock::new(200, 0).unwrap())
        .unwrap();
    let make = |seq, nonce| RpcMutation {
        nonce,
        identity: user.clone(),
        request_seq: seq,
        rpc: "setSamSeck".into(),
        idempotency_key: format!("samseck:{nonce}:{seq}"),
        committed_at: 200 + seq,
    };
    let reward = || RewardGrant {
        reward_type: 1,
        reward_id: 1,
        amount: 5.0,
    };
    assert_eq!(
        db.claim_sam_seck(&make(1, session.nonce), 1, 8001, reward())
            .unwrap(),
        1
    );
    assert_eq!(
        db.claim_sam_seck(&make(1, session.nonce), 1, 8001, reward())
            .unwrap(),
        1
    );
    assert_eq!(db.mailbox(user.usn).unwrap().mail.len(), 1);
    let claim = RpcMutation {
        rpc: "providePost".into(),
        ..make(2, session.nonce)
    };
    db.claim_mail_rpc(&claim, 8001).unwrap();
    assert_eq!(db.currency(user.usn, CurrencyKind::Chocolate).unwrap(), 5.0);

    let session = db
        .begin_login(b"samseck-relogin", DeviceClock::new(900, 600).unwrap())
        .unwrap();
    assert_eq!(db.player_snapshot(user.usn).unwrap().samseck_step, 1);
    assert_eq!(db.player_snapshot(other.usn).unwrap().samseck_step, 0);
    assert_eq!(
        db.claim_sam_seck(&make(1, session.nonce), 1, 8001, reward())
            .unwrap(),
        1
    );
    assert_eq!(
        db.mailbox(user.usn)
            .unwrap()
            .mail
            .iter()
            .filter(|mail| !mail.claimed)
            .count(),
        0
    );

    let path = std::env::temp_dir().join(format!(
        "ggfm-samseck-restart-{}.sqlite",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    db.backup_to(&path).unwrap();
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    let session = reopened
        .begin_login(b"samseck-reopen", DeviceClock::new(90000, -480).unwrap())
        .unwrap();
    assert_eq!(reopened.player_snapshot(user.usn).unwrap().samseck_step, 1);
    assert_eq!(
        reopened
            .claim_sam_seck(&make(1, session.nonce), 1, 8001, reward())
            .unwrap(),
        1
    );
    assert_eq!(reopened.mailbox(user.usn).unwrap().mail.len(), 1);
    assert_eq!(
        reopened
            .currency(user.usn, CurrencyKind::Chocolate)
            .unwrap(),
        5.0
    );
    assert!(reopened.mailbox(other.usn).unwrap().mail.is_empty());
    assert_eq!(reopened.player_snapshot(other.usn).unwrap().samseck_step, 0);
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}
