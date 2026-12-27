//! 零自建服务器、零手动口令的全自动 P2P 协奏 rDPS 联机层。
//!
//! 方案（经 Phase 0.5 国内实机网络验证）：
//! - 基于 `iroh 1.7 + iroh-gossip 0.103 + presets::N0`（DNS/Pkarr + 公共 Relay 自动兜底）；
//! - 同场所有客户端都能从抓包中拿到相同的 `(scene_guid, player_uid)`，离线派生确定性 `EndpointId`；
//! - 绝不传输任何角色属性面板，仅传输队友本机算完的脱敏 rD 增量；
//! - 接收端强制校验 `derive_node_id(room_key, sender_uuid >> 16) == msg.delivered_from`，防止伪造他人 UID。

use crate::rdps::CombatEngine;
use bytes::Bytes;
use futures_lite::StreamExt;
use iroh::{endpoint::presets, protocol::Router, Endpoint, EndpointId, SecretKey};
use iroh_gossip::{Event, Gossip, TopicId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

const MAX_BOOTSTRAP_PEERS: usize = 24;
const HELLO_INTERVAL: Duration = Duration::from_secs(3);
const TICK_INTERVAL: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RdDeltaItem {
    pub provider_uuid: u64,
    pub target_uuid: u64,
    pub rd_gain: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct P2pMessage {
    pub version: u8,
    pub kind: String, // "hello" | "rd_delta"
    pub seq: u64,
    pub sender_uuid: u64,
    pub server_ms: u64,
    pub confidence: String,
    #[serde(default)]
    pub deltas: Vec<RdDeltaItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P2pSyncSummary {
    pub enabled: bool,
    pub state: String,     // "disabled" | "waiting_scene" | "connecting" | "connected" | "error"
    pub room_mode: String, // "none" | "scene" | "fallback"
    pub connected_peers: usize,
    pub synced_players: usize,
    pub total_players: usize,
    pub note: String,
}

impl Default for P2pSyncSummary {
    fn default() -> Self {
        Self {
            enabled: true,
            state: "waiting_scene".to_string(),
            room_mode: "none".to_string(),
            connected_peers: 0,
            synced_players: 0,
            total_players: 0,
            note: "等待进入副本/场景自动联机".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct P2pRoomContext {
    pub self_uuid: u64,
    pub scene_guid: Option<String>,
    pub scene_id: Option<u64>,
    pub peer_player_uuids: Vec<u64>,
    pub combat_player_uuids: Vec<u64>,
    pub fallback_seed: Option<String>,
}

#[inline]
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 从 `(mode, seed)` 派生房间 32 字节唯一键（128-bit 随机 `scene_guid` 外人无法枚举）。
pub fn derive_room_key(mode: &str, seed: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"mangodps-v2:");
    h.update(mode.as_bytes());
    h.update(b":");
    h.update(seed.as_bytes());
    h.finalize().into()
}

/// 从 `(room_key, player_uid)` 派生本节点在该房间内的确定性私钥。
pub fn derive_node_secret(room_key: &[u8; 32], player_uid: u64) -> SecretKey {
    let mut h = Sha256::new();
    h.update(b"mangodps-v2:node:");
    h.update(room_key);
    h.update(player_uid.to_le_bytes());
    let out: [u8; 32] = h.finalize().into();
    SecretKey::from_bytes(&out)
}

/// 从 `(room_key, player_uid)` 离线算出任意同场队友的确定性 `EndpointId`。
pub fn derive_node_id(room_key: &[u8; 32], player_uid: u64) -> EndpointId {
    derive_node_secret(room_key, player_uid).public()
}

struct ActiveRoom {
    room_key: [u8; 32],
    room_mode: String,
    self_uid: u64,
    tx: iroh_gossip::GossipSender,
    router: Router,
    known_peer_ids: HashSet<EndpointId>,
    connected_peers: Arc<Mutex<HashSet<EndpointId>>>,
    recv_task: tokio::task::JoinHandle<()>,
    out_seq: u64,
    last_hello: Instant,
}

impl ActiveRoom {
    async fn shutdown(self) {
        self.recv_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.router.shutdown()).await;
    }
}

fn update_status(
    engine: &Arc<Mutex<CombatEngine>>,
    app: &Option<AppHandle>,
    enabled: bool,
    state: &str,
    room_mode: &str,
    connected_peers: usize,
    note: &str,
) {
    if let Ok(mut eng) = engine.lock() {
        eng.set_p2p_runtime_status(
            enabled,
            state.to_string(),
            room_mode.to_string(),
            connected_peers,
            note.to_string(),
        );
        if let Some(a) = app {
            let snap = eng.snapshot();
            let _ = a.emit("dps_update", snap);
        }
    }
}

async fn connect_room(
    app: Option<AppHandle>,
    engine: Arc<Mutex<CombatEngine>>,
    room_key: [u8; 32],
    room_mode: String,
    self_uid: u64,
    initial_peer_uuids: Vec<u64>,
) -> Result<ActiveRoom, String> {
    let sk = derive_node_secret(&room_key, self_uid);
    let ep = Endpoint::builder(presets::N0)
        .secret_key(sk)
        .bind()
        .await
        .map_err(|e| format!("绑定 P2P 端点失败: {e}"))?;

    let _ = tokio::time::timeout(Duration::from_secs(12), ep.online()).await;

    let gossip = Gossip::builder().spawn(ep.clone());
    let router = Router::builder(ep.clone())
        .accept(iroh_gossip::ALPN, gossip.clone())
        .spawn();

    let mut known_peer_ids = HashSet::new();
    let mut bootstrap: Vec<EndpointId> = Vec::new();
    for puid in initial_peer_uuids {
        let short_id = puid >> 16;
        if short_id == 0 || short_id == self_uid {
            continue;
        }
        let eid = derive_node_id(&room_key, short_id);
        if known_peer_ids.insert(eid) {
            bootstrap.push(eid);
            if bootstrap.len() >= MAX_BOOTSTRAP_PEERS {
                break;
            }
        }
    }

    let topic = TopicId::from_bytes(room_key);
    let (tx, mut rx) = gossip
        .subscribe(topic, bootstrap)
        .await
        .map_err(|e| format!("订阅 P2P 频道失败: {e}"))?
        .split();

    let connected_peers: Arc<Mutex<HashSet<EndpointId>>> = Arc::new(Mutex::new(HashSet::new()));
    let conn_clone = connected_peers.clone();
    let engine_rx = engine.clone();
    let app_rx = app.clone();
    let mode_rx = room_mode.clone();

    let recv_task = tokio::spawn(async move {
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        while let Some(ev) = rx.next().await {
            let Ok(ev) = ev else { continue };
            match ev {
                Event::NeighborUp(peer_id) => {
                    let count = {
                        let mut g = conn_clone.lock().unwrap_or_else(|e| e.into_inner());
                        g.insert(peer_id);
                        g.len()
                    };
                    update_status(
                        &engine_rx,
                        &app_rx,
                        true,
                        "connected",
                        &mode_rx,
                        count,
                        &format!("已自动连接 {count} 位插件节点"),
                    );
                }
                Event::NeighborDown(peer_id) => {
                    let count = {
                        let mut g = conn_clone.lock().unwrap_or_else(|e| e.into_inner());
                        g.remove(&peer_id);
                        g.len()
                    };
                    let (st, note) = if count > 0 {
                        ("connected", format!("已自动连接 {count} 位插件节点"))
                    } else {
                        ("connecting", "房间已就绪，等待队友插件上线".to_string())
                    };
                    update_status(&engine_rx, &app_rx, true, st, &mode_rx, count, &note);
                }
                Event::Received(msg) => {
                    let Ok(parsed) = serde_json::from_slice::<P2pMessage>(&msg.content) else {
                        continue;
                    };
                    if parsed.version != 1 {
                        continue;
                    }
                    // 防伪校验：发送者的 game player_uid 派生出的 EndpointId 必须与 QUIC 认证来源一致
                    let expected_id = derive_node_id(&room_key, parsed.sender_uuid >> 16);
                    if expected_id != msg.delivered_from {
                        continue;
                    }
                    let applied = {
                        if let Ok(mut eng) = engine_rx.lock() {
                            eng.apply_remote_p2p_message(&parsed, now_epoch_ms())
                        } else {
                            false
                        }
                    };
                    if applied && last_emit.elapsed() >= Duration::from_millis(120) {
                        if let Some(a) = &app_rx {
                            if let Ok(eng) = engine_rx.lock() {
                                let _ = a.emit("dps_update", eng.snapshot());
                                last_emit = Instant::now();
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    });

    Ok(ActiveRoom {
        room_key,
        room_mode,
        self_uid,
        tx,
        router,
        known_peer_ids,
        connected_peers,
        recv_task,
        out_seq: 0,
        last_hello: Instant::now() - HELLO_INTERVAL,
    })
}

/// 启动后台独立 P2P 联机线程（自带轻量 Tokio 运行时，不阻塞抓包与 UI）。
pub fn spawn_p2p_worker(
    app: Option<AppHandle>,
    engine: Arc<Mutex<CombatEngine>>,
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mango-p2p")
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                update_status(
                    &engine,
                    &app,
                    false,
                    "error",
                    "none",
                    0,
                    &format!("启动 P2P 运行时失败: {e}"),
                );
                return;
            }
        };

        rt.block_on(async move {
            let mut active: Option<ActiveRoom> = None;
            let mut last_state_key: Option<(bool, String, String)> = None;

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                if !enabled.load(Ordering::Relaxed) {
                    if let Some(room) = active.take() {
                        room.shutdown().await;
                    }
                    let key = (false, "disabled".to_string(), "none".to_string());
                    if last_state_key.as_ref() != Some(&key) {
                        update_status(
                            &engine,
                            &app,
                            false,
                            "disabled",
                            "none",
                            0,
                            "单机模式（自动联机已关闭）",
                        );
                        last_state_key = Some(key);
                    }
                    tokio::time::sleep(TICK_INTERVAL).await;
                    continue;
                }

                let ctx_opt = engine.lock().ok().and_then(|eng| eng.p2p_room_context());
                let Some(ctx) = ctx_opt else {
                    let key = (true, "waiting_scene".to_string(), "none".to_string());
                    if last_state_key.as_ref() != Some(&key) {
                        update_status(
                            &engine,
                            &app,
                            true,
                            "waiting_scene",
                            "none",
                            0,
                            "等待识别本机角色与场景 ID",
                        );
                        last_state_key = Some(key);
                    }
                    tokio::time::sleep(TICK_INTERVAL).await;
                    continue;
                };

                let target_room = if let Some(ref guid) = ctx.scene_guid {
                    let rk = derive_room_key("scene", guid);
                    Some((rk, "scene".to_string(), ctx.self_uuid >> 16))
                } else if let Some(ref seed) = ctx.fallback_seed {
                    let rk = derive_room_key("fallback", seed);
                    Some((rk, "fallback".to_string(), ctx.self_uuid >> 16))
                } else {
                    None
                };

                let Some((want_key, want_mode, want_self_uid)) = target_room else {
                    if active.is_none() {
                        let key = (true, "waiting_scene".to_string(), "none".to_string());
                        if last_state_key.as_ref() != Some(&key) {
                            update_status(
                                &engine,
                                &app,
                                true,
                                "waiting_scene",
                                "none",
                                0,
                                "等待进入副本/开战自动联机",
                            );
                            last_state_key = Some(key);
                        }
                    }
                    tokio::time::sleep(TICK_INTERVAL).await;
                    continue;
                };

                let need_reconnect = match &active {
                    None => true,
                    Some(r) => r.room_key != want_key || r.self_uid != want_self_uid,
                };

                if need_reconnect {
                    if let Some(old) = active.take() {
                        old.shutdown().await;
                    }
                    update_status(
                        &engine,
                        &app,
                        true,
                        "connecting",
                        &want_mode,
                        0,
                        "正在自动连接同场队友插件…",
                    );

                    let mut init_peers = ctx.peer_player_uuids.clone();
                    for &u in &ctx.combat_player_uuids {
                        if !init_peers.contains(&u) {
                            init_peers.push(u);
                        }
                    }

                    match connect_room(
                        app.clone(),
                        engine.clone(),
                        want_key,
                        want_mode.clone(),
                        want_self_uid,
                        init_peers,
                    )
                    .await
                    {
                        Ok(room) => {
                            active = Some(room);
                            last_state_key = None;
                        }
                        Err(err) => {
                            update_status(&engine, &app, true, "error", &want_mode, 0, &err);
                            last_state_key = Some((true, "error".to_string(), want_mode));
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            continue;
                        }
                    }
                }

                if let Some(room) = active.as_mut() {
                    // 动态补加新发现的同场队友 EndpointId
                    let mut newly_found = Vec::new();
                    for puid in ctx.peer_player_uuids.into_iter().chain(ctx.combat_player_uuids) {
                        let short_id = puid >> 16;
                        if short_id == 0 || short_id == room.self_uid {
                            continue;
                        }
                        let eid = derive_node_id(&room.room_key, short_id);
                        if room.known_peer_ids.len() < MAX_BOOTSTRAP_PEERS
                            && room.known_peer_ids.insert(eid)
                        {
                            newly_found.push(eid);
                        }
                    }
                    if !newly_found.is_empty() {
                        let _ = room.tx.join_peers(newly_found).await;
                    }

                    let conn_n = room
                        .connected_peers
                        .lock()
                        .map(|g| g.len())
                        .unwrap_or(0);

                    // 只有至少连上 1 位队友节点时才 drain 并广播 rD 增量，
                    // 避免对方晚 1~2s 上线时把开局增量广播进空气导致永久丢失。
                    if conn_n > 0 {
                        let outbound = engine
                            .lock()
                            .ok()
                            .and_then(|mut eng| eng.take_outbound_rd_batch());
                        if let Some((sender_uuid, server_ms, confidence, deltas)) = outbound {
                            room.out_seq += 1;
                            let msg = P2pMessage {
                                version: 1,
                                kind: "rd_delta".to_string(),
                                seq: room.out_seq,
                                sender_uuid,
                                server_ms,
                                confidence,
                                deltas,
                            };
                            if let Ok(bytes) = serde_json::to_vec(&msg) {
                                let _ = room.tx.broadcast(Bytes::from(bytes)).await;
                                room.last_hello = Instant::now();
                            }
                        } else if room.last_hello.elapsed() >= HELLO_INTERVAL {
                            let hello = P2pMessage {
                                version: 1,
                                kind: "hello".to_string(),
                                seq: 0,
                                sender_uuid: ctx.self_uuid,
                                server_ms: 0,
                                confidence: "exact".to_string(),
                                deltas: Vec::new(),
                            };
                            if let Ok(bytes) = serde_json::to_vec(&hello) {
                                let _ = room.tx.broadcast(Bytes::from(bytes)).await;
                                room.last_hello = Instant::now();
                            }
                        }
                    } else {
                        let key = (true, "connecting".to_string(), room.room_mode.clone());
                        if last_state_key.as_ref() != Some(&key) {
                            update_status(
                                &engine,
                                &app,
                                true,
                                "connecting",
                                &room.room_mode,
                                0,
                                "房间已就绪，等待队友插件上线",
                            );
                            last_state_key = Some(key);
                        }
                    }
                }

                tokio::time::sleep(TICK_INTERVAL).await;
            }

            if let Some(room) = active.take() {
                room.shutdown().await;
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdps::{ActiveBuff, BUFF_CONCERTO_AURA, MID_SYNC_NEAR_DELTA, SERVICE_SCENE};

    #[test]
    fn test_deterministic_key_derivation_and_codec() {
        let rk1 = derive_room_key("scene", "967bd12d-0e88-4762-a352-6c27f5b7d2e5");
        let rk2 = derive_room_key("scene", "967bd12d-0e88-4762-a352-6c27f5b7d2e5");
        let rk_diff = derive_room_key("scene", "00000000-0e88-4762-a352-6c27f5b7d2e5");
        assert_eq!(rk1, rk2);
        assert_ne!(rk1, rk_diff);

        let id_a = derive_node_id(&rk1, 94865);
        let id_b = derive_node_id(&rk1, 1508423);
        assert_ne!(id_a, id_b);
        assert_eq!(id_a, derive_node_secret(&rk1, 94865).public());

        let msg = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            seq: 7,
            sender_uuid: (94865u64 << 16) | 0x0280,
            server_ms: 1798052981980,
            confidence: "exact".to_string(),
            deltas: vec![RdDeltaItem {
                provider_uuid: (1508423u64 << 16) | 0x0280,
                target_uuid: (1008u64 << 16) | 0x0040,
                rd_gain: 1234.5,
            }],
        };
        let enc = serde_json::to_vec(&msg).unwrap();
        let dec: P2pMessage = serde_json::from_slice(&enc).unwrap();
        assert_eq!(msg, dec);
    }

    #[test]
    #[ignore]
    fn test_p2p_two_nodes_rd_sync() {
        fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
            while v >= 0x80 {
                out.push(((v as u8) & 0x7F) | 0x80);
                v >>= 7;
            }
            out.push(v as u8);
        }
        fn push_varint(out: &mut Vec<u8>, fno: u32, v: u64) {
            encode_varint(((fno as u64) << 3) | 0, out);
            encode_varint(v, out);
        }
        fn push_bytes(out: &mut Vec<u8>, fno: u32, data: &[u8]) {
            encode_varint(((fno as u64) << 3) | 2, out);
            encode_varint(data.len() as u64, out);
            out.extend_from_slice(data);
        }
        fn build_dmg(target: u64, dmg: u64, attacker: u64, skill_id: u64) -> Vec<u8> {
            let mut d = Vec::new();
            push_varint(&mut d, 4, 0);
            push_varint(&mut d, 6, dmg);
            push_varint(&mut d, 11, attacker);
            push_varint(&mut d, 12, skill_id);
            let mut f7 = Vec::new();
            push_bytes(&mut f7, 2, &d);
            let mut entity = Vec::new();
            push_varint(&mut entity, 1, target);
            push_bytes(&mut entity, 7, &f7);
            let mut top = Vec::new();
            push_bytes(&mut top, 1, &entity);
            top
        }

        let guid = format!("test-sync-{}-aabb-ccdd", now_epoch_ms());
        let mut f1_04 = Vec::new();
        push_varint(&mut f1_04, 1, 12000);
        push_bytes(&mut f1_04, 2, guid.as_bytes());
        let mut scene_pkt = Vec::new();
        push_bytes(&mut scene_pkt, 1, &f1_04);

        let dps_uid: u64 = (94865u64 << 16) | 0x0280;
        let bard_uid: u64 = (1508423u64 << 16) | 0x0280;
        let boss_uid: u64 = (20001u64 << 16) | 0x0040;

        let eng_dps = Arc::new(Mutex::new(CombatEngine::new()));
        let eng_bard = Arc::new(Mutex::new(CombatEngine::new()));
        {
            let mut a = eng_dps.lock().unwrap();
            a.self_uuid = Some(dps_uid);
            a.self_uuid_confirmed = true;
            a.on_frame(1.0, Some(SERVICE_SCENE), Some(0x04), &scene_pkt);
            a.seen_scene_players.insert(bard_uid);
            a.active_concerto_buffs.insert(
                (dps_uid, 9001),
                ActiveBuff {
                    base_id: BUFF_CONCERTO_AURA,
                    fire_uuid: Some(bard_uid),
                    target_uuid: Some(dps_uid),
                    layer: 1,
                    create_ms: None,
                    duration_ms: None,
                },
            );
            let dmg_pkt = build_dmg(boss_uid, 10000, dps_uid, 2413);
            a.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &dmg_pkt);
        }
        {
            let mut b = eng_bard.lock().unwrap();
            b.self_uuid = Some(bard_uid);
            b.self_uuid_confirmed = true;
            b.on_frame(1.0, Some(SERVICE_SCENE), Some(0x04), &scene_pkt);
            b.seen_scene_players.insert(dps_uid);
            let dmg_pkt = build_dmg(boss_uid, 10000, dps_uid, 2413);
            b.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &dmg_pkt);
        }

        let enabled = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let h_a = spawn_p2p_worker(None, eng_dps.clone(), enabled.clone(), stop.clone());
        let h_b = spawn_p2p_worker(None, eng_bard.clone(), enabled.clone(), stop.clone());

        let t0 = Instant::now();
        let mut synced = false;
        while t0.elapsed() < Duration::from_secs(20) {
            {
                let b = eng_bard.lock().unwrap().snapshot();
                let bard_given = b
                    .players
                    .iter()
                    .find(|p| p.uuid == bard_uid.to_string())
                    .map(|p| p.rdps_gain_given)
                    .unwrap_or(0.0);
                if bard_given > 0.0 && b.p2p_sync.synced_players == 2 {
                    let a = eng_dps.lock().unwrap().snapshot();
                    let a_recv = a
                        .players
                        .iter()
                        .find(|p| p.uuid == dps_uid.to_string())
                        .map(|p| p.rdps_gain_received)
                        .unwrap_or(0.0);
                    println!(
                        "P2P SYNC PASS in {}ms! a_recv={a_recv:.2}, b_given={bard_given:.2}, synced={}/{}",
                        t0.elapsed().as_millis(),
                        b.p2p_sync.synced_players,
                        b.p2p_sync.total_players
                    );
                    assert!((bard_given - a_recv).abs() < 1e-3);
                    synced = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(250));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = h_a.join();
        let _ = h_b.join();
        if !synced {
            let a_st = eng_dps.lock().unwrap().snapshot().p2p_sync;
            let b_st = eng_bard.lock().unwrap().snapshot().p2p_sync;
            eprintln!("A p2p_sync={a_st:?}");
            eprintln!("B p2p_sync={b_st:?}");
        }
        assert!(synced, "双节点真实 iroh 自动联机汇总 rDPS 超时未成功");
    }
}
