<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { ChevronRight } from '@lucide/vue'
import { bytes, dateTime, duration, fmt, percent, shortKey, time, useResource, type Dashboard } from './dashboard'
import Empty from './Empty.vue'
import InstanceDetail from './InstanceDetail.vue'
import Resources from './Resources.vue'

interface Minute { minute:number; requests:number; errors:number; bytes:number }
interface Upstream {
  name:string; requests:number; errors:number; avg_ms:number; last_seen:number|null
  circuit:'open'|'closed'|'disabled'|'half_open'; consecutive_failures:number; retry_after_secs:number
}
interface Traffic { total_bytes:number; instances:{key:string|null; bytes:number}[] }
interface Day {
  start:number; percent:number|null; up_secs:number; down_secs:number
  maintenance_secs:number; unobserved_secs:number
}

const { data } = defineProps<{data:Dashboard}>()
const { data:live, error:liveError } = useResource<{series:Minute[]; upstream:Upstream[]}>(
  () => 'analytics', () => data.now
)
const minutes = ref(60)
const series = computed(() => {
  const first = Math.floor((data.now - data.uptime_secs) / 60) * 60
  return (live.value?.series ?? []).slice(-minutes.value).filter(p => p.minute >= first)
})
const total = computed(() => series.value.reduce((sum,p) => ({
  requests:sum.requests + p.requests, errors:sum.errors + p.errors, bytes:sum.bytes + p.bytes,
}), { requests:0, errors:0, bytes:0 }))
const cursor = ref<number>()
watch(minutes, () => cursor.value = undefined)
const last = computed(() => series.value.length - 1)
const index = computed(() => Math.min(cursor.value ?? last.value, last.value))
const selected = computed(() => series.value[index.value])
const x = (i:number) => (i + .5) * 100 / series.value.length
const peak = computed(() => Math.max(0, ...series.value.map(p => p.requests)))
const maxBytes = computed(() => Math.max(0, ...series.value.map(p => p.bytes)))
const y = (n:number) => 60 - 57 * n / Math.max(1,peak.value)
const bar = (n:number) => 30 * n / Math.max(1,maxBytes.value)
const line = (key:'requests'|'errors') => series.value.map((p,i) => x(i) + ',' + y(p[key])).join(' ')
const labels = computed(() => [...new Set([0, Math.round(last.value / 2), last.value])])
function locate(event:PointerEvent) {
  const rect = (event.currentTarget as HTMLElement).getBoundingClientRect()
  cursor.value = Math.max(0, Math.min(last.value, Math.floor((event.clientX - rect.left) / rect.width * series.value.length)))
}
function describe(point:Minute) {
  return time(point.minute,false) + '，请求 ' + fmt(point.requests) + '，错误 ' + fmt(point.errors) + '，出站 ' + bytes(point.bytes)
}
const latency = computed(() => [
  { label:'P50', ms:data.metrics.p50_ms, color:'var(--accent)' },
  { label:'P95', ms:data.metrics.p95_ms, color:'var(--violet)' },
  { label:'P99', ms:data.metrics.p99_ms, color:'var(--amber)' },
])
function health(row:Upstream) {
  if (row.circuit === 'open') return { label:'已熔断', tone:'warn' }
  if (row.circuit === 'half_open') return { label:'半开探测', tone:'warn' }
  if (!row.last_seen) return { label:'未观测', tone:'idle' }
  if (data.now - row.last_seen > 900) return { label:'近期无观测', tone:'idle' }
  if (row.consecutive_failures) return { label:'连续失败 ' + row.consecutive_failures, tone:'warn' }
  return { label:'最近正常', tone:'' }
}

const days = ref(1)
const instance = ref('')
const { data:traffic, error:trafficError } = useResource<Traffic>(
  () => 'traffic?days=' + days.value, () => Math.floor(data.now / 60)
)
const notes = computed(() => new Map(data.instances.map(i => [i.key,i.note])))
const ranks = computed(() => (traffic.value?.instances ?? [])
  .filter((r): r is {key:string; bytes:number} => !!r.key && r.bytes > 0).slice(0,5))

