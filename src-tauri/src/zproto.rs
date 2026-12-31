// SPDX-License-Identifier: AGPL-3.0-only
//! BPSR TCP 流重组与 ZProto 二进制帧解析器（含 Zstd 解压、非游戏流熔断与空闲流淘汰）。

use std::collections::{BTreeMap, HashMap};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAX_PACKET_SIZE: usize = 4 * 1024 * 1024;
const RESYNC_TAIL_KEEP: usize = 14;
const NON_GAME_BLACKLIST_BYTES: usize = 32 * 1024;
const STREAM_IDLE_TIMEOUT_SEC: f64 = 120.0;
const MAX_STREAMS: usize = 512;

#[derive(Debug, Clone)]
pub struct ZProtoFrame {
    pub ts: f64,
    pub pkt_type: u16,
    pub service_uuid: Option<u64>,
    pub method_id: Option<u32>,
    pub body: Vec<u8>,
}

struct StreamState {
    next_seq: u32,
    pending: BTreeMap<u32, Vec<u8>>,
    gap_since_ts: Option<f64>,
    buf: Vec<u8>,
    last_ts: f64,
    valid_frames: u64,
    non_game_bytes: usize,
    blacklisted: bool,
}

pub struct ZProtoDecoder {
    streams: HashMap<(String, u16, String, u16), StreamState>,
    packet_counter: u64,
}

impl Default for ZProtoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ZProtoDecoder {
    pub fn new() -> Self {
        Self {
            streams: HashMap::new(),
            packet_counter: 0,
        }
    }

