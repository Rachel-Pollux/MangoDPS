<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";

export interface TimelinePoint {
  sec: number;
  adps: number;
  rdps: number;
  ndps: number;
  inst_adps: number;
  inst_rdps: number;
  inst_1s_adps?: number;
  heal_hps?: number;
  inst_1s_heal?: number;
}

const props = withDefaults(
  defineProps<{
    timeline: TimelinePoint[];
    mode?: "damage" | "heal";
    embedded?: boolean;
    showRdps?: boolean;
  }>(),
  {
    mode: "damage",
    embedded: false,
    showRdps: undefined,
  }
);

const hoverIdx = ref<number | null>(null);
const canvasRef = ref<HTMLElement | null>(null);
const widthPx = ref(600);
const heightPx = ref(152);
let ro: ResizeObserver | null = null;

// 生成每个实例唯一的 SVG 渐变 ID，避免主界面与弹窗同时渲染时发生 ID 冲突
const gradId = `dpsAreaFill-${Math.random().toString(36).slice(2, 9)}`;

const PAD_L = 62;
const PAD_R = 16;
const PAD_T = 12;
const PAD_B = 22;

const plotW = computed(() => Math.max(40, widthPx.value - PAD_L - PAD_R));
const plotH = computed(() => Math.max(40, heightPx.value - PAD_T - PAD_B));

const isHeal = computed(() => props.mode === "heal");

function fmtVal(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  const abs = Math.abs(n);
  if (abs >= 1e8) return (n / 1e8).toFixed(2) + "亿";
  if (abs >= 1e4) return (n / 1e4).toFixed(2) + "万";
  return Math.round(n).toString();
}