const { data:availability, error:calendarError } = useResource<{percent:number|null; calendar:Day[]}>(
  () => 'availability?days=30', () => Math.floor(data.now / 60)
)
const chosen = ref<number>()
const calendar = computed(() => availability.value?.calendar ?? [])
const day = computed(() => calendar.value.find(d => d.start === chosen.value) ?? calendar.value.at(-1))
const utcDate = (d:Day) => new Date(d.start * 1000).toISOString().slice(0,10)
const ratio = (n:number|null) => n == null ? '—' : n.toFixed(3) + '%'
const states = ['未观测','可用','有维护','有中断']
const state = (d:Day) => d.down_secs ? 3 : d.maintenance_secs ? 2 : d.up_secs ? 1 : 0
</script>

<template>
  <div v-if="liveError" class="alert" role="alert">实时趋势与上游数据更新失败 · {{ liveError }}</div>
  <div class="monitor-grid lead">
    <section class="panel">
      <header>
        <h2>请求与出站流量</h2>
        <select v-model="minutes" aria-label="实时趋势时间范围">
          <option v-for="n in [15,30,60]" :key="n" :value="n">近 {{ n }} 分钟</option>
        </select>
      </header>
      <template v-if="selected">
        <div class="totals">
          <div><small><i></i>请求</small><strong>{{ fmt(total.requests) }}</strong></div>
          <div class="errors"><small><i></i>错误</small><strong>{{ fmt(total.errors) }}</strong></div>
          <div class="egress"><small><i></i>出站响应体</small><strong>{{ bytes(total.bytes) }}</strong></div>
        </div>
        <div class="plot" role="slider" tabindex="0" aria-label="每分钟请求、错误和出站流量，使用左右键查看"
          :aria-valuemin="0" :aria-valuemax="last" :aria-valuenow="index" :aria-valuetext="describe(selected)"
          @pointerdown="locate" @pointermove="locate" @pointerleave="($event.pointerType === 'mouse') && (cursor = undefined)"
          @blur="cursor = undefined" @keydown.left.prevent="cursor = Math.max(0,index-1)"
          @keydown.right.prevent="cursor = Math.min(last,index+1)" @keydown.home.prevent="cursor = 0" @keydown.end.prevent="cursor = last">
          <svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
            <defs>
              <linearGradient id="request-fill" x1="0" x2="0" y1="0" y2="1">
                <stop offset="0%" stop-color="var(--accent)" stop-opacity=".22" />
                <stop offset="100%" stop-color="var(--accent)" stop-opacity=".02" />
              </linearGradient>
            </defs>
            <path d="M0 3H100M0 31.5H100M0 60H100M0 100H100" stroke="var(--line)" stroke-dasharray="4 4"/>
            <polygon :points="x(0) + ',60 ' + line('requests') + ' ' + x(last) + ',60'" fill="url(#request-fill)" />
            <polyline :points="line('requests')" stroke="var(--accent)" />
            <polyline v-if="total.errors" :points="line('errors')" stroke="var(--red)" />
            <rect v-for="(p,i) in series" :key="p.minute" :x="x(i) - Math.min(2,34 / series.length)"
              :width="Math.min(4,68 / series.length)" :y="100 - bar(p.bytes)" :height="bar(p.bytes)"
              fill="var(--green)" :opacity="i === index ? 1 : .62" />
            <path :d="'M' + x(index) + ' 0V100'" stroke="var(--muted)" stroke-dasharray="3 3" />
          </svg>
          <span class="marker" :style="{left:x(index)+'%', top:y(selected.requests)+'%'}"></span>
          <span v-if="selected.errors" class="marker errors" :style="{left:x(index)+'%', top:y(selected.errors)+'%'}"></span>
          <small v-if="!total.requests && !total.bytes" class="quiet">此时段暂无请求或流量</small>
          <small class="tick" v-for="i in labels" :key="i" :style="{left:x(i)+'%'}">{{ time(series[i].minute,false) }}</small>
        </div>
        <div class="readout">
          <b>{{ time(selected.minute,false) }}</b>
          <span><i></i>{{ fmt(selected.requests) }} 次</span>
          <span class="errors"><i></i>{{ fmt(selected.errors) }} 错误</span>
          <span class="egress"><i></i>{{ bytes(selected.bytes) }}</span>
        </div>
        <small>显示本次启动后最近 {{ series.length }} 分钟，含当前分钟。每分钟峰值为 {{ fmt(peak) }} 次请求、{{ bytes(maxBytes) }} 出站流量。</small>
      </template>
      <Empty v-else>{{ liveError ? '暂时无法读取趋势' : live ? '等待首个分钟样本' : '正在读取趋势…' }}</Empty>
    </section>
    <section class="panel latency">
      <header><h2>响应时间</h2><small>本次启动以来</small></header>
      <template v-if="data.metrics.requests">
        <small>平均耗时 · {{ fmt(data.metrics.requests) }} 个请求</small>
        <strong>{{ fmt(data.metrics.avg_ms) }} ms</strong>
        <div v-for="row in latency" :key="row.label" class="quantile">
          <div><b>{{ row.label }}</b><span>{{ fmt(row.ms) }} ms</span></div>
          <div class="track"><div :style="{background:row.color, width:100 * row.ms / Math.max(1,data.metrics.p99_ms)+'%'}"></div></div>
        </div>
        <small>按耗时分桶估算。约 95% 的请求在 {{ fmt(data.metrics.p95_ms) }} ms 内完成。</small>
      </template>
      <Empty v-else>等待首个请求完成</Empty>
    </section>
  </div>

  <Resources :now="data.now" />

  <div class="monitor-grid">
    <section class="panel">
      <header>
        <h2>实例出站流量</h2>
        <select v-model="days" aria-label="实例出站流量时间范围">
          <option :value="1">今天</option><option :value="7">近 7 天</option><option :value="30">近 30 天</option>
        </select>
      </header>
      <div v-if="trafficError" class="alert" role="alert">{{ trafficError }}</div>
      <template v-if="traffic">
        <small>UTC 自然日 · 全站 {{ bytes(traffic.total_bytes) }} · 显示前 5 名与各自占比</small>
        <button v-for="(row,i) in ranks" :key="row.key" class="rank" :title="row.key" @click="instance = row.key">
          <small>{{ i+1 }}</small>
          <span>
            <b>{{ notes.get(row.key) || shortKey(row.key) }}</b>
            <span class="track"><span :style="{width:100 * row.bytes / traffic.total_bytes+'%'}"></span></span>
          </span>
          <span>{{ bytes(row.bytes) }}<small>{{ percent(row.bytes,traffic.total_bytes) }}</small></span>
          <ChevronRight />
        </button>
        <Empty v-if="!ranks.length">暂无可归属到实例的流量</Empty>
      </template>
      <Empty v-else-if="!trafficError">正在读取流量…</Empty>
    </section>
    <section class="panel">
      <header><h2>上游健康</h2><small>本次启动以来</small></header>
      <template v-if="live?.upstream.length">
        <small>按实际调用结果判断，超过 15 分钟未观测则标灰。</small>
        <div v-for="row in live.upstream" :key="row.name" class="upstream">
          <div><b>{{ row.name }}</b><span class="badge" :class="health(row).tone">{{ health(row).label }}</span></div>
          <span v-if="row.requests">成功率 {{ percent(row.requests-row.errors,row.requests) }} · {{ fmt(row.requests) }} 次 · 平均 {{ fmt(row.avg_ms) }} ms</span>
          <small v-if="row.last_seen">最近观测 {{ dateTime(row.last_seen) }}</small>
          <small v-if="row.retry_after_secs">{{ row.retry_after_secs }} 秒后可探测</small>
        </div>
      </template>
      <Empty v-else>{{ liveError ? '上游状态暂不可用' : live ? '暂无上游调用' : '正在读取上游状态…' }}</Empty>
    </section>
  </div>
  <section class="panel">
    <header><h2>本机可用率日历</h2><small v-if="availability">滚动 30 天 · {{ ratio(availability.percent) }}</small></header>
    <div v-if="calendarError" class="alert" role="alert">{{ calendarError }}</div>
    <div class="monitor-grid" v-if="day">
      <div>
        <div class="calendar">
          <small v-for="w in '一二三四五六日'" :key="w">{{ w }}</small>
          <button v-for="(d,i) in calendar" :key="d.start" :class="'state'+state(d)"
            :style="{gridColumn:i ? undefined : (new Date(d.start*1000).getUTCDay() || 7)}"
            :aria-label="utcDate(d)+' '+states[state(d)]+' '+ratio(d.percent)" :aria-pressed="d === day"
            @click="chosen = d.start">{{ utcDate(d).slice(-2) }}</button>
        </div>
        <div class="legend">
          <small v-for="(label,i) in states" :key="label" :class="'state'+i"><i></i>{{ label }}</small>
        </div>
      </div>
      <div>
        <header><b>{{ utcDate(day) }} UTC</b><b>{{ ratio(day.percent) }}</b></header>
        <dl>
          <div><dt>可用</dt><dd>{{ duration(day.up_secs) }}</dd></div>
          <div><dt>不可用</dt><dd>{{ duration(day.down_secs) }}</dd></div>
          <div><dt>计划维护</dt><dd>{{ duration(day.maintenance_secs) }}</dd></div>
          <div><dt>未观测</dt><dd>{{ duration(day.unobserved_secs) }}</dd></div>
        </dl>
        <small>按 UTC 自然日显示本机心跳。维护和未观测时间不计入可用率，今天只统计到当前时刻。</small>
      </div>
    </div>
    <Empty v-else-if="!calendarError">{{ availability ? '暂无可用率记录' : '正在读取日历…' }}</Empty>
  </section>
  <InstanceDetail v-if="instance" :instance="instance" :data="data" @close="instance = ''" />
