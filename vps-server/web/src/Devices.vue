<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { CircleGauge, Download, Layers, RefreshCw, Search, Stethoscope, TriangleAlert } from '@lucide/vue'
import { dateTime, downloadJson, duration, fmt, message, shortKey, useApi, useResource, type Dashboard } from './dashboard'
import DevicePoolEvents from './DevicePoolEvents.vue'
import DevicePoolStorage from './DevicePoolStorage.vue'
import DevicePoolTrend from './DevicePoolTrend.vue'
import Empty from './Empty.vue'
import InstanceDetail from './InstanceDetail.vue'
import Pager from './Pager.vue'
import Stat from './Stat.vue'
import Tabs from './Tabs.vue'

const states = {
  load_failed:'加载失败', save_failed:'存储异常', empty:'设备池为空', low:'容量不足',
  refilling:'补充中', unknown:'未观测', healthy:'正常',
}
type State = keyof typeof states
interface Pool {
  key:string; note:string; last_seen:number; devices:number | null; min_devices:number; max_devices:number
  state:State; since:number; last_upstream_at:number; last_error_at:number; last_saved_at:number
  refilling:boolean; saving_failed:boolean; low:boolean; empty:boolean
}
const { data } = defineProps<{data:Dashboard}>()
const tab = ref('概览')
const selected = ref('')
const logKey = ref('')
const { data: snapshot, error, reload } = useResource<{time:number; rows:Pool[]}>(
  () => tab.value === '概览' || tab.value === '设备池列表' ? 'pools' : '', () => data.now
)
const pools = computed(() => snapshot.value?.rows ?? [])
const abnormal = (row:Pool) => row.empty || row.saving_failed || row.state === 'load_failed'
const loaded = computed(() => pools.value.filter(row => row.devices !== null))
const devices = computed(() => loaded.value.reduce((sum,row) => sum + (row.devices ?? 0), 0))
const issues = computed(() => pools.value.filter(abnormal).length)
const filter = ref('')
const query = ref('')
const page = ref(1)
const size = 12
const priority = Object.keys(states)
const rank = (row:Pool) => priority.indexOf(row.empty && row.state === 'refilling' ? 'empty' : row.state)
const rows = computed(() => {
  const term = query.value.trim().toLowerCase()
  return pools.value.filter(row => {
    if (term && !row.key.includes(term) && !row.note.toLowerCase().includes(term)) return false
    if (filter.value === 'abnormal') return abnormal(row)
    if (filter.value === 'empty') return row.empty
    if (filter.value === 'save_failed') return row.saving_failed
    if (filter.value === 'low') return row.low
    if (filter.value === 'refilling') return row.refilling
    return !filter.value || row.state === filter.value
  }).sort((a,b) => rank(a) - rank(b) || b.last_seen - a.last_seen)
})
const pages = computed(() => Math.ceil(rows.value.length / size))
watch([query,filter], () => page.value = 1)
watch(snapshot, next => {
  if (next && page.value > pages.value) page.value = Math.max(1,pages.value)
})
function showIssues() {
  query.value = ''
  filter.value = 'abnormal'
  tab.value = '设备池列表'
}
function events(key:string) {
  logKey.value = key
  tab.value = '事件日志'
}
watch(tab, next => {
  if (next !== '事件日志') logKey.value = ''
})

const api = useApi()
const status = {ok:'正常', warn:'注意', error:'异常'}
interface Report { time:number; checks:{name:string; status:keyof typeof status; detail:string}[] }
const report = ref<Report>()
const diagnosing = ref(false)
const failure = ref('')
async function diagnose() {
  if (diagnosing.value) return
  diagnosing.value = true
  report.value = undefined
  failure.value = ''
  try { report.value = await api.request<Report>('pools/diagnostics', {}) }
  catch (e) { failure.value = message(e) }
  finally { diagnosing.value = false }
}
</script>

