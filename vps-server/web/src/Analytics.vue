<script setup lang="ts">
import { computed, ref } from 'vue'
import { Search } from '@lucide/vue'
import { dateTime, fmt, percent, useResource } from './dashboard'
import Empty from './Empty.vue'
import Trend from './Trend.vue'

interface Calls { requests:number; errors:number; avg_ms:number }
interface Analytics {
  routes: (Calls & {route:string; p95_ms:number; p99_ms:number})[]
  upstream: (Calls & {name:string; circuit:'open'|'half_open'|'closed'|'disabled'; retry_after_secs:number; rejected:number; timeouts:number; cancelled:number; consecutive_failures:number; last_seen:number|null})[]
  slow: {time:number; method:string; route:string; status:number; elapsed_ms:number}[]
  errors: {reason:string; count:number; last_seen:number}[]
  series: {minute:number; errors:number}[]
}
const { now, tab } = defineProps<{now:number; tab:string}>()
const { data, error } = useResource<Analytics>(() => 'analytics', () => now)
const query = ref('')
const sort = ref<'requests'|'errors'|'avg_ms'|'p95_ms'|'p99_ms'|'consecutive_failures'>('requests')
function weight(row:Analytics['routes'][number] | Analytics['upstream'][number]) {
  const key = sort.value
  if (key === 'p95_ms' || key === 'p99_ms') return 'route' in row ? row[key] : 0
  if (key === 'consecutive_failures') return 'name' in row ? row[key] : 0
  return row[key]
}
const rows = computed(() => {
  const entries = tab === '上游调用' ? data.value?.upstream : data.value?.routes
  return (entries ?? []).filter(row => ('route' in row ? row.route : row.name)
    .toLowerCase().includes(query.value.trim().toLowerCase()))
    .sort((a, b) => weight(b) - weight(a))
})
const circuitLabel = {open:'已熔断', half_open:'半开探测', closed:'正常放行', disabled:'未启用'}
const failures = computed(() => data.value?.series.map(p => ({...p, requests:p.errors})) ?? [])
</script>

