use super::*;
use crate::{admin_mutation_error, admin_write_context, authorized, internal_error, request_clock};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use ggfm_persistence_sqlite::calendar::{Calendar, CalendarGroup, Control};

fn metadata(master: &ggfm_master_data::MasterCatalog, id: i64) -> Option<&MasterRow> {
    master
        .game_data
        .get("Event_list")?
        .iter()
        .find(|r| master_i64(r, "idx") == Some(id) && master_i64(r, "isactive") == Some(1))
}

fn text_field<'a>(row: &'a MasterRow, key: &str) -> &'a str {
    row.get(key).and_then(master_string_value).unwrap_or("")
}

fn groups(master: &ggfm_master_data::MasterCatalog, clock: DeviceClock) -> Vec<CalendarGroup> {
    let (y, m, d) = civil_from_days(clock.local_epoch_day());
    let minute =
        (clock.unix_seconds + i64::from(clock.utc_offset_minutes) * 60).rem_euclid(86400) / 60;
    let time = format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", minute / 60, minute % 60);
    let mut groups = BTreeMap::new();
    for row in &master.daily_rewards {
        let Some(meta) = metadata(master, row.group) else {
            continue;
        };
        let g = groups.entry(row.group).or_insert_with(|| CalendarGroup {
            id: row.group,
            scheduled: text_field(meta, "startdate") <= time.as_str()
                && time.as_str() <= text_field(meta, "enddate"),
            rows: Vec::new(),
        });
        g.rows.push((
            row.id,
            RewardGrant {
                reward_type: row.reward_type,
                reward_id: row.reward_id,
                amount: row.quantity,
            },
        ));
    }
    groups.into_values().collect()
}

pub(super) async fn read(state: &AppState, usn: i64) -> Result<Calendar, GameplayError> {
    Ok(state.database.execute(move |db| db.calendar(usn)).await?)
}

// Unity's OnRecv converts Unix seconds from a 1970-01-01 09:00 epoch.
// Its calendar compares Get_date with GgUtil.GetNow by civil date. Preserve
// the age of each stamp, including accelerated days, relative to that clock.
// The ledger and actual eligibility always use the device-local day.
const UNITY_OFFSET: i64 = 9 * 60;

fn stamp_date(clock: DeviceClock, day: i64) -> i32 {
    let unity_day = (clock.unix_seconds + UNITY_OFFSET * 60).div_euclid(86400);
    let (y, m, d) = civil_from_days(day + unity_day - clock.local_epoch_day());
    y * 10000 + m * 100 + d
}

fn window_boundary(clock: DeviceClock, day: i64, minute: i64) -> String {
    let minutes = minute + UNITY_OFFSET - i64::from(clock.utc_offset_minutes);
    let (y, m, d) = civil_from_days(day + minutes.div_euclid(1440));
    let t = minutes.rem_euclid(1440);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", t / 60, t % 60)
}

pub(super) async fn list(
    state: &AppState,
    usn: i64,
    clock: DeviceClock,
    requested: i64,
) -> Result<Value, GameplayError> {
    let config = read(state, usn).await?;
    let mut entries = Vec::new();
    for g in groups(&state.master, clock) {
        if !config.enabled || (requested != 0 && requested != g.id) {
            continue;
        }
        let meta = metadata(&state.master, g.id)
            .ok_or_else(|| GameplayError::Invalid("calendar metadata".into()))?;
        let mut progress = config.progress(g.id, &g.ids(), clock.local_epoch_day());
        // PeriodCheck_First keeps an expired event visible after its first stamp.
        // Hide inactive history from Unity, retaining it in this slot for replay.
        if !config.active(g.id, g.scheduled, clock.local_epoch_day()) {
            progress.days.clear();
        }
        let mut rows = Vec::new();
        for row in state
            .master
            .daily_rewards
            .iter()
            .filter(|r| r.group == g.id)
        {
            let date = progress.days.get(&row.id).map_or(0, |day| stamp_date(clock, *day));
            rows.push(event_reward_wire_value(
                row,
                text_field(meta, "eventname"),
                text_field(meta, "eventtype"),
                date,
            )?);
        }
        let value = sparse_struct_value(
            ProtocolSchema::embedded(),
            "main_model",
            "GetEventRewardListRetDataInfo",
            [
                (
                    "Reward_list".into(),
                    Value::List {
                        element_type: STRUCT,
                        values: rows,
                    },
                ),
                ("Group_idx".into(), Value::I32(g.id as i32)),
            ],
        )?;
        entries.push((Value::I32(g.id as i32), value));
    }
    Ok(Value::Map {
        key_type: I32,
        value_type: STRUCT,
        entries,
    })
}

