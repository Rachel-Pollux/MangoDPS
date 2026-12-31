<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";
import DpsChart, { type TimelinePoint } from "./DpsChart.vue";

export interface SkillRow {
  skill_id: string;
  name: string;
  total_damage: number;
  avg_damage: number;
  hits: number;
  crit_hits: number;
  crit_rate: number;
}

export interface PlayerDetail {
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
  rdps: number;
  rdps_dps: number;
  rdps_gain_given: number;
  rdps_gain_received: number;
  confidence: "exact" | "synced" | "est" | "unsupported";
  skills: SkillRow[];
  heal_skills: SkillRow[];
  timeline?: TimelinePoint[];
}

type SortKey = "total_damage" | "dps" | "hits" | "crit_rate" | "avg_damage" | "share";

const props = withDefaults(
  defineProps<{
    player: PlayerDetail;
    combatTimeSec: number;
    mode: "damage" | "heal";
    isHistory?: boolean;
    fallbackTimeline?: TimelinePoint[];
  }>(),
  {
    isHistory: false,
    fallbackTimeline: () => [],
  }
);

const emit = defineEmits<{
  (e: "close"): void;
}>();

const sortKey = ref<SortKey>("total_damage");
const sortDesc = ref(true);

const isHeal = computed(() => props.mode === "heal");

const displayPlayerUid = computed(() => {
  if (props.player.uid && props.player.uid.length > 0) {
    return props.player.uid;
  }
  try {
    const raw = BigInt(props.player.uuid);
    return raw >= 0x10000n ? (raw >> 16n).toString() : raw.toString();
  } catch {
    return props.player.uuid;
  }
});

function onDragStart(e: MouseEvent) {
  const target = e.target as HTMLElement | null;
  if (target?.closest("button, input, select")) return;
  getCurrentWindow().startDragging().catch(() => {});
}

const safeDur = computed(() => Math.max(1, props.combatTimeSec));

const activeSkills = computed(() =>
  isHeal.value ? props.player.heal_skills : props.player.skills
);

const totalSkillValue = computed(() =>
  activeSkills.value.reduce((acc, s) => acc + s.total_damage, 0)
);

const topSkillValue = computed(() =>
  Math.max(1, ...activeSkills.value.map((s) => s.total_damage))
);

const netRdps = computed(
  () => props.player.rdps_gain_given - props.player.rdps_gain_received
);

const hasRdpsDiff = computed(
  () => !isHeal.value && Math.abs(netRdps.value) >= 1
);

const chartTimeline = computed<TimelinePoint[]>(() => {
  if (props.player.timeline && props.player.timeline.length > 0) {
    return props.player.timeline;
  }
  if (props.player.is_self && props.fallbackTimeline.length > 0) {
    return props.fallbackTimeline;
  }
  return [];
});

interface EnrichedSkill extends SkillRow {
  dps: number;
  share: number;
}

const enrichedSkills = computed<EnrichedSkill[]>(() => {
  const denom = safeDur.value;
  const total = totalSkillValue.value;
  return activeSkills.value.map((sk) => ({
    ...sk,
    dps: sk.total_damage / denom,
    share: total > 0 ? sk.total_damage / total : 0,
  }));
});

const sortedSkills = computed(() => {
  const list = [...enrichedSkills.value];
  const key = sortKey.value;
  const dir = sortDesc.value ? -1 : 1;
  list.sort((a, b) => (a[key] - b[key]) * dir);
  return list;
});

function fmtNum(n: number): string {
  if (!Number.isFinite(n)) return "0";
  const abs = Math.abs(n);
  if (abs >= 1e8) return (n / 1e8).toFixed(2) + "亿";
  if (abs >= 1e4) return (n / 1e4).toFixed(2) + "万";
  return Math.round(n).toString();
}

function fmtPct(r: number): string {
  if (!Number.isFinite(r)) return "0.0%";
  return (r * 100).toFixed(1) + "%";
}

function toggleSort(key: SortKey) {
  if (sortKey.value === key) {
    sortDesc.value = !sortDesc.value;
  } else {
    sortKey.value = key;
    sortDesc.value = true;
  }
}

function sortArrow(key: SortKey): string {
  if (sortKey.value !== key) return "";
  return sortDesc.value ? " ↓" : " ↑";
}

function onKeyDown(e: KeyboardEvent) {
  if (e.key === "Escape") emit("close");
}

onMounted(() => window.addEventListener("keydown", onKeyDown));
onUnmounted(() => window.removeEventListener("keydown", onKeyDown));
</script>

