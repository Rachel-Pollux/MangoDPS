// SPDX-License-Identifier: AGPL-3.0-only
pub mod overlay;
pub mod p2p;
pub mod pb;
pub mod pcap_capture;
pub mod rdps;
pub mod skills;
pub mod zproto;

use overlay::{spawn_overlay_controller, OverlayControllerHandle, OverlayStatePayload};
use pcap_capture::{list_candidate_interfaces, pick_interface, run_capture_loop, NetInterface};
use rdps::{
    AttrItem, CombatEngine, CombatSnapshot, DummyMode, MID_PLAYER_INFO, SERVICE_PLAYER_INFO,
    SERVICE_SCENE, SERVICE_SCENE_ROUTE,
};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindowBuilder};
use zproto::ZProtoDecoder;

const MAX_HISTORY_LEN: usize = 20;

#[derive(Debug, Clone, Serialize)]
pub struct ReplayFileItem {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EncounterSummary {
    pub id: u64,
    pub label: String,
    pub source_mode: String,
    pub combat_time_sec: f64,
    pub total_damage: f64,
    pub event_count: u64,
    pub saved_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureStatusPayload {
    pub capturing: bool,
    pub scanning_count: usize,
    pub locked_iface: Option<String>,
    pub tcp_packets: u64,
    pub game_frames: u64,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct CaptureStatusHandles {
    pub capturing: Arc<AtomicBool>,
    pub scanning_count: Arc<AtomicUsize>,
    pub locked_iface_name: Arc<Mutex<Option<String>>>,
    pub tcp_packets: Arc<AtomicU64>,
    pub game_frames: Arc<AtomicU64>,
    pub capture_error: Arc<Mutex<Option<String>>>,
}

impl CaptureStatusHandles {
    pub fn snapshot(&self) -> CaptureStatusPayload {
        CaptureStatusPayload {
            capturing: self.capturing.load(Ordering::Relaxed),
            scanning_count: self.scanning_count.load(Ordering::Relaxed),
            locked_iface: self.locked_iface_name.lock().ok().and_then(|g| g.clone()),
            tcp_packets: self.tcp_packets.load(Ordering::Relaxed),
            game_frames: self.game_frames.load(Ordering::Relaxed),
            error: self.capture_error.lock().ok().and_then(|g| g.clone()),
        }
    }

    pub fn emit(&self, app: &AppHandle) {
        let _ = app.emit("capture_status", self.snapshot());
    }
}

pub struct EncounterRecord {
    summary: EncounterSummary,
    snapshot: CombatSnapshot,
}

pub struct AppState {
    pub engine: Arc<Mutex<CombatEngine>>,
    pub stop_flag: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    pub session_id: Arc<AtomicU64>,
    pub status: CaptureStatusHandles,
    pub auto_reset_sec: Arc<AtomicU64>,
    pub active_workers: Arc<AtomicUsize>,
    pub locked_iface: Arc<AtomicI32>,
    pub history: Arc<Mutex<Vec<EncounterRecord>>>,
    pub next_history_id: Arc<AtomicU64>,
    pub click_through: Arc<AtomicBool>,
    pub pinned: Arc<AtomicBool>,
    pub game_focused: Arc<AtomicBool>,
    pub p2p_enabled: Arc<AtomicBool>,
    pub p2p_stop: Arc<AtomicBool>,
    pub overlay_handle: Arc<Mutex<Option<OverlayControllerHandle>>>,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn archive_snapshot_arc(
    history: &Arc<Mutex<Vec<EncounterRecord>>>,
    next_history_id: &Arc<AtomicU64>,
    snapshot: CombatSnapshot,
    label: String,
) {
    if snapshot.event_count == 0 {
        return;
    }
    let id = next_history_id.fetch_add(1, Ordering::Relaxed);
    let summary = EncounterSummary {
        id,
        label,
        source_mode: snapshot.source_mode.clone(),
        combat_time_sec: snapshot.combat_time_sec,
        total_damage: snapshot.total_damage,
        event_count: snapshot.event_count,
        saved_at_ms: now_epoch_ms(),
    };
    if let Ok(mut list) = history.lock() {
        list.insert(0, EncounterRecord { summary, snapshot });
        if list.len() > MAX_HISTORY_LEN {
            list.truncate(MAX_HISTORY_LEN);
        }
    }
}

fn archive_snapshot(state: &State<'_, AppState>, snapshot: CombatSnapshot, label: String) {
    archive_snapshot_arc(&state.history, &state.next_history_id, snapshot, label);
}

fn friendly_capture_error(dev_desc: &str, err: &str) -> String {
    if err.contains("wpcap.dll") {
        "未检测到 Npcap，请先安装 npcap.com（勾选 WinPcap 兼容模式）；若已安装请尝试右键以管理员身份运行".to_string()
    } else {
        format!("{dev_desc}: {err}")
    }
}

fn start_capture_inner(
    app: AppHandle,
    state: &AppState,
    iface_hint: Option<String>,
) -> Result<String, String> {
    // P1-03: 先解析并校验目标网卡，成功后再停止旧会话，避免切网卡失败导致 capturing 卡死在 true
    let targets: Vec<NetInterface> = match iface_hint.as_deref().map(str::trim) {
        Some(h) if !h.is_empty() && !h.eq_ignore_ascii_case("auto") => {
            vec![pick_interface(Some(h))?]
        }
        _ => list_candidate_interfaces()?,
    };
    if targets.is_empty() {
        return Err("未找到可用的抓包网卡".to_string());
    }

    // 为本次监听创建独立会话 ID 与停止标志，彻底隔离旧会话线程，防止切网卡竞态双倍计伤
    if let Ok(mut guard) = state.stop_flag.lock() {
        if let Some(old) = guard.take() {
            old.store(true, Ordering::SeqCst);
        }
    }
    let my_session_id = state.session_id.fetch_add(1, Ordering::SeqCst) + 1;
    let my_stop = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = state.stop_flag.lock() {
        *guard = Some(my_stop.clone());
    }

    let scan_n = targets.len();
    let status = &state.status;
    status.capturing.store(true, Ordering::Relaxed);
    status.scanning_count.store(scan_n, Ordering::Relaxed);
    state.active_workers.store(scan_n, Ordering::Relaxed);
    state.locked_iface.store(-1, Ordering::Relaxed);
    status.tcp_packets.store(0, Ordering::Relaxed);
    status.game_frames.store(0, Ordering::Relaxed);
    if let Ok(mut g) = status.locked_iface_name.lock() {
        *g = None;
    }
    if let Ok(mut g) = status.capture_error.lock() {
        *g = None;
    }
    if let Ok(mut eng) = state.engine.lock() {
        eng.source_mode = "live".to_string();
        let snap = eng.snapshot();
        let _ = app.emit("dps_update", snap);
    }

    status.emit(&app);

    let msg = if scan_n == 1 {
        format!("已启动监听: {}", targets[0].description)
    } else {
        format!("自动探测 {scan_n} 张网卡...")
    };

    for dev in targets {
        let my_idx = dev.index as i32;
        let dev_name = dev.name.clone();
        let dev_desc = dev.description.clone();

        let app_c = app.clone();
        let stop_shared = my_stop.clone();
        let session_id = state.session_id.clone();
        let status_c = state.status.clone();
        let active_workers = state.active_workers.clone();
        let locked_iface = state.locked_iface.clone();
        let engine = state.engine.clone();
        let auto_reset_sec = state.auto_reset_sec.clone();
        let history = state.history.clone();
        let next_history_id = state.next_history_id.clone();

        thread::spawn(move || {
            let mut decoder = ZProtoDecoder::new();
            let mut last_dps_emit = Instant::now();
            let mut last_status_emit = Instant::now();
            let local_stop = AtomicBool::new(false);

            let res = run_capture_loop(&dev_name, &stop_shared, |seg| {
                if session_id.load(Ordering::Relaxed) != my_session_id {
                    local_stop.store(true, Ordering::Relaxed);
                    return;
                }
                let locked = locked_iface.load(Ordering::Relaxed);
                if locked >= 0 && locked != my_idx {
                    local_stop.store(true, Ordering::Relaxed);
                    return;
                }
                if local_stop.load(Ordering::Relaxed) {
                    return;
                }

                status_c.tcp_packets.fetch_add(1, Ordering::Relaxed);

                let frames = decoder.feed(
                    seg.ts,
                    seg.src,
                    seg.sport,
                    seg.dst,
                    seg.dport,
                    seg.seq,
                    &seg.payload,
                );

                let mut saw_game = false;
                for fr in &frames {
                    if fr.service_uuid == Some(SERVICE_SCENE) {
                        saw_game = true;
                        break;
                    }
                }

                if saw_game {
                    if locked_iface
                        .compare_exchange(-1, my_idx, Ordering::SeqCst, Ordering::Relaxed)
                        .is_ok()
                    {
                        if let Ok(mut g) = status_c.locked_iface_name.lock() {
                            *g = Some(dev_desc.clone());
                        }
                        status_c.emit(&app_c);
                        last_status_emit = Instant::now();
                    }
                }

                if locked_iface.load(Ordering::Relaxed) == my_idx && !frames.is_empty() {
                    let mut n_game = 0u64;
                    let mut to_archive: Option<(CombatSnapshot, String)> = None;
                    let reset_gap = auto_reset_sec.load(Ordering::Relaxed);
                    if let Ok(mut eng) = engine.lock() {
                        for fr in frames {
                            let is_scene = fr.service_uuid == Some(SERVICE_SCENE);
                            let is_info = fr.service_uuid == Some(SERVICE_PLAYER_INFO)
                                && fr.method_id == Some(MID_PLAYER_INFO);
                            let is_route = fr.service_uuid == Some(SERVICE_SCENE_ROUTE)
                                && fr.method_id == Some(0x03);
                            if is_scene {
                                n_game += 1;
                                if reset_gap > 0
                                    && !eng.is_dummy_frozen()
                                    && eng.event_count > 0
                                    && CombatEngine::peek_has_damage(fr.method_id, &fr.body)
                                {
                                    if let Some(last_ts) = eng.last_damage_ts() {
                                        if fr.ts - last_ts >= reset_gap as f64 {
                                            let prev = eng.snapshot();
                                            let label = prev
                                                .targets
                                                .first()
                                                .map(|t| format!("自动归档 · {}", t.name))
                                                .unwrap_or_else(|| "自动归档战斗".to_string());
                                            to_archive = Some((prev, label));
                                            eng.reset();
                                        }
                                    }
                                }
                            }
                            if is_scene || is_info || is_route {
                                let was_frozen = eng.is_dummy_frozen();
                                eng.on_frame(fr.ts, fr.service_uuid, fr.method_id, &fr.body);
                                if !was_frozen && eng.is_dummy_frozen() {
                                    let frozen_snap = eng.snapshot();
                                    let label = format!(
                                        "3分钟打桩 · {}",
                                        frozen_snap
                                            .locked_dummy_name
                                            .as_deref()
                                            .unwrap_or("协会木桩")
                                    );
                                    to_archive = Some((frozen_snap.clone(), label));
                                    let _ = app_c.emit("dps_update", frozen_snap);
                                    last_dps_emit = Instant::now();
                                }
                            }
                        }
                        if n_game > 0 {
                            status_c.game_frames.fetch_add(n_game, Ordering::Relaxed);
                        }
                        if last_dps_emit.elapsed() >= Duration::from_millis(120) {
                            let snap = eng.snapshot();
                            let _ = app_c.emit("dps_update", snap);
                            last_dps_emit = Instant::now();
                        }
                    }
                    if let Some((snap, label)) = to_archive {
                        archive_snapshot_arc(&history, &next_history_id, snap, label);
                    }
                }

                if last_status_emit.elapsed() >= Duration::from_millis(500) {
                    let cur_locked = locked_iface.load(Ordering::Relaxed);
                    if cur_locked == -1 || cur_locked == my_idx {
                        status_c.emit(&app_c);
                        last_status_emit = Instant::now();
                    }
                }
            });

            if session_id.load(Ordering::Relaxed) != my_session_id {
                return;
            }
            if let Err(err) = res {
                if let Ok(mut g) = status_c.capture_error.lock() {
                    if g.is_none() {
                        *g = Some(friendly_capture_error(&dev_desc, &err));
                    }
                }
            }

            let left = active_workers.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
            if left == 0 && session_id.load(Ordering::Relaxed) == my_session_id {
                status_c.capturing.store(false, Ordering::Relaxed);
            }
            status_c.emit(&app_c);
        });
    }

    Ok(msg)
}

#[tauri::command]
async fn list_interfaces() -> Result<Vec<NetInterface>, String> {
    tauri::async_runtime::spawn_blocking(pcap_capture::list_interfaces)
        .await
        .map_err(|e| format!("枚举网卡任务失败: {e}"))?
}

#[tauri::command]
fn get_capture_status(state: State<'_, AppState>) -> Result<CaptureStatusPayload, String> {
    Ok(state.status.snapshot())
}

#[tauri::command]
async fn start_capture(
    app: AppHandle,
    iface_hint: Option<String>,
) -> Result<String, String> {
    let app_clone = app.clone();
    let app_for_state = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_state.state::<AppState>();
        start_capture_inner(app_clone, &st, iface_hint)
    })
    .await
    .map_err(|e| format!("启动监听任务失败: {e}"))?
}

#[tauri::command]
fn stop_capture(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if let Ok(mut guard) = state.stop_flag.lock() {
        if let Some(old) = guard.take() {
            old.store(true, Ordering::SeqCst);
        }
    }
    state.session_id.fetch_add(1, Ordering::SeqCst);
    state.status.capturing.store(false, Ordering::Relaxed);
    state.status.emit(&app);
    Ok(())
}

#[tauri::command]
fn get_auto_reset_sec(state: State<'_, AppState>) -> Result<u64, String> {
    Ok(state.auto_reset_sec.load(Ordering::Relaxed))
}

#[tauri::command]
fn set_auto_reset_sec(state: State<'_, AppState>, sec: u64) -> Result<u64, String> {
    let clamped = sec.min(300);
    state.auto_reset_sec.store(clamped, Ordering::Relaxed);
    Ok(clamped)
}

#[tauri::command]
fn get_p2p_enabled(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.p2p_enabled.load(Ordering::Relaxed))
}

#[tauri::command]
fn set_p2p_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<bool, String> {
    state.p2p_enabled.store(enabled, Ordering::Relaxed);
    if let Ok(eng) = state.engine.lock() {
        let _ = app.emit("dps_update", eng.snapshot());
    }
    Ok(enabled)
}

#[tauri::command]
fn get_overlay_state(state: State<'_, AppState>) -> Result<OverlayStatePayload, String> {
    Ok(OverlayStatePayload {
        click_through: state.click_through.load(Ordering::Relaxed),
        game_focused: state.game_focused.load(Ordering::Relaxed),
        pinned: state.pinned.load(Ordering::Relaxed),
    })
}

#[tauri::command]
fn set_click_through(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<OverlayStatePayload, String> {
    Ok(overlay::apply_click_through(
        &app,
        &state.click_through,
        &state.game_focused,
        &state.pinned,
        enabled,
    ))
}

#[tauri::command]
fn set_overlay_pin(
    app: AppHandle,
    state: State<'_, AppState>,
    pinned: bool,
) -> Result<OverlayStatePayload, String> {
    state.pinned.store(pinned, Ordering::Relaxed);
    let payload = OverlayStatePayload {
        click_through: state.click_through.load(Ordering::Relaxed),
        game_focused: state.game_focused.load(Ordering::Relaxed),
        pinned,
    };
    let _ = app.emit("overlay_state", payload.clone());
    Ok(payload)
}

#[tauri::command]
async fn load_replay(state: State<'_, AppState>, path: String) -> Result<CombatSnapshot, String> {
    // P2-02 & P2-03: 在后台线程用独立临时 CombatEngine 解析回放，绝不阻塞主线程或污染实时战斗/P2P 房间
    let path_c = path.clone();
    let snap = tauri::async_runtime::spawn_blocking(move || {
        let mut tmp_eng = CombatEngine::new();
        tmp_eng.load_jsonl_replay(&path_c)
    })
    .await
    .map_err(|e| format!("加载回放任务失败: {e}"))??;
    let label = Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("回放记录")
        .to_string();
    archive_snapshot(&state, snap.clone(), label);
    Ok(snap)
}

#[tauri::command]
fn get_combat_snapshot(state: State<'_, AppState>) -> Result<CombatSnapshot, String> {
    let eng = state.engine.lock().map_err(|_| "锁冲突".to_string())?;
    Ok(eng.snapshot())
}

#[tauri::command]
fn get_live_attributes(state: State<'_, AppState>) -> Result<Vec<AttrItem>, String> {
    let eng = state.engine.lock().map_err(|_| "锁冲突".to_string())?;
    Ok(eng.live_attributes())
}

#[tauri::command]
fn end_combat(state: State<'_, AppState>) -> Result<CombatSnapshot, String> {
    let (prev_snap, next_snap) = {
        let mut eng = state.engine.lock().map_err(|_| "锁冲突".to_string())?;
        let prev = eng.snapshot();
        eng.reset();
        let next = eng.snapshot();
        (prev, next)
    };
    if prev_snap.event_count > 0 && !prev_snap.dummy_frozen {
        let label = prev_snap
            .targets
            .first()
            .map(|t| format!("实时 · {}", t.name))
            .unwrap_or_else(|| "实时战斗".to_string());
        archive_snapshot(&state, prev_snap, label);
    }
    Ok(next_snap)
}

#[tauri::command]
fn set_k_override(state: State<'_, AppState>, k: Option<f64>) -> Result<CombatSnapshot, String> {
    let mut eng = state.engine.lock().map_err(|_| "锁冲突".to_string())?;
    eng.set_k_override(k);
    Ok(eng.snapshot())
}

#[tauri::command]
fn set_dummy_mode(
    mode: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<CombatSnapshot, String> {
    let next_mode = DummyMode::from_str_code(&mode);
    let (prev_snap, next_snap) = {
        let mut eng = state.engine.lock().map_err(|_| "锁冲突".to_string())?;
        let changed = eng.dummy_mode() != next_mode;
        let prev = if changed { Some(eng.snapshot()) } else { None };
        if changed {
            eng.reset();
            eng.set_dummy_mode(next_mode);
        }
        (prev, eng.snapshot())
    };
    if let Some(prev) = prev_snap {
        if prev.event_count > 0 && !prev.dummy_frozen {
            let label = prev
                .targets
                .first()
                .map(|t| format!("实时 · {}", t.name))
                .unwrap_or_else(|| "实时战斗".to_string());
            archive_snapshot(&state, prev, label);
        }
    }
    let _ = app.emit("dps_update", &next_snap);
    Ok(next_snap)
}

#[tauri::command]
async fn list_replay_files(dir: Option<String>) -> Result<Vec<ReplayFileItem>, String> {
    tauri::async_runtime::spawn_blocking(move || list_replay_files_sync(dir))
        .await
        .map_err(|e| format!("读取回放目录任务失败: {e}"))?
}

fn list_replay_files_sync(dir: Option<String>) -> Result<Vec<ReplayFileItem>, String> {
    let mut candidates: Vec<String> = match dir {
        Some(d) if !d.trim().is_empty() => vec![d],
        _ => {
            let mut list = Vec::new();
            if let Ok(exe) = std::env::current_exe() {
                if let Some(parent) = exe.parent() {
                    list.push(parent.join("captures").to_string_lossy().to_string());
                }
            }
            list.push("./captures".to_string());
            list
        }
    };
    candidates.retain(|p| !p.trim().is_empty());

    let target_dir = candidates.into_iter().find(|p| Path::new(p).is_dir());

    let Some(dir_path) = target_dir else {
        return Ok(Vec::new());
    };

    let mut items = Vec::new();
    let entries = fs::read_dir(&dir_path).map_err(|e| format!("读取回放目录失败: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_jsonl = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("jsonl"))
            .unwrap_or(false);
        if !is_jsonl {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown.jsonl")
            .to_string();
        let full_path = path.to_string_lossy().to_string();
        items.push(ReplayFileItem {
            name,
            path: full_path,
            size_bytes: meta.len(),
            modified_ms,
        });
    }
    items.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    Ok(items)
}

#[tauri::command]
fn list_encounter_history(state: State<'_, AppState>) -> Result<Vec<EncounterSummary>, String> {
    let list = state.history.lock().map_err(|_| "锁冲突".to_string())?;
    Ok(list.iter().map(|r| r.summary.clone()).collect())
}

#[tauri::command]
fn view_encounter(state: State<'_, AppState>, id: u64) -> Result<CombatSnapshot, String> {
    let list = state.history.lock().map_err(|_| "锁冲突".to_string())?;
    list.iter()
        .find(|r| r.summary.id == id)
        .map(|r| r.snapshot.clone())
        .ok_or_else(|| "未找到对应的历史记录".to_string())
}

#[tauri::command]
fn delete_encounter(state: State<'_, AppState>, id: u64) -> Result<Vec<EncounterSummary>, String> {
    let mut list = state.history.lock().map_err(|_| "锁冲突".to_string())?;
    list.retain(|r| r.summary.id != id);
    Ok(list.iter().map(|r| r.summary.clone()).collect())
}

fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write_probe");
    match fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn resolve_writable_webview_dir() -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // 优先使用 LocalAppData，避免单文件 exe 放在桌面时生成杂项文件夹
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("MangoDPS").join("webview_data"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("webview_data"));
        }
    }
    candidates.push(std::env::temp_dir().join("MangoDPS").join("webview_data"));

    for dir in &candidates {
        if is_dir_writable(dir) {
            return dir.clone();
        }
    }
    std::env::temp_dir().join("MangoDPS").join("webview_data")
}

fn write_startup_error(msg: &str) {
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("startup_error.log")))
        .unwrap_or_else(|| PathBuf::from("startup_error.log"));
    let _ = fs::write(log_path, msg);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // P3-06: 恢复 unwind 并注册轻量崩溃日志 hook，避免单线程 panic 静默带走进程
    std::panic::set_hook(Box::new(|info| {
        let log_dir = resolve_writable_webview_dir();
        let _ = fs::create_dir_all(&log_dir);
        let msg = format!("[{}] panic: {info}\n", now_epoch_ms());
        let _ = fs::write(log_dir.join("last_panic.log"), &msg);
        eprintln!("{msg}");
    }));

