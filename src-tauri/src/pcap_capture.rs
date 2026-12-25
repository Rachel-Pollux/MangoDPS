//! 零 Npcap SDK 依赖的实时抓包模块（通过 libloading 动态加载 wpcap.dll）。

use libloading::{Library, Symbol};
use serde::Serialize;
use std::ffi::{CStr, CString};
use std::net::Ipv4Addr;
use std::os::raw::{c_char, c_int, c_long, c_uchar, c_uint, c_ushort, c_void};
use std::path::Path;
use std::ptr;

const PCAP_ERRBUF_SIZE: usize = 256;
const AF_INET: u16 = 2;

const DLT_NULL: i32 = 0;
const DLT_EN10MB: i32 = 1;
const DLT_RAW: i32 = 12;
const DLT_LINUX_SLL: i32 = 113;

#[repr(C)]
struct SockAddr {
    sa_family: c_ushort,
    sa_data: [c_char; 14],
}

#[repr(C)]
struct SockAddrIn {
    sin_family: c_ushort,
    sin_port: c_ushort,
    sin_addr: [c_uchar; 4],
    sin_zero: [c_char; 8],
}

#[repr(C)]
struct PcapAddr {
    next: *mut PcapAddr,
    addr: *mut SockAddr,
    netmask: *mut SockAddr,
    broadaddr: *mut SockAddr,
    dstaddr: *mut SockAddr,
}

#[repr(C)]
struct PcapIf {
    next: *mut PcapIf,
    name: *mut c_char,
    description: *mut c_char,
    addresses: *mut PcapAddr,
    flags: c_uint,
}

#[repr(C)]
struct TimeVal {
    tv_sec: c_long,
    tv_usec: c_long,
}