<template>
  <div class="detail-mask" @click.self="emit('close')">
    <div class="detail-card">
      <!-- 顶部标题栏 + 金色底线（支持直接拖动窗口） -->
      <div class="detail-head" @mousedown="onDragStart">
        <div class="detail-title-wrap">
          <span class="detail-mode-pill" :class="isHistory ? 'history' : 'live'">
            {{ isHistory ? "历史" : "实时" }}
          </span>
          <span class="detail-title">
            {{ player.name }} - {{ isHeal ? "技能治疗详情" : "技能伤害详情" }}
          </span>
        </div>
        <button class="icon-btn danger" title="关闭 (Esc)" @click="emit('close')">×</button>
      </div>

      <!-- 玩家元信息栏 -->
      <div class="detail-meta">
        <span class="meta-item">玩家编号 <strong>{{ displayPlayerUid }}</strong></span>
        <span class="meta-item">名称 <strong>{{ player.name }}</strong></span>
        <span class="meta-item">职业 <strong>{{ player.job }}</strong></span>
        <span v-if="player.score > 0" class="meta-item">
          评分 <strong>{{ player.score }}</strong>
        </span>
        <template v-if="hasRdpsDiff">
          <span class="meta-item">
            rDPS <strong class="color-rdps">{{ fmtNum(player.rdps_dps) }}</strong>
          </span>
          <span class="meta-item">
            净贡献
            <strong :style="{ color: netRdps >= 0 ? '#4ade80' : '#fbbf24' }">
              {{ netRdps >= 0 ? "+" : "" }}{{ fmtNum(netRdps) }}
            </strong>
          </span>
        </template>
      </div>

      <!-- 内嵌秒伤/秒疗曲线图 -->
      <DpsChart
        :timeline="chartTimeline"
        :mode="mode"
        :embedded="true"
        :show-rdps="hasRdpsDiff"
      />

      <!-- 8列技能明细表 -->
      <div class="detail-table-wrap">
        <div class="detail-table-head">
          <span class="dc-rank">#</span>
          <span class="dc-name">技能名称</span>
          <button class="dc-total sort-btn" @click="toggleSort('total_damage')">
            {{ isHeal ? "总治疗" : "总伤害" }}{{ sortArrow("total_damage") }}
          </button>
          <button class="dc-dps sort-btn" @click="toggleSort('dps')">
            {{ isHeal ? "秒疗" : "秒伤" }}{{ sortArrow("dps") }}
          </button>
          <button class="dc-hits sort-btn" @click="toggleSort('hits')">
            命中{{ sortArrow("hits") }}
          </button>
          <button class="dc-crit sort-btn" @click="toggleSort('crit_rate')">
            暴击率{{ sortArrow("crit_rate") }}
          </button>
          <button class="dc-avg sort-btn" @click="toggleSort('avg_damage')">
            {{ isHeal ? "平均治疗" : "平均伤害" }}{{ sortArrow("avg_damage") }}
          </button>
          <button class="dc-share sort-btn" @click="toggleSort('share')">
            占比{{ sortArrow("share") }}
          </button>
        </div>

        <div class="detail-skill-list">
          <div v-if="!sortedSkills.length" class="muted empty-tip">暂无技能明细数据</div>
          <div v-for="(sk, idx) in sortedSkills" :key="sk.skill_id" class="detail-skill-row">
            <div
              class="detail-skill-bar"
              :class="{ heal: isHeal }"
              :style="{
                transform: `scaleX(${Math.min(1, sk.total_damage / topSkillValue)})`,
              }"
            />
            <div class="detail-skill-inner">
              <span class="dc-rank">
                <span v-if="idx < 3" class="rank-medal">{{ idx + 1 }}</span>
                <span v-else class="rank-plain">{{ idx + 1 }}</span>
              </span>
              <span class="dc-name detail-skill-name" :title="`${sk.name} (#${sk.skill_id})`">
                {{ sk.name || `技能 #${sk.skill_id}` }}
              </span>
              <span class="dc-total num-cell detail-val-strong">{{ fmtNum(sk.total_damage) }}</span>
              <span class="dc-dps num-cell detail-val-dps">{{ fmtNum(sk.dps) }}</span>
              <span class="dc-hits num-cell detail-val-hits">{{ sk.hits }}</span>
              <span class="dc-crit num-cell detail-val-crit">{{ fmtPct(sk.crit_rate) }}</span>
              <span class="dc-avg num-cell detail-val-avg">{{ fmtNum(sk.avg_damage) }}</span>
              <span class="dc-share num-cell detail-val-strong">{{ fmtPct(sk.share) }}</span>
            </div>
          </div>
        </div>
      </div>

      <!-- 底栏汇总 -->
      <div class="detail-foot">
        <span class="detail-foot-left">共 {{ activeSkills.length }} 个技能</span>
        <div class="detail-foot-right">
          <template v-if="isHeal">
            <span>总治疗 <strong>{{ fmtNum(player.total_heal) }}</strong></span>
            <span>HPS <strong class="color-heal">{{ fmtNum(player.hps) }}</strong></span>
          </template>
          <template v-else>
            <span>总伤害 <strong>{{ fmtNum(player.total_damage) }}</strong></span>
            <span>DPS <strong class="detail-val-dps">{{ fmtNum(player.dps) }}</strong></span>
            <span v-if="hasRdpsDiff">
              rDPS <strong class="color-rdps">{{ fmtNum(player.rdps_dps) }}</strong>
            </span>
          </template>
        </div>
      </div>
    </div>
  </div>
</template>