pub(super) async fn claim(
    state: &AppState,
    clock: DeviceClock,
    mutation: RpcMutation,
    id: i64,
) -> Result<ggfm_persistence_sqlite::calendar::Receipt, GameplayError> {
    let group = groups(&state.master, clock)
        .into_iter()
        .find(|g| g.id == id)
        .ok_or_else(|| GameplayError::Invalid("unknown calendar".into()))?;
    let mut bundles = BTreeMap::new();
    for (_, r) in &group.rows {
        if r.reward_type != 13 {
            continue;
        }
        for opt in state
            .master
            .select_rewards
            .iter()
            .filter(|s| s.active && s.group == i64::from(r.reward_id))
        {
            for k in [opt.reward_group, opt.alternate_reward_group] {
                bundles
                    .entry(k)
                    .or_insert_with(|| reward_group(state, k, 1.0));
            }
        }
    }
    Ok(state
        .database
        .execute(move |db| db.claim_calendar(&mutation, clock.local_epoch_day(), group, bundles))
        .await?)
}

pub(super) fn overlay(row: &MasterRow, settings: &Calendar, clock: DeviceClock) -> MasterRow {
    let mut row = row.clone();
    let id = master_i64(&row, "idx").unwrap_or(0);
    if !settings.enabled {
        row.insert("isactive".into(), MasterScalar::Integer(0));
    } else if id > 0 && id == settings.selected_on(clock.local_epoch_day()) {
        if let Some((first, last)) = settings.window {
            // The new-player event also checks account creation. An explicit
            // replay must admit existing saves without altering their identity.
            let start = if id == 202111 {
                "0001-01-01 00:00".to_owned()
            } else {
                window_boundary(clock, first, 0)
            };
            row.insert(
                "startdate".into(),
                MasterScalar::Text(start),
            );
            row.insert(
                "enddate".into(),
                MasterScalar::Text(window_boundary(clock, last, 1439)),
            );
        }
    }
    row
}

pub(crate) async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(session) = state.session.lock().await.clone() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let clock = request_clock(&headers, session.clock, false).unwrap_or(session.clock);
    let config = match read(&state, session.identity.usn).await {
        Ok(c) => c,
        Err(e) => return internal_error(e),
    };
    let groups:Vec<_>=groups(&state.master,clock).into_iter().map(|g|{
        let p=config.progress(g.id,&g.ids(),clock.local_epoch_day());
        serde_json::json!({"id":g.id,"active":config.active(g.id,g.scheduled,clock.local_epoch_day()),"claimed":p.days.len(),
            "count":g.rows.len(),"advance":p.can_advance,"ready":p.next.is_some()})
    }).collect();
    Json(serde_json::json!({"enabled":config.enabled,"selected":config.selected_on(clock.local_epoch_day()),"groups":groups}))
        .into_response()
}

