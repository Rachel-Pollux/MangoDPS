<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { getVersion } from "@tauri-apps/api/app";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { availableMonitors, getCurrentWindow, LogicalPosition, LogicalSize } from "@tauri-apps/api/window";
import mangoIconUrl from "./assets/mango-icon.png";
import SkillDetailModal, { type SkillRow } from "./components/SkillDetailModal.vue";
import DpsChart, { type TimelinePoint } from "./components/DpsChart.vue";

type TabMode = "adps" | "rdps" | "compare" | "heal" | "chart" | "history";
type ResizeDir =
  | "North"
  | "South"
  | "East"
  | "West"
  | "NorthEast"
  | "NorthWest"
  | "SouthEast"
  | "SouthWest";

interface TargetSummary {
  target_uuid: string;
  name: string;
  total_damage: number;
  hits: number;
}

interface PlayerRow {
  uuid: string;
  uid?: string;
  name: string;
  job: string;
  job_color: string;
  score: number;
  is_self: boolean;
  is_synced?: boolean;
  total_damage: number;
  dps: number;
  total_heal: number;
  hps: number;
  rdps_gain_given: number;
  rdps_gain_received: number;
  rdps: number;
  rdps_dps: number;
  confidence: "exact" | "synced" | "est" | "unsupported";
  target_damage: Record<string, number>;
  target_rdps_given: Record<string, number>;
  target_rdps_received: Record<string, number>;
  skills: SkillRow[];
  heal_skills: SkillRow[];
  timeline?: TimelinePoint[];
}

interface ConcertoCoverage {
  tier1_pct: number;
  tier2_pct: number;
  tier3_pct: number;
  tier1_sec: number;
  tier2_sec: number;
  tier3_sec: number;
}

interface ConcertoStatus {
  active_sources: number;
  tier: number;
  aura_value: number;
  buff_ids_active: number[];
  note: string;
  coverage: ConcertoCoverage;
}

interface P2pSyncSummary {
  enabled: boolean;
  state: "disabled" | "waiting_scene" | "connecting" | "connected" | "error" | string;
  room_mode: string;
  connected_peers: number;
  synced_players: number;
  total_players: number;
  note: string;
}

interface CombatSnapshot {
  source_mode: "idle" | "live" | "replay";
  combat_time_sec: number;
  total_damage: number;
  total_heal: number;
  player_count: number;
  event_count: number;
  self_uuid: string | null;
  concerto: ConcertoStatus;
  p2p_sync?: P2pSyncSummary;
  targets: TargetSummary[];
  players: PlayerRow[];
  timeline: TimelinePoint[];
  dummy_mode?: string;
  locked_dummy_name?: string | null;
  dummy_frozen?: boolean;
  dummy_remaining_sec?: number | null;
}

interface ReplayFileItem {
  name: string;
  path: string;
  size_bytes: number;
  modified_ms: number;
}

interface EncounterSummary {
  id: number;
  label: string;
  source_mode: string;
  combat_time_sec: number;
  total_damage: number;
  event_count: number;
  saved_at_ms: number;
}

interface NetInterface {
  index: number;
  name: string;
  description: string;
  ipv4: string[];
}

interface CaptureStatusPayload {
  capturing: boolean;
  scanning_count: number;
  locked_iface: string | null;
  tcp_packets: number;
  game_frames: number;
  error: string | null;
}

interface OverlayStatePayload {
  click_through: boolean;
  game_focused: boolean;
  pinned: boolean;
}

const SIZE_STORAGE_KEY = "mango-dps-win-size";
const POS_STORAGE_KEY = "mango-dps-win-pos";
const OPACITY_STORAGE_KEY = "mango-dps-opacity";
const AUTO_RESET_STORAGE_KEY = "mango-dps-auto-reset-sec";
const P2P_ENABLED_STORAGE_KEY = "mango-dps-p2p-enabled";
const win = getCurrentWindow();
const tab = ref<TabMode>("adps");
const opacity = ref(0.84);
const autoResetSec = ref(15);
const p2pEnabled = ref(true);
const appVersion = ref("1.1.0");
const customReplayPath = ref("");
const showCustomPath = ref(false);
const showReplaySection = ref(false);
const statusMsg = ref("自动监听中");
const selectedTarget = ref<string>("all");
const selectedPlayerUuid = ref<string | null>(null);
const modalRestoreSize = ref<{ width: number; height: number } | null>(null);
const viewingHistoryLabel = ref<string | null>(null);
const selectedIface = ref<string>("auto");
const netInterfaces = ref<NetInterface[]>([]);
const coverageExpanded = ref(false);
const viewMenuOpen = ref(false);
const dummyMenuOpen = ref(false);

const VIEW_OPTIONS: Array<{ value: TabMode; label: string }> = [
  { value: "adps", label: "aDPS" },
  { value: "rdps", label: "rDPS" },
  { value: "compare", label: "对比" },
  { value: "heal", label: "治疗" },
  { value: "chart", label: "曲线" },
  { value: "history", label: "历史" },
];

const DUMMY_OPTIONS: Array<{ value: string; label: string; desc: string }> = [
  { value: "off", label: "关闭打桩模式", desc: "正常统计全部目标" },
  { value: "auto", label: "智能单桩", desc: "自动锁 #75/#179 · 限时3分钟冻结" },
  { value: "enemy_75", label: "精英敌方木桩", desc: "仅计中桩 #75 · 限时3分钟冻结" },
  { value: "guard_179", label: "精英守护木桩", desc: "仅计 T 桩 #179 · 限时3分钟冻结" },
];

