<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { bytes, dateTime, duration, fmt, time, useResource } from './dashboard'
import Empty from './Empty.vue'

const { now } = defineProps<{now:number}>()
const hours = ref(1)
const cursor = ref<number>()
const charts = [
  {title:'资源使用率', lines:[
    ['cpu_percent','CPU','accent'], ['memory_percent','内存','violet'], ['disk_percent','磁盘','amber'],
  ]},
  {title:'网络速率', lines:[['rx_bps','下行','accent'], ['tx_bps','上行','green']]},
] as const
type Metric = typeof charts[number]['lines'][number][0]
type Sample = {time:number} & Record<Metric, number | null>
interface History {step_secs:number; series:Sample[]}
function localMinute(unix:number) {
  const date = new Date(unix * 1000)
  return new Date(date.getTime() - date.getTimezoneOffset() * 60000).toISOString().slice(0,16)
}
const from = ref(localMinute(now - 3600))
const until = ref(localMinute(now))
const applied = ref('')
const query = computed(() => hours.value ? 'resources?hours=' + hours.value : applied.value)
const invalid = computed(() => {
  const a = Date.parse(from.value) / 1000
  const b = Date.parse(until.value) / 1000
  return !(a >= Math.floor(now / 60) * 60 - 604800 && a < b && b <= now)
})
function applyRange() {
  if (invalid.value) return
  const url = 'resources?start=' + Date.parse(from.value) / 1000 + '&end=' + Date.parse(until.value) / 1000
  if (applied.value === url) reload()
  else applied.value = url
}
const { data, error, reload } = useResource<History>(() => query.value, () => hours.value ? Math.floor(now / 60) : 0)
watch([from, until], () => applied.value = '')
watch(query, () => cursor.value = undefined)
const series = computed(() => data.value?.series ?? [])
const end = computed(() => series.value.length - 1)
const selected = computed(() => series.value[cursor.value ?? end.value])
const labels = computed(() => [...new Set([0, 1, 2, 3, 4].map(i => Math.round(end.value * i / 4)))])
const x = (i:number) => i * 100 / Math.max(end.value, 1)
const stamp = (unix:number) => (data.value?.step_secs ?? 0) === 3600
  ? new Date(unix * 1000).toLocaleDateString('zh-CN',{month:'numeric',day:'numeric'})
  : time(unix, data.value?.step_secs === 30)
const value = (n:number | null, network:boolean) =>
  n === null ? '—' : network ? bytes(n) + '/s' : fmt(n) + '%'
const readout = computed(() => {
  const p = selected.value
  return p && [dateTime(p.time), ...charts.flatMap((chart,i) =>
    chart.lines.map(([key,name]) => name + ' ' + value(p[key], i === 1)))].join('，')
})

const plots = computed(() => charts.map((chart, index) => {
  const network = index === 1
  const max = network ? Math.max(2, ...series.value.map(p => Math.max(p.rx_bps ?? 0,p.tx_bps ?? 0))) : 100
  const lines = chart.lines.map(([key,name,color]) => {
    // Start a new path at each gap. A round zero-length stroke shows isolated readings.
    let path = ''
    series.value.forEach((p,i) => {
      const n = p[key]
      if (n === null) return
      const point = x(i) + ' ' + (100 - n * 100 / max)
      path += (series.value[i-1]?.[key] == null ? 'M' + point : '') + 'L' + point
    })
    return {key,name,color:'var(--' + color + ')',path}
  })
  return {title:chart.title, max, network, lines, empty:lines.every(line => !line.path)}
}))