    let state = AppState {
        engine: Arc::new(Mutex::new(CombatEngine::new())),
        stop_flag: Arc::new(Mutex::new(None)),
        session_id: Arc::new(AtomicU64::new(0)),
        status: CaptureStatusHandles {
            capturing: Arc::new(AtomicBool::new(false)),
            scanning_count: Arc::new(AtomicUsize::new(0)),
            locked_iface_name: Arc::new(Mutex::new(None)),
            tcp_packets: Arc::new(AtomicU64::new(0)),
            game_frames: Arc::new(AtomicU64::new(0)),
            capture_error: Arc::new(Mutex::new(None)),
        },
        auto_reset_sec: Arc::new(AtomicU64::new(15)),
        active_workers: Arc::new(AtomicUsize::new(0)),
        locked_iface: Arc::new(AtomicI32::new(-1)),
        history: Arc::new(Mutex::new(Vec::new())),
        next_history_id: Arc::new(AtomicU64::new(1)),
        click_through: Arc::new(AtomicBool::new(false)),
        pinned: Arc::new(AtomicBool::new(false)),
        game_focused: Arc::new(AtomicBool::new(false)),
        p2p_enabled: Arc::new(AtomicBool::new(true)),
        p2p_stop: Arc::new(AtomicBool::new(false)),
        overlay_handle: Arc::new(Mutex::new(None)),
    };

