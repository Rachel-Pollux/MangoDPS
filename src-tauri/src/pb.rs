// SPDX-License-Identifier: AGPL-3.0-only
//! 纯 Rust 无 Schema Protobuf Wire Format 解码器，提取实机已验证的 Attr / Damage / Buff / 昵称 事件。

#[derive(Debug, Clone)]
pub enum PbValue<'a> {
    Varint(u64),
    Fixed64(&'a [u8]),
    Bytes(&'a [u8]),
    Fixed32(&'a [u8]),
}

#[derive(Debug, Clone)]
pub struct AttrEvent {
    pub attr_id: u32,
    pub value: u64,
}

#[derive(Debug, Clone)]
pub struct RawDamageEvent {
    pub target_uuid: Option<u64>,
    pub dmg_type: u64,
    pub damage: u64,
    pub flag5: u64,
    pub attacker: u64,
    pub owner: Option<u64>,
    pub skill_id: u64,
    pub skill_lv: u64,
    pub elem: Option<u64>,
}

/// 根据实体 UUID 位掩码判断是否为玩家/人机队友实体（实测：玩家/AI=10，怪物/木桩=1，召唤体=520，且均 >= 0x1_0000）。
#[inline]
pub fn is_player_uuid(uuid: u64) -> bool {
    uuid >= 0x1_0000 && ((uuid >> 6) & 0x3FF) == 10
}

#[inline]
fn is_valid_entity_uuid(uuid: u64) -> bool {
    if uuid < 0x1_0000 {
        return false;
    }
    let t = (uuid >> 6) & 0x3FF;
    t == 10 || t == 1
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuffEventKind {
    Add,
    Change,
    Remove,
}

#[derive(Debug, Clone)]
pub struct RawBuffEvent {
    pub kind: BuffEventKind,
    pub entity_uuid: Option<u64>,
    pub buff_uuid: u64,
    pub base_id: u64,
    pub fire_uuid: Option<u64>,
    pub layer: Option<u64>,
    pub create_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub server_ms: Option<u64>,
}

pub fn read_varint(data: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while pos < data.len() {
        let b = data[pos];
        pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((val, pos));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

pub fn decode_fields(data: &[u8]) -> Option<Vec<(u32, PbValue<'_>)>> {
    if data.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < data.len() {
        let (tag, next) = read_varint(data, pos)?;
        pos = next;
        let fno = (tag >> 3) as u32;
        let wt = tag & 0x07;
        if fno == 0 {
            return None;
        }
        match wt {
            0 => {
                let (v, n2) = read_varint(data, pos)?;
                pos = n2;
                out.push((fno, PbValue::Varint(v)));
            }
            1 => {
                let end = pos.checked_add(8)?;
                if end > data.len() {
                    return None;
                }
                out.push((fno, PbValue::Fixed64(&data[pos..end])));
                pos = end;
            }
            2 => {
                let (len, n2) = read_varint(data, pos)?;
                let len = usize::try_from(len).ok()?;
                let end = n2.checked_add(len)?;
                if end > data.len() {
                    return None;
                }
                out.push((fno, PbValue::Bytes(&data[n2..end])));
                pos = end;
            }
            5 => {
                let end = pos.checked_add(4)?;
                if end > data.len() {
                    return None;
                }
                out.push((fno, PbValue::Fixed32(&data[pos..end])));
                pos = end;
            }
            _ => return None,
        }
    }
    Some(out)
}

pub fn extract_attrs(data: &[u8]) -> Vec<AttrEvent> {
    let mut out = Vec::new();
    fn walk(buf: &[u8], depth: usize, out: &mut Vec<AttrEvent>) {
        if depth > 8 {
            return;
        }
        let Some(fs) = decode_fields(buf) else { return };
        if fs.len() == 2 {
            if let ((1, PbValue::Varint(id)), (2, PbValue::Bytes(raw))) = (&fs[0], &fs[1]) {
                if (11000..=12999).contains(id) {
                    if raw.is_empty() {
                        out.push(AttrEvent {
                            attr_id: *id as u32,
                            value: 0,
                        });
                        return;
                    }
                    if let Some((v, end)) = read_varint(raw, 0) {
                        if end == raw.len() {
                            out.push(AttrEvent {
                                attr_id: *id as u32,
                                value: v,
                            });
                            return;
                        }
                    }
                }
            }
        }
        for (_, v) in fs {
            if let PbValue::Bytes(b) = v {
                if !b.is_empty() {
                    walk(b, depth + 1, out);
                }
            }
        }
    }
    walk(data, 0, &mut out);
    out
}

/// 尝试将 AttrId=1 的 RawData 解码为干净的非空 UTF-8 玩家/实体昵称。
fn decode_name_raw(raw: &[u8]) -> Option<String> {
    if raw.is_empty() || raw.len() > 64 {
        return None;
    }
    // 游戏常见格式：[len_varint][utf8_bytes] 或直接 utf8_bytes
    let candidate = if let Some((len, pos)) = read_varint(raw, 0) {
        if let Some(len_usize) = usize::try_from(len).ok().filter(|&l| l > 0) {
            if pos.checked_add(len_usize) == Some(raw.len()) {
                &raw[pos..]
            } else {
                raw
            }
        } else {
            raw
        }
    } else {
        raw
    };
    let s = std::str::from_utf8(candidate).ok()?.trim();
    if s.is_empty() || s.len() > 48 {
        return None;
    }
    if s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

/// 从实体同步或 Delta 包中提取 `(entity_uuid, name)`（来源：`AttrId = 1` 或 `AttrId = 473`）。
pub fn extract_entity_names(data: &[u8]) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    fn walk(buf: &[u8], depth: usize, cur_uid: Option<u64>, out: &mut Vec<(u64, String)>) {
        if depth > 8 {
            return;
        }
        let Some(fs) = decode_fields(buf) else { return };
        if fs.len() == 2 {
            if let ((1, PbValue::Varint(aid)), (2, PbValue::Bytes(raw))) = (&fs[0], &fs[1]) {
                if *aid == 1 || *aid == 473 {
                    if let (Some(uid), Some(name)) = (cur_uid, decode_name_raw(raw)) {
                        out.push((uid, name));
                        return;
                    }
                }
            }
        }
        let mut next_uid = cur_uid;
        for (fno, val) in &fs {
            if *fno == 1 {
                if let PbValue::Varint(v) = *val {
                    if is_valid_entity_uuid(v) {
                        next_uid = Some(v);
                        break;
                    }
                }
            }
        }
        for (_, v) in fs {
            if let PbValue::Bytes(b) = v {
                if !b.is_empty() {
                    walk(b, depth + 1, next_uid, out);
                }
            }
        }
    }
    walk(data, 0, None, &mut out);
    out
}

/// 从 `SyncToMeDeltaInfo (0x2E)` 提取本机玩家的权威 `entity_uuid`（实测路径：`1.1` 或 `1.1.1`）。
pub fn extract_me_uuid(data: &[u8]) -> Option<u64> {
    let top = decode_fields(data)?;
    for (fno, val) in top {
        if fno == 1 {
            if let PbValue::Bytes(f1) = val {
                let f1s = decode_fields(f1)?;
                for (sfn, sval) in f1s {
                    if sfn == 1 {
                        match sval {
                            PbValue::Varint(v) if is_player_uuid(v) => return Some(v),
                            PbValue::Bytes(f11) => {
                                if let Some(f11s) = decode_fields(f11) {
                                    for (tfn, tval) in f11s {
                                        if tfn == 1 {
                                            if let PbValue::Varint(v) = tval {
                                                if is_player_uuid(v) {
                                                    return Some(v);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    None
}

/// 从 `SyncContainerData(0x15)` 或角色信息包 `0x01` 中提取 `(entity_uuid, name)`。
/// 实测规则：`entity_uuid = (player_uid << 16) | 0x0280`。
pub fn extract_player_info_names(method_id: u32, data: &[u8]) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    if method_id == 0x15 {
        // 路径 1.2: f1 = player_uid, f5 = name
        if let Some(top) = decode_fields(data) {
            for (fno, val) in top {
                if fno == 1 {
                    if let PbValue::Bytes(f1) = val {
                        if let Some(f1s) = decode_fields(f1) {
                            for (sfn, sval) in f1s {
                                if sfn == 2 {
                                    if let PbValue::Bytes(node) = sval {
                                        if let Some(nfs) = decode_fields(node) {
                                            let mut puid = None;
                                            let mut name = None;
                                            for (nfn, nv) in nfs {
                                                match (nfn, nv) {
                                                    (1, PbValue::Varint(x)) if x > 0 && x < 1_000_000_000 => puid = Some(x),
                                                    (5, PbValue::Bytes(b)) => name = decode_name_raw(b),
                                                    _ => {}
                                                }
                                            }
                                            if let (Some(id), Some(nm)) = (puid, name) {
                                                out.push(((id << 16) | 0x0280, nm));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    } else if method_id == 0x01 {
        // 递归查找包含 f1=player_uid, f3=name, f6=level 的角色卡片节点
        fn walk(buf: &[u8], depth: usize, out: &mut Vec<(u64, String)>) {
            if depth > 6 {
                return;
            }
            let Some(fs) = decode_fields(buf) else { return };
            let mut f1_id = None;
            let mut f2_id = None;
            let mut f3_name = None;
            let mut f6_lv = None;
            for (fno, val) in &fs {
                match (fno, val) {
                    (1, PbValue::Varint(x)) => f1_id = Some(*x),
                    (2, PbValue::Varint(x)) => f2_id = Some(*x),
                    (3, PbValue::Bytes(b)) => f3_name = decode_name_raw(b),
                    (6, PbValue::Varint(x)) => f6_lv = Some(*x),
                    _ => {}
                }
            }
            if let (Some(id1), Some(id2), Some(nm), Some(lv)) = (f1_id, f2_id, f3_name, f6_lv) {
                if id1 == id2 && id1 > 0 && id1 < 1_000_000_000 && (1..=200).contains(&lv) {
                    out.push(((id1 << 16) | 0x0280, nm));
                    return;
                }
            }
            for (_, v) in fs {
                if let PbValue::Bytes(b) = v {
                    if !b.is_empty() {
                        walk(b, depth + 1, out);
                    }
                }
            }
        }
        walk(data, 0, &mut out);
    }
    out
}

/// 提取实体战力评分 `(entity_uuid, score)`（来源：`AttrId = 10030`）。
pub fn extract_entity_scores(data: &[u8]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    fn walk(buf: &[u8], depth: usize, cur_uid: Option<u64>, out: &mut Vec<(u64, u64)>) {
        if depth > 8 {
            return;
        }
        let Some(fs) = decode_fields(buf) else { return };
        if fs.len() == 2 {
            if let ((1, PbValue::Varint(10030)), (2, PbValue::Bytes(raw))) = (&fs[0], &fs[1]) {
                if let (Some(uid), Some((score, end))) = (cur_uid, read_varint(raw, 0)) {
                    if end == raw.len() && score > 0 && score < 10_000_000 {
                        out.push((uid, score));
                        return;
                    }
                }
            }
        }
        let mut next_uid = cur_uid;
        for (fno, val) in &fs {
            if *fno == 1 {
                if let PbValue::Varint(v) = *val {
                    if is_valid_entity_uuid(v) {
                        next_uid = Some(v);
                        break;
                    }
                }
            }
        }
        for (_, v) in fs {
            if let PbValue::Bytes(b) = v {
                if !b.is_empty() {
                    walk(b, depth + 1, next_uid, out);
                }
            }
        }
    }
    walk(data, 0, None, &mut out);
    out
}

pub fn extract_damages(data: &[u8]) -> Vec<RawDamageEvent> {
    let mut out = Vec::new();
    fn walk(
        buf: &[u8],
        depth: usize,
        p1: u32,
        p2: u32,
        cur_target: Option<u64>,
        out: &mut Vec<RawDamageEvent>,
    ) {
        if depth > 8 {
            return;
        }
        let Some(fs) = decode_fields(buf) else { return };
        let mut target = cur_target;
        // DeltaInfo 节点通常位于顶层 f1 (0x2d) 或 f1.f1 (0x2e)，其自身 f1 为受击目标 entity_uuid
        if depth == 1 || depth == 2 {
            for (fno, val) in &fs {
                if *fno == 1 {
                    if let PbValue::Varint(v) = *val {
                        if is_valid_entity_uuid(v) {
                            target = Some(v);
                            break;
                        }
                    }
                }
            }
        }
        if p1 == 7 && p2 == 2 {
            let mut dmg_type = 0u64;
            let mut dmg6 = None;
            let mut dmg8 = None;
            let mut dmg9 = None;
            let mut flag5 = 0u64;
            let mut attacker = None;
            let mut owner = None;
            let mut skill_id = None;
            let mut skill_lv = 0u64;
            let mut elem = None;
            for (fno, val) in &fs {
                if let PbValue::Varint(v) = *val {
                    match fno {
                        4 => dmg_type = v,
                        5 => flag5 = v,
                        6 => dmg6 = Some(v),
                        8 => dmg8 = Some(v),
                        9 => dmg9 = Some(v),
                        11 => attacker = Some(v),
                        12 => skill_id = Some(v),
                        13 => skill_lv = v,
                        18 => elem = Some(v),
                        21 => owner = Some(v),
                        _ => {}
                    }
                }
            }
            if let (Some(damage), Some(att), Some(sk)) = (dmg6.or(dmg8).or(dmg9), attacker, skill_id) {
                out.push(RawDamageEvent {
                    target_uuid: target,
                    dmg_type,
                    damage,
                    flag5,
                    attacker: att,
                    owner,
                    skill_id: sk,
                    skill_lv,
                    elem,
                });
                return;
            }
        }
        for (fno, v) in fs {
            if let PbValue::Bytes(b) = v {
                if !b.is_empty() {
                    walk(b, depth + 1, p2, fno, target, out);
                }
            }
        }
    }
    walk(data, 0, 0, 0, None, &mut out);
    out
}

pub fn extract_buffs(data: &[u8]) -> Vec<RawBuffEvent> {
    let mut out = Vec::new();
    fn walk(
        buf: &[u8],
        depth: usize,
        cur_entity: Option<u64>,
        outer_buff_uuid: Option<u64>,
        outer_server_ms: Option<u64>,
        out: &mut Vec<RawBuffEvent>,
    ) {
        if depth > 8 {
            return;
        }
        let Some(fs) = decode_fields(buf) else { return };

        let mut entity_uuid = cur_entity;
        if depth == 1 || depth == 2 {
            for (fno, v) in &fs {
                if *fno == 1 {
                    if let PbValue::Varint(id) = *v {
                        if is_valid_entity_uuid(id) {
                            entity_uuid = Some(id);
                            break;
                        }
                    }
                }
            }
        }

        // 外层 BuffEffect 事件上下文：f1=type, f2=buff_uuid, f4=event_server_ms, f5=logic_effect
        let mut f1_var = None;
        let mut f2_var = None;
        let mut f4_var = None;
        let mut f2_bytes = None;
        for (fno, v) in &fs {
            match (fno, v) {
                (1, PbValue::Varint(x)) => f1_var = Some(*x),
                (2, PbValue::Varint(x)) => f2_var = Some(*x),
                (4, PbValue::Varint(x)) => f4_var = Some(*x),
                (2, PbValue::Bytes(b)) => f2_bytes = Some(*b),
                _ => {}
            }
        }

        let eff_buff_uuid = if matches!(f4_var, Some(ms) if ms > 1_600_000_000_000) {
            f2_var.or(outer_buff_uuid)
        } else {
            outer_buff_uuid
        };
        let eff_server_ms = if matches!(f4_var, Some(ms) if ms > 1_600_000_000_000) {
            f4_var
        } else {
            outer_server_ms
        };

        // EffectType=18: BuffEffectAddBuff
        if let (Some(18), Some(raw)) = (f1_var, f2_bytes) {
            if let Some(bfs) = decode_fields(raw) {
                let mut buff_uuid = eff_buff_uuid.unwrap_or(0);
                let mut base_id = None;
                let mut fire_uuid = None;
                let mut layer = None;
                let mut create_ms = None;
                let mut duration_ms = None;
                for (fn2, v2) in bfs {
                    if let PbValue::Varint(x) = v2 {
                        match fn2 {
                            1 => buff_uuid = x,
                            2 => base_id = Some(x),
                            6 => create_ms = Some(x),
                            7 => fire_uuid = Some(x),
                            8 => layer = Some(x),
                            11 => duration_ms = Some(x),
                            _ => {}
                        }
                    }
                }
                if let Some(bid) = base_id {
                    out.push(RawBuffEvent {
                        kind: BuffEventKind::Add,
                        entity_uuid,
                        buff_uuid,
                        base_id: bid,
                        fire_uuid,
                        layer,
                        create_ms,
                        duration_ms,
                        server_ms: eff_server_ms.or(create_ms),
                    });
                    return;
                }
            }
        }

        // EffectType=19: BuffEffectBuffChange -> f2={f1=layer, f2=duration_ms, f3=create_ms}
        if let (Some(19), Some(raw)) = (f1_var, f2_bytes) {
            if let (Some(buid), Some(cfs)) = (eff_buff_uuid, decode_fields(raw)) {
                let mut layer = None;
                let mut duration_ms = None;
                let mut create_ms = None;
                for (fn2, v2) in cfs {
                    if let PbValue::Varint(x) = v2 {
                        match fn2 {
                            1 => layer = Some(x),
                            2 => duration_ms = Some(x),
                            3 => create_ms = Some(x),
                            _ => {}
                        }
                    }
                }
                if layer.is_some() || duration_ms.is_some() || create_ms.is_some() {
                    out.push(RawBuffEvent {
                        kind: BuffEventKind::Change,
                        entity_uuid,
                        buff_uuid: buid,
                        base_id: 0,
                        fire_uuid: None,
                        layer,
                        create_ms,
                        duration_ms,
                        server_ms: eff_server_ms.or(create_ms),
                    });
                    return;
                }
            }
        }

        // BuffEventRemove: f1=2, f2=buff_uuid (varint)。实机协议 Remove 不带 f4 时间戳，仅位于合法实体下且字段精简（<=3）
        if let (Some(2), Some(uid)) = (f1_var, f2_var) {
            if f2_bytes.is_none()
                && entity_uuid.is_some()
                && fs.len() <= 3
                && uid > 0
                && uid < 10_000_000
            {
                out.push(RawBuffEvent {
                    kind: BuffEventKind::Remove,
                    entity_uuid,
                    buff_uuid: uid,
                    base_id: 0,
                    fire_uuid: None,
                    layer: None,
                    create_ms: None,
                    duration_ms: None,
                    server_ms: eff_server_ms,
                });
                return;
            }
        }

        for (_, v) in fs {
            if let PbValue::Bytes(b) = v {
                if !b.is_empty() {
                    walk(b, depth + 1, entity_uuid, eff_buff_uuid, eff_server_ms, out);
                }
            }
        }
    }
    walk(data, 0, None, None, None, &mut out);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneContext {
    pub scene_id: Option<u64>,
    pub scene_guid: String,
}

#[inline]
pub fn is_valid_scene_guid(s: &str) -> bool {
    let len = s.len();
    (32..=48).contains(&len)
        && s.contains('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn try_decode_guid(raw: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    if is_valid_scene_guid(s) {
        Some(s.to_string())
    } else {
        None
    }
}

/// 提取副本/场景唯一实例 `scene_guid`（实测来源：0x63335342:0x03、0x63335342:0x04、0x04a84519:0x03）。
pub fn extract_scene_context(
    service_uuid: Option<u64>,
    method_id: u32,
    data: &[u8],
) -> Option<SceneContext> {
    let top = decode_fields(data)?;
    match (service_uuid, method_id) {
        (Some(0x6333_5342), 0x03) => {
            for (fno, val) in top {
                if fno == 1 {
                    if let PbValue::Bytes(f1) = val {
                        if let Some(inner) = decode_fields(f1) {
                            for (ifn, iv) in inner {
                                if ifn == 7 {
                                    if let PbValue::Bytes(raw) = iv {
                                        if let Some(scene_guid) = try_decode_guid(raw) {
                                            return Some(SceneContext {
                                                scene_id: None,
                                                scene_guid,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        (Some(0x6333_5342), 0x04) => {
            for (fno, val) in top {
                if fno == 1 {
                    if let PbValue::Bytes(f1) = val {
                        if let Some(inner) = decode_fields(f1) {
                            let mut scene_id = None;
                            let mut scene_guid = None;
                            for (ifn, iv) in inner {
                                match (ifn, iv) {
                                    (1, PbValue::Varint(x)) => scene_id = Some(x),
                                    (2, PbValue::Bytes(raw)) => scene_guid = try_decode_guid(raw),
                                    _ => {}
                                }
                            }
                            if let Some(guid) = scene_guid {
                                return Some(SceneContext {
                                    scene_id,
                                    scene_guid: guid,
                                });
                            }
                        }
                    }
                }
            }
        }
        (Some(0x04A8_4519), 0x03) => {
            for (fno, val) in top {
                if fno == 1 {
                    if let PbValue::Bytes(f1) = val {
                        if let Some(inner) = decode_fields(f1) {
                            for (ifn, iv) in inner {
                                if ifn == 7 || ifn == 5 {
                                    if let PbValue::Bytes(sub) = iv {
                                        if let Some(sfields) = decode_fields(sub) {
                                            let target_fno = if ifn == 7 { 3 } else { 7 };
                                            for (sfn, sv) in sfields {
                                                if sfn == target_fno {
                                                    if let PbValue::Bytes(raw) = sv {
                                                        if let Some(scene_guid) =
                                                            try_decode_guid(raw)
                                                        {
                                                            return Some(SceneContext {
                                                                scene_id: None,
                                                                scene_guid,
                                                            });
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    None
}

/// 扫描附近玩家实体的 `entity_uuid`（去重），便于开打前提前发现尚未出手的同场队友。
pub fn extract_near_player_uuids(data: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    fn walk(buf: &[u8], depth: usize, out: &mut Vec<u64>) {
        if depth > 4 || out.len() >= 64 {
            return;
        }
        let Some(fs) = decode_fields(buf) else {
            return;
        };
        for (fno, val) in fs {
            match val {
                PbValue::Varint(v) if fno == 1 && v > 0x10000 && is_player_uuid(v) => {
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
                PbValue::Bytes(b) if b.len() > 2 => walk(b, depth + 1, out),
                _ => {}
            }
        }
    }
    walk(data, 0, &mut out);
    out
}

#[cfg(test)]
pub(crate) mod test_util {
    pub fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7F) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    pub fn push_varint_field(out: &mut Vec<u8>, fno: u32, v: u64) {
        encode_varint(((fno as u64) << 3) | 0, out);
        encode_varint(v, out);
    }

    pub fn push_bytes_field(out: &mut Vec<u8>, fno: u32, data: &[u8]) {
        encode_varint(((fno as u64) << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    pub fn build_damage_delta(target: u64, dmg_type: u64, dmg: u64, attacker: u64, skill_id: u64) -> Vec<u8> {
        let mut d = Vec::new();
        push_varint_field(&mut d, 4, dmg_type);
        push_varint_field(&mut d, 6, dmg);
        push_varint_field(&mut d, 11, attacker);
        push_varint_field(&mut d, 12, skill_id);
        let mut f7 = Vec::new();
        push_bytes_field(&mut f7, 2, &d);
        let mut ent = Vec::new();
        push_varint_field(&mut ent, 1, target);
        push_bytes_field(&mut ent, 7, &f7);
        let mut top = Vec::new();
        push_bytes_field(&mut top, 1, &ent);
        top
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::{encode_varint, push_bytes_field, push_varint_field};
    use super::*;

    #[test]
    fn test_malformed_protobuf_no_panic() {
        // 1) len = u64::MAX（旧代码在 release 下会 n2 + len 溢出回绕 panic）
        let mut huge_len = Vec::new();
        encode_varint((1u64 << 3) | 2, &mut huge_len);
        encode_varint(u64::MAX, &mut huge_len);
        huge_len.extend_from_slice(b"abc");
        assert!(decode_fields(&huge_len).is_none());
        assert!(extract_attrs(&huge_len).is_empty());
        assert!(extract_damages(&huge_len).is_empty());
        assert!(extract_buffs(&huge_len).is_empty());
        assert!(extract_entity_names(&huge_len).is_empty());

        // 2) len = u64::MAX - 1
        let mut huge_len2 = Vec::new();
        encode_varint((1u64 << 3) | 2, &mut huge_len2);
        encode_varint(u64::MAX - 1, &mut huge_len2);
        assert!(decode_fields(&huge_len2).is_none());

        // 3) 截断 fixed32 / fixed64 / 超长 varint
        assert!(decode_fields(&[0x09, 0x01, 0x02]).is_none());
        assert!(decode_fields(&[0x0D, 0x01]).is_none());
        assert!(decode_fields(&[0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]).is_none());

        // 4) UUID 下界启发式一致性
        assert!(!is_player_uuid(640));
        assert!(!is_valid_entity_uuid(64));
        assert!(is_player_uuid((94865u64 << 16) | 0x0280));
        assert!(is_valid_entity_uuid((1008u64 << 16) | 0x0040));
    }

    #[test]
    fn test_extract_scene_context_0x03_and_0x04() {
        let guid = "967bd12d-0e88-4762-a352-6c27f5b7d2e5";

        let mut f1_03 = Vec::new();
        push_bytes_field(&mut f1_03, 7, guid.as_bytes());
        let mut p03 = Vec::new();
        push_bytes_field(&mut p03, 1, &f1_03);
        let ctx03 = extract_scene_context(Some(0x6333_5342), 0x03, &p03).expect("应解出 0x03 guid");
        assert_eq!(ctx03.scene_guid, guid);
        assert_eq!(ctx03.scene_id, None);

        let mut f1_04 = Vec::new();
        push_varint_field(&mut f1_04, 1, 10);
        push_bytes_field(&mut f1_04, 2, guid.as_bytes());
        let mut p04 = Vec::new();
        push_bytes_field(&mut p04, 1, &f1_04);
        let ctx04 = extract_scene_context(Some(0x6333_5342), 0x04, &p04).expect("应解出 0x04 guid");
        assert_eq!(ctx04.scene_guid, guid);
        assert_eq!(ctx04.scene_id, Some(10));

        let mut f7_rt = Vec::new();
        push_bytes_field(&mut f7_rt, 3, guid.as_bytes());
        let mut f1_rt = Vec::new();
        push_bytes_field(&mut f1_rt, 7, &f7_rt);
        let mut prt = Vec::new();
        push_bytes_field(&mut prt, 1, &f1_rt);
        let ctx_rt = extract_scene_context(Some(0x04A8_4519), 0x03, &prt).expect("应解出路由包 guid");
        assert_eq!(ctx_rt.scene_guid, guid);
    }

    #[test]
    #[ignore = "requires local capture files"]
    fn test_extract_scene_context_from_real_capture_if_present() {
        let path = std::path::Path::new(r"D:\xhgm\probe\captures\cap_20261224_032429.jsonl");
        if !path.exists() {
            return;
        }
        use base64::Engine;
        let text = std::fs::read_to_string(path).expect("读取实机样本");
        let mut dec = crate::zproto::ZProtoDecoder::new();
        let mut got_03 = None;
        let mut got_04 = None;
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let ts = v["ts"].as_f64().unwrap_or(0.0);
            let src = v["src"].as_str().unwrap_or("");
            let dst = v["dst"].as_str().unwrap_or("");
            let sport = v["sport"].as_u64().unwrap_or(0) as u16;
            let dport = v["dport"].as_u64().unwrap_or(0) as u16;
            let seq = v["seq"].as_u64().unwrap_or(0) as u32;
            let Some(b64) = v["b64"].as_str() else { continue };
            let Ok(payload) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                continue;
            };
            for fr in dec.feed(ts, src.to_string(), sport, dst.to_string(), dport, seq, &payload) {
                if let Some(mid) = fr.method_id {
                    if let Some(ctx) = extract_scene_context(fr.service_uuid, mid, &fr.body) {
                        if fr.service_uuid == Some(0x6333_5342) && mid == 0x03 {
                            got_03 = Some(ctx);
                        } else if fr.service_uuid == Some(0x6333_5342) && mid == 0x04 {
                            got_04 = Some(ctx);
                        }
                    }
                }
            }
        }
        assert_eq!(
            got_03.as_ref().map(|c| c.scene_guid.as_str()),
            Some("967bd12d-0e88-4762-a352-6c27f5b7d2e5")
        );
        assert_eq!(got_04.as_ref().and_then(|c| c.scene_id), Some(10));
        assert_eq!(
            got_04.as_ref().map(|c| c.scene_guid.as_str()),
            Some("967bd12d-0e88-4762-a352-6c27f5b7d2e5")
        );
    }

    #[test]
    fn test_extract_buffs_rejects_fake_entity_and_orphan_remove() {
        let real_player: u64 = 6_217_073_280; // (uuid >> 6) & 0x3FF == 10
        let fake_id: u64 = 55_341; // > 1000 但非合法实体 UUID
        let server_ms: u64 = 1_798_042_000_000;

        // 1) depth=1 为合法玩家，depth=2 含干扰 f1=55341，内部为 Add(f1=18)
        let mut add_body = Vec::new();
        push_varint_field(&mut add_body, 1, 77);
        push_varint_field(&mut add_body, 2, 2_207_252);
        push_varint_field(&mut add_body, 6, server_ms);
        push_varint_field(&mut add_body, 7, real_player);
        push_varint_field(&mut add_body, 8, 1);
        push_varint_field(&mut add_body, 11, 1500);

        let mut add_ev = Vec::new();
        push_varint_field(&mut add_ev, 1, 18);
        push_bytes_field(&mut add_ev, 2, &add_body);

        let mut d2_noise = Vec::new();
        push_varint_field(&mut d2_noise, 1, fake_id);
        push_bytes_field(&mut d2_noise, 5, &add_ev);

        let mut d1_wrap = Vec::new();
        push_varint_field(&mut d1_wrap, 1, real_player);
        push_bytes_field(&mut d1_wrap, 2, &d2_noise);

        let mut root_add = Vec::new();
        push_bytes_field(&mut root_add, 1, &d1_wrap);

        let added = extract_buffs(&root_add);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].kind, BuffEventKind::Add);
        assert_eq!(
            added[0].entity_uuid,
            Some(real_player),
            "干扰整数 55341 不得覆写合法实体 UUID"
        );
        assert_eq!(added[0].base_id, 2_207_252);

        // 2) 孤立伪造 Remove（无 entity_uuid）必须被忽略
        let mut orphan_rm = Vec::new();
        push_varint_field(&mut orphan_rm, 1, 2);
        push_varint_field(&mut orphan_rm, 2, 77);
        assert!(
            extract_buffs(&orphan_rm).is_empty(),
            "无上下文的孤立 Remove 不得被接受"
        );

        // 3) 真实协议形态 Remove（合法 entity_uuid 下不带 f4 时间戳，仅有 f1=2, f2=77）必须正确提取
        let mut no_ts_inner = Vec::new();
        push_varint_field(&mut no_ts_inner, 1, 2);
        push_varint_field(&mut no_ts_inner, 2, 77);
        let mut no_ts_d1 = Vec::new();
        push_varint_field(&mut no_ts_d1, 1, real_player);
        push_bytes_field(&mut no_ts_d1, 2, &no_ts_inner);
        let mut no_ts_root = Vec::new();
        push_bytes_field(&mut no_ts_root, 1, &no_ts_d1);
        let rm_no_ts = extract_buffs(&no_ts_root);
        assert_eq!(rm_no_ts.len(), 1, "挂在合法实体下无 f4 的真实 Remove 必须被提取");
        assert_eq!(rm_no_ts[0].kind, BuffEventKind::Remove);
        assert_eq!(rm_no_ts[0].entity_uuid, Some(real_player));
        assert_eq!(rm_no_ts[0].buff_uuid, 77);
        assert_eq!(rm_no_ts[0].server_ms, None);

        // 4) 带外层 server_ms 的 Remove 同样应正确提取
        let mut valid_rm_ev = Vec::new();
        push_varint_field(&mut valid_rm_ev, 1, 2);
        push_varint_field(&mut valid_rm_ev, 2, 77);
        push_varint_field(&mut valid_rm_ev, 4, server_ms);
        let mut valid_rm_d1 = Vec::new();
        push_varint_field(&mut valid_rm_d1, 1, real_player);
        push_bytes_field(&mut valid_rm_d1, 2, &valid_rm_ev);
        let mut valid_rm_root = Vec::new();
        push_bytes_field(&mut valid_rm_root, 1, &valid_rm_d1);

        let removed = extract_buffs(&valid_rm_root);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].kind, BuffEventKind::Remove);
        assert_eq!(removed[0].entity_uuid, Some(real_player));
        assert_eq!(removed[0].buff_uuid, 77);
        assert_eq!(removed[0].server_ms, Some(server_ms));

        // 5) 实机抓包 cap_20261224_015310.jsonl 的真实 20 字节 Remove 帧回归验证
        let real_rm_frame: [u8; 20] = [
            0x0a, 0x12, 0x08, 0xc0, 0x80, 0xc0, 0x05, 0x12, 0x00, 0x1a, 0x00, 0x52, 0x07, 0x12,
            0x05, 0x08, 0x02, 0x10, 0xd9, 0x01,
        ];
        let real_removed = extract_buffs(&real_rm_frame);
        assert_eq!(real_removed.len(), 1);
        assert_eq!(real_removed[0].kind, BuffEventKind::Remove);
        assert_eq!(real_removed[0].entity_uuid, Some(11_534_400));
        assert_eq!(real_removed[0].buff_uuid, 217);
        assert_eq!(real_removed[0].server_ms, None);
    }
}