pub(crate) async fn change(
    State(state): State<AppState>,
    Path((action, id)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (_, clock, mutation) =
        match admin_write_context(&state, &headers, "memorial.calendar").await {
            Ok(v) => v,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        };
    let cmd = match action.as_str() {
        "start" if matches!(id, 0 | 1) => Control::Enable(id == 1),
        "select" => Control::Select(id),
        "advance" => Control::Advance(id),
        "restore" if id == 0 => Control::Restore,
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let group = groups(&state.master, clock)
        .into_iter()
        .find(|g| g.id == id);
    match state
        .database
        .execute(move |db| {
            db.control_calendar(&mutation, clock.local_epoch_day(), cmd, group)?;
            db.holiday_groups(mutation.identity.usn)
        })
        .await
    {
        Ok(mask) => Json(mask).into_response(),
        Err(ggfm_persistence_sqlite::StoreError::Domain(ggfm_domain::DomainError::Locked)) => {
            StatusCode::CONFLICT.into_response()
        }
        Err(e) => admin_mutation_error(e),
    }
}

#[test]
fn stamps_match_unity_today_until_local_midnight() {
    let now = DeviceClock::new(1798258208, -360).unwrap();
    let day = now.local_epoch_day();
    assert_eq!(civil_from_days(day), (2026, 12, 25));
    assert_eq!(stamp_date(now, day), 20261226);
    assert_eq!(stamp_date(now, day - 1), 20261225);
    assert_eq!(window_boundary(now, day, 0), "2026-12-25 15:00");
    assert_eq!(window_boundary(now, day, 1439), "2026-12-26 14:59");
    let midnight = (day + 1) * 86400 + 6 * 3600;
    for (time, expected) in [(midnight - 1, 20261226), (midnight, 20261225)] {
        assert_eq!(stamp_date(DeviceClock::new(time, -360).unwrap(), day), expected);
    }
    // East of Korea the player may already be in the next year.
    let east = DeviceClock::new(1798722000, 840).unwrap();
    assert_eq!(civil_from_days(east.local_epoch_day()), (2027, 1, 1));
    assert_eq!(stamp_date(east, east.local_epoch_day()), 20261231);
}

#[tokio::test]
#[ignore = "requires GGFM_ORIGINAL_MASTER extracted from 8.0.0"]
async fn calendar_claims_every_original_tile() {
    let path = std::path::PathBuf::from(std::env::var_os("GGFM_ORIGINAL_MASTER").unwrap());
    let master = ggfm_master_data::MasterData::open_read_only(&path)
        .unwrap()
        .load_catalog()
        .unwrap();
    let rules = ggfm_domain::RewardRules {
        costume_fan_bonuses: master
            .costumes
            .iter()
            .map(|row| {
                (
                    row.id,
                    (
                        row.area,
                        crate::memorial_costume_fan_bonus(&master, row) as f32,
                    ),
                )
            })
            .collect(),
        ..profile_reward_rules(&master)
    };
    let database = ggfm_persistence_sqlite::DatabaseActor::open(":memory:".into()).unwrap();
    let start = 1798214400;
    let clock = DeviceClock::new(start, -360).unwrap();
    let session = database
        .execute(move |db| {
            db.configure_reward_rules(rules)?;
            db.ensure_default_slot(start)?;
            db.begin_login(b"calendar", clock)
        })
        .await
        .unwrap();
    let state = AppState {
        database,
        master: master.into(),
        session: Default::default(),
        capability: "test".into(),
        capability_hash: Vec::new().into(),
        endpoint: "http://127.0.0.1:1".into(),
        asset_source: None,
        startup_notice_emitted: Default::default(),
    };
    let usn = session.identity.usn;
    let mut seq = 0;
    let mut request = |now| {
        seq += 1;
        RpcMutation {
            nonce: session.nonce,
            identity: session.identity.clone(),
            request_seq: seq,
            rpc: "fixture".into(),
            idempotency_key: format!("calendar:{seq}"),
            committed_at: now,
        }
    };
    let enable = request(start);
    let choose = request(start);
    state
        .database
        .execute(move |db| {
            db.control_calendar(
                &enable,
                clock.local_epoch_day(),
                Control::Enable(true),
                None,
            )?;
            db.select_reward(&choose, 1, 10, 10010, 10130)?;
            Ok(())
        })
        .await
        .unwrap();
    let mut count = 0;
    for g in groups(&state.master, clock) {
        let id = g.id;
        let rows = g.rows.clone();
        let now = start + count * 86400;
        let day = DeviceClock::new(now, -360).unwrap().local_epoch_day();
        if !g.scheduled {
            let select = request(now);
            state
                .database
                .execute(move |db| db.control_calendar(&select, day, Control::Select(id), Some(g)))
                .await
                .unwrap();
        }
        for (tile, expected) in rows {
            let now = start + count * 86400;
            let date = DeviceClock::new(now, -360).unwrap();
            let receipt = claim(&state, date, request(now), id)
                .await
                .unwrap_or_else(|e| panic!("group {id} tile {tile}: {e:?}"));
            assert_eq!(receipt.reward.reward_id, expected.reward_id);
            assert_eq!(receipt.reward.amount, expected.amount);
            if expected.reward_type == 13 {
                assert!(!receipt.bundle.is_empty());
            }
            list(&state, usn, date, id).await.unwrap();
            if tile == 1 || tile == 201 {
                let request_data = NamedRequest {
                    call: "setEventReward".into(),
                    fields: BTreeMap::from([("Event_idx".into(), Value::I32(id as i32))]),
                    raw_fields: vec![],
                };
                let before = read(&state, usn).await.unwrap();
                let again = execute(&state, &session, GameplayCall {
                    rpc: RpcName::SetEventReward,
                    locale: "en",
                    request: &request_data,
                    clock: date,
                    sequence: Some(request(now).request_seq),
                    raw_request: b"reopen",
                }).await.unwrap().unwrap();
                let schema = ProtocolSchema::embedded();
                assert_eq!(again, response_sparse_struct(schema.call_typed(RpcName::SetEventReward),
                    schema, [("Status".into(), text("N"))]).unwrap());
                let ids = [tile, tile + 1];
                let today = date.local_epoch_day();
                let after = read(&state, usn).await.unwrap();
                assert_eq!(before.progress(id, &ids, today).days, after.progress(id, &ids, today).days);
                assert_eq!(after.progress(id, &ids, today).next, None);
                assert_eq!(after.progress(id, &ids, today + 1).next, Some(tile + 1));
            }
            count += 1;
        }
    }
    assert_eq!(count, 49);
}
