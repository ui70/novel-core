<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { Download } from '@lucide/vue'
import { bytes, dateTime, fmt, message, percent, time, useApi, useResource } from './dashboard'
import Empty from './Empty.vue'

interface Point {
  time: number
  requests: number
  errors: number
  avg_ms: number
  media_bytes: number
}
const { now, instance } = defineProps<{now: number; instance?: string}>()
const days = ref(1)
const comparison = ref(0)
const range = computed(() => comparison.value ? (days.value === 1 && comparison.value === 1 ? 7 : 30) : days.value)
const metric = ref<'requests' | 'errors' | 'avg_ms' | 'media_bytes'>('requests')
const cursor = ref<number>()
const api = useApi()
const exporting = ref(false)
const exportError = ref('')
const query = computed(() => 'days=' + range.value + (instance ? '&key=' + encodeURIComponent(instance) : ''))
const { data, error } = useResource<{series: Point[]}>(
  () => 'history?' + query.value,
  () => Math.floor(now / 60)
)
async function exportCSV() {
  exporting.value = true
  exportError.value = ''
  try {
    await api.downloadCsv('history.csv?' + query.value, 'novel-core-' + (instance ? instance.slice(0,8) : 'all') + '-' + days.value + 'd.csv')
  } catch (e) { exportError.value = message(e) }
  finally { exporting.value = false }
}
watch(days, () => comparison.value = 0)
watch([days, metric, comparison], () => cursor.value = undefined)
function period(offset: number) {
  const points = data.value?.series ?? []
  // Omit the current partial hour when comparing equal windows.
  if (!comparison.value) return points
  const end = points.length - 1 - offset * 24
  return points.slice(end - days.value * 24, end)
}
const series = computed(() => period(0))
const baseline = computed(() => comparison.value ? period(comparison.value) : [])
function aggregate(points: Point[]) {
  let requests = 0, errors = 0, elapsed = 0, media_bytes = 0
  for (const p of points) {
    requests += p.requests
    errors += p.errors
    elapsed += p.requests * p.avg_ms
    media_bytes += p.media_bytes
  }
  return {time: points[0]?.time, requests, errors, media_bytes, avg_ms: requests ? elapsed / requests : 0}
}
const totals = computed(() => aggregate(series.value))
const previous = computed(() => aggregate(baseline.value))
const hours = computed(() => days.value === 1 ? 1 : days.value === 7 ? 6 : 24)
function group(points: Point[]) {
  const groups = []
  for (let i = 0; i < points.length; i += hours.value) {
    groups.push(aggregate(points.slice(i, i + hours.value)))
  }
  return groups
}
const bars = computed(() => group(series.value))
const reference = computed(() => group(baseline.value))
const max = computed(() => Math.max(1, ...bars.value.concat(reference.value).map(p => p[metric.value])))
const selected = computed(() => cursor.value ?? bars.value.length - 1)
const current = computed(() => bars.value[selected.value])
const prior = computed(() => reference.value[selected.value])
const change = computed(() => {
  const base = previous.value[metric.value]
  if (!base || (metric.value === 'avg_ms' && !totals.value.requests)) return '无可比基准'
  const diff = totals.value[metric.value] - base
  return '较基期 ' + (diff > 0 ? '+' : '') + percent(diff, base)
})
const value = (p: Point) => metric.value === 'media_bytes' ? bytes(p.media_bytes)
  : metric.value === 'avg_ms' ? (p.requests ? fmt(p.avg_ms) + ' ms' : '—') : fmt(p[metric.value]) + ' 次'
const tick = (p: Point) => days.value === 1 ? time(p.time, false)
  : new Date(p.time * 1000).toLocaleDateString('zh-CN', {month:'numeric', day:'numeric'})
</script>

