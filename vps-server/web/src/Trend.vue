<script setup lang="ts">
import { computed, ref } from 'vue'
import { fmt, time, type Minute } from './dashboard'

const { now, series, errorsOnly } = defineProps<{ now: number; series: Minute[]; errorsOnly?: boolean }>()
const range = ref(60)
const cursor = ref<number>()
const points = computed(() => {
  const samples = new Map(series.map(point => [point.minute, point]))
  return Array.from({length: range.value}, (_, index) => {
    const minute = (Math.floor(now / 60) - range.value + 1 + index) * 60
    return samples.get(minute) ?? { minute, requests: 0, errors: 0 }
  })
})
const peak = computed(() => Math.max(...points.value.map(p => p.requests)))
const ceiling = computed(() => Math.max(1, Math.ceil(peak.value / 4)) * 4)
const x = (index: number) => (index + 0.5) * 100 / range.value
const height = (value: number) => value ? 'max(2px, ' + value * 100 / ceiling.value + '%)' : '0'
const labels = computed(() => [0, 1, 2, 3, 4].map(i => Math.round(i * (range.value - 1) / 4)))
const point = computed(() => cursor.value === undefined ? undefined : points.value[cursor.value])

function locate(event: PointerEvent) {
  const rect = (event.currentTarget as HTMLElement).getBoundingClientRect()
  cursor.value = Math.max(0, Math.min(range.value - 1, Math.floor((event.clientX - rect.left) / rect.width * range.value)))
}

function step(direction: number) {
  cursor.value = Math.max(0, Math.min((cursor.value ?? range.value - 1) + direction, range.value - 1))
}
</script>

<template>
  <section class="panel trend">
    <header>
      <h2>{{ errorsOnly ? '错误趋势' : '请求趋势' }}</h2>
      <select v-model="range" aria-label="趋势时间范围" @change="cursor = undefined">
        <option v-for="n in [15, 30, 60]" :key="n" :value="n">近 {{ n }} 分钟</option>
      </select>
    </header>
    <p class="legend"><span v-if="!errorsOnly">全部请求</span><span class="error-key">失败请求</span><small>次 / 分钟</small></p>
    <div class="plot" :class="{errors:errorsOnly}" role="slider" :aria-label="errorsOnly ? '按分钟查看失败请求量' : '按分钟查看请求量'" tabindex="0"
      :aria-valuemin="0" :aria-valuemax="range - 1" :aria-valuenow="cursor ?? range - 1"
      :aria-valuetext="point && time(point.minute, false) + (errorsOnly ? '' : ' 请求 ' + point.requests) + ' 失败 ' + point.errors"
      @focus="cursor = range - 1" @blur="cursor = undefined"
      @keydown.left.prevent="step(-1)" @keydown.right.prevent="step(1)"
      @pointermove="locate" @pointerdown="locate" @pointerleave="cursor = undefined">
      <div v-for="n in [0, 1, 2, 3, 4]" :key="n" class="gridline" :style="{bottom: n * 25 + '%'}">
        <small>{{ Intl.NumberFormat('en', {notation:'compact'}).format(ceiling * n / 4) }}</small>
      </div>
      <div class="bars" aria-hidden="true">
        <div v-for="(sample, i) in points" :key="sample.minute" :class="{highlight: i === cursor || sample.requests === peak}">
          <i v-if="!errorsOnly" :style="{height:height(sample.requests)}" />
          <i class="failed" :style="{height:height(sample.errors)}" />
        </div>
      </div>
      <small v-for="i in labels" :key="i" class="tick" :style="{left:x(i)+'%'}">
        {{ time(points[i].minute, false) }}
      </small>
      <span v-if="!points.some(p => p.requests) && !point" class="empty-trend">{{ errorsOnly ? '该时段无失败请求' : '该时段暂无请求' }}</span>
      <div v-if="point && cursor !== undefined" class="cursor" :style="{left: x(cursor) + '%'}">
        <div :class="{flip: x(cursor) > 50}">
          <b>{{ time(point.minute, false) }}</b>
          <span v-if="!errorsOnly">全部 {{ fmt(point.requests) }}</span>
          <span>失败 {{ fmt(point.errors) }}</span>
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.legend, .legend span { display:flex; align-items:center; gap:16px; color:var(--muted); font-size:12px }
.legend span { gap:6px }
.legend span::before { content:''; background:var(--accent); width:6px; height:12px; border-radius:2px }
.legend .error-key::before { background:var(--red) }
.plot.errors { --accent:var(--red) }
.legend small { margin-left:auto }
.plot { position:relative; height:164px; margin:32px 16px 32px 36px; cursor:crosshair; touch-action:pan-y }
.bars { position:absolute; inset:0; display:flex }
.bars div { position:relative; flex:1 }
.bars i { position:absolute; bottom:0; inset-inline:0; margin:auto; width:min(65%,12px); border-radius:4px 4px 0 0;
  background:color-mix(in srgb,var(--accent) 55%,var(--panel)) }
.highlight i { background:var(--accent) }
.bars .failed { background:var(--red) }
.errors .bars div:not(.highlight) i { opacity:.6 }
.gridline { position:absolute; width:100%; border-top:1px dashed var(--line) }
.plot small { white-space:nowrap }
.gridline small { position:absolute; right:calc(100% + 10px); transform:translateY(-50%) }
.tick { position:absolute; top:calc(100% + 10px); transform:translateX(-50%) }
.empty-trend { position:absolute; inset:50% auto auto 50%; transform:translate(-50%, -50%); background:var(--panel); padding:6px; color:var(--muted); white-space:nowrap }
.cursor { position:absolute; height:100%; border-left:1px dashed var(--accent); pointer-events:none }
.cursor div { position:absolute; left:8px; top:12%; padding:10px 14px; background:var(--panel); border:1px solid var(--line); border-radius:8px; box-shadow:var(--shadow); white-space:nowrap; display:grid; gap:4px; font-size:12px }
.cursor div.flip { left:auto; right:8px }
@media (max-width:740px) {
  .plot { height:130px; margin:24px 16px 28px 27px }
  .plot small { font-size:11px }
  .legend { gap:12px; margin:8px 0 0 }
  .cursor div { padding:7px 9px }
}
@media (max-width:360px) {
  .tick:nth-of-type(even) { display:none }
}
</style>