#[repr(C)]
pub struct PcapPkthdr {
    ts: TimeVal,
    pub caplen: c_uint,
    pub len: c_uint,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetInterface {
    pub index: usize,
    pub name: String,
    pub description: String,
    pub ipv4: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TcpSegment {
    pub ts: f64,
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
    pub seq: u32,
    pub payload: Vec<u8>,
}

fn load_wpcap() -> Result<Library, String> {
    let packet_dll = r"C:\Windows\System32\Npcap\Packet.dll";
    let npcap_dll = r"C:\Windows\System32\Npcap\wpcap.dll";
    unsafe {
        if Path::new(packet_dll).exists() {
            if let Ok(pkt_lib) = Library::new(packet_dll) {
                std::mem::forget(pkt_lib);
            }
        }
        if Path::new(npcap_dll).exists() {
            Library::new(npcap_dll).map_err(|e| format!("加载 wpcap.dll 失败: {e}"))
        } else {
            Library::new("wpcap.dll").map_err(|e| format!("加载 wpcap.dll 失败: {e}"))
        }
    }
}

pub fn list_interfaces() -> Result<Vec<NetInterface>, String> {
    let lib = load_wpcap()?;
    unsafe {
        let findall: Symbol<unsafe extern "C" fn(*mut *mut PcapIf, *mut c_char) -> c_int> = lib
            .get(b"pcap_findalldevs")
            .map_err(|e| format!("缺少 pcap_findalldevs: {e}"))?;
        let freeall: Symbol<unsafe extern "C" fn(*mut PcapIf)> = lib
            .get(b"pcap_freealldevs")
            .map_err(|e| format!("缺少 pcap_freealldevs: {e}"))?;

        let mut alldevs: *mut PcapIf = ptr::null_mut();
        let mut errbuf = [0 as c_char; PCAP_ERRBUF_SIZE];
        if findall(&mut alldevs, errbuf.as_mut_ptr()) != 0 {
            let msg = CStr::from_ptr(errbuf.as_ptr()).to_string_lossy().to_string();
            return Err(format!("pcap_findalldevs 失败: {msg}"));
        }

        let mut out = Vec::new();
        let mut cur = alldevs;
        let mut idx = 0;
        while !cur.is_null() {
            let dev = &*cur;
            let name = if dev.name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(dev.name).to_string_lossy().to_string()
            };
            let description = if dev.description.is_null() {
                String::new()
            } else {
                CStr::from_ptr(dev.description).to_string_lossy().to_string()
            };
            let mut ipv4 = Vec::new();
            let mut a = dev.addresses;
            while !a.is_null() {
                let addr = &*a;
                if !addr.addr.is_null() && (*addr.addr).sa_family == AF_INET {
                    let sin = &*(addr.addr as *const SockAddrIn);
                    ipv4.push(Ipv4Addr::from(sin.sin_addr).to_string());
                }
                a = addr.next;
            }
            out.push(NetInterface {
                index: idx,
                name,
                description,
                ipv4,
            });
            idx += 1;
            cur = dev.next;
        }
        freeall(alldevs);
        Ok(out)
    }
}

pub fn list_candidate_interfaces() -> Result<Vec<NetInterface>, String> {
    let list = list_interfaces()?;
    if list.is_empty() {
        return Err("未检测到任何 Npcap 网卡".to_string());
    }
    let mut valid: Vec<NetInterface> = list
        .iter()
        .filter(|d| {
            d.ipv4
                .iter()
                .any(|ip| !ip.starts_with("127.") && !ip.starts_with("169.254."))
        })
        .cloned()
        .collect();
    if valid.is_empty() {
        valid = list
            .into_iter()
            .filter(|d| !d.name.to_lowercase().contains("loopback"))
            .collect();
    }
    valid.sort_by_key(|d| {
        let low = d.description.to_lowercase();
        if d.ipv4.iter().any(|ip| ip == "198.18.0.1") {
            0usize
        } else if low.contains("wi-fi") || low.contains("wireless") || low.contains("ethernet") || low.contains("realtek") || low.contains("intel") {
            1usize
        } else {
            2usize
        }
    });
    Ok(valid)
}

pub fn pick_interface(hint: Option<&str>) -> Result<NetInterface, String> {
    let list = list_interfaces()?;
    if list.is_empty() {
        return Err("未检测到任何 Npcap 网卡".to_string());
    }
    if let Some(h) = hint {
        let low = h.to_lowercase();
        if let Some(found) = list.iter().find(|d| {
            d.name.to_lowercase().contains(&low)
                || d.description.to_lowercase().contains(&low)
                || d.ipv4.iter().any(|ip| ip == h)
        }) {
            return Ok(found.clone());
        }
    }
    if let Some(tun) = list.iter().find(|d| d.ipv4.iter().any(|ip| ip == "198.18.0.1")) {
        return Ok(tun.clone());
    }
    if let Some(normal) = list
        .iter()
        .find(|d| d.ipv4.iter().any(|ip| !ip.starts_with("127.") && !ip.starts_with("169.254.")))
    {
        return Ok(normal.clone());
    }
    Ok(list[0].clone())
}

pub fn parse_ipv4_tcp(raw: &[u8], dlt: i32, ts: f64) -> Option<TcpSegment> {
    let off = match dlt {
        DLT_EN10MB => {
            if raw.len() < 14 {
                return None;
            }
            let mut eth_type = u16::from_be_bytes([raw[12], raw[13]]);
            let mut o = 14usize;
            if eth_type == 0x8100 && raw.len() >= 18 {
                eth_type = u16::from_be_bytes([raw[16], raw[17]]);
                o = 18;
            }
            if eth_type != 0x0800 {
                return None;
            }
            o
        }
        DLT_RAW => 0,
        DLT_NULL => {
            if raw.len() < 4 {
                return None;
            }
            let fam = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            if fam != 2 && fam != 0x0200_0000 {
                return None;
            }
            4
        }
        DLT_LINUX_SLL => {
            if raw.len() < 16 {
                return None;
            }
            let proto = u16::from_be_bytes([raw[14], raw[15]]);
            if proto != 0x0800 {
                return None;
            }
            16
        }
        _ => {
            if !raw.is_empty() && (raw[0] >> 4) == 4 {
                0
            } else if raw.len() > 14 && (raw[14] >> 4) == 4 {
                14
            } else {
                return None;
            }
        }
    };

    if raw.len() < off + 20 {
        return None;
    }
    if (raw[off] >> 4) != 4 {
        return None;
    }
    let ihl = ((raw[off] & 0x0F) as usize) * 4;
    if ihl < 20 || raw.len() < off + ihl + 20 {
        return None;
    }
    if raw[off + 9] != 6 {
        return None;
    }
    let total_len = u16::from_be_bytes([raw[off + 2], raw[off + 3]]) as usize;
    let ip_end = if total_len >= ihl {
        (off + total_len).min(raw.len())
    } else {
        raw.len()
    };
    let src = Ipv4Addr::new(raw[off + 12], raw[off + 13], raw[off + 14], raw[off + 15]).to_string();
    let dst = Ipv4Addr::new(raw[off + 16], raw[off + 17], raw[off + 18], raw[off + 19]).to_string();

    let t = off + ihl;
    let sport = u16::from_be_bytes([raw[t], raw[t + 1]]);
    let dport = u16::from_be_bytes([raw[t + 2], raw[t + 3]]);
    if sport == 443 || dport == 443 {
        return None;
    }
    let seq = u32::from_be_bytes([raw[t + 4], raw[t + 5], raw[t + 6], raw[t + 7]]);
    let tcp_hdr_len = ((raw[t + 12] >> 4) as usize) * 4;
    if tcp_hdr_len < 20 || t + tcp_hdr_len > ip_end {
        return None;
    }
    let payload = raw[t + tcp_hdr_len..ip_end].to_vec();
    if payload.is_empty() {
        return None;
    }
    Some(TcpSegment {
        ts,
        src,
        sport,
        dst,
        dport,
        seq,
        payload,
    })
}

pub fn run_capture_loop<F>(
    dev_name: &str,
    stop_flag: &std::sync::atomic::AtomicBool,
    mut on_segment: F,
) -> Result<(), String>
where
    F: FnMut(TcpSegment),
{
    let lib = load_wpcap()?;
    unsafe {
        let open_live: Symbol<
            unsafe extern "C" fn(*const c_char, c_int, c_int, c_int, *mut c_char) -> *mut c_void,
        > = lib
            .get(b"pcap_open_live")
            .map_err(|e| format!("缺少 pcap_open_live: {e}"))?;
        let close_fn: Symbol<unsafe extern "C" fn(*mut c_void)> = lib
            .get(b"pcap_close")
            .map_err(|e| format!("缺少 pcap_close: {e}"))?;
        let datalink_fn: Symbol<unsafe extern "C" fn(*mut c_void) -> c_int> = lib
            .get(b"pcap_datalink")
            .map_err(|e| format!("缺少 pcap_datalink: {e}"))?;
        let next_ex: Symbol<
            unsafe extern "C" fn(*mut c_void, *mut *mut PcapPkthdr, *mut *const c_uchar) -> c_int,
        > = lib
            .get(b"pcap_next_ex")
            .map_err(|e| format!("缺少 pcap_next_ex: {e}"))?;

        let cname = CString::new(dev_name).map_err(|e| e.to_string())?;
        let mut errbuf = [0 as c_char; PCAP_ERRBUF_SIZE];
        let handle = open_live(cname.as_ptr(), 65535, 1, 50, errbuf.as_mut_ptr());
        if handle.is_null() {
            let msg = CStr::from_ptr(errbuf.as_ptr()).to_string_lossy().to_string();
            return Err(format!("打开网卡失败: {msg}"));
        }
        if let Ok(setbuff) = lib.get::<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>(b"pcap_setbuff") {
            let _ = setbuff(handle, 16 * 1024 * 1024);
        }
        let dlt = datalink_fn(handle);

        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let mut hdr: *mut PcapPkthdr = ptr::null_mut();
            let mut data: *const c_uchar = ptr::null();
            let rc = next_ex(handle, &mut hdr, &mut data);
            if rc == 1 && !hdr.is_null() && !data.is_null() {
                let caplen = (*hdr).caplen as usize;
                let ts = (*hdr).ts.tv_sec as f64 + (*hdr).ts.tv_usec as f64 / 1e6;
                let slice = std::slice::from_raw_parts(data, caplen);
                if let Some(seg) = parse_ipv4_tcp(slice, dlt, ts) {
                    on_segment(seg);
                }
            } else if rc < 0 {
                break;
            }
        }
        close_fn(handle);
    }
    Ok(())
}
