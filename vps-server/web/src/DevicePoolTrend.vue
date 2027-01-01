<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { dateTime, duration, fmt, time, useResource } from './dashboard'
import Empty from './Empty.vue'

const { now } = defineProps<{now:number}>()
const metrics = {
  loaded: '已加载', devices: '设备总数', low: '低于下限', abnormal: '异常', refilling: '补充中',
}
type Metric = keyof typeof metrics
const compact: Record<Metric, string> = {
  loaded:'池数', devices:'设备', low:'偏低', abnormal:'异常', refilling:'补充',
}
type Sample = {time:number} & Record<Metric, number | null>
const metric = ref<Metric>('devices')
const hours = ref(1)
const { data, error, reload } = useResource<{step_secs:number; series:Sample[]}>(
  () => 'pools/history?hours=' + hours.value, () => Math.floor(now / 60)
)
const series = computed(() => data.value?.series ?? [])
const end = computed(() => series.value.length - 1)
const cursor = ref<number>()
watch(hours, () => cursor.value = undefined)
const index = computed(() => Math.min(cursor.value ?? end.value, end.value))
const selected = computed(() => series.value[index.value])
const value = (n:number | null) => n === null ? '无采样' : fmt(n)
const readout = computed(() => selected.value &&
  dateTime(selected.value.time) + ' · ' + metrics[metric.value] + ' ' + value(selected.value[metric.value]))
const stamp = (t:number) => hours.value === 168
  ? new Date(t * 1000).toLocaleDateString('zh-CN', {month:'numeric', day:'numeric'}) : time(t, false)
const x = (i:number) => end.value > 0 ? 100 * i / end.value : 50
const max = computed(() => 2 * Math.ceil(Math.max(1, ...series.value.map(p => p[metric.value] ?? 0)) / 2))
const y = (n:number) => 100 - n * 100 / max.value
const line = computed(() => {
  let path = ''
  series.value.forEach((row,i) => {
    const n = row[metric.value]
    if (n === null) return
    const point = x(i) + ' ' + y(n)
    // Round caps keep a single observation visible between missing samples.
    if (series.value[i-1]?.[metric.value] == null) path += 'M' + point
    path += 'L' + point
  })
  return path
})
function locate(event:PointerEvent) {
  const bounds = (event.currentTarget as HTMLElement).getBoundingClientRect()
  cursor.value = Math.max(0, Math.min(end.value, Math.round((event.clientX - bounds.left) * end.value / bounds.width)))
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>设备池趋势</h2>
      <select v-model="hours" aria-label="设备池趋势时间范围">
        <option :value="1">近 1 小时</option>
        <option :value="24">近 24 小时</option>
        <option :value="168">近 7 天</option>
      </select>
    </header>
    <div class="metrics" role="group" aria-label="趋势指标">
      <button v-for="(label,key) in metrics" :key="key" :aria-label="label" :aria-pressed="metric === key" @click="metric = key">
        <span>{{ label }}</span><span class="compact">{{ compact[key] }}</span>
      </button>
    </div>
    <p v-if="error" role="alert" class="alert">{{ error }} <button class="link" @click="reload">重试</button></p>
    <template v-if="data && selected && line">
      <p class="readout"><small>{{ dateTime(selected.time) }}</small><span>{{ metrics[metric] }} <b>{{ value(selected[metric]) }}</b></span></p>
      <div class="plot" role="slider" tabindex="0" :aria-label="metrics[metric] + '趋势，使用左右键查看'"
        :aria-valuemin="0" :aria-valuemax="end" :aria-valuenow="index" :aria-valuetext="readout"
        @pointerdown="locate" @pointermove="locate" @pointerleave="($event.pointerType === 'mouse') && (cursor = undefined)"
        @keydown.left.prevent="cursor = Math.max(0,index-1)" @keydown.right.prevent="cursor = Math.min(end,index+1)"
        @keydown.home.prevent="cursor = 0" @keydown.end.prevent="cursor = end" @blur="cursor = undefined">
        <div v-for="n in [0,1,2]" :key="n" class="guide" :style="{bottom:n*50+'%'}">
          <small>{{ fmt(max*n/2) }}</small>
        </div>
        <svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true"><path :d="line" /></svg>
        <span class="cursor" :style="{left:x(index)+'%'}">
          <i v-if="selected[metric] !== null" :style="{top:y(selected[metric]!)+'%'}"></i>
        </span>
        <div class="axis"><small>{{ stamp(series[0].time) }}</small><small v-if="end">{{ stamp(series[end].time) }}</small></div>
      </div>
      <small>每 {{ duration(data.step_secs) }} 显示最后一次采样，空白处无数据。</small>
    </template>
    <Empty v-else-if="!error">{{ data ? '该时段暂无采样' : '正在读取趋势…' }}</Empty>
  </section>
</template>

<style scoped>
.metrics, .readout, .axis { display:flex; align-items:center; flex-wrap:wrap; gap:6px }
.metrics button { font-size:max(13px,.9rem); min-height:38px; border-radius:9px; padding:5px 10px; color:var(--muted) }
.metrics button[aria-pressed="true"] { color:var(--accent); background:var(--tint); font-weight:600 }
.compact { display:none }
@media(max-width:520px) {
  .metrics { display:grid; grid-template-columns:repeat(5,minmax(0,1fr)); gap:2px; background:var(--surface); padding:3px; border-radius:12px }
  .metrics button { padding:4px 0; min-width:0; min-height:40px }
  .metrics span:first-child { display:none }
  .compact { display:inline }
}
.readout, .axis { justify-content:space-between }
.readout { background:var(--surface); padding:8px 12px; border-radius:10px }
.readout b { color:var(--accent); margin-left:5px }
.plot { position:relative; height:148px; margin:26px 8px 40px 54px; touch-action:pan-y; cursor:crosshair }
.plot svg { position:absolute; width:100%; height:100%; overflow:visible }
path { fill:none; stroke:var(--accent); stroke-width:2.5; stroke-linecap:round; stroke-linejoin:round; vector-effect:non-scaling-stroke }
.guide { position:absolute; width:100%; border-top:1px dashed var(--line) }
.guide small { position:absolute; right:calc(100% + 8px); transform:translateY(-50%); white-space:nowrap }
.axis { position:absolute; top:calc(100% + 9px); width:100% }
.cursor { position:absolute; height:100%; border-left:1px dashed var(--accent) }
.cursor i { position:absolute; left:-.5px; width:10px; height:10px; transform:translate(-50%,-50%); background:var(--accent); border:2px solid var(--panel); border-radius:50% }
</style>