<template>
  <section :class="instance ? 'inline-history' : 'panel'">
    <header>
      <h2>历史统计</h2>
      <div class="tools">
        <select v-model="days" aria-label="历史统计时间范围" :disabled="exporting">
          <option :value="1">近 24 小时</option>
          <option :value="7">近 7 天</option>
          <option :value="30">近 30 天</option>
        </select>
        <select v-if="days !== 30" v-model="comparison" aria-label="对比时段" :disabled="exporting">
          <option :value="0">不对比</option>
          <option :value="days">上一时段</option>
          <option v-if="days === 1" :value="7">上周同期</option>
        </select>
        <button v-if="!comparison" class="secondary" :disabled="exporting" @click="exportCSV">
          <Download />{{ exporting ? '正在导出' : '导出 CSV' }}
        </button>
      </div>
    </header>
    <p v-if="days === 30">历史保留 30 天，切换至 24 小时或 7 天可对比时段。</p>
    <p v-if="comparison">按完整小时对比，不含当前小时。关闭对比后可导出原始数据。</p>
    <div v-if="exportError" class="alert" role="alert">{{ exportError }}</div>
    <div v-if="error" class="alert" role="alert">{{ error }}</div>
    <Empty v-else-if="!data">正在读取历史记录</Empty>
    <Empty v-else-if="!totals.requests && !totals.media_bytes && !previous.requests && !previous.media_bytes">所选时段暂无记录</Empty>
    <template v-else>
      <div class="totals">
        <div><small>请求总量</small><b>{{ fmt(totals.requests) }}</b></div>
        <div><small>失败率</small><b>{{ percent(totals.errors, totals.requests) }}</b></div>
        <div><small>平均响应</small><b>{{ totals.requests ? fmt(totals.avg_ms) + ' ms' : '—' }}</b></div>
        <div><small>媒体传输</small><b>{{ bytes(totals.media_bytes) }}</b></div>
      </div>
      <header>
        <select v-model="metric" aria-label="历史统计指标">
          <option value="requests">请求数</option><option value="errors">失败数</option>
          <option value="avg_ms">平均响应</option><option value="media_bytes">媒体传输</option>
        </select>
        <small v-if="comparison" class="comparison">
          <span>本期 {{ value(totals) }}</span>
          <span>基期 {{ value(previous) }}</span>
          {{ change }}
        </small>
        <small>{{ hours }} 小时 / 组</small>
      </header>
      <div class="bars" @pointerleave="cursor = undefined">
        <button v-for="(p, i) in bars" :key="p.time" :aria-label="dateTime(p.time) + ' ' + value(p) + (reference[i] ? ' 基期 ' + value(reference[i]) : '')"
          :class="{selected: p === current}" @pointerenter="cursor = i" @focus="cursor = i" @click="cursor = i">
          <span :style="{height: p[metric] / max * 100 + '%'}"></span>
          <span v-if="reference[i]" :style="{height: reference[i][metric] / max * 100 + '%'}"></span>
        </button>
      </div>
      <div class="axis">
        <small v-for="n in [0, 1, 2, 3]" :key="n">{{ tick(bars[Math.round(n * (bars.length - 1) / 3)]) }}</small>
      </div>
      <div v-if="current" class="caption">
        <small>{{ comparison ? '本期 ' : '' }}{{ dateTime(current.time) }} 起</small> <b>{{ value(current) }}</b>
      </div>
      <div v-if="prior" class="caption">
        <small>基期 {{ dateTime(prior.time) }} 起</small> <b>{{ value(prior) }}</b>
      </div>
    </template>
  </section>
</template>

<style scoped>
.inline-history { border-top:1px solid var(--line); margin-top:18px; padding-top:18px }
.totals { display:grid; grid-template-columns:repeat(4,minmax(0,1fr)); gap:12px; margin-bottom:22px }
b { display:block; font-size:17px }
.bars { display:flex; height:110px; border-bottom:1px solid var(--line); background:linear-gradient(var(--line) 1px, transparent 1px) 0 0/100% 50% }
.bars button { align-items:end; flex:1; min-width:0; padding:0 1px; gap:0 }
.bars span { display:block; width:min(100%,30px); border-radius:3px 3px 0 0; background:var(--accent); opacity:.7 }
.tools, .comparison { display:flex; flex-wrap:wrap; gap:8px }
.comparison span::before { content:''; display:inline-block; width:9px; height:9px; margin-right:4px; border-radius:2px; background:var(--accent) }
.bars span + span, .comparison span + span::before { background:var(--amber) }
.bars .selected span { opacity:1 }
.axis, .caption { display:flex; flex-wrap:wrap; align-items:center; justify-content:space-between; padding-top:8px }
@media(max-width:560px) { .totals { grid-template-columns:repeat(2,minmax(0,1fr)) } }
</style>