function fmtMMSS(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return `${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
}

const getInst = (pt: TimelinePoint): number => {
  if (isHeal.value) {
    return pt.inst_1s_heal ?? 0;
  }
  return pt.inst_1s_adps ?? pt.inst_adps;
};

const getRealtime = (pt: TimelinePoint): number => {
  if (isHeal.value) {
    return pt.heal_hps ?? 0;
  }
  return pt.adps;
};

const hasData = computed(() => props.timeline.length > 0);

const hasRdpsDiff = computed(
  () =>
    !isHeal.value &&
    props.timeline.some((pt) => Math.abs(pt.rdps - pt.adps) > 1)
);

const shouldShowRdps = computed(() => {
  if (isHeal.value || !hasRdpsDiff.value) return false;
  return props.showRdps !== undefined ? props.showRdps : !props.embedded;
});

const maxY = computed(() => {
  if (!props.timeline.length) return 1000;
  let m = 0;
  for (const pt of props.timeline) {
    m = Math.max(m, getInst(pt), getRealtime(pt));
    if (shouldShowRdps.value) {
      m = Math.max(m, pt.rdps);
    }
  }
  return Math.max(100, m * 1.12);
});

const maxSec = computed(() => {
  if (props.timeline.length <= 1) return 1;
  return Math.max(1, props.timeline[props.timeline.length - 1].sec);
});

function xOf(sec: number): number {
  if (props.timeline.length <= 1) return PAD_L + plotW.value / 2;
  return PAD_L + (sec / maxSec.value) * plotW.value;
}

function yOf(val: number): number {
  return (
    PAD_T +
    plotH.value -
    Math.min(1, Math.max(0, val / maxY.value)) * plotH.value
  );
}

function makePath(getter: (pt: TimelinePoint) => number): string {
  if (!props.timeline.length) return "";
  return props.timeline
    .map(
      (pt, i) =>
        `${i === 0 ? "M" : "L"}${xOf(pt.sec).toFixed(1)},${yOf(getter(pt)).toFixed(1)}`
    )
    .join(" ");
}

function makeArea(getter: (pt: TimelinePoint) => number): string {
  if (props.timeline.length < 2) return "";
  const line = makePath(getter);
  const first = props.timeline[0];
  const last = props.timeline[props.timeline.length - 1];
  const baseY = (PAD_T + plotH.value).toFixed(1);
  return `${line} L${xOf(last.sec).toFixed(1)},${baseY} L${xOf(first.sec).toFixed(1)},${baseY} Z`;
}

const instPath = computed(() => makePath(getInst));
const instArea = computed(() => makeArea(getInst));
const rtPath = computed(() => makePath(getRealtime));
const rdpsPath = computed(() => makePath((pt) => pt.rdps));

// 沿着实时秒伤黄线均匀采样 10~18 个小圆点节点，复刻参考图质感
const rtDots = computed(() => {
  const pts = props.timeline;
  if (!pts.length) return [];
  if (pts.length <= 16) return pts;
  const target = 16;
  const out: TimelinePoint[] = [];
  for (let i = 0; i < target; i++) {
    const idx = Math.round((i / (target - 1)) * (pts.length - 1));
    out.push(pts[idx]);
  }
  return out;
});

const yTicks = computed(() => {
  const m = maxY.value;
  return [0, 0.25, 0.5, 0.75, 1].map((r) => ({
    y: PAD_T + plotH.value * (1 - r),
    label: r === 0 ? "0" : fmtVal(m * r),
  }));
});

const xTicks = computed(() => {
  if (!props.timeline.length) return [];
  const last = props.timeline[props.timeline.length - 1].sec;
  if (last <= 0) return [{ x: xOf(0), label: "00:00", anchor: "middle" as const }];
  if (last <= 4) {
    return [
      { x: xOf(0), label: "00:00", anchor: "start" as const },
      { x: xOf(last), label: fmtMMSS(last), anchor: "end" as const },
    ];
  }
  const ratios = [0, 0.25, 0.5, 0.75, 1];
  const seen = new Set<string>();
  const out: Array<{ x: number; label: string; anchor: "start" | "middle" | "end" }> = [];
  ratios.forEach((r, idx) => {
    const sec = Math.round(last * r);
    const label = fmtMMSS(sec);
    if (seen.has(label) && idx !== ratios.length - 1) return;
    seen.add(label);
    const anchor = idx === 0 ? "start" : idx === ratios.length - 1 ? "end" : "middle";
    out.push({ x: xOf(sec), label, anchor });
  });
  return out;
});

const activePoint = computed(() => {
  if (hoverIdx.value === null || !props.timeline.length) return null;
  return props.timeline[hoverIdx.value] ?? null;
});

function onMouseMove(e: MouseEvent) {
  if (!props.timeline.length) return;
  const svg = e.currentTarget as SVGSVGElement;
  const rect = svg.getBoundingClientRect();
  const relX = ((e.clientX - rect.left) / Math.max(1, rect.width)) * widthPx.value;
  const clamped = Math.min(PAD_L + plotW.value, Math.max(PAD_L, relX));
  const targetSec = ((clamped - PAD_L) / plotW.value) * maxSec.value;
  let bestIdx = 0;
  let bestDist = Infinity;
  for (let i = 0; i < props.timeline.length; i++) {
    const d = Math.abs(props.timeline[i].sec - targetSec);
    if (d < bestDist) {
      bestDist = d;
      bestIdx = i;
    }
  }
  hoverIdx.value = bestIdx;
}

function onMouseLeave() {
  hoverIdx.value = null;
}

const tooltipStyle = computed(() => {
  if (!activePoint.value) return {};
  const xPct = (xOf(activePoint.value.sec) / Math.max(1, widthPx.value)) * 100;
  return xPct > 65
    ? { right: `${Math.max(2, 100 - xPct + 2)}%` }
    : { left: `${Math.min(72, xPct + 2)}%` };
});

function updateSize() {
  const el = canvasRef.value;
  if (!el) return;
  const rect = el.getBoundingClientRect();
  if (rect.width > 40 && rect.height > 40) {
    widthPx.value = Math.round(rect.width);
    heightPx.value = Math.round(rect.height);
  }
}

onMounted(() => {
  updateSize();
  if (typeof ResizeObserver !== "undefined" && canvasRef.value) {
    ro = new ResizeObserver(updateSize);
    ro.observe(canvasRef.value);
  }
});

onUnmounted(() => {
  if (ro) ro.disconnect();
});
</script>

<template>
  <div class="curve-card" :class="{ embedded }">
    <div class="curve-head">
      <span class="curve-title">{{ isHeal ? "秒疗曲线" : "秒伤曲线" }}</span>
      <div class="curve-legend">
        <span class="legend-item">
          <i class="lg-dot" :class="isHeal ? 'lg-inst-heal' : 'lg-inst'" />
          {{ isHeal ? "瞬时HPS" : "瞬时DPS" }}
        </span>
        <span class="legend-item">
          <i class="lg-dot lg-realtime" />
          {{ isHeal ? "实时秒疗" : "实时秒伤" }}
        </span>
        <span v-if="shouldShowRdps" class="legend-item">
          <i class="lg-dot lg-rdps" />实时rDPS
        </span>
      </div>
    </div>

    <div v-if="!hasData" class="muted curve-empty">
      暂无战斗曲线数据（开始战斗或加载回放后自动绘制）
    </div>

    <div v-else ref="canvasRef" class="curve-canvas">
      <svg
        :viewBox="`0 0 ${widthPx} ${heightPx}`"
        class="chart-svg"
        @mousemove="onMouseMove"
        @mouseleave="onMouseLeave"
      >
        <defs>
          <linearGradient :id="gradId" x1="0" y1="0" x2="0" y2="1">
            <stop
              offset="0%"
              :stop-color="isHeal ? '#34d399' : '#5b8def'"
              stop-opacity="0.28"
            />
            <stop
              offset="100%"
              :stop-color="isHeal ? '#34d399' : '#5b8def'"
              stop-opacity="0.02"
            />
          </linearGradient>
        </defs>

        <g v-for="(t, idx) in yTicks" :key="idx">
          <line
            :x1="PAD_L"
            :x2="PAD_L + plotW"
            :y1="t.y"
            :y2="t.y"
            stroke="rgba(255,255,255,0.07)"
            stroke-width="1"
          />
          <text
            :x="PAD_L - 8"
            :y="t.y + 3"
            text-anchor="end"
            fill="rgba(255,255,255,0.52)"
            font-size="10"
          >
            {{ t.label }}
          </text>
        </g>

        <g v-for="(xt, idx) in xTicks" :key="idx">
          <text
            :x="xt.x"
            :y="heightPx - 6"
            :text-anchor="xt.anchor"
            fill="rgba(255,255,255,0.52)"
            font-size="10"
          >
            {{ xt.label }}
          </text>
        </g>

        <path v-if="instArea" :d="instArea" :fill="`url(#${gradId})`" />
        <path
          :d="instPath"
          fill="none"
          :stroke="isHeal ? '#34d399' : '#5b8def'"
          stroke-width="1.5"
          stroke-linejoin="round"
        />
        <path
          v-if="shouldShowRdps"
          :d="rdpsPath"
          fill="none"
          stroke="#c084fc"
          stroke-width="1.5"
          stroke-dasharray="4 3"
        />
        <path
          :d="rtPath"
          fill="none"
          stroke="#facc15"
          stroke-width="1.8"
          stroke-linejoin="round"
        />
        <circle
          v-for="pt in rtDots"
          :key="pt.sec"
          :cx="xOf(pt.sec)"
          :cy="yOf(getRealtime(pt))"
          r="2.2"
          fill="#facc15"
        />

        <g v-if="activePoint">
          <line
            :x1="xOf(activePoint.sec)"
            :x2="xOf(activePoint.sec)"
            :y1="PAD_T"
            :y2="PAD_T + plotH"
            stroke="rgba(255,255,255,0.35)"
            stroke-width="1"
            stroke-dasharray="2 2"
          />
          <circle
            :cx="xOf(activePoint.sec)"
            :cy="yOf(getInst(activePoint))"
            r="3.2"
            :fill="isHeal ? '#34d399' : '#5b8def'"
          />
          <circle
            :cx="xOf(activePoint.sec)"
            :cy="yOf(getRealtime(activePoint))"
            r="3.4"
            fill="#facc15"
          />
          <circle
            v-if="shouldShowRdps"
            :cx="xOf(activePoint.sec)"
            :cy="yOf(activePoint.rdps)"
            r="3.1"
            fill="#c084fc"
          />
        </g>
      </svg>

      <div v-if="activePoint" class="chart-tooltip" :style="tooltipStyle">
        <div class="tt-head">{{ fmtMMSS(activePoint.sec) }}</div>
        <div class="tt-row">
          <span :style="{ color: isHeal ? '#34d399' : '#60a5fa' }">
            {{ isHeal ? "瞬时HPS" : "瞬时DPS" }}
          </span>
          <strong>{{ fmtVal(getInst(activePoint)) }}</strong>
        </div>
        <div class="tt-row">
          <span style="color: #facc15">
            {{ isHeal ? "实时秒疗" : "实时秒伤" }}
          </span>
          <strong>{{ fmtVal(getRealtime(activePoint)) }}</strong>
        </div>
        <div v-if="shouldShowRdps" class="tt-row">
          <span class="color-rdps">实时rDPS</span>
          <strong>{{ fmtVal(activePoint.rdps) }}</strong>
        </div>
      </div>
    </div>
  </div>
</template>