<template>
  <Tabs v-model="tab" label="设备池视图" :options="['概览','设备池列表','存储','事件日志','诊断']"
    :compact="{'设备池列表':'列表','事件日志':'事件'}" />
  <p v-if="error" class="alert" role="alert">{{ error }} <button class="link" @click="reload">重试</button></p>
  <template v-if="tab === '概览'">
    <template v-if="snapshot?.time">
      <div class="stats">
        <Stat :icon="Layers" label="已加载" :value="fmt(loaded.length)">未观测 {{ fmt(pools.filter(r => r.state === 'unknown').length) }} 个</Stat>
        <Stat :icon="CircleGauge" label="设备总数" color="green" :value="fmt(devices)">仅计已加载的设备池</Stat>
        <Stat :icon="RefreshCw" label="补充中" color="violet" :value="fmt(pools.filter(r => r.refilling).length)">低于下限 {{ fmt(pools.filter(r => r.low).length) }} 个</Stat>
        <Stat :icon="TriangleAlert" label="异常" color="orange" :value="fmt(issues)">空池、加载或存储异常</Stat>
      </div>
      <div class="summary">
        <small>本机采样 {{ dateTime(snapshot.time) }} · 未主动探测上游</small>
        <button v-if="issues" class="link" @click="showIssues">查看异常池</button>
      </div>
    </template>
    <Empty v-else-if="!error">{{ snapshot ? '正在等待首次采样…' : '正在读取设备池…' }}</Empty>
    <DevicePoolTrend :now="data.now" />
  </template>

  <template v-else-if="tab === '设备池列表'">
    <section class="panel">
      <header>
        <h2>设备池列表<small v-if="snapshot">共 {{ fmt(rows.length) }} 个</small></h2>
        <div class="tools">
          <div class="search"><Search :size="16" /><input v-model="query" type="search" placeholder="实例标识或备注" aria-label="搜索设备池" /></div>
          <select v-model="filter" aria-label="筛选设备池">
            <option value="">全部状态</option>
            <option value="abnormal">全部异常</option>
            <option v-for="(name,id) in states" :key="id" :value="id">{{ id === 'low' ? '低于下限' : name }}</option>
          </select>
        </div>
      </header>
      <small>异常优先显示。尚无使用记录的新空池标为未观测。时间为本机最近观测值。</small>
      <Empty v-if="!rows.length && !error">{{ snapshot?.time ? '暂无符合条件的设备池' : '正在读取设备池…' }}</Empty>
    </section>
    <div v-if="rows.length" class="pool-grid">
      <article v-for="row in rows.slice((page-1)*size,page*size)" :key="row.key" class="panel pool">
        <header>
          <div class="identity"><b v-if="row.note">{{ row.note }}</b><code :title="row.key">{{ shortKey(row.key) }}</code></div>
          <div class="flags">
            <span v-if="row.empty && row.state !== 'empty'" class="badge issue">{{ states.empty }}</span>
            <span v-if="row.saving_failed && row.state !== 'save_failed'" class="badge issue">{{ states.save_failed }}</span>
            <span class="badge" :class="{issue:['empty','load_failed','save_failed'].includes(row.state),warn:row.state === 'low',idle:row.state === 'unknown',active:row.state === 'refilling'}">{{ states[row.state] }}</span>
          </div>
        </header>
        <div class="capacity">
          <b>{{ row.devices === null ? '未加载' : fmt(row.devices) + ' 台' }}</b>
          <progress v-if="row.devices !== null" :value="row.devices" :max="row.max_devices" aria-label="设备池容量" />
          <small>容量 {{ row.min_devices }} – {{ row.max_devices }}</small>
        </div>
        <small v-if="row.since">当前状态已持续 {{ duration(data.now - row.since) }}</small>
        <small v-if="row.refilling && row.state !== 'refilling'"> · 正在补充</small>
        <dl>
          <div><dt>最近访问</dt><dd>{{ dateTime(row.last_seen) }}</dd></div>
          <div><dt>上游成功</dt><dd>{{ dateTime(row.last_upstream_at) }}</dd></div>
          <div><dt>最近异常</dt><dd>{{ dateTime(row.last_error_at) }}</dd></div>
          <div><dt>文件修改</dt><dd :class="{issue:row.saving_failed}">{{ dateTime(row.last_saved_at) }}</dd></div>
        </dl>
        <footer>
          <button class="link" @click="events(row.key)">查看事件</button>
          <button v-if="row.devices !== null && row.state !== 'load_failed'" class="secondary" @click="selected = row.key">实例详情</button>
        </footer>
      </article>
    </div>
    <Pager v-if="snapshot" v-model="page" :pages="pages" />
    <InstanceDetail v-if="selected" :instance="selected" :data="data" @saved="reload" @close="selected = ''" />
  </template>

  <DevicePoolStorage v-else-if="tab === '存储'" :now="data.now" />
  <DevicePoolEvents v-else-if="tab === '事件日志'" :instance="logKey" :now="data.now" />

  <section v-else class="panel">
    <header>
      <h2>设备池诊断</h2>
      <button class="primary" :disabled="diagnosing" @click="diagnose"><Stethoscope />{{ diagnosing ? '诊断中…' : '一键诊断' }}</button>
    </header>
    <p>根据本机检查和最近的设备池采样生成报告。诊断不会向上游发出请求。</p>
    <p v-if="failure" role="alert" class="alert">{{ failure }}</p>
    <template v-if="report">
      <article v-for="check in report.checks" :key="check.name" class="check">
        <b>{{ check.name }}</b>
        <span class="badge" :class="{warn:check.status === 'warn',issue:check.status === 'error'}">{{ status[check.status] }}</span>
        <p>{{ check.detail }}</p>
      </article>
      <footer>
        <small>诊断于 {{ dateTime(report.time) }}</small>
        <button class="secondary" @click="downloadJson(report,'novel-core-device-pools.json')"><Download />导出脱敏报告</button>
      </footer>
    </template>
  </section>
</template>

<style scoped>
.summary, .capacity { display:flex; align-items:center; flex-wrap:wrap; gap:8px }
.summary { justify-content:space-between }
.link { min-height:40px }
.issue { color:var(--red) }
.flags { display:flex; justify-content:flex-end; gap:5px; flex-wrap:wrap }
.active { color:var(--accent) }
.pool-grid { display:grid; gap:var(--gap); grid-template-columns:repeat(auto-fit, minmax(min(100%,320px),1fr)) }
.pool { min-width:0 }
.identity { display:grid; gap:2px; min-width:0 }
.identity b { overflow-wrap:anywhere }
.identity code { color:var(--muted) }
.capacity { background:var(--surface); border-radius:10px; padding:12px; margin-bottom:8px }
.capacity progress { display:block; flex:1 1 50px; min-width:0; margin:0 }
dl { margin-top:8px; font-size:max(13px,.91rem) }
dl div { min-height:38px; padding:7px 0 }
dt { flex-shrink:0 }
.pool footer { margin-top:12px; border-top:1px solid var(--line); padding-top:12px; gap:18px }
.check { display:grid; grid-template-columns:minmax(0,1fr) auto; gap:6px 12px; align-items:center; padding-block:14px; border-top:1px solid var(--line) }
.check p { grid-column:1/-1; margin:0 }
@media(max-width:600px) {
  .tools { display:grid; grid-template-columns:1fr }
  .tools select { width:100% }
  .pool small { font-size:max(12px,.83rem) }
}
</style>
