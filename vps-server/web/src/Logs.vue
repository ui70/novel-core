<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { ChevronRight, Download, Pause, Play, Search } from '@lucide/vue'
import { dateTime, downloadJson, duration, fmt, shortKey, useResource } from './dashboard'
import { useRequestStream, type RequestLog } from './requestStream'
import { outcomes, type AlertEntry, type Delivery } from './alerts'
import Empty from './Empty.vue'
import RequestDetail from './RequestDetail.vue'
import Tabs from './Tabs.vue'

interface Audit { time:number; action:string; detail:string }
interface AlertGroup extends Pick<AlertEntry,'time'|'state'|'severity'> { kinds: string[] }
const severity = {critical:'严重', warning:'警告'}
const levels = {info:'信息', warn:'警告', error:'错误'}
const logLevel = (status:number) => status >= 500 ? 'error' : status >= 400 ? 'warn' : 'info'
const labels = {firing:'触发', resolved:'恢复', disabled:'已关闭'}
const states = {connecting:'正在连接', live:'实时接收', retrying:'正在重连', closed:'连接中断'}
const { now } = defineProps<{now:number}>()
const tab = ref('请求日志')
const query = ref('')
const category = ref('')
const level = ref('')
const status = ref('')
const paused = ref(false)
const tick = ref(now)
const selected = shallowRef<RequestLog>()
const business = computed(() => tab.value === '请求日志' || tab.value === '异常日志')
const {rows, connection, reconnect} = useRequestStream(() => business.value && !paused.value)
const audit = useResource<{audit: Audit[]}>(() => tab.value === '操作审计' ? 'logs' : '', () => tick.value)
const history = useResource<{items: AlertEntry[]; groups: AlertGroup[]}>(() => tab.value === '告警历史' ? 'alerts' : '', () => tick.value)
const notifications = useResource<{items: Delivery[]}>(() => tab.value === '通知记录' ? 'alerts/deliveries' : '', () => tick.value)
const current = computed(() => tab.value === '操作审计' ? audit : tab.value === '告警历史' ? history : notifications)
const error = computed(() => business.value ? '' : current.value.error.value)

watch(() => now, t => { if (!paused.value) tick.value = t })
watch(paused, stopped => { if (!stopped) tick.value = now })
watch(tab, () => {
  query.value = ''
  category.value = ''
  level.value = ''
  status.value = ''
  paused.value = false
  tick.value = now
})
const term = computed(() => query.value.trim().toLowerCase())
const match = (value: string) => value.toLowerCase().includes(term.value)
const categories = computed(() => [...new Set([...rows.value.map(r => r.category), category.value].filter(Boolean))])
const requests = computed(() => rows.value.filter(row =>
  (tab.value !== '异常日志' || row.status >= 400) &&
  (!category.value || row.category === category.value) &&
  (!level.value || logLevel(row.status) === level.value) &&
  String(row.status).startsWith(status.value) &&
  (!term.value || match([row.id, row.key, row.route, row.method, row.category, row.status, row.reason].join(' ')))))
const audits = computed(() => (audit.data.value?.audit ?? []).filter(row => match(row.action + ' ' + row.detail)))
const alerts = computed(() => (history.data.value?.items ?? []).filter(row =>
  (!level.value || row.severity === level.value) && match([row.kind,row.message,labels[row.state],severity[row.severity]].join(' '))))
const groups = computed(() => (history.data.value?.groups ?? []).filter(row =>
  row.kinds.length > 1 && (!level.value || row.severity === level.value) &&
  match([...row.kinds,labels[row.state],severity[row.severity]].join(' '))))
const deliveries = computed(() => (notifications.data.value?.items ?? []).filter(row =>
  (!status.value || status.value === row.status) && match([row.kind,row.message,row.detail,outcomes[row.status]].join(' '))))