<template>
  <div v-if="error" class="alert" role="alert">{{ error }}</div>
  <Empty v-if="!data && !error">读取分析数据中…</Empty>
  <template v-else-if="data">
    <template v-if="tab === '错误分析'">
      <p class="hint">分钟趋势覆盖最近一小时。错误原因从本次启动开始累计，包括鉴权失败、限流及主动停用。</p>
      <Trend :now="now" :series="failures" errors-only />
      <section class="panel table-panel">
        <header><h2>错误原因</h2><a class="link" href="#logs">查看日志</a></header>
        <table v-if="data.errors.length">
          <thead><tr><th>原因</th><th>出现次数</th><th>最近发生</th></tr></thead>
          <tbody><tr v-for="row in data.errors" :key="row.reason">
            <td>{{ row.reason }}</td><td>{{ fmt(row.count) }}</td><td>{{ dateTime(row.last_seen) }}</td>
          </tr></tbody>
        </table>
        <Empty v-else>暂无错误记录</Empty>
      </section>
    </template>
    <template v-else>
      <p v-if="tab === '上游调用'" class="hint">单个请求可能发起多次调用。失败数包含超时和取消。连续失败及最近观测按调用完成顺序统计，忽略取消、响应超限和本地写入失败。</p>
      <p v-else class="hint">按接口名称累计，HTTP 2xx 和 3xx 计为成功。P95 与 P99 为响应耗时分桶估算值。</p>
      <section v-if="tab === '上游调用' && data.upstream.length" class="panel">
        <header><h2>上游熔断器</h2><a class="link" href="#settings">请求保护设置</a></header>
        <dl>
          <div v-for="row in data.upstream" :key="row.name">
            <dt>{{ row.name }}</dt>
            <dd :class="{failed:row.circuit === 'open'}">{{ circuitLabel[row.circuit] }}
              <small v-if="row.retry_after_secs">{{ row.retry_after_secs }} 秒后可探测</small>
              <small>拦截 {{ fmt(row.rejected) }} 次</small>
            </dd>
          </div>
        </dl>
        <p>每类上游独立保护。拦截的请求不计入实际调用，普通 4xx 计入失败统计但不会触发熔断。</p>
      </section>
      <section v-if="tab === '接口性能' && data.slow.length" class="panel">
        <header><h2>慢请求排行</h2><small>最近 200 条请求中耗时最长的 5 条</small></header>
        <table class="calls">
          <thead><tr><th>方法与接口</th><th>时间</th><th>状态码</th><th>耗时</th></tr></thead>
          <tbody>
            <tr v-for="(row,i) in data.slow" :key="i">
              <td><code>{{ row.method }} {{ row.route }}</code></td>
              <td data-label="时间">{{ dateTime(row.time) }}</td>
              <td data-label="状态码" :class="{failed:row.status >= 400}">{{ row.status }}</td>
              <td data-label="耗时"><b>{{ fmt(row.elapsed_ms) }} ms</b></td>
            </tr>
          </tbody>
        </table>
      </section>
      <section class="panel">
        <header>
          <h2>{{ tab }}<small>本次启动以来</small></h2>
          <div class="tools">
            <label class="search"><Search :size="16" /><input type="search" v-model="query" aria-label="搜索名称" placeholder="搜索名称"></label>
            <select v-model="sort" aria-label="数据排序">
              <option value="requests">请求数优先</option>
              <option value="errors">失败数优先</option>
              <option value="avg_ms">平均耗时优先</option>
              <template v-if="tab === '接口性能'">
                <option value="p95_ms">P95 耗时优先</option>
                <option value="p99_ms">P99 耗时优先</option>
              </template>
              <option v-else value="consecutive_failures">连续失败优先</option>
            </select>
          </div>
        </header>
        <table v-if="rows.length" class="calls">
          <thead><tr>
            <th>{{ tab === '接口性能' ? '接口' : '上游' }}</th><th>请求数</th><th>成功率</th><th>失败数</th><th>平均耗时</th>
            <template v-if="tab === '接口性能'"><th>P95</th><th>P99</th></template>
            <template v-else><th>超时数 / 超时率</th><th>取消</th><th>连续失败</th><th>最近观测</th></template>
          </tr></thead>
          <tbody>
            <tr v-for="row in rows" :key="'route' in row ? row.route : row.name">
              <td><code>{{ 'route' in row ? row.route : row.name }}</code></td>
              <td data-label="请求数">{{ fmt(row.requests) }}</td>
              <td data-label="成功率">{{ percent(row.requests - row.errors, row.requests) }}</td>
              <td data-label="失败数" :class="{failed:row.errors}">{{ fmt(row.errors) }}</td>
              <td data-label="平均耗时">{{ fmt(row.avg_ms) }} ms</td>
              <template v-if="'route' in row">
                <td data-label="P95">{{ fmt(row.p95_ms) }} ms</td>
                <td data-label="P99">{{ fmt(row.p99_ms) }} ms</td>
              </template>
              <template v-else>
                <td data-label="超时数 / 超时率">{{ fmt(row.timeouts) }} / {{ percent(row.timeouts,row.requests) }}</td>
                <td data-label="取消">{{ fmt(row.cancelled) }}</td>
                <td data-label="连续失败" :class="{failed:row.consecutive_failures}">{{ fmt(row.consecutive_failures) }}</td>
                <td data-label="最近观测">{{ row.last_seen === null ? '—' : dateTime(row.last_seen) }}</td>
              </template>
            </tr>
          </tbody>
        </table>
        <Empty v-else>{{ query ? '没有匹配的名称' : '当前暂无记录' }}</Empty>
      </section>
    </template>
  </template>
</template>

<style scoped>
th, td { padding-inline:9px }
td { white-space:normal }
.failed { color:var(--red) }
.calls th:first-child { width:22% }
@media(max-width:860px), (min-width:981px) and (max-width:1140px) {
  .calls, .calls tbody { display:block }
  .calls thead { display:none }
  .calls tr { display:grid; gap:12px; grid-template-columns:repeat(3,minmax(0,1fr)); padding-block:15px; border-top:1px solid var(--line) }
  .calls td { display:block; border:none; padding:0; font-size:13px; font-weight:500 }
  .calls td:first-child { grid-column:1/-1; color:var(--accent) }
  .calls td[data-label]::before { content:attr(data-label); display:block; font-size:12px; font-weight:400; color:var(--muted) }
}
@media(max-width:460px) {
  .calls tr { grid-template-columns:repeat(2,minmax(0,1fr)) }
  .tools .search { flex-basis:100% }
}
</style>
