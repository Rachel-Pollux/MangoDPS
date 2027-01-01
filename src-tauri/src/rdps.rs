// SPDX-License-Identifier: AGPL-3.0-only
//! 《星痕共鸣》战斗统计状态机、灵魂乐手·协奏流 rDPS 引擎与离线 JSONL 回放器。
//!
//! 本版已实现：
//! 1. Buff 完整生命周期：Add(18) / Change(19) 刷新 / Remove(2) / 基于服务器时间的 duration_ms 自动过期；
//! 2. 目标实体分桶（target_uuid）与真实昵称解析（AttrId=1）；
//! 3. 动态主属性转化系数 k 自动校准（0.60 / 0.725）与手动覆盖（set_k_override）。

use crate::p2p::{P2pMessage, P2pRoomContext, P2pSyncSummary, RdDeltaItem};
use crate::pb::{
    extract_attrs, extract_buffs, extract_damages, extract_entity_names, extract_entity_scores,
    extract_me_uuid, extract_near_player_uuids, extract_player_info_names, extract_scene_context,
    is_player_uuid, BuffEventKind,
};
use crate::skills::SkillMetaTable;
use crate::zproto::ZProtoDecoder;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};

pub const SERVICE_SCENE: u64 = 0x6333_5342;
pub const SERVICE_PLAYER_INFO: u64 = 0x254C_89A3;
pub const SERVICE_SCENE_ROUTE: u64 = 0x04A8_4519;
pub const MID_PLAYER_INFO: u32 = 0x01;
pub const MID_SYNC_SCENE: u32 = 0x03;
pub const MID_SYNC_SCENE_GUID: u32 = 0x04;
pub const MID_SYNC_NEAR: u32 = 0x06;
pub const MID_SYNC_CONTAINER: u32 = 0x15;
pub const MID_SYNC_NEAR_DELTA: u32 = 0x2D;
pub const MID_SYNC_ME_DELTA: u32 = 0x2E;

fn infer_job_from_skill(skill_id: u64) -> Option<(&'static str, &'static str)> {
    match skill_id {
        // 特殊指定：剑盾（防盾/光盾）蓝色系、灵魂乐手（协奏）橙色系
        2400..=2499 | 240100..=240199 | 55400..=55499 | 2206000..=2206999 => {
            Some(("防盾", "#0ea5e9"))
        }
        2300..=2399 | 230100..=231099 | 55300..=55399 | 2207000..=2207999 => {
            Some(("乐手", "#f97316"))
        }
        // 按元素分色：冰蓝 / 风青 / 森绿 / 火红 / 雷紫 / 岩褐 / 光金
        1200..=1299 | 120200..=121599 | 2204000..=2204999 => Some(("冰法", "#3b82f6")),
        1400..=1499 | 140300..=149999 | 2205000..=2205999 => Some(("青岚", "#14b8a6")),
        1500..=1599 | 150100..=155199 | 2202000..=2202999 => Some(("森语", "#22c55e")),
        1600..=1699 | 35100..=35199 | 160100..=160199 => Some(("无相", "#ef4444")),
        1700..=1799 | 179900..=179999 => Some(("雷影", "#a855f7")),
        1900..=1999 | 199900..=199999 | 2201000..=2201999 => Some(("巨刃", "#b45309")),
        2200..=2299 | 220100..=221199 | 55200..=55299 | 2203000..=2203999 => {
            Some(("射手", "#eab308"))
        }
        _ => None,
    }
}

/// 按技能中文名聚合多段/派生同名技能（如普攻 1~4 段），保留组内最高伤害的 `skill_id` 作为代表键。
fn aggregate_skill_rows(map: &HashMap<u64, SkillStats>) -> Vec<SkillRow> {
    struct MergedSkill {
        rep_skill_id: u64,
        rep_damage: f64,
        rep_c_skill: f64,
        total_damage: f64,
        hits: u64,
        crit_hits: u64,
    }

    let tbl = SkillMetaTable::global();
    let mut grouped: HashMap<String, MergedSkill> = HashMap::new();
    for (&skid, ss) in map {
        let name = tbl.lookup_name(skid);
        let entry = grouped.entry(name).or_insert(MergedSkill {
            rep_skill_id: skid,
            rep_damage: ss.total_damage,
            rep_c_skill: ss.c_skill,
            total_damage: 0.0,
            hits: 0,
            crit_hits: 0,
        });
        entry.total_damage += ss.total_damage;
        entry.hits += ss.hits;
        entry.crit_hits += ss.crit_hits;
        let is_better_rep = ss.total_damage > entry.rep_damage
            || (ss.total_damage == entry.rep_damage && skid < entry.rep_skill_id);
        if is_better_rep {
            entry.rep_skill_id = skid;
            entry.rep_damage = ss.total_damage;
            entry.rep_c_skill = ss.c_skill;
        }
    }

    let mut list: Vec<SkillRow> = grouped
        .into_iter()
        .map(|(name, m)| SkillRow {
            skill_id: m.rep_skill_id.to_string(),
            name,
            total_damage: m.total_damage,
            avg_damage: if m.hits > 0 {
                m.total_damage / m.hits as f64
            } else {
                0.0
            },
            hits: m.hits,
            crit_hits: m.crit_hits,
            crit_rate: if m.hits > 0 {
                m.crit_hits as f64 / m.hits as f64
            } else {
                0.0
            },
            c_skill: m.rep_c_skill,
        })
        .collect();
    list.sort_by(|a, b| {
        b.total_damage
            .partial_cmp(&a.total_damage)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.skill_id.cmp(&b.skill_id))
    });
    list
}

// 灵魂乐手·协奏流 Buff ID（已在实机 cap_20261224_015310.jsonl 中 5/5 全部命中确认）
pub const BUFF_CONCERTO_PLAY: u64 = 2207251;
pub const BUFF_CONCERTO_AURA: u64 = 2207252;
pub const BUFF_CONCERTO_CARTER: u64 = 2110140;
pub const BUFF_CONCERTO_ENCORE: u64 = 2207651;
pub const BUFF_CONCERTO_SPRAY: u64 = 2207261;

#[derive(Debug, Clone)]
pub struct ActiveBuff {
    pub base_id: u64,
    pub fire_uuid: Option<u64>,
    pub target_uuid: Option<u64>,
    pub layer: u64,
    pub create_ms: Option<u64>,
    pub duration_ms: Option<u64>,
}