const count = computed(() => {
  if (business.value) return requests.value.length
  if (tab.value === '操作审计') return audits.value.length
  return tab.value === '通知记录' ? deliveries.value.length : alerts.value.length
})
const loading = computed(() => business.value ? connection.value === 'connecting' : !current.value.data.value)
const placeholder = computed(() => {
  if (business.value) return '接口、实例、ID、状态码或原因'
  if (tab.value === '操作审计') return '搜索操作或明细'
  return tab.value === '通知记录' ? '搜索通知或投递结果' : '搜索告警类型或内容'
})
function exportLogs() {
  // Only export the static route/category labels and request metrics. Omit IDs,
  // instance keys, free-form details, and the underlying SSE trace.
  const entries = requests.value.map(({time,category,route,method,status,elapsed_ms}) =>
    ({time,level:logLevel(status),category,route,method,status,elapsed_ms}))
  downloadJson(entries, 'novel-core-requests-' + now + '.json')
}
</script>

<template>
  <Tabs v-model="tab" label="日志类型"
    :compact="{'请求日志':'请求','异常日志':'异常','告警历史':'告警','通知记录':'通知','操作审计':'审计'}" :options="['请求日志','异常日志','告警历史','通知记录','操作审计']" />
  <section class="panel table-panel">
    <header>
      <h2>{{ tab }}<small>{{ count }} 条</small></h2>
      <div class="controls">
        <span v-if="paused" class="badge idle">已暂停</span>
        <span v-else-if="business" class="badge" :class="{warn:connection !== 'live'}">{{ states[connection] }}</span>
        <button v-if="business" class="secondary" :disabled="!count" @click="exportLogs"><Download />脱敏导出</button>
        <button v-if="business && !paused && connection === 'closed'" class="secondary" @click="reconnect">重新连接</button>
        <button v-else class="secondary" @click="paused = !paused"><component :is="paused ? Play : Pause"/>{{ paused ? '继续' : '暂停' }}</button>
      </div>
    </header>
    <p v-if="business">最近 200 条业务请求{{ tab === '异常日志' ? '，仅显示状态码 ≥ 400 的请求' : '' }}。4xx 标为警告，5xx 标为错误。点击记录查看调用详情。导出仅包含筛选结果，不含请求 ID 和实例标识。</p>
    <p v-else-if="tab === '通知记录'">显示最近 100 条通知投递记录。</p>
    <div class="filters">
      <label class="search">
        <Search :size="16"/>
        <input v-model="query" type="search" aria-label="筛选日志" :placeholder="placeholder">
      </label>
      <template v-if="business">
        <select v-model="level" aria-label="日志等级">
          <option value="">全部等级</option>
          <option v-if="tab === '请求日志'" value="info">信息</option>
          <option value="warn">警告</option>
          <option value="error">错误</option>
        </select>
        <select v-model="category" aria-label="日志分类">
          <option value="">全部分类</option>
          <option v-for="name in categories" :key="name">{{ name }}</option>
        </select>
        <select v-model="status" aria-label="日志状态">
          <option value="">全部状态</option>
          <option v-for="n in tab === '异常日志' ? [4,5] : [2,3,4,5]" :key="n" :value="String(n)">{{ n }}xx</option>
        </select>
      </template>
      <select v-else-if="tab === '告警历史'" v-model="level" aria-label="告警等级">
        <option value="">全部等级</option>
        <option v-for="(label,key) in severity" :key="key" :value="key">{{ label }}</option>
      </select>
      <select v-else-if="tab === '通知记录'" v-model="status" aria-label="投递状态">
        <option value="">全部状态</option>
        <option v-for="(label,value) in outcomes" :key="value" :value="value">{{ label }}</option>
      </select>
    </div>
    <div v-if="error" role="alert" class="alert">{{ error }}</div>
    <Empty v-if="!count">{{ !paused && loading && !error ? '正在读取日志…' : '暂无符合条件的日志' }}</Empty>
    <template v-else-if="business">
      <button v-for="row in requests" :key="row.id" class="record" @click="selected = row">
        <b class="badge" :class="{failed:row.status >= 500,warn:logLevel(row.status) === 'warn'}">{{ levels[logLevel(row.status)] }} {{ row.status }}</b>
        <span class="route">{{ row.method }} {{ row.route }}
          <small>{{ row.category }}<template v-if="row.reason"> · {{ row.reason }}</template></small>
        </span>
        <span class="meta">{{ dateTime(row.time) }}
          <small>{{ row.key ? shortKey(row.key) : '—' }}</small>
        </span>
        <span class="latency">{{ fmt(row.elapsed_ms) }} ms</span>
        <span class="request-id"><small>Request ID</small><code>{{ row.id }}</code></span>
        <span class="link">详情 <ChevronRight /></span>
      </button>
    </template>
    <div v-else-if="tab === '操作审计'" class="table-scroll">
      <table>
        <thead><tr><th>时间</th><th>操作</th><th>明细</th></tr></thead>
        <tbody>
          <tr v-for="(row,i) in audits" :key="i">
            <td>{{ dateTime(row.time) }}</td><td>{{ row.action }}</td><td>{{ row.detail || '—' }}</td>
          </tr>
        </tbody>
      </table>
    </div>
    <template v-else-if="tab === '通知记录'">
      <article v-for="(item,i) in deliveries" :key="i">
        <span class="badge" :class="{failed:item.status === 'failed', idle:item.status === 'muted', warn:item.status === 'retrying'}">{{ outcomes[item.status] }}</span>
        <b>{{ item.kind }}</b>
        <small>{{ dateTime(item.time) }}</small>
        <small v-if="item.attempt">第 {{ item.attempt }} 次尝试</small>
        <p>{{ item.message }}</p>
        <small v-if="item.detail">{{ item.detail }}</small>
      </article>
    </template>
    <template v-else>
      <details v-if="groups.length" class="groups">
        <summary>同一轮的多项告警 · {{ groups.length }} 组</summary>
        <article v-for="(group,i) in groups" :key="i">
          <b>{{ severity[group.severity] }} · {{ labels[group.state] }}</b>
          <small>{{ dateTime(group.time) }}</small>
          <span>{{ group.kinds.join('、') }}</span>
        </article>
      </details>
      <article v-for="(item,i) in alerts" :key="i">
        <span class="badge" :class="{warn:item.state === 'firing' && item.severity === 'warning', failed:item.state === 'firing' && item.severity === 'critical', idle:item.state === 'disabled'}">{{ severity[item.severity] }} · {{ labels[item.state] }}</span>
        <b>{{ item.kind }}</b>
        <small>{{ dateTime(item.time) }}</small>
        <small v-if="item.duration_secs !== null">持续 {{ duration(item.duration_secs) }}</small>
        <p>{{ item.message }}</p>
      </article>
    </template>
  </section>
  <RequestDetail v-if="selected" :entry="selected" @close="selected = undefined" />