    let app = tauri::Builder::default()
        .manage(state)
        .setup(|app| {
            let data_dir = resolve_writable_webview_dir();
            if let Some(mut cfg) = app.config().app.windows.first().cloned() {
                cfg.create = true;
                match WebviewWindowBuilder::from_config(app.handle(), &cfg)
                    .and_then(|b| b.data_directory(data_dir.clone()).build())
                {
                    Ok(win) => {
                        let st = app.state::<AppState>();
                        // 1) 启动游戏内覆盖层控制器（智能置顶 + 最小化 + 全局 Alt+F8 穿透）
                        let ov_handle = spawn_overlay_controller(
                            app.handle().clone(),
                            win,
                            st.click_through.clone(),
                            st.pinned.clone(),
                            st.game_focused.clone(),
                        );
                        if let Ok(mut g) = st.overlay_handle.lock() {
                            *g = ov_handle;
                        }
                        // 2) 启动即默认自动多网卡探测监听
                        if let Err(err) = start_capture_inner(app.handle().clone(), &st, None) {
                            if let Ok(mut g) = st.status.capture_error.lock() {
                                *g = Some(err);
                            }
                        }
                        // 3) 启动全自动 P2P 协奏 rDPS 联机后台工作线程（默认开启）
                        p2p::spawn_p2p_worker(
                            Some(app.handle().clone()),
                            st.engine.clone(),
                            st.p2p_enabled.clone(),
                            st.p2p_stop.clone(),
                        );
                        // 4) 启动协会 3 分钟打桩倒计时守护线程（停手无新包也准时冻结并自动归档）
                        let tick_app = app.handle().clone();
                        let tick_engine = st.engine.clone();
                        let tick_stop = st.p2p_stop.clone();
                        let tick_history = st.history.clone();
                        let tick_next_id = st.next_history_id.clone();
                        thread::spawn(move || {
                            while !tick_stop.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(250));
                                if tick_stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                let mut emit_snap: Option<CombatSnapshot> = None;
                                let mut freeze_archive: Option<(CombatSnapshot, String)> = None;
                                if let Ok(mut eng) = tick_engine.lock() {
                                    if eng.has_dummy_started() && !eng.is_dummy_frozen() {
                                        let just_frozen = eng.tick_dummy_wall_clock();
                                        let snap = eng.snapshot();
                                        if just_frozen {
                                            let label = format!(
                                                "3分钟打桩 · {}",
                                                snap.locked_dummy_name
                                                    .as_deref()
                                                    .unwrap_or("协会木桩")
                                            );
                                            freeze_archive = Some((snap.clone(), label));
                                        }
                                        emit_snap = Some(snap);
                                    }
                                }
                                if let Some((snap, label)) = freeze_archive {
                                    archive_snapshot_arc(&tick_history, &tick_next_id, snap, label);
                                }
                                if let Some(snap) = emit_snap {
                                    let _ = tick_app.emit("dps_update", snap);
                                }
                            }
                        });
                    }
                    Err(err) => {
                        let msg = format!(
                            "创建主窗口失败: {err}\nwebview_data={}",
                            data_dir.display()
                        );
                        write_startup_error(&msg);
                        return Err(Box::new(err));
                    }
                }
            } else {
                let msg = "配置中未找到 main 窗口定义".to_string();
                write_startup_error(&msg);
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, msg).into());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_interfaces,
            get_capture_status,
            start_capture,
            stop_capture,
            get_auto_reset_sec,
            set_auto_reset_sec,
            get_p2p_enabled,
            set_p2p_enabled,
            get_overlay_state,
            set_click_through,
            set_overlay_pin,
            load_replay,
            get_combat_snapshot,
            get_live_attributes,
            end_combat,
            set_k_override,
            set_dummy_mode,
            list_replay_files,
            list_encounter_history,
            view_encounter,
            delete_encounter
        ])
        .build(tauri::generate_context!())
        .expect("构建 Tauri 应用失败");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            let st = app_handle.state::<AppState>();
            if let Ok(mut guard) = st.stop_flag.lock() {
                if let Some(old) = guard.take() {
                    old.store(true, Ordering::SeqCst);
                }
            }
            st.p2p_stop.store(true, Ordering::SeqCst);
            if let Ok(mut g) = st.overlay_handle.lock() {
                if let Some(h) = g.take() {
                    h.shutdown();
                }
            };
        }
    });
}
