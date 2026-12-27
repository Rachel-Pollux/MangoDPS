<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";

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
}

type SortKey = "total_damage" | "avg_damage" | "crit_rate" | "hits";

const props = defineProps<{
  player: PlayerDetail;
  combatTimeSec: number;
  mode: "damage" | "heal";
}>();

const emit = defineEmits<{
  (e: "close"): void;
}>();

const sortKey = ref<SortKey>("total_damage");
const sortDesc = ref(true);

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

const activeSkills = computed(() =>
  props.mode === "heal" ? props.player.heal_skills : props.player.skills
);

const totalSkillDamage = computed(() =>
  activeSkills.value.reduce((acc, s) => acc + s.total_damage, 0)
);

const topSkillDamage = computed(() =>
  Math.max(1, ...activeSkills.value.map((s) => s.total_damage))
);

const sortedSkills = computed(() => {
  const list = [...activeSkills.value];
  const key = sortKey.value;
  const dir = sortDesc.value ? -1 : 1;
  list.sort((a, b) => (a[key] - b[key]) * dir);
  return list;
});

function onKeyDown(e: KeyboardEvent) {
  if (e.key === "Escape") emit("close");
}

onMounted(() => window.addEventListener("keydown", onKeyDown));
onUnmounted(() => window.removeEventListener("keydown", onKeyDown));
</script>

<template>
  <div class="modal-mask" @click.self="emit('close')">
    <div class="modal-card">
      <div class="modal-head">
        <div class="modal-title-wrap">
          <span class="job-pill" :style="{ background: player.job_color }">
            {{ player.job }}
          </span>
          <span class="modal-title">{{ player.name }}</span>
          <span v-if="player.score > 0" class="muted">({{ player.score }})</span>
          <span class="muted">· {{ mode === "heal" ? "治疗明细" : "伤害明细" }}</span>
        </div>
        <button class="icon-btn danger" title="关闭 (Esc)" @click="emit('close')">×</button>
      </div>

      <div class="modal-summary">
        <template v-if="mode === 'heal'">
          <div class="summary-chip">
            <span class="muted">总治疗</span>
            <strong class="color-heal">{{ fmtNum(player.total_heal) }}</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">HPS</span>
            <strong class="color-heal">{{ fmtNum(player.hps) }}/s</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">技能数</span>
            <strong>{{ activeSkills.length }}</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">时长</span>
            <strong>{{ Math.max(0, Math.round(combatTimeSec)) }}s</strong>
          </div>
        </template>
        <template v-else>
          <div class="summary-chip">
            <span class="muted">总伤害</span>
            <strong>{{ fmtNum(player.total_damage) }}</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">aDPS</span>
            <strong class="color-adps">{{ fmtNum(player.dps) }}/s</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">rDPS</span>
            <strong class="color-rdps">{{ fmtNum(player.rdps_dps) }}/s</strong>
          </div>
          <div class="summary-chip">
            <span class="muted">净贡献</span>
            <strong
              :style="{
                color:
                  player.rdps_gain_given - player.rdps_gain_received >= 0
                    ? '#4ade80'
                    : '#fbbf24',
              }"
            >
              {{ player.rdps_gain_given - player.rdps_gain_received >= 0 ? "+" : "" }}{{ fmtNum(player.rdps_gain_given - player.rdps_gain_received) }}
            </strong>
          </div>
        </template>
      </div>

      <div class="skill-table-head">
        <span class="col-name">技能名称</span>
        <button class="col-num sort-btn" @click="toggleSort('hits')">
          次数{{ sortArrow("hits") }}
        </button>
        <button class="col-dmg sort-btn" @click="toggleSort('total_damage')">
          {{ mode === "heal" ? "总疗 / 占比" : "总伤 / 占比" }}{{ sortArrow("total_damage") }}
        </button>
        <button class="col-avg sort-btn" @click="toggleSort('avg_damage')">
          {{ mode === "heal" ? "技能均疗" : "技能均伤" }}{{ sortArrow("avg_damage") }}
        </button>
        <button class="col-crit sort-btn" @click="toggleSort('crit_rate')">
          暴击率{{ sortArrow("crit_rate") }}
        </button>
      </div>

      <div class="skill-list">
        <div v-if="!sortedSkills.length" class="muted empty-tip">暂无技能明细数据</div>
        <div v-for="sk in sortedSkills" :key="sk.skill_id" class="skill-row">
          <div
            class="skill-bar"
            :style="{
              background: mode === 'heal' ? 'rgba(34, 197, 94, 0.28)' : 'rgba(89, 131, 218, 0.3)',
              transform: `scaleX(${Math.min(1, sk.total_damage / topSkillDamage)})`,
            }"
          />
          <div class="skill-row-inner">
            <span class="col-name skill-name" :title="`${sk.name} (#${sk.skill_id})`">
              {{ sk.name || `技能 #${sk.skill_id}` }}
            </span>
            <span class="col-num num-cell">{{ sk.hits }}</span>
            <span class="col-dmg num-cell">
              {{ fmtNum(sk.total_damage) }}
              <span class="muted">
                {{ totalSkillDamage > 0 ? fmtPct(sk.total_damage / totalSkillDamage) : "0%" }}
              </span>
            </span>
            <span class="col-avg num-cell">{{ fmtNum(sk.avg_damage) }}</span>
            <span class="col-crit num-cell crit-val">{{ fmtPct(sk.crit_rate) }}</span>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