</template>

<style scoped>
.monitor-grid { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:var(--gap) }
.lead { grid-template-columns:minmax(0,1.8fr) minmax(265px,1fr) }
.totals,.readout,.legend,.upstream div,.quantile > div:first-child { display:flex; align-items:center; flex-wrap:wrap; gap:8px 16px }
.totals { gap:12px 8% }
strong { display:block; font-size:clamp(20px,2.3vw,32px); font-weight:600; letter-spacing:-.4px }
i { display:inline-block; width:8px; height:8px; border-radius:50%; background:var(--tone,var(--accent)); margin-right:6px }
.errors,.state3 { --tone:var(--red) }
.egress,.state1 { --tone:var(--green) }
.plot { position:relative; margin:24px 20px 40px; height:180px; touch-action:pan-y; cursor:crosshair }
svg { width:100%; height:100%; overflow:visible }
polyline,path { fill:none; stroke-width:1; vector-effect:non-scaling-stroke; stroke-linejoin:round }
polyline { stroke-width:2 }
.marker,.tick,.quiet { position:absolute; transform:translate(-50%,-50%); white-space:nowrap }
.marker { border:2px solid var(--panel); border-radius:50%; background:var(--tone,var(--accent)); width:10px; height:10px }
.quiet { left:50%; top:30%; background:var(--panel); padding:6px }
.tick { top:calc(100% + 16px) }
.readout { background:var(--surface); padding:8px 12px; font-size:13px; border-radius:8px; margin-bottom:12px }
.quantile { margin:20px 0 }
.quantile > div:first-child,.upstream div { justify-content:space-between }
.track,.track > * { display:block; height:6px; border-radius:8px; background:var(--line) }
.track { margin-top:8px }
.track > * { background:var(--accent) }
.rank,.upstream { border-top:1px solid var(--line); padding:12px 0; font-size:13px }
.rank:first-of-type,.upstream:first-of-type { margin-top:12px }
.rank { width:100%; gap:12px }
.rank span:first-of-type { flex:1; min-width:0; text-align:left }
.rank span:nth-of-type(2) { text-align:right }
.rank small,.upstream small { display:block }
.rank svg { width:16px; height:16px; color:var(--muted) }
.upstream div { margin-bottom:4px }
.calendar { display:grid; grid-template-columns:repeat(7,minmax(0,1fr)); text-align:center; gap:6px }
.state0 { --tone:var(--muted) }
.state2 { --tone:var(--amber) }
.calendar button { border-radius:6px; min-height:40px; color:var(--tone); background:color-mix(in srgb,var(--tone) 12%,var(--panel)); font-weight:600 }
.calendar button[aria-pressed="true"] { box-shadow:inset 0 0 0 2px var(--tone) }
.legend { margin-top:16px }
@media(max-width:990px) {
  .monitor-grid { grid-template-columns:minmax(0,1fr) }
}
@media(max-width:480px) {
  .totals { gap:8px 5% }
  .calendar { gap:4px }
  .legend,.readout { column-gap:10px }
  .plot { height:150px }
}
</style>
