//! BPSR TCP 流重组与 ZProto 二进制帧解析器（含 Zstd 解压）。

use std::collections::{BTreeMap, HashMap};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAX_PACKET_SIZE: usize = 4 * 1024 * 1024;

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
}

pub struct ZProtoDecoder {
    streams: HashMap<(String, u16, String, u16), StreamState>,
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
        }
    }

    pub fn debug_summary(&self) -> String {
        self.streams
            .iter()
            .filter(|(_, st)| st.buf.len() > 0 || !st.pending.is_empty())
            .map(|((s, sp, d, dp), st)| {
                format!("{s}:{sp}->{d}:{dp}(buf={},pending={})", st.buf.len(), st.pending.len())
            })
            .collect::<Vec<_>>()
            .join(", ")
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
        let key = (src.clone(), sport, dst.clone(), dport);
        let st = self.streams.entry(key).or_insert_with(|| StreamState {
            next_seq: seq,
            pending: BTreeMap::new(),
            gap_since_ts: None,
            buf: Vec::new(),
        });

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
            // 与 Python 对齐：缓存乱序段；超过 64 个或卡顿超过 1.0s 时跳到最早可用段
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

        let out = Self::drain(ts, &mut st.buf);
        out
    }

    fn find_resync(buf: &[u8]) -> Option<usize> {
        let svc_magic = [0x00, 0x00, 0x00, 0x00, 0x63, 0x33, 0x53, 0x42];
        if let Some(pos) = buf.windows(8).skip(1).take(4096).position(|w| w == svc_magic) {
            if pos + 1 >= 6 {
                return Some(pos + 1 - 6);
            }
        }
        let limit = buf.len().saturating_sub(14).min(4096);
        for i in 1..limit {
            let sz = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
            let raw_pt = u16::from_be_bytes([buf[i + 4], buf[i + 5]]);
            let pt = raw_pt & 0x7FFF;
            if !(10..=65536).contains(&sz) || pt != 6 {
                continue;
            }
            if raw_pt == 0x8006 {
                if buf[i + 6..i + 10] == ZSTD_MAGIC || buf[i + 10..i + 14] == ZSTD_MAGIC {
                    return Some(i);
                }
                continue;
            }
            let sub_sz = u32::from_be_bytes([buf[i + 10], buf[i + 11], buf[i + 12], buf[i + 13]]) as usize;
            if sub_sz >= 6 && sub_sz <= sz {
                return Some(i);
            }
        }
        None
    }

    fn drain(ts: f64, buf: &mut Vec<u8>) -> Vec<ZProtoFrame> {
        let mut out = Vec::new();
        while buf.len() >= 6 {
            let sz = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            let raw_type = u16::from_be_bytes([buf[4], buf[5]]);
            let pkt_type = raw_type & 0x7FFF;
            if sz < 6 || sz > MAX_PACKET_SIZE || !matches!(pkt_type, 1..=8) {
                if let Some(off) = Self::find_resync(buf) {
                    buf.drain(..off);
                    continue;
                }
                buf.remove(0);
                continue;
            }
            if buf.len() < sz {
                if sz > 262_144 {
                    if let Some(off) = Self::find_resync(buf) {
                        buf.drain(..off);
                        continue;
                    }
                }
                break;
            }
            let raw: Vec<u8> = buf.drain(..sz).collect();
            Self::parse_frame(ts, &raw, &mut out);
        }
        out
    }

    fn maybe_decompress(data: &[u8], is_zstd: bool) -> Option<Vec<u8>> {
        if !is_zstd && !data.starts_with(&ZSTD_MAGIC) {
            return Some(data.to_vec());
        }
        let off = if data.starts_with(&ZSTD_MAGIC) {
            0
        } else {
            data.windows(4)
                .take(20)
                .position(|w| w == ZSTD_MAGIC)?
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
                let svc = u64::from_be_bytes(after[0..8].try_into().unwrap());
                let mid = u32::from_be_bytes(after[12..16].try_into().unwrap());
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
                if is_zstd {
                    // 检查 Zstd 压缩长度
                }
                let Some(payload) = Self::maybe_decompress(inner, is_zstd) else {
                    return;
                };
                let mut off = 0usize;
                while off + 6 <= payload.len() {
                    let sub_sz = u32::from_be_bytes(payload[off..off + 4].try_into().unwrap()) as usize;
                    if sub_sz < 6 || off + sub_sz > payload.len() {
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