impl ActiveBuff {
    pub fn is_expired(&self, now_server_ms: u64) -> bool {
        match (self.create_ms, self.duration_ms) {
            (Some(c), Some(d)) if d > 0 => now_server_ms >= c.saturating_add(d),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerSnapshot {
    pub main_attr_id: u32,
    pub main_attr_total: f64,
    pub main_attr_base: f64,
    pub main_attr_panel_base: f64,
    pub main_attr_pct: f64,
    pub is_magic: bool,
    pub panel_attack: f64,
    pub attack_add: f64,
    pub attack_pct: f64, // 小数，如 0.08 表示 8%
    pub refine_phys: f64,
    pub refine_magic: f64,
    pub elem_attack: f64,
    pub elem_all: f64,
    pub elem_by_id: [f64; 9],
    pub k_coeff: f64,
    pub k_source: String, // "default" | "calibrated" | "manual"
    pub version: u64,
}

impl Default for PlayerSnapshot {
    fn default() -> Self {
        Self {
            main_attr_id: 11010,
            main_attr_total: 0.0,
            main_attr_base: 0.0,
            main_attr_panel_base: 0.0,
            main_attr_pct: 0.0,
            is_magic: false,
            panel_attack: 0.0,
            attack_add: 0.0,
            attack_pct: 0.0,
            refine_phys: 0.0,
            refine_magic: 0.0,
            elem_attack: 0.0,
            elem_all: 0.0,
            elem_by_id: [0.0; 9],
            k_coeff: 0.6,
            k_source: "default".to_string(),
            version: 0,
        }
    }
}

impl PlayerSnapshot {
    pub fn k_coeff(&self) -> f64 {
        self.k_coeff
    }

    pub fn resistance(&self) -> f64 {
        if self.is_magic {
            0.92
        } else {
            0.70
        }
    }

    pub fn refine(&self) -> f64 {
        if self.is_magic {
            self.refine_magic
        } else {
            self.refine_phys
        }
    }

    /// 根据伤害包自带的技能元素编号（1..=8 对应 11510..=11580），精准取「全元素攻 + 对应单元素攻」。
    pub fn elem_for_skill(&self, skill_elem: Option<u64>) -> f64 {
        if self.elem_all == 0.0 && self.elem_by_id.iter().all(|&v| v == 0.0) {
            return self.elem_attack;
        }
        if let Some(e) = skill_elem {
            if (1..=8).contains(&e) {
                return self.elem_all + self.elem_by_id[e as usize];
            }
        }
        self.elem_all
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetSummary {
    pub target_uuid: String,
    pub name: String,
    pub total_damage: f64,
    pub hits: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillRow {
    pub skill_id: String,
    pub name: String,
    pub total_damage: f64,
    pub avg_damage: f64,
    pub hits: u64,
    pub crit_hits: u64,
    pub crit_rate: f64,
    pub c_skill: f64,
}

/// 协会两个常用单木桩的静态实体编号（`target_uuid >> 16`），已通过本地实机抓包 `cap_20261224_035342.jsonl` 确认。
pub const GUILD_DUMMY_ELITE_ENEMY_UID: u64 = 75; // 精英敌方木桩（中桩，模板 115）
pub const GUILD_DUMMY_ELITE_GUARD_UID: u64 = 179; // 精英守护木桩（T 桩，模板 122）
pub const DUMMY_DURATION_SEC: f64 = 180.0; // 协会打桩模式固定限时 3 分钟，到点自动冻结

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DummyMode {
    #[default]
    Off,
    AutoSingle,
    EliteEnemy,
    EliteGuard,
}

impl DummyMode {
    pub fn from_str_code(code: &str) -> Self {
        match code.trim() {
            "auto" => Self::AutoSingle,
            "enemy_75" => Self::EliteEnemy,
            "guard_179" => Self::EliteGuard,
            _ => Self::Off,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::AutoSingle => "auto",
            Self::EliteEnemy => "enemy_75",
            Self::EliteGuard => "guard_179",
        }
    }
}

/// 将 64 位实体 UUID 换算为游戏内短编号（实测：`uuid >> 16`，如 `6217073280 -> 94865`）。
#[inline]
pub fn player_short_uid(uuid: u64) -> u64 {
    if uuid >= 0x1_0000 {
        uuid >> 16
    } else {
        uuid
    }
}

fn known_guild_dummy_name(target_uuid: u64) -> Option<&'static str> {
    match player_short_uid(target_uuid) {
        GUILD_DUMMY_ELITE_ENEMY_UID => Some("精英敌方木桩"),
        GUILD_DUMMY_ELITE_GUARD_UID => Some("精英守护木桩"),
        70 | 71 | 72 | 73 | 76 => Some("敌方木桩"),
        173..=177 => Some("友方木桩"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerRow {
    pub uuid: String,
    pub uid: String,
    pub name: String,
    pub job: String,
    pub job_color: String,
    pub score: u64,
    pub is_self: bool,
    pub is_synced: bool,
    pub total_damage: f64,
    pub dps: f64,
    pub total_heal: f64,
    pub hps: f64,
    pub rdps_gain_given: f64,
    pub rdps_gain_received: f64,
    pub rdps: f64,
    pub rdps_dps: f64,
    pub confidence: String,
    pub target_damage: HashMap<String, f64>,
    pub target_rdps_given: HashMap<String, f64>,
    pub target_rdps_received: HashMap<String, f64>,
    pub skills: Vec<SkillRow>,
    pub heal_skills: Vec<SkillRow>,
    pub timeline: Vec<TimelinePoint>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ConcertoCoverage {
    pub tier1_pct: f64, // 一档 (≥8%) 覆盖率 0.0..=1.0
    pub tier2_pct: f64, // 二档 (≥16%) 覆盖率 0.0..=1.0
    pub tier3_pct: f64, // 三档 (32%) 覆盖率 0.0..=1.0
    pub tier1_sec: f64,
    pub tier2_sec: f64,
    pub tier3_sec: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConcertoStatus {
    pub active_sources: usize,
    pub tier: f64,
    pub aura_value: f64,
    pub buff_ids_active: Vec<u64>,
    pub k_coeff: f64,
    pub k_source: String,
    pub note: String,
    pub coverage: ConcertoCoverage,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelinePoint {
    pub sec: u32,
    pub adps: f64,
    pub rdps: f64,
    pub ndps: f64,
    pub inst_adps: f64,
    pub inst_rdps: f64,
    pub inst_1s_adps: f64,
    pub heal_hps: f64,
    pub inst_1s_heal: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CombatSnapshot {
    pub source_mode: String,
    pub combat_time_sec: f64,
    pub total_damage: f64,
    pub total_heal: f64,
    pub player_count: usize,
    pub event_count: u64,
    pub self_uuid: Option<String>,
    pub concerto: ConcertoStatus,
    pub p2p_sync: P2pSyncSummary,
    pub targets: Vec<TargetSummary>,
    pub players: Vec<PlayerRow>,
    pub timeline: Vec<TimelinePoint>,
    pub dummy_mode: String,
    pub locked_dummy_name: Option<String>,
    pub dummy_frozen: bool,
    pub dummy_remaining_sec: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttrItem {
    pub label: String,
    pub value: String,
    pub attr_id: u32,
}

#[derive(Default)]
struct SkillStats {
    total_damage: f64,
    hits: u64,
    crit_hits: u64,
    c_skill: f64,
}

#[derive(Default)]
struct PlayerStats {
    total_damage: f64,
    total_heal: f64,
    rdps_given: f64,
    rdps_received: f64,
    hits: u64,
    job_label: Option<&'static str>,
    job_color: Option<&'static str>,
    confidence: String,
    target_damage: HashMap<u64, f64>,
    target_rdps_given: HashMap<u64, f64>,
    target_rdps_received: HashMap<u64, f64>,
    skills: HashMap<u64, SkillStats>,
    heal_skills: HashMap<u64, SkillStats>,
}

#[derive(Default, Clone, Copy)]
struct SecDamage {
    adps: f64,
    rdps_recv: f64,
    rdps_given: f64,
    heal: f64,
}

#[derive(Debug, Clone)]
struct PendingRemoteDelta {
    provider_uuid: u64,
    target_uuid: u64,
    rd_gain: f64,
    confidence: String,
    received_epoch_ms: u64,
}

#[derive(Default)]
struct TargetStats {
    total_damage: f64,
    hits: u64,
}

pub struct CombatEngine {
    pub source_mode: String,
    pub self_uuid: Option<u64>,
    pub self_uuid_confirmed: bool,
    pub self_attrs: BTreeMap<u32, u64>,
    pub self_snapshot: PlayerSnapshot,
    pub entity_names: HashMap<u64, String>,
    pub entity_scores: HashMap<u64, u64>,
    pub active_concerto_buffs: HashMap<(u64, u64), ActiveBuff>, // (entity_uuid, buff_uuid) -> ActiveBuff
    pub scene_id: Option<u64>,
    pub scene_guid: Option<String>,
    pub seen_scene_players: HashSet<u64>,
    fight_start_server_ms: Option<u64>,
    pending_outbound_deltas: HashMap<(u64, u64), f64>, // (provider_uuid, target_uuid) -> rd_gain
    pending_outbound_confidence: String,
    synced_peers: HashMap<u64, u64>,          // entity_uuid -> last_seen_epoch_ms
    last_remote_seq: HashMap<u64, (u64, u64)>, // sender_uuid -> (session_nonce, max_seq)
    pending_remote_deltas: HashMap<u64, Vec<PendingRemoteDelta>>, // sender_uuid -> 先到增量缓释队列
    p2p_runtime_status: P2pSyncSummary,
    last_server_ms: Option<u64>,
    last_server_ts: Option<f64>,
    prev_k_pair: Option<(f64, f64)>, // (main_attr_total, attack_add)
    k_samples: Vec<f64>,
    k_manual_override: Option<f64>,
    main_extra_baseline: f64,
    last_observed_aura: Option<(u64, f64, f64)>, // (sole_source, tier, aura)
    cov_last_ts: Option<f64>,
    cov_last_tier: f64,
    cov_tier1_sec: f64,
    cov_tier2_sec: f64,
    cov_tier3_sec: f64,
    first_dmg_ts: Option<f64>,
    last_dmg_ts: Option<f64>,
    pub event_count: u64,
    dummy_mode: DummyMode,
    locked_dummy_uid: Option<u64>,
    dummy_frozen: bool,
    dummy_started_instant: Option<std::time::Instant>,
    players: HashMap<u64, PlayerStats>,
    targets: HashMap<u64, TargetStats>,
    sec_buckets: BTreeMap<u32, HashMap<u64, SecDamage>>,
}

impl Default for CombatEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CombatEngine {
    pub fn new() -> Self {
        Self {
            source_mode: "idle".to_string(),
            self_uuid: None,
            self_uuid_confirmed: false,
            self_attrs: BTreeMap::new(),
            self_snapshot: PlayerSnapshot::default(),
            entity_names: HashMap::new(),
            entity_scores: HashMap::new(),
            active_concerto_buffs: HashMap::new(),
            scene_id: None,
            scene_guid: None,
            seen_scene_players: HashSet::new(),
            fight_start_server_ms: None,
            pending_outbound_deltas: HashMap::new(),
            pending_outbound_confidence: "exact".to_string(),
            synced_peers: HashMap::new(),
            last_remote_seq: HashMap::new(),
            pending_remote_deltas: HashMap::new(),
            p2p_runtime_status: P2pSyncSummary::default(),
            last_server_ms: None,
            last_server_ts: None,
            prev_k_pair: None,
            k_samples: Vec::new(),
            k_manual_override: None,
            main_extra_baseline: 0.0,
            last_observed_aura: None,
            cov_last_ts: None,
            cov_last_tier: 0.0,
            cov_tier1_sec: 0.0,
            cov_tier2_sec: 0.0,
            cov_tier3_sec: 0.0,
            first_dmg_ts: None,
            last_dmg_ts: None,
            event_count: 0,
            dummy_mode: DummyMode::Off,
            locked_dummy_uid: None,
            dummy_frozen: false,
            dummy_started_instant: None,
            players: HashMap::new(),
            targets: HashMap::new(),
            sec_buckets: BTreeMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.first_dmg_ts = None;
        self.last_dmg_ts = None;
        self.fight_start_server_ms = None;
        self.pending_outbound_deltas.clear();
        self.pending_outbound_confidence = "exact".to_string();
        self.pending_remote_deltas.clear();
        self.cov_last_ts = None;
        self.cov_last_tier = 0.0;
        self.cov_tier1_sec = 0.0;
        self.cov_tier2_sec = 0.0;
        self.cov_tier3_sec = 0.0;
        self.event_count = 0;
        self.locked_dummy_uid = None;
        self.dummy_frozen = false;
        self.dummy_started_instant = None;
        self.players.clear();
        self.targets.clear();
        self.sec_buckets.clear();
        if !self.self_uuid_confirmed {
            self.self_uuid = None;
        }
    }

    pub fn set_dummy_mode(&mut self, mode: DummyMode) {
        self.dummy_mode = mode;
        self.locked_dummy_uid = None;
        self.dummy_frozen = false;
        self.dummy_started_instant = None;
    }

    pub fn dummy_mode(&self) -> DummyMode {
        self.dummy_mode
    }

    pub fn is_dummy_frozen(&self) -> bool {
        self.dummy_frozen
    }

    pub fn has_dummy_started(&self) -> bool {
        self.dummy_mode != DummyMode::Off && self.first_dmg_ts.is_some()
    }

    fn freeze_dummy_at_limit(&mut self) -> bool {
        if self.dummy_mode == DummyMode::Off || self.dummy_frozen {
            return false;
        }
        let Some(first_ts) = self.first_dmg_ts else {
            return false;
        };
        let end_ts = first_ts + DUMMY_DURATION_SEC;
        self.advance_coverage(end_ts);
        self.last_dmg_ts = Some(end_ts);
        self.dummy_frozen = true;
        true
    }

    /// 供后台定时线程调用：实时打桩模式下即使停手无新伤害包，到满 180 秒也准时冻结。
    pub fn tick_dummy_wall_clock(&mut self) -> bool {
        if self.dummy_mode == DummyMode::Off || self.dummy_frozen || self.source_mode != "live" {
            return false;
        }
        if self
            .dummy_started_instant
            .is_some_and(|st| st.elapsed().as_secs_f64() >= DUMMY_DURATION_SEC)
        {
            return self.freeze_dummy_at_limit();
        }
        false
    }

    pub fn last_damage_ts(&self) -> Option<f64> {
        self.last_dmg_ts
    }

    /// 快速判定某帧是否包含至少一条非治疗的玩家伤害事件（用于自动脱战归档重置判断）。
    pub fn peek_has_damage(method_id: Option<u32>, body: &[u8]) -> bool {
        if !matches!(method_id, Some(MID_SYNC_NEAR_DELTA) | Some(MID_SYNC_ME_DELTA)) {
            return false;
        }
        for dev in extract_damages(body) {
            if dev.dmg_type == 2 || dev.damage == 0 {
                continue;
            }
            let owner = dev.owner.filter(|&o| o > 0).unwrap_or(dev.attacker);
            if owner == 0 || !is_player_uuid(owner) || dev.target_uuid == Some(owner) {
                continue;
            }
            return true;
        }
        false
    }

    fn advance_coverage(&mut self, ts: f64) {
        if self.first_dmg_ts.is_none() || self.dummy_frozen {
            return;
        }
        if let Some(prev_ts) = self.cov_last_ts {
            let dt = (ts - prev_ts).max(0.0);
            if dt > 0.0 && dt <= 10.0 {
                if self.cov_last_tier >= 0.075 {
                    self.cov_tier1_sec += dt;
                }
                if self.cov_last_tier >= 0.155 {
                    self.cov_tier2_sec += dt;
                }
                if self.cov_last_tier >= 0.315 {
                    self.cov_tier3_sec += dt;
                }
            }
        }
        self.cov_last_ts = Some(ts);
    }

    pub fn set_k_override(&mut self, k: Option<f64>) {
        self.k_manual_override = k.filter(|v| *v > 0.1 && *v < 2.0);
        self.apply_k_selection();
    }

    fn update_server_clock(&mut self, ts: f64, server_ms: u64) {
        if server_ms >= 1_600_000_000_000 {
            if self.last_server_ms.map_or(true, |prev| server_ms >= prev) {
                self.last_server_ms = Some(server_ms);
                self.last_server_ts = Some(ts);
            }
        }
    }

    pub fn estimated_server_ms(&self, ts: f64) -> Option<u64> {
        let base_ms = self.last_server_ms?;
        let base_ts = self.last_server_ts?;
        let delta_sec = (ts - base_ts).max(0.0);
        Some(base_ms.saturating_add((delta_sec * 1000.0) as u64))
    }

    pub fn prune_expired_buffs(&mut self, now_server_ms: u64) {
        self.active_concerto_buffs
            .retain(|_, b| !b.is_expired(now_server_ms));
    }

    fn is_concerto_buff_id(base_id: u64) -> bool {
        matches!(
            base_id,
            BUFF_CONCERTO_PLAY
                | BUFF_CONCERTO_AURA
                | BUFF_CONCERTO_CARTER
                | BUFF_CONCERTO_ENCORE
                | BUFF_CONCERTO_SPRAY
        )
    }

    pub fn on_frame(&mut self, ts: f64, service_uuid: Option<u64>, method_id: Option<u32>, body: &[u8]) {
        let Some(mid) = method_id else { return };

        // 优先提取场景实例 scene_guid / scene_id（覆盖 0x63335342:0x03/0x04 与 0x04a84519:0x03）
        if let Some(sctx) = extract_scene_context(service_uuid, mid, body) {
            let changed = self.scene_guid.as_deref() != Some(sctx.scene_guid.as_str());
            if changed {
                self.scene_guid = Some(sctx.scene_guid);
                self.scene_id = sctx.scene_id;
                self.seen_scene_players.clear();
                self.synced_peers.clear();
                self.last_remote_seq.clear();
            } else if sctx.scene_id.is_some() {
                self.scene_id = sctx.scene_id;
            }
        }

        // 非场景服务的角色名片包 (0x254c89a3 / 0x01) 仅提取玩家昵称
        if service_uuid == Some(SERVICE_PLAYER_INFO) && mid == MID_PLAYER_INFO {
            for (uid, name) in extract_player_info_names(mid, body) {
                self.entity_names.insert(uid, name);
            }
            return;
        }

        if service_uuid != Some(SERVICE_SCENE) {
            return;
        }

        if mid == MID_SYNC_SCENE_GUID {
            return;
        }

        if mid == MID_SYNC_CONTAINER {
            let names = extract_player_info_names(mid, body);
            if let Some(&(uid, _)) = names.first() {
                if is_player_uuid(uid) {
                    self.self_uuid = Some(uid);
                    self.self_uuid_confirmed = true;
                }
            }
            for (uid, name) in names {
                self.entity_names.insert(uid, name);
            }
            return;
        }

        if mid == MID_SYNC_ME_DELTA {
            if let Some(me_uid) = extract_me_uuid(body) {
                self.self_uuid = Some(me_uid);
                self.self_uuid_confirmed = true;
            }
        }

        if matches!(mid, MID_SYNC_SCENE | MID_SYNC_NEAR | MID_SYNC_NEAR_DELTA | MID_SYNC_ME_DELTA) {
            for (uid, name) in extract_entity_names(body) {
                if is_player_uuid(uid) && Some(uid) != self.self_uuid && self.seen_scene_players.len() < 64 {
                    self.seen_scene_players.insert(uid);
                }
                self.entity_names.insert(uid, name);
            }
            for (uid, score) in extract_entity_scores(body) {
                self.entity_scores.insert(uid, score);
            }
            if self.seen_scene_players.len() < 64 {
                for uid in extract_near_player_uuids(body) {
                    if Some(uid) != self.self_uuid {
                        self.seen_scene_players.insert(uid);
                        if self.seen_scene_players.len() >= 64 {
                            break;
                        }
                    }
                }
            }
        }

        if mid == MID_SYNC_SCENE || mid == MID_SYNC_ME_DELTA {
            let mut touched_attr = false;
            for ev in extract_attrs(body) {
                self.self_attrs.insert(ev.attr_id, ev.value);
                touched_attr = true;
            }
            if touched_attr {
                self.rebuild_self_snapshot();
            }
        }

        if matches!(mid, MID_SYNC_SCENE | MID_SYNC_NEAR | MID_SYNC_NEAR_DELTA | MID_SYNC_ME_DELTA) {
            // 在 Buff 变更/过期之前，先用上一状态对本机三档覆盖率做时间积分
            self.advance_coverage(ts);
            for bev in extract_buffs(body) {
                if let Some(sms) = bev.server_ms {
                    self.update_server_clock(ts, sms);
                }
                match bev.kind {
                    BuffEventKind::Remove => {
                        if let Some(euid) = bev.entity_uuid {
                            if self.active_concerto_buffs.remove(&(euid, bev.buff_uuid)).is_none() {
                                self.active_concerto_buffs
                                    .retain(|&(_, buid), _| buid != bev.buff_uuid);
                            }
                        } else {
                            self.active_concerto_buffs
                                .retain(|&(_, buid), _| buid != bev.buff_uuid);
                        }
                    }
                    BuffEventKind::Change => {
                        let exact_key = bev.entity_uuid.map(|euid| (euid, bev.buff_uuid));
                        if let Some(entry) = exact_key.and_then(|k| self.active_concerto_buffs.get_mut(&k)) {
                            if let Some(layer) = bev.layer {
                                entry.layer = layer;
                            }
                            if let Some(c) = bev.create_ms {
                                entry.create_ms = Some(c);
                            }
                            if let Some(d) = bev.duration_ms {
                                entry.duration_ms = Some(d);
                            }
                        } else {
                            for (&(_, buid), entry) in self.active_concerto_buffs.iter_mut() {
                                if buid == bev.buff_uuid {
                                    if let Some(layer) = bev.layer {
                                        entry.layer = layer;
                                    }
                                    if let Some(c) = bev.create_ms {
                                        entry.create_ms = Some(c);
                                    }
                                    if let Some(d) = bev.duration_ms {
                                        entry.duration_ms = Some(d);
                                    }
                                }
                            }
                        }
                    }
                    BuffEventKind::Add => {
                        if Self::is_concerto_buff_id(bev.base_id) {
                            let key = (bev.entity_uuid.unwrap_or(0), bev.buff_uuid);
                            self.active_concerto_buffs.insert(
                                key,
                                ActiveBuff {
                                    base_id: bev.base_id,
                                    fire_uuid: bev.fire_uuid,
                                    target_uuid: bev.entity_uuid,
                                    layer: bev.layer.unwrap_or(1),
                                    create_ms: bev.create_ms.or(bev.server_ms),
                                    duration_ms: bev.duration_ms,
                                },
                            );
                        }
                    }
                }
            }
        }

        if let Some(now_ms) = self.estimated_server_ms(ts) {
            self.prune_expired_buffs(now_ms);
        }

        // 在属性/Buff 更新与过期清理后，同步更新本机协奏真实额外主属性基线与实测跳变缓存
        let (cur_self_sources, cur_self_tier) = self.concerto_info_for_entity(self.self_uuid);
        self.cov_last_tier = if cur_self_sources.is_empty() { 0.0 } else { cur_self_tier };
        if cur_self_sources.is_empty() {
            let main_panel_id = self.self_snapshot.main_attr_id + 1;
            if self.self_attrs.contains_key(&main_panel_id) {
                self.main_extra_baseline = self.live_main_extra().unwrap_or(0.0);
            } else {
                self.main_extra_baseline = 0.0;
                if self.last_observed_aura.is_some() {
                    self.self_attrs.remove(&(self.self_snapshot.main_attr_id + 3));
                }
            }
            self.last_observed_aura = None;
        } else if cur_self_sources.len() == 1 && cur_self_tier > 0.0 {
            let sole = *cur_self_sources.iter().next().unwrap();
            if let Some(extra) = self.live_main_extra() {
                if extra > self.main_extra_baseline + 1.0 {
                    self.last_observed_aura = Some((
                        sole,
                        cur_self_tier,
                        (extra - self.main_extra_baseline).round(),
                    ));
                }
            }
        }

        if mid == MID_SYNC_NEAR_DELTA || mid == MID_SYNC_ME_DELTA {
            if self.dummy_mode != DummyMode::Off && !self.dummy_frozen {
                if let Some(first_ts) = self.first_dmg_ts {
                    if ts - first_ts >= DUMMY_DURATION_SEC {
                        self.freeze_dummy_at_limit();
                    }
                }
            }
            if self.dummy_frozen {
                return;
            }
            for dev in extract_damages(body) {
                let effective_owner = dev.owner.filter(|&o| o > 0).unwrap_or(dev.attacker);
                if effective_owner == 0 || dev.damage == 0 {
                    continue;
                }
                // 只统计玩家与人机队友（过滤木桩/BOSS/怪物等非玩家实体）
                if !is_player_uuid(effective_owner) {
                    continue;
                }

                let c_skill = SkillMetaTable::global().lookup_c_skill(dev.skill_id, dev.skill_lv);
                let job_hint = infer_job_from_skill(dev.skill_id);

                // f4 == 2 为治疗/回血事件，单独归入治疗统计，不污染总伤/DPS/rDPS/时间轴
                if dev.dmg_type == 2 {
                    let p = self.players.entry(effective_owner).or_default();
                    p.total_heal += dev.damage as f64;
                    if let Some((jlabel, jcolor)) = job_hint {
                        if p.job_label.is_none() {
                            p.job_label = Some(jlabel);
                            p.job_color = Some(jcolor);
                        }
                    }
                    let hs = p.heal_skills.entry(dev.skill_id).or_default();
                    hs.total_damage += dev.damage as f64;
                    hs.hits += 1;
                    if dev.flag5 == 1 || dev.flag5 == 5 {
                        hs.crit_hits += 1;
                    }
                    hs.c_skill = c_skill;
                    if let Some(first_ts) = self.first_dmg_ts {
                        let sec = (ts - first_ts).max(0.0).floor() as u32;
                        self.sec_buckets
                            .entry(sec)
                            .or_default()
                            .entry(effective_owner)
                            .or_default()
                            .heal += dev.damage as f64;
                    }
                    continue;
                }

                // 忽略打到自己身上的异常非伤害事件
                if dev.target_uuid == Some(effective_owner) {
                    continue;
                }

                // 协会打桩模式：仅记录单个目标木桩伤害，防止 AOE 溅射周围小木桩
                if self.dummy_mode != DummyMode::Off {
                    let short_tgt = dev.target_uuid.map(player_short_uid);
                    let allowed = match self.dummy_mode {
                        DummyMode::Off => true,
                        DummyMode::EliteEnemy => short_tgt == Some(GUILD_DUMMY_ELITE_ENEMY_UID),
                        DummyMode::EliteGuard => short_tgt == Some(GUILD_DUMMY_ELITE_GUARD_UID),
                        DummyMode::AutoSingle => match self.locked_dummy_uid {
                            Some(locked) => short_tgt == Some(locked),
                            None => {
                                if matches!(
                                    short_tgt,
                                    Some(GUILD_DUMMY_ELITE_ENEMY_UID | GUILD_DUMMY_ELITE_GUARD_UID)
                                ) {
                                    self.locked_dummy_uid = short_tgt;
                                    true
                                } else {
                                    false
                                }
                            }
                        },
                    };
                    if !allowed {
                        continue;
                    }
                }

                self.event_count += 1;
                if self.first_dmg_ts.is_none() {
                    self.first_dmg_ts = Some(ts);
                    if self.dummy_mode != DummyMode::Off {
                        self.dummy_started_instant = Some(std::time::Instant::now());
                    }
                    if self.fight_start_server_ms.is_none() {
                        self.fight_start_server_ms = self.estimated_server_ms(ts);
                    }
                    self.cov_last_ts = Some(ts);
                    self.cov_last_tier = if cur_self_sources.is_empty() { 0.0 } else { cur_self_tier };
                } else {
                    if self.fight_start_server_ms.is_none() {
                        self.fight_start_server_ms = self.estimated_server_ms(ts);
                    }
                    self.advance_coverage(ts);
                }
                self.last_dmg_ts = Some(ts);

                let is_self_hit = self.self_uuid == Some(effective_owner)
                    || (!self.self_uuid_confirmed && self.self_uuid.is_none());
                let mut rdps_hit = 0.0;
                let mut source_uuid: Option<u64> = None;
                let mut conf = "exact".to_string();

                if is_self_hit {
                    let (concerto_sources, tier) =
                        self.concerto_info_for_entity(Some(effective_owner));
                    if concerto_sources.len() == 1 && tier > 0.0 {
                        let sole_src = concerto_sources.iter().copied().next();
                        if self.self_snapshot.panel_attack > 0.0 {
                            let aura_val = self.self_aura_for_tier(sole_src, tier);
                            if aura_val > 0.0 {
                                rdps_hit = compute_concerto_rdps_hit_with_elem(
                                    dev.damage as f64,
                                    aura_val,
                                    &self.self_snapshot,
                                    c_skill,
                                    dev.elem,
                                );
                                conf = "exact".to_string();
                            } else {
                                let est_pct = tier * 0.70;
                                rdps_hit = (dev.damage as f64) * (est_pct / (1.0 + est_pct));
                                conf = "est".to_string();
                            }
                        } else {
                            let est_pct = tier * 0.70;
                            rdps_hit = (dev.damage as f64) * (est_pct / (1.0 + est_pct));
                            conf = "est".to_string();
                        }
                        // 跨队友协奏归因：本机视角立即归还给光环来源乐手；若来源是队友乐手，同步生成脱敏 rD 增量待 P2P 广播
                        source_uuid = sole_src;
                        if let Some(src) = sole_src {
                            if rdps_hit > 0.0 && src != effective_owner {
                                let tgt_key = dev.target_uuid.unwrap_or(0);
                                *self
                                    .pending_outbound_deltas
                                    .entry((src, tgt_key))
                                    .or_insert(0.0) += rdps_hit;
                                self.pending_outbound_confidence = conf.clone();
                            }
                        }
                    } else if concerto_sources.len() > 1 {
                        conf = "unsupported".to_string();
                    }
                }

                let tgt_id = dev.target_uuid.unwrap_or(0);
                if tgt_id > 0 {
                    let ts_entry = self.targets.entry(tgt_id).or_default();
                    ts_entry.total_damage += dev.damage as f64;
                    ts_entry.hits += 1;
                }

                let p = self.players.entry(effective_owner).or_default();
                p.total_damage += dev.damage as f64;
                p.hits += 1;
                p.rdps_received += rdps_hit;
                p.confidence = conf;
                if let Some((jlabel, jcolor)) = job_hint {
                    p.job_label = Some(jlabel);
                    p.job_color = Some(jcolor);
                }
                let sk_entry = p.skills.entry(dev.skill_id).or_default();
                sk_entry.total_damage += dev.damage as f64;
                sk_entry.hits += 1;
                if dev.flag5 == 1 || dev.flag5 == 5 {
                    sk_entry.crit_hits += 1;
                }
                sk_entry.c_skill = c_skill;
                if tgt_id > 0 {
                    *p.target_damage.entry(tgt_id).or_insert(0.0) += dev.damage as f64;
                    if rdps_hit > 0.0 {
                        *p.target_rdps_received.entry(tgt_id).or_insert(0.0) += rdps_hit;
                    }
                }

                if let Some(src) = source_uuid {
                    if rdps_hit > 0.0 {
                        let sp = self.players.entry(src).or_default();
                        sp.rdps_given += rdps_hit;
                        if tgt_id > 0 {
                            *sp.target_rdps_given.entry(tgt_id).or_insert(0.0) += rdps_hit;
                        }
                        if sp.confidence.is_empty() {
                            sp.confidence = "exact".to_string();
                        }
                    }
                }

                // P1-02: 若非本机玩家此前有先到达的 P2P 增量缓释在队列中，立即按最新 local_dmg 冲抵释放
                if !is_self_hit && self.pending_remote_deltas.contains_key(&effective_owner) {
                    self.flush_pending_remote_deltas(effective_owner, crate::p2p::now_epoch_ms());
                }

                if let Some(first_ts) = self.first_dmg_ts {
                    let sec = (ts - first_ts).max(0.0).floor() as u32;
                    let bucket = self.sec_buckets.entry(sec).or_default();
                    let me_sec = bucket.entry(effective_owner).or_default();
                    me_sec.adps += dev.damage as f64;
                    me_sec.rdps_recv += rdps_hit;
                    if let Some(src) = source_uuid {
                        if rdps_hit > 0.0 {
                            bucket.entry(src).or_default().rdps_given += rdps_hit;
                        }
                    }
                }
            }
        }

        // 若尚未通过权威包锁定自身 UUID，则仅从实际造成过伤害(hits > 0)的玩家中暂猜，避免被路人治疗劫持
        if !self.self_uuid_confirmed && self.self_uuid.is_none() {
            if let Some((&top_id, _)) = self
                .players
                .iter()
                .filter(|(_, s)| s.hits > 0)
                .max_by_key(|(_, s)| s.hits)
            {
                self.self_uuid = Some(top_id);
            }
        }
    }

    fn apply_k_selection(&mut self) {
        if let Some(manual_k) = self.k_manual_override {
            self.self_snapshot.k_coeff = manual_k;
            self.self_snapshot.k_source = "manual".to_string();
            return;
        }
        if self.k_samples.is_empty() {
            self.self_snapshot.k_coeff = 0.6;
            self.self_snapshot.k_source = "default".to_string();
            return;
        }
        let mut sorted = self.k_samples.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = sorted.len() / 2;
        let med = if sorted.len() % 2 == 1 {
            sorted[mid]
        } else {
            (sorted[mid - 1] + sorted[mid]) * 0.5
        };
        let snapped = if (0.585..=0.615).contains(&med) {
            0.6
        } else if (0.710..=0.740).contains(&med) {
            0.725
        } else {
            (med * 1000.0).round() / 1000.0
        };
        self.self_snapshot.k_coeff = snapped;
        self.self_snapshot.k_source = "calibrated".to_string();
    }

    fn observe_k_sample(&mut self, main_total: f64, attack_add: f64) {
        if main_total <= 0.0 || attack_add <= 0.0 {
            return;
        }
        if let Some((prev_m, prev_a)) = self.prev_k_pair {
            let dm = main_total - prev_m;
            let da = attack_add - prev_a;
            if dm.abs() >= 20.0 && dm * da > 0.0 {
                let k_obs = da / dm;
                if (0.30..=1.20).contains(&k_obs) {
                    self.k_samples.push(k_obs);
                    if self.k_samples.len() > 32 {
                        self.k_samples.remove(0);
                    }
                }
            }
        }
        self.prev_k_pair = Some((main_total, attack_add));
    }

    fn rebuild_self_snapshot(&mut self) {
        let a = &self.self_attrs;
        let patk = *a.get(&11330).unwrap_or(&0) as f64;
        let matk = *a.get(&11340).unwrap_or(&0) as f64;
        let is_magic = matk > patk;

        // 按力量(11010)、智力(11020)、敏捷(11030)三者最大值自动识别真实主属性
        let str_tot = *a.get(&11010).unwrap_or(&0) as f64;
        let int_tot = *a.get(&11020).unwrap_or(&0) as f64;
        let agi_tot = *a.get(&11030).unwrap_or(&0) as f64;
        let main_id = if int_tot >= str_tot && int_tot >= agi_tot {
            11020u32
        } else if agi_tot > str_tot && agi_tot > int_tot {
            11030u32
        } else {
            11010u32
        };
        let main_total = *a.get(&main_id).unwrap_or(&0) as f64;
        let main_panel_base = *a.get(&(main_id + 1)).unwrap_or_else(|| a.get(&main_id).unwrap_or(&0)) as f64;
        let main_base = *a.get(&(main_id + 2)).unwrap_or(&0) as f64;
        let main_pct = *a.get(&(main_id + 4)).unwrap_or(&0) as f64 / 10000.0;
        let (panel_attack, attack_add, raw_attack_pct) = if is_magic {
            (
                matk,
                *a.get(&11342).unwrap_or(&0) as f64,
                *a.get(&11344).unwrap_or(&0) as f64 / 10000.0,
            )
        } else {
            (
                patk,
                *a.get(&11332).unwrap_or(&0) as f64,
                *a.get(&11334).unwrap_or(&0) as f64 / 10000.0,
            )
        };
        // 实机证实 11344 有时会漏算隐藏攻击%（如 11266/9222=1.2217 实际 22.17% 但 11344=12.05%），
        // 因此优先用 panel_attack / attack_add - 1 反推实时总攻击力%，并与 raw_attack_pct 取较大值。
        let attack_pct = if panel_attack > 0.0 && attack_add > 0.0 && panel_attack >= attack_add {
            ((panel_attack / attack_add) - 1.0).max(raw_attack_pct)
        } else {
            raw_attack_pct
        };

        // 实机对账确认：面板精炼物攻取 11411，面板精炼魔攻取 11431（11413/11433 为临时额外值）
        let refine_phys = *a.get(&11411).or_else(|| a.get(&11410)).unwrap_or(&0) as f64;
        let refine_magic = *a.get(&11431).or_else(|| a.get(&11430)).unwrap_or(&0) as f64;
        let elem_all = *a.get(&11500).unwrap_or(&0) as f64;
        let mut elem_by_id = [0.0f64; 9];
        let mut elem_attack = elem_all;
        for (idx, id) in [11510u32, 11520, 11530, 11540, 11550, 11560, 11570, 11580]
            .into_iter()
            .enumerate()
        {
            if let Some(&v) = a.get(&id) {
                elem_by_id[idx + 1] = v as f64;
                elem_attack += v as f64;
            }
        }

        self.observe_k_sample(main_total, attack_add);

        let prev_ver = self.self_snapshot.version;
        self.self_snapshot = PlayerSnapshot {
            main_attr_id: main_id,
            main_attr_total: main_total,
            main_attr_base: main_base,
            main_attr_panel_base: main_panel_base,
            main_attr_pct: main_pct,
            is_magic,
            panel_attack,
            attack_add,
            attack_pct,
            refine_phys,
            refine_magic,
            elem_attack,
            elem_all,
            elem_by_id,
            k_coeff: self.self_snapshot.k_coeff,
            k_source: self.self_snapshot.k_source.clone(),
            version: prev_ver + 1,
        };
        self.apply_k_selection();
    }

    fn concerto_info_for_entity(&self, target_uid: Option<u64>) -> (HashSet<u64>, f64) {
        let mut sources = HashSet::new();
        for b in self.active_concerto_buffs.values() {
            if b.base_id == BUFF_CONCERTO_AURA {
                // 仅计入作用于目标实体身上的协奏光环，避免多人同场时串台
                let applies_to_target = b.target_uuid.is_none()
                    || target_uid.is_none()
                    || b.target_uuid == target_uid;
                if applies_to_target {
                    if let Some(f) = b.fire_uuid {
                        sources.insert(f);
                    }
                }
            }
        }
        if sources.is_empty() {
            return (sources, 0.0);
        }
        let sole_source = if sources.len() == 1 {
            sources.iter().copied().next()
        } else {
            None
        };
        let mut has_spray = false;
        let mut has_encore = false;
        for b in self.active_concerto_buffs.values() {
            let scoped_ok = b.target_uuid.is_none()
                || target_uid.is_none()
                || b.target_uuid == target_uid
                || (sole_source.is_some() && b.target_uuid == sole_source);
            if !scoped_ok {
                continue;
            }
            match b.base_id {
                BUFF_CONCERTO_SPRAY => has_spray = true,
                BUFF_CONCERTO_ENCORE => has_encore = true,
                _ => {}
            }
        }
        let tier = 0.08 * if has_spray { 2.0 } else { 1.0 } * if has_encore { 2.0 } else { 1.0 };
        (sources, tier)
    }

    fn live_main_extra(&self) -> Option<f64> {
        let main_id = self.self_snapshot.main_attr_id;
        if let (Some(&v0), Some(&v1)) = (self.self_attrs.get(&main_id), self.self_attrs.get(&(main_id + 1))) {
            if v0 >= v1 {
                return Some((v0 - v1) as f64);
            }
        }
        self.self_attrs.get(&(main_id + 3)).map(|&v| v as f64)
    }

    fn self_aura_for_tier(&self, sole_source: Option<u64>, tier: f64) -> f64 {
        if tier <= 0.0 {
            return 0.0;
        }
        // 优先 1：直接读取本机主属性额外加算项相对无光环基线的真实跳变（队友乐手拐自己也能拿到真实取样智力增量）
        if let Some(extra) = self.live_main_extra() {
            let delta = extra - self.main_extra_baseline;
            if delta > 1.0 {
                return delta.round();
            }
        }
        // 优先 2：承接同来源同档位的最近实测跳变值
        if let Some((s, t, a)) = self.last_observed_aura {
            if sole_source == Some(s) && (t - tier).abs() < 1e-6 && a > 0.0 {
                return a;
            }
        }
        // 兜底 3：尚未收到 0x2E 属性跳变包时，暂用自身面板基础主属性估算
        let base_main = if let Some(&v) = self.self_attrs.get(&(self.self_snapshot.main_attr_id + 1)) {
            v as f64
        } else if self.self_snapshot.main_attr_total > 0.0 {
            (self.self_snapshot.main_attr_total / (1.0 + tier)).round()
        } else {
            *self
                .self_attrs
                .get(&11021)
                .or_else(|| self.self_attrs.get(&11020))
                .unwrap_or(&0) as f64
        };
        (base_main * tier).round()
    }

    fn current_concerto_info(&self) -> (HashSet<u64>, f64, f64) {
        let (sources, tier) = self.concerto_info_for_entity(self.self_uuid);
        if sources.is_empty() {
            return (sources, 0.0, 0.0);
        }
        let sole_src = if sources.len() == 1 {
            sources.iter().copied().next()
        } else {
            None
        };
        let aura = self.self_aura_for_tier(sole_src, tier);
        (sources, tier, aura)
    }

    fn display_name(&self, uid: u64, is_self: bool) -> String {
        if let Some(n) = self.entity_names.get(&uid) {
            if is_self {
                return format!("{n} (我)");
            }
            return n.clone();
        }
        if is_self {
            format!("自己 ({})", uid % 10000)
        } else {
            format!("实体 #{}", uid % 10000)
        }
    }

    pub fn p2p_room_context(&self) -> Option<P2pRoomContext> {
        let self_uuid = self.self_uuid?;
        if !is_player_uuid(self_uuid) {
            return None;
        }
        let mut combat_set: HashSet<u64> = HashSet::new();
        for &uid in self.players.keys() {
            if is_player_uuid(uid) && uid != self_uuid {
                combat_set.insert(uid);
            }
        }
        for b in self.active_concerto_buffs.values() {
            if let Some(f) = b.fire_uuid {
                if is_player_uuid(f) && f != self_uuid {
                    combat_set.insert(f);
                }
            }
        }
        let combat_player_uuids: Vec<u64> = combat_set.iter().copied().collect();
        let peer_player_uuids: Vec<u64> = if self.seen_scene_players.len() <= 24 {
            let mut s = combat_set;
            for &u in &self.seen_scene_players {
                if u != self_uuid && is_player_uuid(u) {
                    s.insert(u);
                }
            }
            s.into_iter().collect()
        } else {
            combat_player_uuids.clone()
        };

        let fallback_seed = if self.scene_guid.is_none() {
            let (srcs, _) = self.concerto_info_for_entity(Some(self_uuid));
            let bard_uid = if srcs.len() == 1 {
                srcs.iter().copied().next()
            } else {
                None
            };
            let top_tgt = self
                .targets
                .iter()
                .max_by(|a, b| {
                    a.1.total_damage
                        .partial_cmp(&b.1.total_damage)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(&tid, _)| tid);
            match (bard_uid, top_tgt) {
                (Some(b), Some(t)) if t > 0 => Some(format!("{}:{}", b >> 16, t)),
                _ => None,
            }
        } else {
            None
        };

        Some(P2pRoomContext {
            self_uuid,
            scene_guid: self.scene_guid.clone(),
            scene_id: self.scene_id,
            peer_player_uuids,
            combat_player_uuids,
            fallback_seed,
        })
    }

    pub fn take_outbound_rd_batch(&mut self) -> Option<(u64, u64, String, Vec<RdDeltaItem>)> {
        let self_uuid = self.self_uuid?;
        if self.pending_outbound_deltas.is_empty() {
            return None;
        }
        let mut deltas = Vec::with_capacity(self.pending_outbound_deltas.len());
        for ((provider_uuid, target_uuid), rd_gain) in self.pending_outbound_deltas.drain() {
            if rd_gain.is_finite() && rd_gain > 0.0 && provider_uuid != self_uuid {
                deltas.push(RdDeltaItem {
                    provider_uuid,
                    target_uuid,
                    rd_gain,
                });
            }
        }
        if deltas.is_empty() {
            return None;
        }
        let server_ms = self
            .last_dmg_ts
            .and_then(|ts| self.estimated_server_ms(ts))
            .or(self.last_server_ms)
            .unwrap_or(0);
        let conf = self.pending_outbound_confidence.clone();
        Some((self_uuid, server_ms, conf, deltas))
    }

    pub fn set_p2p_runtime_status(
        &mut self,
        enabled: bool,
        state: String,
        room_mode: String,
        connected_peers: usize,
        note: String,
    ) {
        self.p2p_runtime_status.enabled = enabled;
        self.p2p_runtime_status.state = state;
        self.p2p_runtime_status.room_mode = room_mode;
        self.p2p_runtime_status.connected_peers = connected_peers;
        self.p2p_runtime_status.note = note;
    }

    /// 清理超过 30 秒无心跳的离线队友在线绿点（保留其已累加的 rD 统计）。
    pub fn prune_stale_synced_peers(&mut self, now_epoch_ms: u64) {
        self.synced_peers
            .retain(|_, last_ms| now_epoch_ms.saturating_sub(*last_ms) <= 30_000);
    }

    /// 按当前已捕获的队友本地伤害冲抵缓释队列里的 P2P 增量（物理上界 `0.38 × local_dmg`）。
    fn flush_pending_remote_deltas(&mut self, sender_uuid: u64, now_epoch_ms: u64) -> bool {
        let local_dmg = self
            .players
            .get(&sender_uuid)
            .map(|p| p.total_damage)
            .unwrap_or(0.0);
        if local_dmg <= 0.0 {
            if let Some(q) = self.pending_remote_deltas.get_mut(&sender_uuid) {
                q.retain(|item| now_epoch_ms.saturating_sub(item.received_epoch_ms) <= 10_000);
                if q.is_empty() {
                    self.pending_remote_deltas.remove(&sender_uuid);
                }
            }
            return false;
        }
        let Some(mut queue) = self.pending_remote_deltas.remove(&sender_uuid) else {
            return false;
        };
        queue.retain(|item| now_epoch_ms.saturating_sub(item.received_epoch_ms) <= 10_000);
        if queue.is_empty() {
            return false;
        }

        let max_allowed = local_dmg * 0.38;
        let mut already_recv = self
            .players
            .get(&sender_uuid)
            .map(|p| p.rdps_received)
            .unwrap_or(0.0);
        let latest_sec = match (self.first_dmg_ts, self.last_dmg_ts) {
            (Some(a), Some(b)) if b >= a => Some((b - a).floor() as u32),
            _ => None,
        };

        let mut total_applied = 0.0;
        let mut leftover = Vec::new();
        for mut item in queue {
            let room_left = (max_allowed - already_recv).max(0.0);
            if room_left <= 0.0 {
                // 超额部分保留到下一跳伤害到达时再评估，或 10s 后自然过期
                if item.rd_gain > 0.0 {
                    leftover.push(item);
                }
                continue;
            }
            let eff = item.rd_gain.min(room_left);
            already_recv += eff;
            total_applied += eff;

            let sender = self.players.entry(sender_uuid).or_default();
            sender.rdps_received += eff;
            sender.confidence = if item.confidence == "est" {
                "est".to_string()
            } else {
                "synced".to_string()
            };
            if item.target_uuid > 0 {
                *sender.target_rdps_received.entry(item.target_uuid).or_insert(0.0) += eff;
            }

            let provider = self.players.entry(item.provider_uuid).or_default();
            provider.rdps_given += eff;
            if provider.confidence.is_empty() {
                provider.confidence = "exact".to_string();
            }
            if item.target_uuid > 0 {
                *provider.target_rdps_given.entry(item.target_uuid).or_insert(0.0) += eff;
            }

            if let Some(sec) = latest_sec {
                let bucket = self.sec_buckets.entry(sec).or_default();
                bucket.entry(sender_uuid).or_default().rdps_recv += eff;
                bucket.entry(item.provider_uuid).or_default().rdps_given += eff;
            }

            let remain = item.rd_gain - eff;
            if remain > 1e-6 {
                item.rd_gain = remain;
                leftover.push(item);
            }
        }
        if !leftover.is_empty() {
            if leftover.len() > 64 {
                let excess = leftover.len() - 64;
                leftover.drain(..excess);
            }
            self.pending_remote_deltas.insert(sender_uuid, leftover);
        }
        total_applied > 0.0
    }

    /// 合并来自 P2P 队友的脱敏 rD 增量（支持重连 session_nonce 复位、先到增量缓释与 0.38×local_dmg 物理上界裁剪）。
    pub fn apply_remote_p2p_message(&mut self, msg: &P2pMessage, now_epoch_ms: u64) -> bool {
        if Some(msg.sender_uuid) == self.self_uuid || !is_player_uuid(msg.sender_uuid) {
            return false;
        }
        self.synced_peers.insert(msg.sender_uuid, now_epoch_ms);
        if self.dummy_frozen || msg.kind != "rd_delta" || msg.deltas.is_empty() {
            return !self.dummy_frozen;
        }

        // P1-02: 若对方重连换了新的非零 session_nonce，则允许 seq 重新从 1 开始
        if let Some(&(last_nonce, last_seq)) = self.last_remote_seq.get(&msg.sender_uuid) {
            let same_session = msg.session_nonce == 0 || msg.session_nonce == last_nonce;
            if same_session && msg.seq <= last_seq {
                return false;
            }
        }
        if msg.server_ms > 0 {
            if let Some(fight_start) = self.fight_start_server_ms {
                if msg.server_ms.saturating_add(3000) < fight_start {
                    return false;
                }
            }
        }
        let next_nonce = if msg.session_nonce != 0 {
            msg.session_nonce
        } else {
            self.last_remote_seq
                .get(&msg.sender_uuid)
                .map(|&(n, _)| n)
                .unwrap_or(0)
        };
        self.last_remote_seq.insert(msg.sender_uuid, (next_nonce, msg.seq));

        let q = self.pending_remote_deltas.entry(msg.sender_uuid).or_default();
        for d in &msg.deltas {
            if !d.rd_gain.is_finite()
                || d.rd_gain <= 0.0
                || d.provider_uuid == msg.sender_uuid
                || !is_player_uuid(d.provider_uuid)
            {
                continue;
            }
            q.push(PendingRemoteDelta {
                provider_uuid: d.provider_uuid,
                target_uuid: d.target_uuid,
                rd_gain: d.rd_gain,
                confidence: msg.confidence.clone(),
                received_epoch_ms: now_epoch_ms,
            });
        }
        if q.len() > 64 {
            let excess = q.len() - 64;
            q.drain(..excess);
        }

        self.flush_pending_remote_deltas(msg.sender_uuid, now_epoch_ms)
    }

    pub fn snapshot(&self) -> CombatSnapshot {
        let (duration, dummy_remaining_sec) = if self.dummy_mode != DummyMode::Off {
            match self.first_dmg_ts {
                None => (0.0, Some(DUMMY_DURATION_SEC)),
                Some(_) if self.dummy_frozen => (DUMMY_DURATION_SEC, Some(0.0)),
                Some(first_ts) => {
                    let pkt_dur = self
                        .last_dmg_ts
                        .map(|b| (b - first_ts).max(0.0))
                        .unwrap_or(0.0);
                    let elapsed = if self.source_mode == "live" {
                        let wall_dur = self
                            .dummy_started_instant
                            .map(|st| st.elapsed().as_secs_f64())
                            .unwrap_or(0.0);
                        pkt_dur.max(wall_dur).min(DUMMY_DURATION_SEC)
                    } else {
                        pkt_dur.min(DUMMY_DURATION_SEC)
                    };
                    (elapsed, Some((DUMMY_DURATION_SEC - elapsed).max(0.0)))
                }
            }
        } else {
            let d = match (self.first_dmg_ts, self.last_dmg_ts) {
                (Some(a), Some(b)) if b > a => b - a,
                (Some(_), Some(_)) => 1.0,
                _ => 0.0,
            };
            (d, None)
        };
        let denom = duration.max(1.0);
        let (sources, tier, aura) = self.current_concerto_info();
        let mut active_ids: Vec<u64> = self
            .active_concerto_buffs
            .values()
            .map(|b| b.base_id)
            .collect();
        active_ids.sort_unstable();
        active_ids.dedup();

        let mut targets: Vec<TargetSummary> = self
            .targets
            .iter()
            .map(|(&tid, st)| TargetSummary {
                target_uuid: tid.to_string(),
                name: self
                    .entity_names
                    .get(&tid)
                    .cloned()
                    .or_else(|| known_guild_dummy_name(tid).map(str::to_string))
                    .unwrap_or_else(|| format!("目标 #{}", player_short_uid(tid))),
                total_damage: st.total_damage,
                hits: st.hits,
            })
            .collect();
        targets.sort_by(|a, b| {
            b.total_damage
                .partial_cmp(&a.total_damage)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut rows: Vec<PlayerRow> = self
            .players
            .iter()
            .map(|(&uid, st)| {
                let is_self = self.self_uuid == Some(uid);
                let rdps = (st.total_damage - st.rdps_received + st.rdps_given).max(0.0);
                let (default_job, default_color) = if is_self {
                    if self.self_snapshot.is_magic {
                        ("魔法", "#60a5fa")
                    } else {
                        ("物理", "#94a3b8")
                    }
                } else {
                    ("未知", "#64748b")
                };
                let build_skill_rows = aggregate_skill_rows;
                PlayerRow {
                    uuid: uid.to_string(),
                    uid: player_short_uid(uid).to_string(),
                    name: self.display_name(uid, is_self),
                    job: st.job_label.unwrap_or(default_job).to_string(),
                    job_color: st.job_color.unwrap_or(default_color).to_string(),
                    score: *self.entity_scores.get(&uid).unwrap_or(&0),
                    is_self,
                    is_synced: is_self || self.synced_peers.contains_key(&uid),
                    total_damage: st.total_damage,
                    dps: st.total_damage / denom,
                    total_heal: st.total_heal,
                    hps: st.total_heal / denom,
                    rdps_gain_given: st.rdps_given,
                    rdps_gain_received: st.rdps_received,
                    rdps,
                    rdps_dps: rdps / denom,
                    confidence: if st.confidence.is_empty() {
                        "exact".to_string()
                    } else {
                        st.confidence.clone()
                    },
                    target_damage: st
                        .target_damage
                        .iter()
                        .map(|(k, v)| (k.to_string(), *v))
                        .collect(),
                    target_rdps_given: st
                        .target_rdps_given
                        .iter()
                        .map(|(k, v)| (k.to_string(), *v))
                        .collect(),
                    target_rdps_received: st
                        .target_rdps_received
                        .iter()
                        .map(|(k, v)| (k.to_string(), *v))
                        .collect(),
                    skills: build_skill_rows(&st.skills),
                    heal_skills: build_skill_rows(&st.heal_skills),
                    timeline: self.build_timeline(Some(uid)),
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            b.total_damage
                .partial_cmp(&a.total_damage)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let total_damage: f64 = rows.iter().map(|r| r.total_damage).sum();
        let total_heal: f64 = rows.iter().map(|r| r.total_heal).sum();
        let player_count = rows.len();
        let synced_players = rows.iter().filter(|r| r.is_synced).count();
        let note = match sources.len() {
            0 => "未检测到协奏光环".to_string(),
            1 => {
                if synced_players > 1 {
                    format!("单协奏来源（已汇总 {synced_players}/{player_count} 人）")
                } else {
                    "单协奏来源（仅本机精准 rDPS）".to_string()
                }
            }
            _ => "多协奏来源（暂不拆分）".to_string(),
        };
        let mut p2p_sync = self.p2p_runtime_status.clone();
        p2p_sync.synced_players = synced_players;
        p2p_sync.total_players = player_count;
        let focus_uuid = self
            .self_uuid
            .or_else(|| rows.first().and_then(|r| r.uuid.parse::<u64>().ok()));
        let timeline = focus_uuid
            .and_then(|fu| {
                let fu_str = fu.to_string();
                rows.iter()
                    .find(|r| r.uuid == fu_str)
                    .map(|r| r.timeline.clone())
            })
            .unwrap_or_else(|| self.build_timeline(focus_uuid));

        let coverage = if self.first_dmg_ts.is_none() {
            ConcertoCoverage::default()
        } else {
            let t1 = (self.cov_tier1_sec / denom).clamp(0.0, 1.0);
            let t2 = (self.cov_tier2_sec / denom).clamp(0.0, t1);
            let t3 = (self.cov_tier3_sec / denom).clamp(0.0, t2);
            ConcertoCoverage {
                tier1_pct: t1,
                tier2_pct: t2,
                tier3_pct: t3,
                tier1_sec: self.cov_tier1_sec,
                tier2_sec: self.cov_tier2_sec,
                tier3_sec: self.cov_tier3_sec,
            }
        };

        CombatSnapshot {
            source_mode: self.source_mode.clone(),
            combat_time_sec: duration,
            total_damage,
            total_heal,
            player_count,
            event_count: self.event_count,
            self_uuid: self.self_uuid.map(|u| u.to_string()),
            concerto: ConcertoStatus {
                active_sources: sources.len(),
                tier,
                aura_value: aura,
                buff_ids_active: active_ids,
                k_coeff: self.self_snapshot.k_coeff,
                k_source: self.self_snapshot.k_source.clone(),
                note,
                coverage,
            },
            p2p_sync,
            targets,
            players: rows,
            timeline,
            dummy_mode: self.dummy_mode.as_str().to_string(),
            locked_dummy_name: match self.dummy_mode {
                DummyMode::Off => None,
                DummyMode::EliteEnemy => Some("精英敌方木桩".to_string()),
                DummyMode::EliteGuard => Some("精英守护木桩".to_string()),
                DummyMode::AutoSingle => self.locked_dummy_uid.map(|u| match u {
                    GUILD_DUMMY_ELITE_ENEMY_UID => "精英敌方木桩".to_string(),
                    GUILD_DUMMY_ELITE_GUARD_UID => "精英守护木桩".to_string(),
                    other => format!("木桩 #{other}"),
                }),
            },
            dummy_frozen: self.dummy_frozen,
            dummy_remaining_sec,
        }
    }

    fn build_timeline(&self, focus_uuid: Option<u64>) -> Vec<TimelinePoint> {
        let Some(uid) = focus_uuid else {
            return Vec::new();
        };
        let Some(&max_sec) = self.sec_buckets.keys().next_back() else {
            return Vec::new();
        };
        let mut per_sec: Vec<(f64, f64, f64)> = Vec::with_capacity((max_sec + 1) as usize);
        let mut cum_dmg = 0.0;
        let mut cum_recv = 0.0;
        let mut cum_given = 0.0;
        let mut cum_heal = 0.0;
        let mut full = Vec::with_capacity((max_sec + 1) as usize);

        for sec in 0..=max_sec {
            let sd = self
                .sec_buckets
                .get(&sec)
                .and_then(|m| m.get(&uid))
                .copied()
                .unwrap_or_default();
            let sec_rdps = (sd.adps - sd.rdps_recv + sd.rdps_given).max(0.0);
            per_sec.push((sd.adps, sec_rdps, sd.rdps_recv));
            cum_dmg += sd.adps;
            cum_recv += sd.rdps_recv;
            cum_given += sd.rdps_given;
            cum_heal += sd.heal;

            let t_sec = (sec + 1) as f64;
            let win_start = sec.saturating_sub(2) as usize;
            let win_end = sec as usize;
            let win_len = (win_end - win_start + 1) as f64;
            let mut win_a = 0.0;
            let mut win_r = 0.0;
            for item in &per_sec[win_start..=win_end] {
                win_a += item.0;
                win_r += item.1;
            }
            full.push(TimelinePoint {
                sec,
                adps: cum_dmg / t_sec,
                rdps: (cum_dmg - cum_recv + cum_given).max(0.0) / t_sec,
                ndps: (cum_dmg - cum_recv).max(0.0) / t_sec,
                inst_adps: win_a / win_len,
                inst_rdps: win_r / win_len,
                inst_1s_adps: sd.adps,
                heal_hps: cum_heal / t_sec,
                inst_1s_heal: sd.heal,
            });
        }

        if full.len() <= 240 {
            return full;
        }
        let step = ((full.len() as f64) / 240.0).ceil() as usize;
        let step = step.max(1);
        let mut out: Vec<TimelinePoint> = Vec::with_capacity(241);
        for chunk in full.chunks(step) {
            let mut pt = chunk.last().cloned().expect("chunk 非空");
            pt.inst_1s_adps = chunk
                .iter()
                .map(|c| c.inst_1s_adps)
                .fold(0.0f64, f64::max);
            pt.inst_1s_heal = chunk
                .iter()
                .map(|c| c.inst_1s_heal)
                .fold(0.0f64, f64::max);
            out.push(pt);
        }
        out
    }

    pub fn live_attributes(&self) -> Vec<AttrItem> {
        let map: &[(u32, &str, bool)] = &[
            (11010, "力量(总)", false),
            (11012, "力量(基)", false),
            (11014, "力量(%)", true),
            (11020, "智力(总)", false),
            (11022, "智力(基)", false),
            (11024, "智力(%)", true),
            (11030, "敏捷(总)", false),
            (11330, "物理攻击", false),
            (11332, "物攻(Add)", false),
            (11334, "物攻(%)", true),
            (11340, "魔法攻击", false),
            (11342, "魔攻(Add)", false),
            (11344, "魔攻(%)", true),
            (11411, "精炼物攻", false),
            (11414, "精炼物(%)", true),
            (11431, "精炼魔攻", false),
            (11434, "精炼魔(%)", true),
            (11500, "全元素攻", false),
            (11510, "火元素攻", false),
            (11520, "水/冰元素", false),
            (11530, "木/森元素", false),
            (11540, "雷元素攻", false),
            (11550, "风元素攻", false),
            (11560, "岩元素攻", false),
            (11570, "光元素攻", false),
            (11580, "暗元素攻", false),
        ];
        let mut items = Vec::new();
        for &(id, label, is_pct) in map {
            if let Some(&v) = self.self_attrs.get(&id) {
                let value = if is_pct {
                    format!("{:.2}%", v as f64 / 100.0)
                } else {
                    v.to_string()
                };
                items.push(AttrItem {
                    label: label.to_string(),
                    value,
                    attr_id: id,
                });
            }
        }
        items
    }

    pub fn load_jsonl_replay(&mut self, path: &str) -> Result<CombatSnapshot, String> {
        let file = File::open(path).map_err(|e| format!("打开回放文件失败: {e}"))?;
        let reader = BufReader::new(file);
        let mut decoder = ZProtoDecoder::new();
        self.reset();
        self.self_attrs.clear();
        self.entity_names.clear();
        self.entity_scores.clear();
        self.active_concerto_buffs.clear();
        self.last_server_ms = None;
        self.last_server_ts = None;
        self.prev_k_pair = None;
        self.k_samples.clear();
        self.main_extra_baseline = 0.0;
        self.last_observed_aura = None;
        self.cov_last_ts = None;
        self.cov_last_tier = 0.0;
        self.cov_tier1_sec = 0.0;
        self.cov_tier2_sec = 0.0;
        self.cov_tier3_sec = 0.0;
        self.self_uuid = None;
        self.self_uuid_confirmed = false;
        self.source_mode = "replay".to_string();

        #[derive(Deserialize)]
        struct Rec {
            ts: f64,
            src: String,
            sport: u16,
            dst: String,
            dport: u16,
            seq: u32,
            b64: String,
        }

        for line in reader.lines() {
            let line = line.map_err(|e| format!("读取行失败: {e}"))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: Rec = serde_json::from_str(trimmed).map_err(|e| format!("JSON 解析失败: {e}"))?;
            let payload = base64::engine::general_purpose::STANDARD
                .decode(&rec.b64)
                .map_err(|e| format!("Base64 解码失败: {e}"))?;
            let frames = decoder.feed(rec.ts, rec.src, rec.sport, rec.dst, rec.dport, rec.seq, &payload);
            for fr in frames {
                self.on_frame(fr.ts, fr.service_uuid, fr.method_id, &fr.body);
            }
        }
        Ok(self.snapshot())
    }
}

/// 协奏流单跳反事实攻击力乘区 rDPS 计算（含静态技能表固定伤害等效项 `C_skill` 与边界保护）
///
/// 公式：`M = A * R + Refine + Element + C_skill`
pub fn compute_concerto_rdps_hit_with_elem(
    damage: f64,
    aura: f64,
    snap: &PlayerSnapshot,
    c_skill: f64,
    skill_elem: Option<u64>,
) -> f64 {
    if damage <= 0.0 || aura <= 0.0 || snap.panel_attack <= 0.0 {
        return 0.0;
    }
    let k = snap.k_coeff();
    let r = snap.resistance();
    let m = snap.panel_attack * r + snap.refine() + snap.elem_for_skill(skill_elem) + c_skill.max(0.0);
    if m <= 0.0 {
        return 0.0;
    }
    let da = aura * k * (1.0 + snap.attack_pct);
    let dm = (da * r).clamp(0.0, m);
    (damage * dm / m).clamp(0.0, damage)
}

pub fn compute_concerto_rdps_hit(damage: f64, aura: f64, snap: &PlayerSnapshot, c_skill: f64) -> f64 {
    compute_concerto_rdps_hit_with_elem(damage, aura, snap, c_skill, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_concerto_rdps_hit_math() {
        let snap = PlayerSnapshot {
            main_attr_id: 11020,
            main_attr_total: 12976.0,
            main_attr_base: 8738.0,
            main_attr_panel_base: 12976.0,
            main_attr_pct: 0.485,
            is_magic: true,
            panel_attack: 8999.0,
            attack_add: 8333.0,
            attack_pct: 0.08,
            refine_phys: 0.0,
            refine_magic: 1048.0,
            elem_attack: 35.0,
            elem_all: 0.0,
            elem_by_id: [0.0; 9],
            k_coeff: 0.6,
            k_source: "calibrated".to_string(),
            version: 1,
        };
        let rdps = compute_concerto_rdps_hit(10000.0, 1000.0, &snap, 0.0);
        assert!(rdps > 0.0 && rdps < 10000.0);
        // 手算验证：dA=1000*0.6*1.08=648, dM=648*0.92=596.16, M=8999*0.92+1048+35=9362.08
        // rdps ≈ 10000 * 596.16 / 9362.08 ≈ 636.78
        assert!((rdps - 636.78).abs() < 1.0, "rdps={rdps}");

        // 带技能固定伤害等效项 C_skill=400 时，分母增大到 9762.08，rdps ≈ 610.69
        let rdps_c = compute_concerto_rdps_hit(10000.0, 1000.0, &snap, 400.0);
        assert!((rdps_c - 610.69).abs() < 1.0, "rdps_c={rdps_c}");

        // 实机 8% Buff 对照（cap_20261224_033652.jsonl 协会木桩 2301 fl=1: 5788 -> 6151, Δ=363）
        // 满阶 2301 实机为 25.2% 魔攻 + 108 -> C_skill = 108 / 0.252 = 428.57
        let snap_live = PlayerSnapshot {
            is_magic: true,
            panel_attack: 11243.0,
            attack_add: 9203.0,
            attack_pct: 0.2217,
            refine_magic: 1048.0,
            elem_attack: 35.0,
            k_coeff: 0.6,
            ..Default::default()
        };
        let rdps_live = compute_concerto_rdps_hit(6151.0, 1038.0, &snap_live, 428.57);
        assert!(
            (rdps_live - 363.0).abs() < 1.0,
            "实机8% Buff贡献误差过大: pred={rdps_live:.2}, actual=363.0"
        );
    }

    #[test]
    fn test_skill_table_lookup() {
        let tbl = SkillMetaTable::global();
        assert!(tbl.len() > 3000, "技能表条数异常: {}", tbl.len());
        assert_eq!(tbl.lookup_name(2413), "炽热清算");
        assert_eq!(tbl.lookup_name(2206401), "神圣之击");
        assert_eq!(tbl.lookup_name(2301), "琴弦撩拨");
        assert!((tbl.lookup_c_skill(240101, 30) - 285.71).abs() < 0.1);
        assert!((tbl.lookup_c_skill(2410, 30) - 285.71).abs() < 0.1);
        assert!((tbl.lookup_c_skill(2206401, 30) - 0.0).abs() < 1e-6);
        assert!((tbl.lookup_c_skill(2301, 30) - 428.57).abs() < 0.1);
    }

    #[test]
    fn test_aggregate_skill_rows_merges_same_name() {
        let mut map = HashMap::new();
        map.insert(
            2401,
            SkillStats {
                total_damage: 10000.0,
                hits: 10,
                crit_hits: 2,
                c_skill: 285.71,
            },
        );
        map.insert(
            2402,
            SkillStats {
                total_damage: 8000.0,
                hits: 5,
                crit_hits: 3,
                c_skill: 0.0,
            },
        );
        map.insert(
            2405,
            SkillStats {
                total_damage: 6000.0,
                hits: 4,
                crit_hits: 1,
                c_skill: 285.71,
            },
        );
        let rows = aggregate_skill_rows(&map);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "公正之剑");
        assert_eq!(rows[0].skill_id, "2401");
        assert_eq!(rows[0].hits, 15);
        assert_eq!(rows[0].crit_hits, 5);
        assert!((rows[0].total_damage - 18000.0).abs() < 1e-6);
        assert!((rows[0].avg_damage - 1200.0).abs() < 1e-6);
        assert!((rows[0].crit_rate - (5.0 / 15.0)).abs() < 1e-6);
        assert_eq!(rows[1].name, "英勇盾击");
    }

    #[test]
    fn test_player_timeline_has_1s_inst_and_heal() {
        let mut eng = CombatEngine::new();
        eng.first_dmg_ts = Some(100.0);
        eng.last_dmg_ts = Some(101.5);
        eng.self_uuid = Some(123456);
        eng.self_uuid_confirmed = true;
        eng.players.entry(123456).or_default().total_damage = 15000.0;
        eng.players.entry(123456).or_default().total_heal = 3500.0;
        eng.sec_buckets.entry(0).or_default().insert(
            123456,
            SecDamage {
                adps: 10000.0,
                rdps_recv: 0.0,
                rdps_given: 0.0,
                heal: 2000.0,
            },
        );
        eng.sec_buckets.entry(1).or_default().insert(
            123456,
            SecDamage {
                adps: 5000.0,
                rdps_recv: 0.0,
                rdps_given: 0.0,
                heal: 1500.0,
            },
        );

        let snap = eng.snapshot();
        let me = snap.players.iter().find(|p| p.uuid == "123456").unwrap();
        assert_eq!(me.timeline.len(), 2);
        assert_eq!(me.timeline[0].sec, 0);
        assert_eq!(me.timeline[1].sec, 1);
        assert!((me.timeline[0].inst_1s_adps - 10000.0).abs() < 1e-6);
        assert!((me.timeline[0].adps - 10000.0).abs() < 1e-6);
        assert!((me.timeline[1].inst_1s_adps - 5000.0).abs() < 1e-6);
        assert!((me.timeline[1].adps - 7500.0).abs() < 1e-6);
        assert!((me.timeline[0].inst_1s_heal - 2000.0).abs() < 1e-6);
        assert!((me.timeline[0].heal_hps - 2000.0).abs() < 1e-6);
        assert!((me.timeline[1].inst_1s_heal - 1500.0).abs() < 1e-6);
        assert!((me.timeline[1].heal_hps - 1750.0).abs() < 1e-6);
    }

    #[test]
    fn test_job_element_colors() {
        let cases = [
            (1701, "雷影", "#a855f7"),
            (1601, "无相", "#ef4444"),
            (2301, "乐手", "#f97316"),
            (2401, "防盾", "#0ea5e9"),
            (1241, "冰法", "#3b82f6"),
            (1401, "青岚", "#14b8a6"),
            (1501, "森语", "#22c55e"),
            (1901, "巨刃", "#b45309"),
            (220101, "射手", "#eab308"),
        ];
        for (skid, want_job, want_color) in cases {
            assert_eq!(
                infer_job_from_skill(skid),
                Some((want_job, want_color)),
                "skill_id={skid} 职业或配色不匹配"
            );
        }
    }

    #[test]
    fn test_player_short_uid_and_guild_dummy_filter() {
        use crate::pb::test_util::build_damage_delta;

        assert_eq!(player_short_uid(6_217_073_280), 94_865);
        assert_eq!(player_short_uid(4_915_264), 75);
        assert_eq!(player_short_uid(11_731_008), 179);

        let f_75 = build_damage_delta(4_915_264, 0, 1000, 6_217_073_280, 2401); // 精英敌方木桩 #75
        let f_70 = build_damage_delta(4_587_584, 0, 500, 6_217_073_280, 2401); // 周围小木桩 #70
        let f_179 = build_damage_delta(11_731_008, 0, 2000, 6_217_073_280, 2401); // 精英守护木桩 #179

        // 1) Off: 全部计入
        let mut eng = CombatEngine::new();
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_75);
        eng.on_frame(1.5, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_70);
        eng.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_179);
        assert!((eng.snapshot().total_damage - 3500.0).abs() < 1e-6);

        // 2) AutoSingle: 自动锁定首个命中的精英木桩 (#75)，过滤 #70 和 #179
        eng.reset();
        eng.set_dummy_mode(DummyMode::AutoSingle);
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_70); // 先溅射小桩，不应锁定
        eng.on_frame(1.5, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_75); // 命中 #75，锁定
        eng.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_179); // 忽略 #179
        let snap_auto = eng.snapshot();
        assert!((snap_auto.total_damage - 1000.0).abs() < 1e-6);
        assert_eq!(snap_auto.dummy_mode, "auto");
        assert_eq!(snap_auto.locked_dummy_name.as_deref(), Some("精英敌方木桩"));

        // reset 后保留 dummy_mode 但释放 locked_dummy_uid，可重新锁定 #179
        eng.reset();
        assert_eq!(eng.dummy_mode(), DummyMode::AutoSingle);
        assert!(eng.snapshot().locked_dummy_name.is_none());
        eng.on_frame(3.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_179);
        let snap_relock = eng.snapshot();
        assert!((snap_relock.total_damage - 2000.0).abs() < 1e-6);
        assert_eq!(snap_relock.locked_dummy_name.as_deref(), Some("精英守护木桩"));

        // 3) EliteEnemy: 仅计 #75
        eng.reset();
        eng.set_dummy_mode(DummyMode::EliteEnemy);
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_179);
        eng.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_75);
        assert!((eng.snapshot().total_damage - 1000.0).abs() < 1e-6);

        // 4) EliteGuard: 仅计 #179
        eng.reset();
        eng.set_dummy_mode(DummyMode::EliteGuard);
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_75);
        eng.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_179);
        assert!((eng.snapshot().total_damage - 2000.0).abs() < 1e-6);
    }

    #[test]
    fn test_guild_dummy_3min_auto_freeze() {
        use crate::pb::test_util::build_damage_delta;

        let mut eng = CombatEngine::new();
        eng.set_dummy_mode(DummyMode::EliteEnemy);
        assert_eq!(eng.snapshot().dummy_remaining_sec, Some(DUMMY_DURATION_SEC));
        assert!(!eng.snapshot().dummy_frozen);

        let f_10k = build_damage_delta(4_915_264, 0, 10_000, 6_217_073_280, 2401);
        let f_20k = build_damage_delta(4_915_264, 0, 20_000, 6_217_073_280, 2401);
        let f_6k = build_damage_delta(4_915_264, 0, 6_000, 6_217_073_280, 2401);
        let f_huge = build_damage_delta(4_915_264, 0, 99_999, 6_217_073_280, 2401);
        let f_heal = build_damage_delta(6_217_073_280, 2, 88_888, 6_217_073_280, 2206460);

        // 首跳起表 t=100.0，挂入本机协奏光环以便校验冻结后覆盖率不再漂移
        eng.on_frame(100.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_10k);
        eng.active_concerto_buffs.insert(
            (6_217_073_280, 101),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(6_217_073_280),
                target_uuid: Some(6_217_073_280),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        eng.cov_last_tier = 0.08;
        // 100s 未冻结
        eng.on_frame(200.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_20k);
        let s_mid = eng.snapshot();
        assert!(!s_mid.dummy_frozen);
        assert!((s_mid.combat_time_sec - 100.0).abs() < 1e-6);
        assert!((s_mid.dummy_remaining_sec.unwrap() - 80.0).abs() < 1e-6);
        assert!((s_mid.total_damage - 30_000.0).abs() < 1e-6);

        // 179.5s 仍计入
        eng.on_frame(279.5, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_6k);
        // 180.0s 触发自动冻结，该跳丢弃
        eng.on_frame(280.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_huge);
        let frozen_t1_sec = eng.snapshot().concerto.coverage.tier1_sec;
        let frozen_t1_pct = eng.snapshot().concerto.coverage.tier1_pct;
        assert!(frozen_t1_sec > 0.0);

        // 185.0s / 195.0s 冻结后伤害、治疗与覆盖率积分均必须停摆
        eng.on_frame(285.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_huge);
        eng.on_frame(285.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_heal);
        eng.on_frame(295.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &f_huge);

        let s_end = eng.snapshot();
        assert!(s_end.dummy_frozen);
        assert_eq!(s_end.dummy_remaining_sec, Some(0.0));
        assert!((s_end.combat_time_sec - 180.0).abs() < 1e-6);
        assert!((s_end.total_damage - 36_000.0).abs() < 1e-6);
        assert!((s_end.total_heal - 0.0).abs() < 1e-6);
        assert!((s_end.players[0].dps - 200.0).abs() < 1e-6);
        assert!((s_end.concerto.coverage.tier1_sec - frozen_t1_sec).abs() < 1e-9);
        assert!((s_end.concerto.coverage.tier1_pct - frozen_t1_pct).abs() < 1e-9);

        // reset 后保留打桩模式并解除冻结，可以立刻打下一把
        eng.reset();
        let s_rst = eng.snapshot();
        assert!(!s_rst.dummy_frozen);
        assert_eq!(s_rst.dummy_mode, "enemy_75");
        assert_eq!(s_rst.dummy_remaining_sec, Some(DUMMY_DURATION_SEC));
    }

    #[test]
    fn test_buff_change_and_expiry() {
        let mut eng = CombatEngine::new();
        eng.active_concerto_buffs.insert(
            (6217073280, 77),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(6217073280),
                target_uuid: Some(6217073280),
                layer: 1,
                create_ms: Some(1_798_042_000_000),
                duration_ms: Some(1500),
            },
        );
        // 未过期时保留
        eng.prune_expired_buffs(1_798_042_001_000);
        assert_eq!(eng.active_concerto_buffs.len(), 1);
        // 刷新 create_ms 后应继续保留
        if let Some(b) = eng.active_concerto_buffs.get_mut(&(6217073280, 77)) {
            b.create_ms = Some(1_798_042_001_200);
        }
        eng.prune_expired_buffs(1_798_042_002_000);
        assert_eq!(eng.active_concerto_buffs.len(), 1);
        // 过期后自动移除
        eng.prune_expired_buffs(1_798_042_003_000);
        assert!(eng.active_concerto_buffs.is_empty());
    }

    #[test]
    fn test_physical_player_receives_concerto_aura() {
        let mut eng = CombatEngine::new();
        eng.self_uuid = Some(6217073280);
        eng.self_attrs.insert(11010, 7500);
        eng.self_attrs.insert(11011, 7500);
        eng.self_attrs.insert(11012, 6500);
        eng.self_attrs.insert(11020, 300);
        eng.self_attrs.insert(11021, 300);
        eng.self_attrs.insert(11330, 5950);
        eng.self_attrs.insert(11332, 5507);
        eng.self_attrs.insert(11411, 772);
        eng.self_attrs.insert(11570, 45);
        eng.rebuild_self_snapshot();

        // 队友乐手挂给自己的 8% 协奏光环
        eng.active_concerto_buffs.insert(
            (6217073280, 101),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(98856010368),
                target_uuid: Some(6217073280),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        // 另一位无关队友身上的 2x 激扬，不应串台到自己的档位里
        eng.active_concerto_buffs.insert(
            (98856141440, 202),
            ActiveBuff {
                base_id: BUFF_CONCERTO_SPRAY,
                fire_uuid: Some(98856141440),
                target_uuid: Some(98856141440),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );

        let (sources, tier, aura) = eng.current_concerto_info();
        assert_eq!(sources.len(), 1);
        assert!((tier - 0.08).abs() < 1e-6, "不应被无关队友激扬串台: tier={tier}");
        assert!((aura - 600.0).abs() < 1e-6, "防盾应按力量 7500*8%=600 计算: aura={aura}");

        let rdps = compute_concerto_rdps_hit(10000.0, aura, &eng.self_snapshot, 285.7);
        // dA=600*0.6*1.0804=388.96, dM=272.27, M=5950*0.7+772+45+285.7=5267.7 -> ~516.87
        assert!((rdps - 516.9).abs() < 5.0, "物理受协奏增益异常: rdps={rdps}");
    }

    #[test]
    fn test_dynamic_k_calibration() {
        let mut eng = CombatEngine::new();
        // 0.60 校准样本
        eng.observe_k_sample(13094.0, 8404.0);
        eng.observe_k_sample(14459.0, 9222.0); // dm=1365, da=818 -> 0.5993
        eng.apply_k_selection();
        assert_eq!(eng.self_snapshot.k_coeff, 0.6);
        assert_eq!(eng.self_snapshot.k_source, "calibrated");

        // 异常换装大比值不应污染
        eng.observe_k_sample(14959.0, 9922.0); // 1.40
        eng.apply_k_selection();
        assert_eq!(eng.self_snapshot.k_coeff, 0.6);

        // 连续 0.725 投票应切到 0.725
        let mut eng2 = CombatEngine::new();
        eng2.observe_k_sample(7000.0, 5000.0);
        eng2.observe_k_sample(8000.0, 5725.0); // 0.725
        eng2.apply_k_selection();
        assert_eq!(eng2.self_snapshot.k_coeff, 0.725);
        assert_eq!(eng2.self_snapshot.k_source, "calibrated");

        // 手动覆盖
        eng2.set_k_override(Some(0.6));
        assert_eq!(eng2.self_snapshot.k_coeff, 0.6);
        assert_eq!(eng2.self_snapshot.k_source, "manual");
        eng2.set_k_override(None);
        assert_eq!(eng2.self_snapshot.k_coeff, 0.725);
        assert_eq!(eng2.self_snapshot.k_source, "calibrated");

        // 新职业未知转化系数（如 k = 0.85）自动自适应拟合
        let mut eng3 = CombatEngine::new();
        eng3.observe_k_sample(10000.0, 8000.0);
        eng3.observe_k_sample(11000.0, 8850.0); // dm=1000, da=850 -> 0.85
        eng3.apply_k_selection();
        assert!((eng3.self_snapshot.k_coeff - 0.85).abs() < 1e-6, "新职业 k 应自动校准为 0.85");
        assert_eq!(eng3.self_snapshot.k_source, "calibrated");
    }

    fn test_capture_path(name: &str) -> std::path::PathBuf {
        if let Ok(dir) = std::env::var("STAR_RDPS_CAPTURE_DIR") {
            return std::path::PathBuf::from(dir).join(name);
        }
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("probe")
            .join("captures")
            .join(name)
    }

    #[test]
    #[ignore = "requires local capture files"]
    fn test_replay_concerto_capture() {
        let path = test_capture_path("cap_20261224_015310.jsonl");
        if !path.exists() {
            return;
        }
        let mut eng = CombatEngine::new();
        let snap = eng
            .load_jsonl_replay(path.to_string_lossy().as_ref())
            .expect("回放应成功");
        // 纯玩家伤害 84 条（约 176.6 万），625 条治疗独立计入 total_heal，木桩实体不入玩家榜
        assert_eq!(snap.event_count, 84, "纯玩家伤害条数应为 84");
        assert!(
            snap.total_damage > 1_500_000.0 && snap.total_damage < 2_200_000.0,
            "纯玩家总伤异常: {}",
            snap.total_damage
        );
        assert!(snap.total_heal > 10_000_000.0, "总治疗异常: {}", snap.total_heal);
        assert_eq!(snap.players.len(), 1, "木桩不应进入玩家榜: {:?}", snap.players);
        assert!(!snap.targets.is_empty(), "应识别出至少 1 个受击目标");
        assert_eq!(snap.concerto.k_coeff, 0.6);
        assert_eq!(snap.concerto.k_source, "calibrated");
        assert!(
            snap.players[0].rdps_gain_given > 50_000.0,
            "协奏贡献异常: {:?}",
            snap.players[0]
        );
        let cov = &snap.concerto.coverage;
        assert!(cov.tier1_pct > 0.0, "协奏回放一档覆盖率应 > 0: {:?}", cov);
        assert!(
            cov.tier1_pct >= cov.tier2_pct && cov.tier2_pct >= cov.tier3_pct,
            "覆盖率应满足一档>=二档>=三档: {:?}",
            cov
        );
    }

    #[test]
    #[ignore = "requires local capture files"]
    fn test_replay_physical_capture() {
        let path = test_capture_path("cap_20261224_000717.jsonl");
        if !path.exists() {
            return;
        }
        let mut eng = CombatEngine::new();
        let snap = eng
            .load_jsonl_replay(path.to_string_lossy().as_ref())
            .expect("物理回放应成功");
        assert!(snap.event_count >= 50, "物理伤害事件偏少: {}", snap.event_count);
        assert!(snap.total_damage > 100_000.0, "物理总伤异常: {}", snap.total_damage);
        assert!(!snap.targets.is_empty(), "物理回放应识别出目标木桩");
        for p in &snap.players {
            let uid = p.uuid.parse::<u64>().unwrap_or(0);
            assert!(is_player_uuid(uid), "非玩家实体不应入榜: {:?}", p);
        }
    }

    #[test]
    #[ignore = "requires local capture files"]
    fn test_name_score_and_heal_separation() {
        let boss_path = test_capture_path("cap_20261224_023636.jsonl");
        if boss_path.exists() {
            let mut eng = CombatEngine::new();
            let snap = eng
                .load_jsonl_replay(boss_path.to_string_lossy().as_ref())
                .expect("防盾BOSS回放应成功");
            assert!(!snap.players.is_empty());
            let me = &snap.players[0];
            assert!(me.name.contains("点点星芒"), "应提取出真实昵称: {}", me.name);
            assert_eq!(me.job, "防盾", "应识别职业为防盾: {}", me.job);
            assert!(me.score > 10_000, "应提取出战力评分: {}", me.score);
        }

        let dun_path = test_capture_path("cap_20261224_030937.jsonl");
        if dun_path.exists() {
            let mut eng = CombatEngine::new();
            let snap = eng
                .load_jsonl_replay(dun_path.to_string_lossy().as_ref())
                .expect("副本回放应成功");
            assert!(
                snap.players.iter().all(|p| p.uuid != "6788743232"),
                "副本怪物不应进入玩家榜"
            );
            let me = snap.players.iter().find(|p| p.uuid == "6217073280").expect("应包含自己");
            assert!(me.total_heal > 50_000.0, "神盾骑士自回血应归入 total_heal: {}", me.total_heal);
            assert!(
                me.heal_skills.iter().any(|s| s.skill_id == "2206460"),
                "2206460 应归入治疗技能"
            );
        }
    }

    #[test]
    #[ignore = "requires local capture files"]
    fn test_timeline_and_skill_avg_damage() {
        let path = test_capture_path("cap_20261224_015310.jsonl");
        if !path.exists() {
            return;
        }
        let mut eng = CombatEngine::new();
        let snap = eng
            .load_jsonl_replay(path.to_string_lossy().as_ref())
            .expect("协奏回放应成功");
        assert!(!snap.timeline.is_empty(), "时间轴曲线不应为空");
        for pair in snap.timeline.windows(2) {
            assert!(pair[1].sec > pair[0].sec, "时间轴秒数应严格递增");
        }
        let top_player = &snap.players[0];
        assert!(!top_player.skills.is_empty(), "技能列表不应为空");
        for sk in &top_player.skills {
            assert!(sk.avg_damage > 0.0, "技能均伤应 > 0: {:?}", sk);
            assert!(
                (0.0..=1.0).contains(&sk.crit_rate),
                "技能暴击率应在 [0,1]: {:?}",
                sk
            );
        }
    }

    #[test]
    fn test_self_uuid_from_0x2e_not_hijacked_by_bystander() {
        use crate::pb::test_util::build_damage_delta;

        // 1) 从实机 0x2E 帧确认能权威提取 6217073280，且不会被预注入的路人劫持
        let dun_path = test_capture_path("cap_20261224_030937.jsonl");
        if dun_path.exists() {
            let mut eng = CombatEngine::new();
            let bystander: u64 = 98_856_010_368;
            // 先注入一个路人（仅治疗，hits == 0）
            eng.players.insert(
                bystander,
                PlayerStats {
                    total_heal: 5000.0,
                    hits: 0,
                    ..Default::default()
                },
            );
            let snap = eng
                .load_jsonl_replay(dun_path.to_string_lossy().as_ref())
                .expect("副本回放应成功");
            assert_eq!(eng.self_uuid, Some(6217073280));
            assert!(eng.self_uuid_confirmed);
            let me = snap
                .players
                .iter()
                .find(|p| p.uuid == "6217073280")
                .expect("应包含自己");
            assert!(me.is_self, "点点星芒应被标记为 is_self");
            assert!(me.name.contains("(我)"), "昵称应包含 (我): {}", me.name);
        }

        // 2) 构造「路人先触发治疗(hits == 0) + 无 panel_attack + 吃到单协奏光环」场景
        let me_uid: u64 = (94865u64 << 16) | 0x0280; // 6217073280
        let bard_uid: u64 = (1508423u64 << 16) | 0x0280; // 玩家 UUID
        let dummy_uid: u64 = (1008u64 << 16) | 0x0040; // 非玩家木桩 UUID

        let mut eng = CombatEngine::new();
        // 路人先触发治疗事件（f4 = 2），此时 self_uuid 不应被路人劫持
        let heal_pkt = build_damage_delta(bard_uid, 2, 12345, bard_uid, 230101);
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &heal_pkt);
        assert_eq!(eng.self_uuid, None, "路人治疗不应抢占 self_uuid");

        // 挂上单来源协奏光环（无 0x03 完整面板，panel_attack == 0）
        eng.active_concerto_buffs.insert(
            (me_uid, 9001),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(bard_uid),
                target_uuid: Some(me_uid),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        // 本机打出 10000 伤害
        let dmg_pkt = build_damage_delta(dummy_uid, 0, 10000, me_uid, 2413);
        eng.on_frame(2.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &dmg_pkt);
        let snap = eng.snapshot();
        let me = snap.players.iter().find(|p| p.uuid == me_uid.to_string()).expect("应有本机玩家");
        let bard_given = snap
            .players
            .iter()
            .find(|p| p.uuid == bard_uid.to_string())
            .map(|p| p.rdps_gain_given)
            .unwrap_or(0.0);
        assert_eq!(me.confidence, "est", "缺 panel_attack 时应标记为 est");
        assert!(me.rdps_gain_received > 0.0, "est 分支不应输出 +0 净贡献");
        assert!(me.rdps < me.total_damage, "吃 buff 后 rDPS 应低于 aDPS");
        assert!(
            (bard_given - me.rdps_gain_received).abs() < 1e-6,
            "本机吃队友协奏应归因给光环来源乐手: bard_given={bard_given}, me_recv={}",
            me.rdps_gain_received
        );

        // 3) 模拟另一名未装插件队友也挂了协奏光环并打出 10000 伤害：绝不在本地猜测拟合
        let teammate_uid: u64 = (1509999u64 << 16) | 0x0280;
        eng.active_concerto_buffs.insert(
            (teammate_uid, 9002),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(bard_uid),
                target_uuid: Some(teammate_uid),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        let tm_pkt = build_damage_delta(dummy_uid, 0, 10000, teammate_uid, 2413);
        eng.on_frame(3.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &tm_pkt);
        let snap2 = eng.snapshot();
        let tm = snap2
            .players
            .iter()
            .find(|p| p.uuid == teammate_uid.to_string())
            .expect("应有队友玩家");
        assert_eq!(tm.rdps_gain_received, 0.0, "未联机队友绝不在本地猜测拟合");
        assert_eq!(tm.rdps, tm.total_damage, "未联机队友 rDPS 应等于其自身总伤");
        assert!(!tm.is_synced, "未联机队友 is_synced 应为 false");
        assert_eq!(tm.confidence, "exact");
    }

    #[test]
    fn test_lucky_hit_f8_without_f9_counted() {
        use crate::pb::test_util::{push_bytes_field, push_varint_field};

        let me_uid: u64 = (71945u64 << 16) | 0x0280;
        let dummy_uid: u64 = (1008u64 << 16) | 0x0040;

        // 模拟木桩锁血时触发幸运一击：仅包含 f8=25000，无 f6、无 f9
        let mut d = Vec::new();
        push_varint_field(&mut d, 4, 0);
        push_varint_field(&mut d, 8, 25000);
        push_varint_field(&mut d, 11, me_uid);
        push_varint_field(&mut d, 12, 2413);
        let mut f7 = Vec::new();
        push_bytes_field(&mut f7, 2, &d);
        let mut entity = Vec::new();
        push_varint_field(&mut entity, 1, dummy_uid);
        push_bytes_field(&mut entity, 7, &f7);
        let mut top = Vec::new();
        push_bytes_field(&mut top, 1, &entity);

        let parsed = extract_damages(&top);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].damage, 25000, "应解出 f8 幸运一击伤害");

        let mut eng = CombatEngine::new();
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &top);
        let snap = eng.snapshot();
        assert_eq!(snap.event_count, 1, "幸运一击应计入事件数");
        assert!(
            (snap.total_damage - 25000.0).abs() < 1e-6,
            "幸运一击应完整计入总伤: {}",
            snap.total_damage
        );
    }

    #[test]
    fn test_observed_aura_from_teammate_bard_and_elem_matching() {
        // 1) 防盾自身力量 7500，队友 15000 智力乐手挂 8% 协奏光环，实测主属性额外跳变 +1200
        let mut eng = CombatEngine::new();
        eng.self_uuid = Some(6217073280);
        eng.self_uuid_confirmed = true;
        eng.self_attrs.insert(11010, 7500);
        eng.self_attrs.insert(11011, 7500);
        eng.self_attrs.insert(11330, 5950);
        eng.self_attrs.insert(11332, 5507);
        eng.self_attrs.insert(11500, 100);
        eng.self_attrs.insert(11510, 500); // 火
        eng.self_attrs.insert(11570, 200); // 光
        eng.rebuild_self_snapshot();

        // 按技能元素精确匹配，不把火+光混加
        assert!((eng.self_snapshot.elem_for_skill(Some(7)) - 300.0).abs() < 1e-6);
        assert!((eng.self_snapshot.elem_for_skill(Some(1)) - 600.0).abs() < 1e-6);
        assert!((eng.self_snapshot.elem_for_skill(None) - 100.0).abs() < 1e-6);

        eng.active_concerto_buffs.insert(
            (6217073280, 101),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(98856010368),
                target_uuid: Some(6217073280),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        // 服务端同步主属性跳变 7500 -> 8700 (11013 = 1200)
        eng.self_attrs.insert(11010, 8700);
        eng.self_attrs.insert(11013, 1200);
        eng.rebuild_self_snapshot();

        let (_, tier, aura) = eng.current_concerto_info();
        assert!((tier - 0.08).abs() < 1e-6);
        assert!(
            (aura - 1200.0).abs() < 1e-6,
            "应直接读取实测跳变 +1200，而非按防盾自身力量错算 600: aura={aura}"
        );

        // 光环消失后服务端只更新 11010=7500（不发 11013=0），11010-11011 应立即回到 0
        eng.self_attrs.insert(11010, 7500);
        eng.rebuild_self_snapshot();
        assert_eq!(eng.live_main_extra(), Some(0.0));
    }

    #[test]
    fn test_concerto_three_tier_coverage() {
        let mut eng = CombatEngine::new();
        eng.self_uuid = Some(6217073280);
        eng.self_uuid_confirmed = true;
        // 模拟 10s 战斗：0~4s 一档(8%)，4~7s 二档(16%)，7~9s 三档(32%)，9~10s 无光环
        eng.first_dmg_ts = Some(0.0);
        eng.last_dmg_ts = Some(10.0);
        eng.cov_last_ts = Some(0.0);
        eng.cov_last_tier = 0.08;

        eng.advance_coverage(4.0);
        eng.cov_last_tier = 0.16;

        eng.advance_coverage(7.0);
        eng.cov_last_tier = 0.32;

        eng.advance_coverage(9.0);
        eng.cov_last_tier = 0.0;

        eng.advance_coverage(10.0);

        let snap = eng.snapshot();
        let cov = &snap.concerto.coverage;
        assert!((cov.tier1_pct - 0.9).abs() < 1e-6, "一档应为 90%: {:?}", cov);
        assert!((cov.tier2_pct - 0.5).abs() < 1e-6, "二档应为 50%: {:?}", cov);
        assert!((cov.tier3_pct - 0.2).abs() < 1e-6, "三档应为 20%: {:?}", cov);
    }

    #[test]
    fn test_peek_has_damage_and_last_ts() {
        use crate::pb::test_util::build_damage_delta;

        let me_uid: u64 = (71945u64 << 16) | 0x0280;
        let dummy_uid: u64 = (1008u64 << 16) | 0x0040;
        let heal_pkt = build_damage_delta(me_uid, 2, 5000, me_uid, 2413);
        let dmg_pkt = build_damage_delta(dummy_uid, 0, 12000, me_uid, 2413);

        assert!(!CombatEngine::peek_has_damage(Some(MID_SYNC_NEAR_DELTA), &heal_pkt));
        assert!(CombatEngine::peek_has_damage(Some(MID_SYNC_NEAR_DELTA), &dmg_pkt));
        assert!(!CombatEngine::peek_has_damage(Some(MID_SYNC_SCENE), &dmg_pkt));

        let mut eng = CombatEngine::new();
        assert_eq!(eng.last_damage_ts(), None);
        eng.on_frame(10.5, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &dmg_pkt);
        assert_eq!(eng.last_damage_ts(), Some(10.5));
    }

    #[test]
    fn test_p2p_delta_generation_and_remote_merge() {
        use crate::pb::test_util::build_damage_delta;

        let dps_uid: u64 = (94865u64 << 16) | 0x0280;
        let bard_uid: u64 = (1508423u64 << 16) | 0x0280;
        let bystander_uid: u64 = (1508424u64 << 16) | 0x0280;
        let boss_uid: u64 = (20001u64 << 16) | 0x0040;

        let mut eng_dps = CombatEngine::new();
        eng_dps.self_uuid = Some(dps_uid);
        eng_dps.self_uuid_confirmed = true;
        eng_dps.active_concerto_buffs.insert(
            (dps_uid, 1),
            ActiveBuff {
                base_id: BUFF_CONCERTO_AURA,
                fire_uuid: Some(bard_uid),
                target_uuid: Some(dps_uid),
                layer: 1,
                create_ms: None,
                duration_ms: None,
            },
        );
        eng_dps.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &build_damage_delta(boss_uid, 0, 10000, dps_uid, 2413));
        let (sender_uuid, server_ms, conf, deltas) =
            eng_dps.take_outbound_rd_batch().expect("本机吃队友协奏应产出出站 rD 增量");
        assert_eq!(sender_uuid, dps_uid);
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].provider_uuid, bard_uid);
        assert_eq!(deltas[0].target_uuid, boss_uid);
        assert!(deltas[0].rd_gain > 0.0);
        assert!(eng_dps.take_outbound_rd_batch().is_none(), "drain 后应为空");

        let mut eng_bard = CombatEngine::new();
        eng_bard.self_uuid = Some(bard_uid);
        eng_bard.self_uuid_confirmed = true;
        eng_bard.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &build_damage_delta(boss_uid, 0, 10000, dps_uid, 2413));
        eng_bard.on_frame(1.5, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &build_damage_delta(boss_uid, 0, 8000, bystander_uid, 2413));

        let msg = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            session_nonce: 101,
            seq: 1,
            sender_uuid,
            server_ms,
            confidence: conf,
            deltas: deltas.clone(),
        };
        assert!(eng_bard.apply_remote_p2p_message(&msg, 1000));
        let snap = eng_bard.snapshot();
        let bard = snap.players.iter().find(|p| p.uuid == bard_uid.to_string()).unwrap();
        let dps = snap.players.iter().find(|p| p.uuid == dps_uid.to_string()).unwrap();
        let by = snap.players.iter().find(|p| p.uuid == bystander_uid.to_string()).unwrap();
        assert!((bard.rdps_gain_given - deltas[0].rd_gain).abs() < 1e-6);
        assert!((dps.rdps_gain_received - deltas[0].rd_gain).abs() < 1e-6);
        assert!(dps.is_synced);
        assert!(!by.is_synced);
        assert_eq!(by.rdps_gain_received, 0.0);
        assert_eq!(snap.p2p_sync.synced_players, 2);
        assert_eq!(snap.p2p_sync.total_players, 3);
    }

    #[test]
    fn test_p2p_security_guards() {
        use crate::pb::test_util::build_damage_delta;

        let bard_uid: u64 = (1508423u64 << 16) | 0x0280;
        let dps_uid: u64 = (94865u64 << 16) | 0x0280;
        let boss_uid: u64 = (20001u64 << 16) | 0x0040;

        let mut eng = CombatEngine::new();
        eng.self_uuid = Some(bard_uid);
        eng.self_uuid_confirmed = true;
        eng.fight_start_server_ms = Some(1_798_000_010_000);
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &build_damage_delta(boss_uid, 0, 10000, dps_uid, 2413));

        // 1) 过期 server_ms 丢弃
        let stale = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            session_nonce: 201,
            seq: 1,
            sender_uuid: dps_uid,
            server_ms: 1_798_000_001_000,
            confidence: "exact".to_string(),
            deltas: vec![RdDeltaItem { provider_uuid: bard_uid, target_uuid: boss_uid, rd_gain: 500.0 }],
        };
        assert!(!eng.apply_remote_p2p_message(&stale, 1000));

        // 2) 恶意虚报 999999 应被 0.38 * 10000 = 3800 物理上界裁剪
        let huge = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            session_nonce: 201,
            seq: 2,
            sender_uuid: dps_uid,
            server_ms: 1_798_000_012_000,
            confidence: "exact".to_string(),
            deltas: vec![RdDeltaItem { provider_uuid: bard_uid, target_uuid: boss_uid, rd_gain: 999_999.0 }],
        };
        assert!(eng.apply_remote_p2p_message(&huge, 1100));
        let snap = eng.snapshot();
        let bard = snap.players.iter().find(|p| p.uuid == bard_uid.to_string()).unwrap();
        assert!((bard.rdps_gain_given - 3800.0).abs() < 1e-6);

        // 3) 同会话重复 seq 去重拒绝
        assert!(!eng.apply_remote_p2p_message(&huge, 1200));

        // 4) reset() 保留场景与联机态
        eng.scene_guid = Some("967bd12d-0e88-4762-a352-6c27f5b7d2e5".to_string());
        eng.reset();
        assert_eq!(eng.scene_guid.as_deref(), Some("967bd12d-0e88-4762-a352-6c27f5b7d2e5"));
        assert!(eng.synced_peers.contains_key(&dps_uid));
    }

    #[test]
    fn test_p2p_reconnect_nonce_and_early_delta_buffer() {
        use crate::pb::test_util::build_damage_delta;

        let bard_uid: u64 = (1508423u64 << 16) | 0x0280;
        let dps_uid: u64 = (94865u64 << 16) | 0x0280;
        let boss_uid: u64 = (20001u64 << 16) | 0x0040;
        let now = crate::p2p::now_epoch_ms();

        let mut eng = CombatEngine::new();
        eng.self_uuid = Some(bard_uid);
        eng.self_uuid_confirmed = true;

        // 1) 先收到 P2P 增量（此时本机尚未抓到 dps_uid 的伤害包），应缓释而非丢弃
        let early = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            session_nonce: 111,
            seq: 5,
            sender_uuid: dps_uid,
            server_ms: 0,
            confidence: "exact".to_string(),
            deltas: vec![RdDeltaItem { provider_uuid: bard_uid, target_uuid: boss_uid, rd_gain: 600.0 }],
        };
        assert!(!eng.apply_remote_p2p_message(&early, now));

        // 2) 稍后本地伤害包到达，缓释增量应自动冲抵生效
        eng.on_frame(1.0, Some(SERVICE_SCENE), Some(MID_SYNC_NEAR_DELTA), &build_damage_delta(boss_uid, 0, 10000, dps_uid, 2413));
        let snap1 = eng.snapshot();
        let bard1 = snap1.players.iter().find(|p| p.uuid == bard_uid.to_string()).unwrap();
        assert!((bard1.rdps_gain_given - 600.0).abs() < 1e-6, "先到增量必须在伤害到达后被释放");

        // 3) 对方重连并更换 session_nonce 后，seq 重置为 1 仍应被正常接收
        let reconnected = P2pMessage {
            version: 1,
            kind: "rd_delta".to_string(),
            session_nonce: 222,
            seq: 1,
            sender_uuid: dps_uid,
            server_ms: 0,
            confidence: "exact".to_string(),
            deltas: vec![RdDeltaItem { provider_uuid: bard_uid, target_uuid: boss_uid, rd_gain: 400.0 }],
        };
        assert!(eng.apply_remote_p2p_message(&reconnected, now + 500));
        let snap2 = eng.snapshot();
        let bard2 = snap2.players.iter().find(|p| p.uuid == bard_uid.to_string()).unwrap();
        assert!((bard2.rdps_gain_given - 1000.0).abs() < 1e-6, "重连新 nonce 的 seq=1 应正常累加");
    }

    #[test]
    fn test_full_zproto_to_engine_pipeline() {
        use crate::pb::test_util::{build_damage_delta, push_bytes_field, push_varint_field};
        use crate::zproto::ZProtoDecoder;

        fn wrap_notify(svc: u64, mid: u32, body: &[u8]) -> Vec<u8> {
            let sz = (6 + 16 + body.len()) as u32;
            let mut out = Vec::with_capacity(sz as usize);
            out.extend_from_slice(&sz.to_be_bytes());
            out.extend_from_slice(&2u16.to_be_bytes()); // Notify
            out.extend_from_slice(&svc.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes());
            out.extend_from_slice(&mid.to_be_bytes());
            out.extend_from_slice(body);
            out
        }

        fn wrap_zstd_framedown(inner: &[u8]) -> Vec<u8> {
            let comp = zstd::stream::encode_all(inner, 1).expect("zstd 压缩应成功");
            let sz = (6 + 4 + comp.len()) as u32;
            let mut out = Vec::with_capacity(sz as usize);
            out.extend_from_slice(&sz.to_be_bytes());
            out.extend_from_slice(&0x8006u16.to_be_bytes()); // Zstd FrameDown
            out.extend_from_slice(&(inner.len() as u32).to_be_bytes());
            out.extend_from_slice(&comp);
            out
        }

        let guid = "abcdef01-2345-6789-abcd-ef0123456789";
        let mut f1_04 = Vec::new();
        push_varint_field(&mut f1_04, 1, 12000);
        push_bytes_field(&mut f1_04, 2, guid.as_bytes());
        let mut body_04 = Vec::new();
        push_bytes_field(&mut body_04, 1, &f1_04);

        let dps_uid: u64 = (94865u64 << 16) | 0x0280;
        let boss_uid: u64 = (20001u64 << 16) | 0x0040;
        let body_dmg = build_damage_delta(boss_uid, 0, 15000, dps_uid, 2413);

        let mut inner = wrap_notify(SERVICE_SCENE, MID_SYNC_SCENE_GUID, &body_04);
        inner.extend_from_slice(&wrap_notify(SERVICE_SCENE, MID_SYNC_NEAR_DELTA, &body_dmg));
        let wire = wrap_zstd_framedown(&inner);

        let mut dec = ZProtoDecoder::new();
        let frames = dec.feed(1.0, "1.1.1.1".to_string(), 20000, "2.2.2.2".to_string(), 50000, 1, &wire);
        assert_eq!(frames.len(), 2, "ZProto 应解压出 2 帧");

        let mut eng = CombatEngine::new();
        for fr in frames {
            eng.on_frame(fr.ts, fr.service_uuid, fr.method_id, &fr.body);
        }
        assert_eq!(eng.scene_guid.as_deref(), Some(guid));
        assert_eq!(eng.scene_id, Some(12000));
        assert_eq!(eng.event_count, 1);
        assert!((eng.snapshot().total_damage - 15000.0).abs() < 1e-6);
    }
}