</template>

<style scoped>
.controls,.filters,article { display:flex; align-items:center; flex-wrap:wrap; gap:10px }
.filters { margin-bottom:16px }
.groups { background:var(--surface); border-radius:10px; padding:12px; margin-bottom:12px }
summary { cursor:pointer; color:var(--accent) }
.groups article { padding:10px 0 0; margin-top:10px }
.search { flex:1 1 260px }
select { flex:0 1 auto; max-width:100% }
article,.record { padding:14px 0; border-top:1px solid var(--line) }
article p { flex-basis:100%; margin:0 }
.failed { color:var(--red) }
.record { display:grid; width:100%; grid-template-columns:auto minmax(0,1.35fr) minmax(0,1.1fr) minmax(0,.6fr) minmax(0,1.6fr) auto; align-items:center; text-align:left; gap:16px; font-size:13px }
.record:hover { background:var(--tint) }
.record:last-child { padding-bottom:0 }
.record small { display:block; margin-top:3px }
.record code { font-size:12px }
.route { font-weight:600 }
.route small { font-weight:400 }
td { white-space:normal }
@media(max-width:800px) {
  .record { grid-template-columns:auto minmax(0,1fr) auto; gap:6px 10px }
  .meta { grid-column:1/3; font-size:12px; color:var(--muted) }
  .meta small { display:inline }
  .latency { grid-column:3; grid-row:1; text-align:right }
  .request-id { display:none }
  .meta { display:flex; gap:8px; align-items:baseline; flex-wrap:wrap }
  .meta small { margin:0 }
  .record .link { justify-self:end }
}
@media(max-width:580px) {
  .search { flex-basis:100% }
  select { flex:1 1 92px; min-width:0 }
}
</style>