const currentTabLabel = computed(
  () => VIEW_OPTIONS.find((o) => o.value === tab.value)?.label ?? "aDPS"
);

const currentDummyMode = computed(() => liveSnapshot.value.dummy_mode ?? "off");
const dummyFrozen = computed(() => Boolean(liveSnapshot.value.dummy_frozen));
const dummyLockedName = computed(() => liveSnapshot.value.locked_dummy_name ?? null);
const dummyRemainText = computed(() => {
  const sec = liveSnapshot.value.dummy_remaining_sec ?? 180;
  const s = Math.max(0, Math.ceil(sec));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return `${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
});

function closeMenus() {
  viewMenuOpen.value = false;
  dummyMenuOpen.value = false;
}

function toggleViewMenu() {
  const next = !viewMenuOpen.value;
  closeMenus();
  viewMenuOpen.value = next;
}

function toggleDummyMenu() {
  const next = !dummyMenuOpen.value;
  closeMenus();
  dummyMenuOpen.value = next;
}

function selectViewTab(next: TabMode) {
  tab.value = next;
  closeMenus();
}

async function selectDummyMode(mode: string) {
  closeMenus();
  try {
    const snap = await invoke<CombatSnapshot>("set_dummy_mode", { mode });
    liveSnapshot.value = snap;
    snapshot.value = snap;
    viewingHistoryLabel.value = null;
    selectedTarget.value = "all";
    void closePlayerDetail();
    statusMsg.value = mode === "off" ? "已退出打桩模式" : "已切换协会打桩模式";
  } catch (err) {
    statusMsg.value = `切换打桩失败: ${err}`;
  }
}

function onGlobalClick(e: MouseEvent) {
  const target = e.target as HTMLElement | null;
  if (!target?.closest(".header-dropdown")) {
    closeMenus();
  }
}

function onGlobalKeyDown(e: KeyboardEvent) {
  if (e.key === "Escape") {
    closeMenus();
  }
}

const overlayState = ref<OverlayStatePayload>({
  click_through: false,
  game_focused: false,
  pinned: false,
});

const captureStatus = ref<CaptureStatusPayload>({
  capturing: true,
  scanning_count: 0,
  locked_iface: null,
  tcp_packets: 0,
  game_frames: 0,
  error: null,
});

const replayFiles = ref<ReplayFileItem[]>([]);
const encounterHistory = ref<EncounterSummary[]>([]);

const emptyCoverage = (): ConcertoCoverage => ({
  tier1_pct: 0,
  tier2_pct: 0,
  tier3_pct: 0,
  tier1_sec: 0,
  tier2_sec: 0,
  tier3_sec: 0,
});

const liveSnapshot = ref<CombatSnapshot>({
  source_mode: "live",
  combat_time_sec: 0,
  total_damage: 0,
  total_heal: 0,
  player_count: 0,
  event_count: 0,
  self_uuid: null,
  concerto: {
    active_sources: 0,
    tier: 0,
    aura_value: 0,
    buff_ids_active: [],
    note: "等待协奏数据",
    coverage: emptyCoverage(),
  },
  p2p_sync: {
    enabled: true,
    state: "waiting_scene",
    room_mode: "none",
    connected_peers: 0,
    synced_players: 0,
    total_players: 0,
    note: "等待进入副本/场景自动联机",
  },
  targets: [],
  players: [],
  timeline: [],
  dummy_mode: "off",
  locked_dummy_name: null,
  dummy_frozen: false,
  dummy_remaining_sec: null,
});

const snapshot = ref<CombatSnapshot>({ ...liveSnapshot.value });
let unlisten: UnlistenFn | null = null;
let unlistenStatus: UnlistenFn | null = null;
let unlistenOverlay: UnlistenFn | null = null;
let unlistenResized: UnlistenFn | null = null;
let unlistenMoved: UnlistenFn | null = null;
let resizeSaveTimer: number | null = null;
let moveSaveTimer: number | null = null;
let rafId: number | null = null;
let pendingSnap: CombatSnapshot | null = null;

function shortIfaceName(desc: string): string {
  if (desc.length <= 14) return desc;
  return desc.slice(0, 14) + "…";
}

const p2pBadgeText = computed(() => {
  const s = snapshot.value.p2p_sync;
  if (!s || !s.enabled || s.state === "disabled") return "单机";
  if (s.connected_peers > 0 || s.synced_players > 1) {
    return s.total_players > 0
      ? `P2P ${s.synced_players}/${s.total_players}`
      : `P2P ${s.connected_peers}`;
  }
  if (s.state === "error") return "P2P异常";
  return "P2P待机";
});

const p2pBadgeClass = computed(() => {
  const s = snapshot.value.p2p_sync;
  if (!s || !s.enabled || s.state === "disabled") return "off";
  if (s.connected_peers > 0 || s.synced_players > 1) return "on";
  if (s.state === "error") return "err";
  return "wait";
});

const captureStatusText = computed(() => {
  const st = captureStatus.value;
  if (st.error) {
    return `抓包异常: ${st.error}`;
  }
  if (st.capturing) {
    if (st.locked_iface) {
      return `已连 ${shortIfaceName(st.locked_iface)} (${st.game_frames}帧)`;
    }
    if (st.scanning_count > 1) {
      return `探测${st.scanning_count}网卡 · ${st.tcp_packets}包`;
    }
    return `监听中 · ${st.tcp_packets}包`;
  }
  return statusMsg.value;
});

const coverage = computed<ConcertoCoverage>(
  () => snapshot.value.concerto?.coverage ?? emptyCoverage()
);

function fmtPct(ratio: number): string {
  if (!Number.isFinite(ratio) || ratio <= 0) return "0.0%";
  return `${(Math.min(1, ratio) * 100).toFixed(1)}%`;
}

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  const abs = Math.abs(n);
  if (abs >= 1e8) return (n / 1e8).toFixed(2) + "亿";
  if (abs >= 1e4) return (n / 1e4).toFixed(2) + "万";
  return Math.round(n).toString();
}

function fmtShare(val: number, total: number): string {
  if (!Number.isFinite(val) || !Number.isFinite(total) || total <= 0) return "0.0%";
  return ((val / total) * 100).toFixed(1) + "%";
}

function fmtTime(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return `${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
}

function fmtSize(bytes: number): string {
  if (bytes >= 1024 * 1024) return (bytes / (1024 * 1024)).toFixed(2) + " MB";
  if (bytes >= 1024) return (bytes / 1024).toFixed(0) + " KB";
  return `${bytes} B`;
}

function fmtClock(ms: number): string {
  if (!ms) return "";
  const d = new Date(ms);
  const mo = String(d.getMonth() + 1).padStart(2, "0");
  const da = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${mo}-${da} ${hh}:${mm}`;
}

const sortedPlayers = computed(() => {
  const denom = Math.max(1, snapshot.value.combat_time_sec);
  const tid = selectedTarget.value;
  if (tab.value === "heal") {
    const list = snapshot.value.players.filter((p) => p.total_heal > 0);
    list.sort((a, b) => b.total_heal - a.total_heal);
    return list;
  }
  const list = snapshot.value.players
    .map((p) => {
      if (tid === "all") return p;
      const dmg = p.target_damage?.[tid] ?? 0;
      const given = p.target_rdps_given?.[tid] ?? 0;
      const recv = p.target_rdps_received?.[tid] ?? 0;
      const rdps = Math.max(0, dmg - recv + given);
      return {
        ...p,
        total_damage: dmg,
        dps: dmg / denom,
        rdps_gain_given: given,
        rdps_gain_received: recv,
        rdps,
        rdps_dps: rdps / denom,
      };
    })
    .filter((p) => p.total_damage > 0 || p.rdps_gain_given > 0);
  if (tab.value === "rdps") {
    list.sort((a, b) => b.rdps - a.rdps);
  } else {
    list.sort((a, b) => b.total_damage - a.total_damage);
  }
  return list;
});

const selectedPlayer = computed(() => {
  if (!selectedPlayerUuid.value) return null;
  return (
    snapshot.value.players.find((p) => p.uuid === selectedPlayerUuid.value) ?? null
  );
});

const displayedTotalValue = computed(() => {
  if (tab.value === "heal") {
    return sortedPlayers.value.reduce((acc, p) => acc + p.total_heal, 0);
  }
  if (tab.value === "rdps") {
    return sortedPlayers.value.reduce((acc, p) => acc + p.rdps, 0);
  }
  if (selectedTarget.value === "all") return snapshot.value.total_damage;
  return sortedPlayers.value.reduce((acc, p) => acc + p.total_damage, 0);
});

const topValue = computed(() => {
  const list = sortedPlayers.value;
  if (!list.length) return 1;
  if (tab.value === "heal") return Math.max(1, list[0].total_heal);
  if (tab.value === "rdps") return Math.max(1, list[0].rdps);
  return Math.max(1, list[0].total_damage);
});

function rowBarValue(p: PlayerRow): number {
  if (tab.value === "heal") return p.total_heal;
  if (tab.value === "rdps") return p.rdps;
  return p.total_damage;
}

function rowBarColor(p: PlayerRow): string {
  if (tab.value === "heal") return "#22c55e";
  return p.job_color || "#64748b";
}

function startDrag(e: MouseEvent) {
  const target = e.target as HTMLElement | null;
  if (target?.closest("button, input, select")) return;
  win.startDragging().catch(() => {});
}

function startResize(dir: ResizeDir) {
  win.startResizeDragging(dir).catch(() => {});
}

function minimizeWin() {
  win.minimize().catch(() => {});
}

function closeWin() {
  win.close().catch(() => {});
}

async function toggleClickThrough() {
  try {
    const next = !overlayState.value.click_through;
    overlayState.value = await invoke<OverlayStatePayload>("set_click_through", {
      enabled: next,
    });
  } catch {
    // ignore
  }
}

async function togglePin() {
  try {
    const next = !overlayState.value.pinned;
    overlayState.value = await invoke<OverlayStatePayload>("set_overlay_pin", {
      pinned: next,
    });
  } catch {
    // ignore
  }
}

async function openPlayerDetail(uuid: string) {
  selectedPlayerUuid.value = uuid;
  try {
    const factor = await win.scaleFactor();
    const sz = await win.innerSize();
    const curW = Math.round(sz.width / factor);
    const curH = Math.round(sz.height / factor);
    if (curW < 640 || curH < 540) {
      if (!modalRestoreSize.value) {
        modalRestoreSize.value = { width: curW, height: curH };
      }
      await win.setSize(
        new LogicalSize(Math.max(curW, 660), Math.max(curH, 560))
      );
    }
  } catch {
    // 浏览器预览或无窗口权限时忽略
  }
}

async function closePlayerDetail() {
  selectedPlayerUuid.value = null;
  const restore = modalRestoreSize.value;
  if (restore) {
    modalRestoreSize.value = null;
    try {
      await win.setSize(new LogicalSize(restore.width, restore.height));
    } catch {
      // ignore
    }
  }
}

async function refreshHistoryAndReplays() {
  try {
    const [files, hist] = await Promise.all([
      invoke<ReplayFileItem[]>("list_replay_files", { dir: null }),
      invoke<EncounterSummary[]>("list_encounter_history"),
    ]);
    replayFiles.value = files;
    encounterHistory.value = hist;
  } catch {
    // 忽略预览模式无后端错误
  }
}

async function refreshInterfaces() {
  try {
    netInterfaces.value = await invoke<NetInterface[]>("list_interfaces");
  } catch {
    // ignore
  }
}

async function switchInterface() {
  try {
    viewingHistoryLabel.value = null;
    const hint = selectedIface.value === "auto" ? null : selectedIface.value;
    const msg = await invoke<string>("start_capture", { ifaceHint: hint });
    statusMsg.value = msg;
  } catch (err) {
    statusMsg.value = `切换失败: ${err}`;
  }
}

async function loadReplayByPath(path: string) {
  const trimmed = path.trim();
  if (!trimmed) return;
  try {
    statusMsg.value = "加载回放中...";
    const snap = await invoke<CombatSnapshot>("load_replay", { path: trimmed });
    liveSnapshot.value = snap;
    snapshot.value = snap;
    viewingHistoryLabel.value = null;
    selectedTarget.value = "all";
    void closePlayerDetail();
    await refreshHistoryAndReplays();
    statusMsg.value = `已加载 ${snap.event_count} 条`;
    tab.value = "adps";
  } catch (err) {
    statusMsg.value = `加载失败: ${err}`;
  }
}

async function openEncounter(item: EncounterSummary) {
  try {
    const snap = await invoke<CombatSnapshot>("view_encounter", { id: item.id });
    snapshot.value = snap;
    viewingHistoryLabel.value = item.label;
    selectedTarget.value = "all";
    void closePlayerDetail();
    tab.value = "adps";
  } catch (err) {
    statusMsg.value = `读取失败: ${err}`;
  }
}

async function removeEncounter(id: number) {
  try {
    encounterHistory.value = await invoke<EncounterSummary[]>("delete_encounter", {
      id,
    });
  } catch (err) {
    statusMsg.value = `删除失败: ${err}`;
  }
}

function exitHistoryView() {
  viewingHistoryLabel.value = null;
  snapshot.value = liveSnapshot.value;
  selectedTarget.value = "all";
  void closePlayerDetail();
}

async function resetCombat() {
  try {
    const snap = await invoke<CombatSnapshot>("end_combat");
    liveSnapshot.value = snap;
    snapshot.value = snap;
    viewingHistoryLabel.value = null;
    selectedTarget.value = "all";
    void closePlayerDetail();
    await refreshHistoryAndReplays();
    statusMsg.value = "已重置";
  } catch (err) {
    statusMsg.value = String(err);
  }
}

async function isPosVisibleOnMonitors(x: number, y: number): Promise<boolean> {
  try {
    const monitors = await availableMonitors();
    if (!monitors.length) return true;
    const anchorX = x + 60;
    const anchorY = y + 30;
    return monitors.some((m) => {
      const sf = m.scaleFactor || 1;
      const left = m.position.x / sf;
      const top = m.position.y / sf;
      const right = left + m.size.width / sf;
      const bottom = top + m.size.height / sf;
      return anchorX >= left && anchorX <= right && anchorY >= top && anchorY <= bottom;
    });
  } catch {
    return true;
  }
}

async function restoreUserPrefs() {
  try {
    const savedOp = Number(localStorage.getItem(OPACITY_STORAGE_KEY));
    if (Number.isFinite(savedOp) && savedOp >= 0.35 && savedOp <= 1) {
      opacity.value = savedOp;
    }
    const savedReset = localStorage.getItem(AUTO_RESET_STORAGE_KEY);
    if (savedReset !== null) {
      const n = Number(savedReset);
      if (Number.isFinite(n) && n >= 0 && n <= 300) {
        autoResetSec.value = Math.round(n);
      }
    }
    const savedP2p = localStorage.getItem(P2P_ENABLED_STORAGE_KEY);
    if (savedP2p !== null) {
      p2pEnabled.value = savedP2p === "1" || savedP2p === "true";
    }
    const raw = localStorage.getItem(SIZE_STORAGE_KEY);
    if (raw) {
      const saved = JSON.parse(raw) as { width?: number; height?: number };
      const w = Math.max(300, Math.min(960, Math.round(saved.width ?? 400)));
      const h = Math.max(185, Math.min(720, Math.round(saved.height ?? 270)));
      await win.setSize(new LogicalSize(w, h));
    }
    const rawPos = localStorage.getItem(POS_STORAGE_KEY);
    if (rawPos) {
      const p = JSON.parse(rawPos) as { x?: number; y?: number };
      const x = Math.round(p.x ?? 80);
      const y = Math.round(p.y ?? 80);
      if (Number.isFinite(x) && Number.isFinite(y) && (await isPosVisibleOnMonitors(x, y))) {
        await win.setPosition(new LogicalPosition(x, y));
      } else {
        await win.setPosition(new LogicalPosition(80, 80));
      }
    }
  } catch {
    // ignore
  }
}

watch(opacity, (val) => {
  try {
    localStorage.setItem(OPACITY_STORAGE_KEY, String(val));
  } catch {
    // ignore
  }
});

watch(autoResetSec, async (sec) => {
  try {
    localStorage.setItem(AUTO_RESET_STORAGE_KEY, String(sec));
    await invoke("set_auto_reset_sec", { sec });
  } catch {
    // ignore
  }
});

watch(p2pEnabled, async (enabled) => {
  try {
    localStorage.setItem(P2P_ENABLED_STORAGE_KEY, enabled ? "1" : "0");
    await invoke("set_p2p_enabled", { enabled });
  } catch {
    // ignore
  }
});

watch(tab, (next) => {
  if (next === "history") {
    refreshHistoryAndReplays();
    refreshInterfaces();
  }
});

watch(selectedIface, () => {
  if (tab.value === "history") {
    switchInterface();
  }
});

onMounted(async () => {
  window.addEventListener("click", onGlobalClick);
  window.addEventListener("keydown", onGlobalKeyDown);
  await restoreUserPrefs();
  try {
    appVersion.value = await getVersion();
  } catch {
    // 浏览器预览环境保留默认版本号
  }
  try {
    await invoke("set_auto_reset_sec", { sec: autoResetSec.value });
    await invoke("set_p2p_enabled", { enabled: p2pEnabled.value });
    const [snap, st, ov] = await Promise.all([
      invoke<CombatSnapshot>("get_combat_snapshot"),
      invoke<CaptureStatusPayload>("get_capture_status"),
      invoke<OverlayStatePayload>("get_overlay_state"),
    ]);
    liveSnapshot.value = snap;
    snapshot.value = snap;
    captureStatus.value = st;
    overlayState.value = ov;
    await refreshHistoryAndReplays();
    await refreshInterfaces();
  } catch {
    // 预览模式保持空状态
  }
  try {
    unlisten = await listen<CombatSnapshot>("dps_update", (ev) => {
      pendingSnap = ev.payload;
      if (rafId === null) {
        rafId = window.requestAnimationFrame(() => {
          rafId = null;
          if (!pendingSnap) return;
          liveSnapshot.value = pendingSnap;
          if (!viewingHistoryLabel.value) {
            snapshot.value = pendingSnap;
          }
          pendingSnap = null;
        });
      }
    });
    unlistenStatus = await listen<CaptureStatusPayload>("capture_status", (ev) => {
      captureStatus.value = ev.payload;
    });
    unlistenOverlay = await listen<OverlayStatePayload>("overlay_state", (ev) => {
      overlayState.value = ev.payload;
    });
    unlistenResized = await win.onResized(async () => {
      if (modalRestoreSize.value !== null) return;
      if (resizeSaveTimer) window.clearTimeout(resizeSaveTimer);
      resizeSaveTimer = window.setTimeout(async () => {
        try {
          const factor = await win.scaleFactor();
          const sz = await win.innerSize();
          const w = Math.round(sz.width / factor);
          const h = Math.round(sz.height / factor);
          if (w >= 300 && h >= 185) {
            localStorage.setItem(SIZE_STORAGE_KEY, JSON.stringify({ width: w, height: h }));
          }
        } catch {
          // ignore
        }
      }, 300);
    });
    unlistenMoved = await win.onMoved(async () => {
      if (moveSaveTimer) window.clearTimeout(moveSaveTimer);
      moveSaveTimer = window.setTimeout(async () => {
        try {
          const factor = await win.scaleFactor();
          const pos = await win.outerPosition();
          const x = Math.round(pos.x / factor);
          const y = Math.round(pos.y / factor);
          if (Number.isFinite(x) && Number.isFinite(y) && (await isPosVisibleOnMonitors(x, y))) {
            localStorage.setItem(POS_STORAGE_KEY, JSON.stringify({ x, y }));
          }
        } catch {
          // ignore
        }
      }, 300);
    });
  } catch {
    // ignore
  }
});

onUnmounted(() => {
  window.removeEventListener("click", onGlobalClick);
  window.removeEventListener("keydown", onGlobalKeyDown);
  if (unlisten) unlisten();
  if (unlistenStatus) unlistenStatus();
  if (unlistenOverlay) unlistenOverlay();
  if (unlistenResized) unlistenResized();
  if (unlistenMoved) unlistenMoved();
  if (resizeSaveTimer) window.clearTimeout(resizeSaveTimer);
  if (moveSaveTimer) window.clearTimeout(moveSaveTimer);
  if (rafId !== null) window.cancelAnimationFrame(rafId);
});
</script>

<template>
  <div class="panel" :style="{ '--bg-opacity': opacity }">
    <!-- 四边与四角八向拖拉缩放热区 -->
    <div class="edge-handle edge-n" @mousedown.stop.prevent="startResize('North')" />
    <div class="edge-handle edge-s" @mousedown.stop.prevent="startResize('South')" />
    <div class="edge-handle edge-w" @mousedown.stop.prevent="startResize('West')" />
    <div class="edge-handle edge-e" @mousedown.stop.prevent="startResize('East')" />
    <div class="corner-handle corner-nw" @mousedown.stop.prevent="startResize('NorthWest')" />
    <div class="corner-handle corner-ne" @mousedown.stop.prevent="startResize('NorthEast')" />
    <div class="corner-handle corner-sw" @mousedown.stop.prevent="startResize('SouthWest')" />
    <div
      class="resize-handle"
      title="拖拉调整大小"
      @mousedown.stop.prevent="startResize('SouthEast')"
    />

    <div class="header" @mousedown="startDrag">
      <div class="header-left" :title="captureStatusText">
        <span
          class="dot"
          :class="{
            live: captureStatus.capturing && !viewingHistoryLabel,
            replay: snapshot.source_mode === 'replay' || !!viewingHistoryLabel,
          }"
        />
        <img :src="mangoIconUrl" class="brand-icon" alt="芒果DPS" />
        <span class="title">芒果DPS</span>
        <span v-if="sortedPlayers.length" class="count-pill">
          {{ sortedPlayers.length }}人
        </span>
        <span
          class="p2p-pill"
          :class="p2pBadgeClass"
          :title="snapshot.p2p_sync?.note || 'P2P 自动联机'"
        >
          {{ p2pBadgeText }}
        </span>
      </div>

      <div class="header-menus">
        <div class="header-dropdown" @mousedown.stop>
          <button
            class="menu-trigger-btn"
            :class="{ open: viewMenuOpen }"
            title="切换统计视图"
            @click.stop="toggleViewMenu"
          >
            <span>{{ currentTabLabel }}</span>
            <span class="menu-caret">▾</span>
          </button>
          <div v-if="viewMenuOpen" class="header-menu-pop">
            <button
              v-for="opt in VIEW_OPTIONS"
              :key="opt.value"
              class="header-menu-item"
              :class="{ active: tab === opt.value }"
              @click="selectViewTab(opt.value)"
            >
              <span>{{ opt.label }}</span>
              <span v-if="tab === opt.value" class="menu-check">✓</span>
            </button>
          </div>
        </div>

        <div class="header-dropdown" @mousedown.stop>
          <button
            class="menu-trigger-btn dummy-btn"
            :class="{ open: dummyMenuOpen, active: currentDummyMode !== 'off', frozen: dummyFrozen }"
            title="协会打桩（仅记录单个精英木桩伤害，首跳计时 3 分钟自动冻结）"
            @click.stop="toggleDummyMenu"
          >
            <span>{{ dummyFrozen ? "已冻结" : currentDummyMode !== "off" ? "打桩中" : "打桩" }}</span>
            <span class="menu-caret">▾</span>
          </button>
          <div v-if="dummyMenuOpen" class="header-menu-pop dummy-pop">
            <button
              v-for="opt in DUMMY_OPTIONS"
              :key="opt.value"
              class="header-menu-item dummy-item"
              :class="{ active: currentDummyMode === opt.value }"
              @click="selectDummyMode(opt.value)"
            >
              <div class="dummy-item-text">
                <strong>{{ opt.label }}</strong>
                <span class="dummy-item-desc">{{ opt.desc }}</span>
              </div>
              <span v-if="currentDummyMode === opt.value" class="menu-check">✓</span>
            </button>
          </div>
        </div>
      </div>

      <div class="header-actions">
        <button
          class="icon-btn"
          :class="{ 'is-active': overlayState.click_through }"
          title="鼠标穿透（按 Alt+F8 一键切换/恢复）"
          @click="toggleClickThrough"
        >
          ⌖
        </button>
        <button
          class="icon-btn"
          :class="{ 'is-active': overlayState.pinned }"
          :title="overlayState.pinned ? '已锁定全桌面置顶（点击切回仅游戏内覆盖层）' : '智能游戏内覆盖层（点击锁定桌面置顶）'"
          @click="togglePin"
        >
          📌
        </button>
        <button class="icon-btn" title="归档并重置战斗" @click="resetCombat">↺</button>
        <button class="icon-btn" title="最小化" @click="minimizeWin">−</button>
        <button class="icon-btn danger" title="关闭" @click="closeWin">×</button>
      </div>
    </div>

    <div v-if="overlayState.click_through" class="passthrough-banner">
      已开启鼠标穿透 · 按 <strong>Alt+F8</strong> 恢复操作
    </div>

    <div v-if="viewingHistoryLabel" class="history-banner">
      <span>历史：{{ viewingHistoryLabel }}</span>
      <button class="mini-btn active" @click="exitHistoryView">返回实时</button>
    </div>

    <div
      v-if="!viewingHistoryLabel && currentDummyMode !== 'off'"
      class="dummy-banner"
      :class="{ frozen: dummyFrozen }"
    >
      <span>
        <template v-if="dummyFrozen">
          🔒 3分钟已冻结 · {{ dummyLockedName || "协会木桩" }}
        </template>
        <template v-else>
          🎯 打桩 · {{ dummyLockedName || "等待精英木桩" }} ·
          剩余 <strong class="dummy-remain">{{ dummyRemainText }}</strong>
        </template>
      </span>
      <div class="dummy-banner-actions">
        <button v-if="dummyFrozen" class="mini-btn dummy-retry-btn" @click="resetCombat">
          重打
        </button>
        <button class="mini-btn dummy-exit-btn" @click="selectDummyMode('off')">退出</button>
      </div>
    </div>

    <div class="content">
      <template
        v-if="tab === 'adps' || tab === 'rdps' || tab === 'compare' || tab === 'heal'"
      >
        <div v-if="!sortedPlayers.length" class="muted empty-tip">
          {{
            tab === "heal"
              ? "暂无治疗记录"
              : captureStatus.error
                ? captureStatusText
                : "已默认自动监听，进入战斗即显示数据喵~"
          }}
        </div>
        <div
          v-for="(p, idx) in sortedPlayers"
          :key="p.uuid"
          class="row clickable"
          :class="{ 'is-self': p.is_self }"
          @click="openPlayerDetail(p.uuid)"
        >
          <div
            class="bar"
            :style="{
              width: '100%',
              transform: `scaleX(${Math.min(1, rowBarValue(p) / topValue)})`,
            }"
          >
            <div class="bar-fill" :style="{ background: rowBarColor(p) }" />
            <div class="bar-accent" :style="{ background: rowBarColor(p) }" />
          </div>
          <div class="row-inner">
            <div class="row-left">
              <span
                class="rank"
                :class="idx < 3 ? `rank-${idx + 1}` : ''"
              >{{ String(idx + 1).padStart(2, "0") }}</span>
              <span class="job-pill" :style="{ background: p.job_color || '#64748b' }">
                {{ p.job }}
              </span>
              <span class="name">
                <span
                  v-if="!p.is_self && p.is_synced"
                  class="sync-dot"
                  title="已通过 P2P 自动联机同步精准 rDPS"
                />
                {{ p.name }}
                <span v-if="p.score > 0" class="score-text">({{ p.score }})</span>
              </span>
              <span
                v-if="(tab === 'rdps' || tab === 'compare') && !p.is_self && !p.is_synced"
                class="badge unsynced"
                title="该队友未安装或未联机，自动降级显示普通 DPS"
              >
                仅aDPS
              </span>
              <span
                v-else-if="tab === 'rdps' && (p.confidence === 'est' || p.confidence === 'unsupported')"
                class="badge"
                :class="p.confidence"
              >
                {{ p.confidence === "est" ? "估算" : "待支持" }}
              </span>
            </div>
            <div class="row-right">
              <template v-if="tab === 'adps'">
                <span>{{ fmtNum(p.total_damage) }}</span>
                <span class="muted">{{ fmtNum(p.dps) }}</span>
                <span class="share-text">{{ fmtShare(p.total_damage, displayedTotalValue) }}</span>
              </template>
              <template v-else-if="tab === 'rdps'">
                <span>{{ fmtNum(p.rdps) }}</span>
                <span class="muted">{{ fmtNum(p.rdps_dps) }}</span>
                <span
                  class="share-text"
                  :title="
                    p.rdps_gain_given > 0 && snapshot.p2p_sync
                      ? `已汇总 ${snapshot.p2p_sync.synced_players}/${snapshot.p2p_sync.total_players} 人`
                      : undefined
                  "
                >
                  {{ fmtShare(p.rdps, displayedTotalValue) }}
                </span>
              </template>
              <template v-else-if="tab === 'heal'">
                <span>{{ fmtNum(p.total_heal) }}</span>
                <span class="muted">{{ fmtNum(p.hps) }}</span>
                <span class="share-text">{{ fmtShare(p.total_heal, displayedTotalValue) }}</span>
              </template>
              <template v-else>
                <span :title="`贡献变化: ${p.rdps_gain_given - p.rdps_gain_received >= 0 ? '+' : ''}${fmtNum(p.rdps_gain_given - p.rdps_gain_received)}`">
                  {{ fmtNum(p.dps) }}→{{ fmtNum(p.rdps_dps) }}
                </span>
                <span
                  :style="{
                    color: p.rdps_dps - p.dps >= 0 ? '#4ade80' : '#fbbf24',
                  }"
                >
                  {{ p.rdps_dps - p.dps >= 0 ? "+" : "" }}{{ fmtNum(p.rdps_dps - p.dps) }}/s
                </span>
              </template>
              <span class="row-chevron">›</span>
            </div>
          </div>
        </div>
      </template>

      <template v-else-if="tab === 'chart'">
        <DpsChart :timeline="snapshot.timeline" />
      </template>

      <template v-else>
        <div class="history-pane">
          <section class="pane-section">
            <div class="section-head">
              <span>本次会话历史 ({{ encounterHistory.length }})</span>
              <button class="mini-btn" @click="refreshHistoryAndReplays">刷新</button>
            </div>
            <div v-if="!encounterHistory.length" class="muted section-empty">
              暂无归档记录（重置战斗或加载回放后保存于此）
            </div>
            <div
              v-for="item in encounterHistory"
              :key="item.id"
              class="list-item"
              @click="openEncounter(item)"
            >
              <div class="list-item-main">
                <span class="item-name">{{ item.label }}</span>
                <span class="muted">
                  {{ fmtTime(item.combat_time_sec) }} · 总伤 {{ fmtNum(item.total_damage) }} · {{ fmtClock(item.saved_at_ms) }}
                </span>
              </div>
              <button
                class="icon-btn danger"
                title="删除此记录"
                @click.stop="removeEncounter(item.id)"
              >
                ×
              </button>
            </div>
          </section>

          <section class="pane-section">
            <div class="section-head">
              <span>常用设置</span>
            </div>
            <div class="iface-row">
              <span class="muted">脱战重置</span>
              <select v-model.number="autoResetSec" class="input" style="flex: 1; padding: 2px 6px">
                <option :value="0">手动重置</option>
                <option :value="10">脱战 10 秒自动归档重置</option>
                <option :value="15">脱战 15 秒自动归档重置（默认）</option>
                <option :value="30">脱战 30 秒自动归档重置</option>
              </select>
            </div>
            <div class="iface-row">
              <span class="muted">监听网卡</span>
              <select v-model="selectedIface" class="input" style="flex: 1; padding: 2px 6px">
                <option value="auto">自动探测全部网卡（推荐）</option>
                <option
                  v-for="ni in netInterfaces"
                  :key="ni.name"
                  :value="ni.description || ni.name"
                >
                  {{ ni.description || ni.name }} ({{ ni.ipv4.join(", ") || "无IPv4" }})
                </option>
              </select>
            </div>
            <div class="opacity-row">
              <span class="muted">透明度</span>
              <input
                v-model.number="opacity"
                type="range"
                min="0.35"
                max="1"
                step="0.02"
                style="flex: 1"
              />
              <span class="muted">{{ Math.round(opacity * 100) }}%</span>
            </div>
            <div class="p2p-setting-row">
              <label class="p2p-toggle-label">
                <input v-model="p2pEnabled" type="checkbox" />
                <span>自动联机汇总 rDPS</span>
              </label>
              <span class="p2p-setting-hint">
                按副本 ID 全自动 P2P 配对，仅传脱敏增益增量，绝不传面板
              </span>
            </div>
          </section>

          <section v-if="replayFiles.length || showReplaySection" class="pane-section">
            <div class="section-head">
              <span>本地回放 ({{ replayFiles.length }})</span>
              <button class="mini-btn" @click="showCustomPath = !showCustomPath">
                {{ showCustomPath ? "收起路径" : "自定义路径" }}
              </button>
            </div>
            <div v-if="showCustomPath" class="custom-path-row">
              <input
                v-model="customReplayPath"
                class="input"
                placeholder="输入 .jsonl 文件完整路径"
              />
              <button class="action-btn" @click="loadReplayByPath(customReplayPath)">
                加载
              </button>
            </div>
            <div v-if="!replayFiles.length" class="muted section-empty">
              captures 目录暂无 `.jsonl` 回放文件
            </div>
            <div
              v-for="rf in replayFiles"
              :key="rf.path"
              class="list-item"
              @click="loadReplayByPath(rf.path)"
            >
              <div class="list-item-main">
                <span class="item-name">{{ rf.name }}</span>
                <span class="muted">
                  {{ fmtSize(rf.size_bytes) }} · {{ fmtClock(rf.modified_ms) }}
                </span>
              </div>
              <span class="load-pill">回放</span>
            </div>
          </section>
          <div v-else style="display: flex; justify-content: flex-end">
            <button class="mini-btn" @click="showReplaySection = true">加载本地回放</button>
          </div>

          <div class="license-note">
            芒果DPS v{{ appVersion }} · AGPL-3.0 开源协议 · 按 Alt+F8 切换鼠标穿透
          </div>
        </div>
      </template>
    </div>

    <!-- 协奏三档 Buff 覆盖率监控条（对齐参考图风格） -->
    <div
      v-if="tab !== 'history' && tab !== 'heal'"
      class="coverage-bar"
      @click="coverageExpanded = !coverageExpanded"
    >
      <div class="coverage-row">
        <span class="cov-title">♪ 乐章覆盖</span>
        <div class="cov-tiers">
          <div class="cov-tier" :class="{ active: snapshot.concerto.tier >= 0.075 }">
            <div class="cov-tier-head">
              <span class="cov-label">一档</span>
              <span class="cov-val t1">{{ fmtPct(coverage.tier1_pct) }}</span>
            </div>
            <div class="cov-track">
              <div
                class="cov-fill t1"
                :style="{ width: `${Math.min(100, coverage.tier1_pct * 100)}%` }"
              />
            </div>
          </div>
          <div class="cov-tier" :class="{ active: snapshot.concerto.tier >= 0.155 }">
            <div class="cov-tier-head">
              <span class="cov-label">二档</span>
              <span class="cov-val t2">{{ fmtPct(coverage.tier2_pct) }}</span>
            </div>
            <div class="cov-track">
              <div
                class="cov-fill t2"
                :style="{ width: `${Math.min(100, coverage.tier2_pct * 100)}%` }"
              />
            </div>
          </div>
          <div class="cov-tier" :class="{ active: snapshot.concerto.tier >= 0.315 }">
            <div class="cov-tier-head">
              <span class="cov-label">三档</span>
              <span class="cov-val t3">{{ fmtPct(coverage.tier3_pct) }}</span>
            </div>
            <div class="cov-track">
              <div
                class="cov-fill t3"
                :style="{ width: `${Math.min(100, coverage.tier3_pct * 100)}%` }"
              />
            </div>
          </div>
        </div>
        <span class="cov-chevron">{{ coverageExpanded ? "⌃" : "⌄" }}</span>
      </div>
      <div v-if="coverageExpanded" class="coverage-detail">
        <span>
          当前
          <strong>
            {{
              snapshot.concerto.tier > 0
                ? `+${Math.round(snapshot.concerto.tier * 100)}%`
                : "未生效"
            }}
          </strong>
          <template v-if="snapshot.concerto.aura_value > 0">
            (+{{ Math.round(snapshot.concerto.aura_value) }})
          </template>
        </span>
        <span class="muted">
          8%+: {{ coverage.tier1_sec.toFixed(1) }}s / 16%+: {{ coverage.tier2_sec.toFixed(1) }}s / 32%: {{ coverage.tier3_sec.toFixed(1) }}s
        </span>
      </div>
    </div>

    <div class="footer">
      <span>
        {{ fmtTime(snapshot.combat_time_sec) }} ·
        {{ tab === "heal" ? "总疗" : "总伤" }} {{ fmtNum(displayedTotalValue) }}
      </span>
      <select
        v-if="snapshot.targets.length && tab !== 'heal'"
        v-model="selectedTarget"
        class="input target-select"
      >
        <option value="all">全部目标 ({{ snapshot.targets.length }})</option>
        <option v-for="t in snapshot.targets" :key="t.target_uuid" :value="t.target_uuid">
          {{ t.name }} · {{ fmtNum(t.total_damage) }}
        </option>
      </select>
      <span v-else :class="captureStatus.error ? 'status-err' : 'muted'">
        {{ captureStatusText }}
      </span>
    </div>

    <SkillDetailModal
      v-if="selectedPlayer"
      :player="selectedPlayer"
      :combat-time-sec="snapshot.combat_time_sec"
      :mode="tab === 'heal' ? 'heal' : 'damage'"
      :is-history="!!viewingHistoryLabel || snapshot.source_mode === 'replay'"
      :fallback-timeline="snapshot.timeline"
      @close="closePlayerDetail"
    />
  </div>
</template>
