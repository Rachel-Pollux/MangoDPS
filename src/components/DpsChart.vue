<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";

export interface TimelinePoint {
  sec: number;
  adps: number;
  rdps: number;
  ndps: number;
  inst_adps: number;
  inst_rdps: number;
}

const props = defineProps<{
  timeline: TimelinePoint[];
}>();

const chartMode = ref<"cum" | "inst">("cum");
const hoverIdx = ref<number | null>(null);
const canvasRef = ref<HTMLElement | null>(null);
const widthPx = ref(440);
const heightPx = ref(185);
let ro: ResizeObserver | null = null;

const PAD_L = 48;
const PAD_R = 14;
const PAD_T = 14;
const PAD_B = 24;

const plotW = computed(() => Math.max(40, widthPx.value - PAD_L - PAD_R));
const plotH = computed(() => Math.max(40, heightPx.value - PAD_T - PAD_B));

function fmtShort(n: number): string {
  if (!Number.isFinite(n)) return "0";
  const abs = Math.abs(n);
  if (abs >= 1e8) return (n / 1e8).toFixed(1) + "亿";
  if (abs >= 1e4) return (n / 1e4).toFixed(1) + "万";
  return Math.round(n).toString();
}

function fmtSec(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return m > 0 ? `${m}:${String(r).padStart(2, "0")}` : `${r}s`;
}

const hasData = computed(() => props.timeline.length > 0);

const hasConcertoDiff = computed(() =>
  props.timeline.some((pt) => Math.abs(pt.adps - pt.ndps) > 1)
);