    fn prune_idle_streams(&mut self, now_ts: f64) {
        self.streams
            .retain(|_, st| now_ts - st.last_ts <= STREAM_IDLE_TIMEOUT_SEC);
        if self.streams.len() <= MAX_STREAMS {
            return;
        }
        let mut order: Vec<((String, u16, String, u16), bool, f64)> = self
            .streams
            .iter()
            .map(|(k, st)| (k.clone(), !st.blacklisted, st.last_ts))
            .collect();
        order.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
        });
        let remove_n = self.streams.len() - MAX_STREAMS;
        for (k, _, _) in order.into_iter().take(remove_n) {
            self.streams.remove(&k);
        }
    }

    pub fn feed(
        &mut self,
        ts: f64,
        src: String,
        sport: u16,
        dst: String,
        dport: u16,
        seq: u32,
        payload: &[u8],
    ) -> Vec<ZProtoFrame> {
        if payload.is_empty() {
            return Vec::new();
        }
        self.packet_counter = self.packet_counter.wrapping_add(1);
        if (self.packet_counter & 0xFF) == 0 || self.streams.len() > MAX_STREAMS {
            self.prune_idle_streams(ts);
        }

        let key = (src, sport, dst, dport);
        let st = self.streams.entry(key).or_insert_with(|| StreamState {
            next_seq: seq,
            pending: BTreeMap::new(),
            gap_since_ts: None,
            buf: Vec::new(),
            last_ts: ts,
            valid_frames: 0,
            non_game_bytes: 0,
            blacklisted: false,
        });
        st.last_ts = ts;

        // P1-05: 已被熔断的非游戏流直接 O(1) 丢弃，零内存与 CPU 损耗
        if st.blacklisted {
            return Vec::new();
        }

        let diff = seq.wrapping_sub(st.next_seq) as i32;
        if diff < 0 {
            let overlap = (-diff) as usize;
            if overlap >= payload.len() {
                return Vec::new();
            }
            st.buf.extend_from_slice(&payload[overlap..]);
            st.next_seq = st.next_seq.wrapping_add((payload.len() - overlap) as u32);
        } else if diff == 0 {
            st.buf.extend_from_slice(payload);
            st.next_seq = st.next_seq.wrapping_add(payload.len() as u32);
            st.gap_since_ts = None;
        } else {
            st.pending.entry(seq).or_insert_with(|| payload.to_vec());
            let gap_start = *st.gap_since_ts.get_or_insert(ts);
            if st.pending.len() <= 64 && (ts - gap_start) < 1.0 {
                return Vec::new();
            }
            let earliest = st
                .pending
                .keys()
                .copied()
                .min_by_key(|k| k.wrapping_sub(st.next_seq) as i32);
            if let Some(k) = earliest {
                if let Some(p) = st.pending.remove(&k) {
                    st.buf.extend_from_slice(&p);
                    st.next_seq = k.wrapping_add(p.len() as u32);
                }
            }
            st.gap_since_ts = if st.pending.is_empty() { None } else { Some(ts) };
        }

        loop {
            let next_key = st
                .pending
                .keys()
                .copied()
                .find(|k| (k.wrapping_sub(st.next_seq) as i32) <= 0);
            let Some(k) = next_key else { break };
            if let Some(p) = st.pending.remove(&k) {
                let pdiff = k.wrapping_sub(st.next_seq) as i32;
                let skip = if pdiff < 0 { (-pdiff) as usize } else { 0 };
                if skip < p.len() {
                    st.buf.extend_from_slice(&p[skip..]);
                    st.next_seq = st.next_seq.wrapping_add((p.len() - skip) as u32);
                }
            }
        }
        if st.pending.is_empty() {
            st.gap_since_ts = None;
        }

        let (out, discarded) = Self::drain(ts, &mut st.buf);
        if !out.is_empty() {
            st.valid_frames += out.len() as u64;
        }
        if discarded > 0 {
            st.non_game_bytes = st.non_game_bytes.saturating_add(discarded);
            if st.valid_frames == 0 && st.non_game_bytes >= NON_GAME_BLACKLIST_BYTES {
                st.blacklisted = true;
                st.buf.clear();
                st.buf.shrink_to_fit();
                st.pending.clear();
            }
        }
        out
    }

    fn find_resync(buf: &[u8]) -> Option<usize> {
        let svc_magic = [0x00, 0x00, 0x00, 0x00, 0x63, 0x33, 0x53, 0x42];
        let scan_end = buf.len().min(65_536);
        let slice = &buf[..scan_end];
        if let Some(pos) = slice.windows(8).skip(1).position(|w| w == svc_magic) {
            if pos + 1 >= 6 {
                return Some(pos + 1 - 6);
            }
        }
        let limit = slice.len().saturating_sub(14);
        for i in 1..limit {
            let sz = u32::from_be_bytes([slice[i], slice[i + 1], slice[i + 2], slice[i + 3]]) as usize;
            let raw_pt = u16::from_be_bytes([slice[i + 4], slice[i + 5]]);
            let pt = raw_pt & 0x7FFF;
            if !(10..=65536).contains(&sz) || pt != 6 {
                continue;
            }
            if raw_pt == 0x8006 {
                if slice[i + 6..i + 10] == ZSTD_MAGIC || slice[i + 10..i + 14] == ZSTD_MAGIC {
                    return Some(i);
                }
                continue;
            }
            let sub_sz = u32::from_be_bytes([slice[i + 10], slice[i + 11], slice[i + 12], slice[i + 13]]) as usize;
            if sub_sz >= 6 && sub_sz <= sz {
                return Some(i);
            }
        }
        None
    }

    fn drain(ts: f64, buf: &mut Vec<u8>) -> (Vec<ZProtoFrame>, usize) {
        let mut out = Vec::new();
        let mut discarded = 0usize;
        while buf.len() >= 6 {
            let sz = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            let raw_type = u16::from_be_bytes([buf[4], buf[5]]);
            let pkt_type = raw_type & 0x7FFF;
            if sz < 6 || sz > MAX_PACKET_SIZE || !matches!(pkt_type, 1..=8) {
                if let Some(off) = Self::find_resync(buf) {
                    buf.drain(..off);
                    discarded = discarded.saturating_add(off);
                    continue;
                }
                // P1-05: 找不到同步点时一次性丢弃并保留尾部 14B 跨段窗口，彻底消灭 O(N^2) buf.remove(0)
                let drop_len = buf.len().saturating_sub(RESYNC_TAIL_KEEP);
                if drop_len > 0 {
                    buf.drain(..drop_len);
                    discarded = discarded.saturating_add(drop_len);
                }
                break;
            }
            if buf.len() < sz {
                if sz > 262_144 {
                    if let Some(off) = Self::find_resync(buf) {
                        buf.drain(..off);
                        discarded = discarded.saturating_add(off);
                        continue;
                    }
                }
                break;
            }
            let raw: Vec<u8> = buf.drain(..sz).collect();
            let before = out.len();
            Self::parse_frame(ts, &raw, &mut out);
            if out.len() == before && !matches!(pkt_type, 1 | 3 | 4 | 5 | 7 | 8) {
                discarded = discarded.saturating_add(sz);
            }
        }
        (out, discarded)
    }

    fn maybe_decompress(data: &[u8], is_zstd: bool) -> Option<Vec<u8>> {
        if !is_zstd && !data.starts_with(&ZSTD_MAGIC) {
            return Some(data.to_vec());
        }
        let off = if data.starts_with(&ZSTD_MAGIC) {
            0
        } else {
            data.windows(4).take(20).position(|w| w == ZSTD_MAGIC)?
        };
        zstd::stream::decode_all(&data[off..]).ok()
    }

    fn parse_frame(ts: f64, raw: &[u8], out: &mut Vec<ZProtoFrame>) {
        if raw.len() < 6 {
            return;
        }
        let raw_type = u16::from_be_bytes([raw[4], raw[5]]);
        let pkt_type = raw_type & 0x7FFF;
        let is_zstd = (raw_type & 0x8000) != 0;
        let mut after = &raw[6..];
        let decomp_holder: Vec<u8>;

        match pkt_type {
            2 => {
                if is_zstd && (after.starts_with(&ZSTD_MAGIC) || after.len() < 16) {
                    if let Some(d) = Self::maybe_decompress(after, true) {
                        decomp_holder = d;
                        after = &decomp_holder;
                    } else {
                        return;
                    }
                }
                if after.len() < 16 {
                    return;
                }
                let Ok(svc_bytes) = after[0..8].try_into() else {
                    return;
                };
                let Ok(mid_bytes) = after[12..16].try_into() else {
                    return;
                };
                let svc = u64::from_be_bytes(svc_bytes);
                let mid = u32::from_be_bytes(mid_bytes);
                let body_raw = &after[16..];
                let body = Self::maybe_decompress(body_raw, is_zstd).unwrap_or_else(|| body_raw.to_vec());
                out.push(ZProtoFrame {
                    ts,
                    pkt_type,
                    service_uuid: Some(svc),
                    method_id: Some(mid),
                    body,
                });
            }
            6 => {
                if after.len() < 4 {
                    return;
                }
                let inner = if after.starts_with(&ZSTD_MAGIC) {
                    after
                } else {
                    &after[4..]
                };
                let Some(payload) = Self::maybe_decompress(inner, is_zstd) else {
                    return;
                };
                let mut off = 0usize;
                while off + 6 <= payload.len() {
                    let Ok(sz_bytes) = payload[off..off + 4].try_into() else {
                        break;
                    };
                    let sub_sz = u32::from_be_bytes(sz_bytes) as usize;
                    if sub_sz < 6 || sub_sz > payload.len().saturating_sub(off) {
                        break;
                    }
                    Self::parse_frame(ts, &payload[off..off + sub_sz], out);
                    off += sub_sz;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn test_non_game_stream_high_throughput() {
        let mut dec = ZProtoDecoder::new();
        let total_bytes = 4 * 1024 * 1024usize;
        let chunk = 1460usize;
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        let mut buf = vec![0u8; chunk];
        let mut seq = 1u32;
        let mut sent = 0usize;
        let t0 = Instant::now();
        while sent < total_bytes {
            for b in &mut buf {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (x >> 33) as u8;
            }
            let take = (total_bytes - sent).min(chunk);
            let frames = dec.feed(
                1.0,
                "10.0.0.1".to_string(),
                51234,
                "10.0.0.2".to_string(),
                8080,
                seq,
                &buf[..take],
            );
            assert!(frames.is_empty());
            seq = seq.wrapping_add(take as u32);
            sent += take;
        }
        let elapsed = t0.elapsed();
        let mbps = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(1e-6);
        println!("非游戏流 4MB 吞吐实测: {:?} ({mbps:.1} MB/s)", elapsed);
        assert!(elapsed.as_millis() < 500, "吞吐过慢: {elapsed:?}");
        let key = ("10.0.0.1".to_string(), 51234, "10.0.0.2".to_string(), 8080);
        let st = dec.streams.get(&key).expect("流记录应存在");
        assert!(st.blacklisted, "纯非游戏流应被熔断拉黑");
        assert!(st.buf.is_empty(), "拉黑后缓冲应清空");
    }

    #[test]
    fn test_stream_table_eviction() {
        let mut dec = ZProtoDecoder::new();
        let payload = [0xFFu8; 32];
        for i in 0..600u16 {
            let _ = dec.feed(
                i as f64,
                "10.0.0.1".to_string(),
                10000 + i,
                "10.0.0.2".to_string(),
                20000,
                1,
                &payload,
            );
        }
        assert!(
            dec.streams.len() <= MAX_STREAMS,
            "流表应限制在 <= {MAX_STREAMS}，实际={}",
            dec.streams.len()
        );
    }
}