function locate(event:PointerEvent) {
  const rect = (event.currentTarget as HTMLElement).getBoundingClientRect()
  cursor.value = Math.max(0, Math.min(end.value, Math.round((event.clientX - rect.left) / rect.width * end.value)))
}
function step(by:number) {
  cursor.value = Math.max(0, Math.min(end.value, (cursor.value ?? end.value) + by))
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>资源趋势</h2>
      <select v-model="hours" aria-label="资源趋势时间范围">
        <option :value="1">近 1 小时</option>
        <option :value="24">近 24 小时</option>
        <option :value="168">近 7 天</option>
        <option :value="0">自定义时段</option>
      </select>
    </header>
    <form v-if="!hours" @submit.prevent="applyRange">
      <label>开始时间
        <input class="secondary" type="datetime-local" v-model="from" required
          :min="localMinute(now - 604800)" :max="localMinute(now)">
      </label>
      <label>结束时间
        <input class="secondary" type="datetime-local" v-model="until" required
          :min="localMinute(now - 604800)" :max="localMinute(now)">
      </label>
      <button class="primary" :disabled="invalid">查看趋势</button>
      <small>按本地时间选择近 7 天内的时段。{{ invalid ? '请检查起止时间。' : '' }}</small>
    </form>
    <div v-if="error" role="alert" class="alert">{{ error }}</div>
    <template v-if="data && selected">
      <div class="summary">
        <small>每 {{ data.step_secs === 3600 ? '1 小时' : duration(data.step_secs) }} 取平均值，缺失时段留空</small>
        <small>时段起点 {{ dateTime(selected.time) }}</small>
      </div>
      <div class="plots">
        <div v-for="plot in plots" :key="plot.title">
          <div class="legend">
            <span v-for="line in plot.lines" :key="line.key">
              <i :style="{background:line.color}"></i>
              {{ line.name }} <b>{{ value(selected[line.key],plot.network) }}</b>
            </span>
          </div>
          <div class="plot" :class="{network:plot.network}" role="slider" :aria-label="plot.title + '，使用左右键查看'"
            tabindex="0" :aria-valuemin="0" :aria-valuemax="end" :aria-valuenow="cursor ?? end" :aria-valuetext="readout"
            @pointermove="locate" @pointerdown="locate" @pointerleave="($event.pointerType === 'mouse') && (cursor = undefined)" @blur="cursor = undefined"
            @keydown.left.prevent="step(-1)" @keydown.right.prevent="step(1)" @keydown.home.prevent="cursor = 0" @keydown.end.prevent="cursor = end">
            <div v-for="n in [0,1,2]" :key="n" class="gridline" :style="{bottom:n*50+'%'}">
              <small>{{ value(plot.max * n / 2, plot.network) }}</small>
            </div>
            <svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
              <path v-for="line in plot.lines" :key="line.key" :d="line.path" :stroke="line.color" />
            </svg>
            <div class="ticks">
              <small v-for="i in labels" :key="i" :style="{left:x(i)+'%'}">{{ stamp(series[i].time) }}</small>
            </div>
            <span v-if="plot.empty" class="blank">暂无采样</span>
            <span v-else-if="cursor !== undefined" class="cursor" :style="{left:x(cursor)+'%'}"></span>
          </div>
        </div>
      </div>
    </template>
    <Empty v-else-if="!error && query">{{ data ? '暂无采样' : '正在读取资源趋势…' }}</Empty>
  </section>
</template>

<style scoped>
form { display:flex; align-items:end; gap:12px; flex-wrap:wrap; margin-bottom:12px }
form label { display:grid; gap:5px; font-size:13px; min-width:0; flex:1 1 210px }
form small { flex-basis:100% }
input:focus-visible { outline:2px solid var(--accent) }
.summary, .legend, .legend span { display:flex; align-items:center; flex-wrap:wrap; gap:5px 14px }
.summary { justify-content:space-between; padding-bottom:13px; border-bottom:1px solid var(--line) }
.plots { display:grid; grid-template-columns:repeat(auto-fit,minmax(min(360px,100%),1fr)); gap:var(--gap); margin-top:16px }
.legend { font-size:12px; color:var(--muted) }
.legend span { gap:6px }
.legend i { width:8px; height:8px; border-radius:50% }
.legend b { color:var(--ink); font-weight:600 }
.plot { position:relative; height:150px; margin:26px 27px 30px 45px; touch-action:pan-y; cursor:crosshair; container-type:inline-size }
.network { margin-left:84px }
.plot svg { position:absolute; width:100%; height:100%; overflow:visible }
path { fill:none; stroke-width:2; stroke-linecap:round; stroke-linejoin:round; vector-effect:non-scaling-stroke }
.gridline { position:absolute; width:100%; border-top:1px dashed var(--line) }
.gridline small { position:absolute; right:calc(100% + 7px); transform:translateY(-50%); white-space:nowrap }
.ticks small { position:absolute; top:calc(100% + 10px); transform:translateX(-50%); white-space:nowrap }
.cursor { position:absolute; height:100%; border-left:1px dashed var(--muted) }
.blank { position:absolute; inset:50% auto auto 50%; transform:translate(-50%,-50%); background:var(--panel); padding:6px; color:var(--muted) }
@container (max-width:255px) { .ticks small:nth-child(even):not(:last-child) { display:none } }
@container (max-width:157px) { .ticks small:not(:first-child):not(:last-child) { display:none } }
</style>