const maxY = computed(() => {
  if (!props.timeline.length) return 1000;
  // 累计模式下若数据足够长，跳过开局前 2 秒的极端尖峰，避免整条稳态曲线被压扁在底部
  const sample =
    chartMode.value === "cum" && props.timeline.length >= 6
      ? props.timeline.filter((pt) => pt.sec >= 2)
      : props.timeline;
  const target = sample.length ? sample : props.timeline;
  let m = 0;
  for (const pt of target) {
    if (chartMode.value === "cum") {
      m = Math.max(m, pt.adps, pt.rdps, pt.ndps);
    } else {
      m = Math.max(m, pt.inst_adps, pt.inst_rdps);
    }
  }
  return Math.max(100, m * 1.15);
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
  return PAD_T + plotH.value - Math.min(1, Math.max(0, val / maxY.value)) * plotH.value;
}

function makePath(getter: (pt: TimelinePoint) => number): string {
  if (!props.timeline.length) return "";
  return props.timeline
    .map((pt, i) => `${i === 0 ? "M" : "L"}${xOf(pt.sec).toFixed(1)},${yOf(getter(pt)).toFixed(1)}`)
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

const adpsPath = computed(() =>
  makePath((pt) => (chartMode.value === "cum" ? pt.adps : pt.inst_adps))
);
const rdpsPath = computed(() =>
  makePath((pt) => (chartMode.value === "cum" ? pt.rdps : pt.inst_rdps))
);
const ndpsPath = computed(() => makePath((pt) => pt.ndps));

const adpsArea = computed(() =>
  makeArea((pt) => (chartMode.value === "cum" ? pt.adps : pt.inst_adps))
);

const yTicks = computed(() => {
  const m = maxY.value;
  return [0, 0.5, 1].map((r) => ({
    y: PAD_T + plotH.value * (1 - r),
    label: fmtShort(m * r),
  }));
});

const xTicks = computed(() => {
  if (!props.timeline.length) return [];
  const last = props.timeline[props.timeline.length - 1].sec;
  if (last <= 1) return [{ x: xOf(last), label: fmtSec(last) }];
  const mid = Math.round(last / 2);
  return [
    { x: xOf(0), label: "0s" },
    { x: xOf(mid), label: fmtSec(mid) },
    { x: xOf(last), label: fmtSec(last) },
  ];
});

const activePoint = computed(() => {
  if (hoverIdx.value === null || !props.timeline.length) return null;
  return props.timeline[hoverIdx.value] ?? null;
});

function onMouseMove(e: MouseEvent) {
  if (!props.timeline.length) return;
  const svg = e.currentTarget as SVGSVGElement;
  const rect = svg.getBoundingClientRect();
  const relX = e.clientX - rect.left;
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
  const alignRight = xPct > 65;
  return alignRight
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
  <div class="chart-wrap">
    <div class="chart-bar">
      <div class="chart-legend">
        <span class="legend-item"><i class="lg-dot lg-adps" />aDPS</span>
        <span class="legend-item"><i class="lg-dot lg-rdps" />rDPS</span>
        <span v-if="chartMode === 'cum' && hasConcertoDiff" class="legend-item">
          <i class="lg-dash" />无协奏基线
        </span>
      </div>
      <div class="chart-switch">
        <button
          class="mini-btn"
          :class="{ active: chartMode === 'cum' }"
          @click="chartMode = 'cum'"
        >
          累计
        </button>
        <button
          class="mini-btn"
          :class="{ active: chartMode === 'inst' }"
          @click="chartMode = 'inst'"
        >
          瞬时 3s
        </button>
      </div>
    </div>

    <div v-if="!hasData" class="muted empty-tip">
      暂无战斗曲线数据（开始抓包或加载回放后自动绘制）
    </div>

    <div v-else ref="canvasRef" class="chart-canvas">
      <svg
        :viewBox="`0 0 ${widthPx} ${heightPx}`"
        class="chart-svg"
        @mousemove="onMouseMove"
        @mouseleave="onMouseLeave"
      >
        <defs>
          <linearGradient id="adpsFill" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#3b82f6" stop-opacity="0.30" />
            <stop offset="100%" stop-color="#3b82f6" stop-opacity="0.02" />
          </linearGradient>
        </defs>

        <g v-for="t in yTicks" :key="t.label">
          <line
            :x1="PAD_L"
            :x2="PAD_L + plotW"
            :y1="t.y"
            :y2="t.y"
            stroke="rgba(255,255,255,0.08)"
            stroke-width="1"
          />
          <text
            :x="PAD_L - 6"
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
            :y="heightPx - 7"
            text-anchor="middle"
            fill="rgba(255,255,255,0.52)"
            font-size="10"
          >
            {{ xt.label }}
          </text>
        </g>

        <path v-if="adpsArea" :d="adpsArea" fill="url(#adpsFill)" />
        <path
          v-if="chartMode === 'cum' && hasConcertoDiff"
          :d="ndpsPath"
          fill="none"
          stroke="rgba(251,191,36,0.75)"
          stroke-width="1.3"
          stroke-dasharray="4 3"
        />
        <path :d="adpsPath" fill="none" stroke="#60a5fa" stroke-width="2" />
        <path :d="rdpsPath" fill="none" stroke="#c084fc" stroke-width="2" />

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
            :cy="yOf(chartMode === 'cum' ? activePoint.adps : activePoint.inst_adps)"
            r="3.4"
            fill="#60a5fa"
          />
          <circle
            :cx="xOf(activePoint.sec)"
            :cy="yOf(chartMode === 'cum' ? activePoint.rdps : activePoint.inst_rdps)"
            r="3.4"
            fill="#c084fc"
          />
        </g>
      </svg>

      <div v-if="activePoint" class="chart-tooltip" :style="tooltipStyle">
        <div class="tt-head">{{ fmtSec(activePoint.sec) }}</div>
        <div class="tt-row">
          <span class="color-adps">aDPS</span>
          <strong>
            {{ fmtShort(chartMode === "cum" ? activePoint.adps : activePoint.inst_adps) }}/s
          </strong>
        </div>
        <div class="tt-row">
          <span class="color-rdps">rDPS</span>
          <strong>
            {{ fmtShort(chartMode === "cum" ? activePoint.rdps : activePoint.inst_rdps) }}/s
          </strong>
        </div>
        <div v-if="chartMode === 'cum' && hasConcertoDiff" class="tt-row">
          <span style="color: #fbbf24">无协奏</span>
          <strong>{{ fmtShort(activePoint.ndps) }}/s</strong>
        </div>
      </div>
    </div>
  </div>
</template>
