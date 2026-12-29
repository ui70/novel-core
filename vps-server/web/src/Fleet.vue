<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { Copy, ExternalLink, Search } from '@lucide/vue'
import Modal from './Modal.vue'
import FleetSummary from './FleetSummary.vue'
import FleetBatch from './FleetBatch.vue'
import FleetRollout from './FleetRollout.vue'
import { batchTitles, online, percent, status, target, upgrading, type BatchAction, type Fleet, type Peer, type Plan } from './fleet'
import { bytes, dateTime, fmt, message, useApi, useResource, type Dashboard } from './dashboard'

const titles = {add:'添加节点', rename:'编辑节点', rotate:'重新配对', remove:'移除节点', drain:'开始排空', resume:'结束排空', sync:'同步运行配置'}
type Action = keyof typeof titles
const { data } = defineProps<{data:Dashboard}>()
const { request } = useApi()
const { data:fleet, error, reload } = useResource<Fleet>(()=>'fleet', ()=>data.now)
const { data:rollout, error:rolloutError, reload:refreshPlan } = useResource<{plan:Plan|null}>(()=>'fleet/rollout', ()=>data.now)
const peers = computed(()=>fleet.value?.items ?? [])
const backends = computed(()=>new Map(fleet.value?.gateway.backends.map(b=>[b.id,b])))
const groups = computed(()=>[...new Set(peers.value.map(p=>p.group).filter(Boolean))].sort())
const search = ref('')
const filter = ref('all')
const group = ref<string|null>(null)
const visible = computed(()=>peers.value.filter(p=>
  (group.value===null || p.group===group.value) &&
  (filter.value==='all' || (filter.value==='online' && online(p)) ||
    (filter.value==='offline' && !online(p)) ||
    (filter.value==='changed' && online(p) && p.consistent===false) ||
    (filter.value==='pending' && p.pending)) &&
  (p.name+' '+p.url+' '+p.group).toLowerCase().includes(search.value.trim().toLowerCase())))
function resetFilter(value='all') {
  group.value = null
  search.value = ''
  filter.value = value
}
watch(groups, names=>{
  if (group.value && !names.includes(group.value)) group.value=null
})
const rows = computed(() => visible.value.map(p=>({p, backend:backends.value.get(p.id)})))
const speed = (v:number|null) => v==null ? '—' : bytes(v)+'/s'
const action = ref<Action>()
const current = shallowRef<Peer>()
const name = ref('')
const url = ref('')
const groupName = ref('')
const source = ref(0)
const busy = ref(false)
const failure = ref('')
const pairing = ref('')
const copied = ref(false)
const selected = ref<number[]>([])
const all = computed(()=>visible.value.length>0 && visible.value.every(p=>selected.value.includes(p.id)))
const choice = ref<BatchAction>('group')
const batch = shallowRef<{action:BatchAction; nodes:Peer[]; source:number}>()
const notice = ref('')
const rolling = computed(()=>upgrading(rollout.value?.plan))
const reserved = (id:number)=>rolling.value && !!rollout.value?.plan?.ids.includes(id)
watch(visible, rows=>{
  const kept = selected.value.filter(id=>rows.some(p=>p.id===id))
  if (kept.length!==selected.value.length) selected.value=kept
})
function startBatch() {
  const nodes = selected.value.flatMap(id=>visible.value.filter(p=>p.id===id))
  if (!nodes.length) return
  batch.value = {action:choice.value, nodes, source:fleet.value?.source ?? data.settings_version}
  notice.value = ''
}
function applied() {
  const op = batch.value?.action
  notice.value = op==='group' ? '分组已更新' : op==='upgrade' ? '滚动升级计划已创建' : '操作已排队，请在节点卡片查看执行结果。'
  batch.value=undefined
  selected.value=[]
  reload()
  refreshPlan()
}
function open(next:Action, p?:Peer) {
  notice.value = ''
  current.value = p
  groupName.value = p?.group ?? ''
  name.value = p?.name ?? ''
  url.value = p?.url ?? ''
  source.value = fleet.value?.source ?? data.settings_version
  failure.value = ''
  copied.value = false
  action.value = next
}
function close() {
  pairing.value = ''
  action.value = undefined
}
async function copy() {
  try {
    await navigator.clipboard.writeText(pairing.value)
    copied.value = true
    failure.value = ''
  } catch { failure.value = '请手动选中并复制配对配置' }
}
async function submit() {
  if (busy.value || pairing.value) return
  failure.value = ''
  busy.value = true
  const p = current.value
  try {
    const result = await request<{token:string|null}>('fleet', {
      action:action.value, ...(p ? target(p) : {}), name:name.value, url:url.value,
      group:groupName.value, source:source.value
    })
    reload()
    if (result.token) {
      pairing.value = ['NOVEL_CORE_HUB_URL='+location.origin, 'NOVEL_CORE_NODE_TOKEN='+result.token, 'NOVEL_CORE_NODE_CONTROL=false'].join('\n')
    } else close()
  } catch (e) { failure.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <FleetSummary v-if="fleet" :fleet="fleet" :data="data" @add="open('add')" @differences="resetFilter('changed')" />
  <p v-else-if="!error">正在获取集群状态…</p>
  <div v-if="error" class="alert" role="alert">{{ error }} <button class="link" @click="reload">重试</button></div>
  <div v-if="rolloutError" class="alert" role="alert">升级计划读取失败 · {{ rolloutError }} <button class="link" @click="refreshPlan">重试</button></div>
  <FleetRollout v-if="rollout?.plan" :plan="rollout.plan" @refresh="refreshPlan" />
  <div v-if="peers.length" class="filters">
    <label class="search"><Search :size="16"/><input v-model="search" placeholder="搜索名称、地址或分组" aria-label="搜索节点" type="search" /></label>
    <select v-model="group" aria-label="节点分组">
      <option :value="null">全部分组</option>
      <option value="">未分组</option>
      <option v-for="g in groups" :key="g" :value="g">{{ g }}</option>
    </select>
    <select v-model="filter" aria-label="节点状态">
      <option value="all">全部状态</option>
      <option value="online">在线</option>
      <option value="offline">未连接</option>
      <option value="changed">配置差异</option>
      <option value="pending">等待执行</option>
    </select>
  </div>
  <section v-if="fleet && !visible.length" class="panel empty">
    <h2>{{ peers.length ? '没有匹配的节点' : '接入第一台服务器' }}</h2>
    <p v-if="!peers.length">添加节点后，将配对配置写入该服务器的环境文件并重启。默认只上报状态，节点无需开放管理端口。</p>
    <button v-else class="secondary" @click="resetFilter()">清空筛选</button>
  </section>
  <div v-if="visible.length" class="toolbar">
    <label class="choose">
      <input type="checkbox" :checked="all" :indeterminate="!!selected.length && !all"
        @change="selected=all ? [] : visible.map(p=>p.id)" />全选当前 {{ visible.length }} 台
    </label>
    <span v-if="selected.length" class="selected">已选 {{ selected.length }} 台</span>
    <div>
      <select v-model="choice" aria-label="批量操作">
        <option v-for="(label,key) in batchTitles" :key="key" :value="key">{{ label }}</option>
      </select>
      <button class="primary" :disabled="!selected.length || !!error || (choice==='upgrade' && (rolling || !rollout || !!rolloutError))" @click="startBatch">下一步</button>
    </div>
  </div>
  <div v-if="notice" class="success" role="status">{{ notice }}</div>
  <div class="nodes">
    <article v-for="{p,backend:b} in rows" :key="p.id" class="panel" :class="{chosen:selected.includes(p.id)}">
      <header>
        <label class="choose">
          <input v-model="selected" type="checkbox" :value="p.id" :aria-label="'选择 '+p.name"/>
          <strong>{{ p.name }}</strong>
        </label>
        <a v-if="p.url" class="icon" :href="p.url" target="_blank" rel="noopener noreferrer" :aria-label="'打开 '+p.name+' 的面板'"><ExternalLink /></a>
        <span class="badge" :class="{idle:!online(p),warn:online(p) && status(p)!=='运行中'}">{{ status(p) }}</span>
      </header>
      <div class="meta">
        <small class="group">{{ p.group || '未分组' }}</small>
        <small>节点 #{{ p.id }}</small>
        <small>{{ p.seen ? '最后上报 '+dateTime(p.seen) : '等待节点首次上报' }}</small>
        <small v-if="reserved(p.id)" class="warn">升级计划中</small>
      </div>
      <template v-if="p.sample">
        <div class="totals">
          <div>CPU<strong>{{ percent(p.sample.cpu) }}</strong></div>
          <div>内存<strong>{{ percent(p.sample.memory) }}</strong></div>
          <div>并发<strong>{{ fmt(p.sample.active) }}</strong></div>
          <div>排队<strong>{{ fmt(p.sample.queued) }}</strong></div>
        </div>
        <dl>
          <div><dt>请求 / 错误</dt><dd>{{ fmt(p.sample.requests) }} / {{ fmt(p.sample.errors) }}</dd></div>
          <div><dt>运行配置 #{{ p.sample.revision }}</dt><dd :class="{warn:p.consistent===false && p.online}">{{ !p.online || p.consistent==null ? '未比对' : p.consistent ? '与本机一致' : '与本机有差异' }}</dd></div>
          <div><dt>版本 {{ p.sample.version }}</dt><dd>{{ p.sample.control ? '远程管理' : '仅上报' }}</dd></div>
          <div v-if="p.sample.staged"><dt>已预置升级</dt><dd>{{ p.sample.staged }}</dd></div>
          <div v-if="b">
            <dt>请求调度</dt>
            <dd>{{ b.eligible ? '可调度 · 在途 '+b.inflight : b.cooldown ? '冷却 '+b.cooldown+' 秒' : '已暂停' }}</dd>
          </div>
        </dl>
        <details>
          <summary>负载与调度详情</summary>
          <dl>
            <div><dt>告警</dt><dd>{{ p.sample.warnings }}</dd></div>
            <div><dt>P95 响应时间</dt><dd>{{ p.sample.p95_ms==null ? '—' : fmt(p.sample.p95_ms)+' ms' }}</dd></div>
            <div><dt>上行 / 下行</dt><dd>{{ speed(p.sample.tx_bps) }} / {{ speed(p.sample.rx_bps) }}</dd></div>
            <div><dt>可用磁盘</dt><dd>{{ bytes(p.sample.disk_free) }}</dd></div>
            <template v-if="b">
              <div><dt>调度延迟</dt><dd>{{ b.latency_ms==null ? '—' : fmt(b.latency_ms)+' ms' }}</dd></div>
              <div><dt>尝试 / 传输失败</dt><dd>{{ fmt(b.requests) }} / {{ fmt(b.failures) }}</dd></div>
            </template>
            <div v-else><dt>请求调度</dt><dd>未接入</dd></div>
          </dl>
        </details>
      </template>
      <p v-if="p.result" role="status">{{ p.pending ? '等待节点执行 · ' : '' }}{{ p.result }}</p>
      <div v-if="p.sample?.control && p.online" class="actions">
        <button class="secondary" :disabled="p.pending || reserved(p.id)" @click="open(p.sample.draining?'resume':'drain',p)">{{ p.sample.draining ? titles.resume : titles.drain }}</button>
        <button class="secondary" :disabled="p.pending || reserved(p.id)" @click="open('sync',p)">同步运行配置</button>
      </div>
      <footer>
        <button class="link" :disabled="reserved(p.id)" @click="open('rename',p)">编辑</button>
        <button class="link" @click="open('rotate',p)">重新配对</button>
        <button class="link remove" @click="open('remove',p)">移除</button>
      </footer>
    </article>
  </div>
  <FleetBatch v-if="batch" v-bind="batch" :groups="groups" :reserved="reserved" @close="batch=undefined" @applied="applied" />
  <Modal v-if="action" :title="pairing ? '节点配对配置' : titles[action]" :locked="busy" @close="close">
    <template v-if="pairing">
      <p>令牌仅显示一次。将以下配置保存在 {{ name }} 的私有环境文件中，检查中心地址可通过受信任的 HTTPS 访问后重启节点。</p>
      <code>{{ pairing }}</code>
      <p>仅当允许中心排空、结束排空及覆盖运行配置时，才将 NOVEL_CORE_NODE_CONTROL 设为 true。</p>
      <button class="secondary" @click="copy"><Copy />{{ copied ? '已复制' : '复制配置' }}</button>
    </template>
    <form v-else @submit.prevent="submit">
      <template v-if="action==='add' || action==='rename'">
        <label>节点名称<input class="search" v-model.trim="name" autocomplete="off" required maxlength="48" placeholder="例如 新加坡 01" /></label>
        <label>节点分组（可选）<input class="search" v-model.trim="groupName" autocomplete="off" maxlength="32" list="fleet-groups" placeholder="输入或选择分组" /></label>
        <datalist id="fleet-groups"><option v-for="g in groups" :key="g" :value="g" /></datalist>
        <label>管理地址（可选）<input class="search" v-model.trim="url" autocomplete="off" type="url" maxlength="256" placeholder="https://node.example.com" /></label>
        <small>仅用于在新窗口打开节点面板，留空也能接收上报。</small>
      </template>
      <template v-else>
        <strong>{{ name }}</strong>
        <p v-if="action==='remove'">移除后该节点令牌立即失效。节点服务将继续运行，已下发的操作可能仍会执行。</p>
        <p v-else-if="action==='rotate'">旧令牌立即失效。请在节点端替换令牌并重启服务，恢复上报。</p>
        <p v-else-if="action==='sync'">将本机配置 #{{ source }} 覆盖到节点配置 #{{ current?.sample?.revision }}，包括限流、超时、日志、缓存、稳定性和告警阈值。会立即生效并保留版本记录。凭据及业务数据不参与同步。</p>
        <p v-else-if="action==='drain'">节点将停止接收新的业务请求，已在处理的请求可继续完成。请先确认其他节点有足够可用容量。</p>
        <p v-else>节点将退出排空状态。停用开关和过载保护仍然生效。</p>
      </template>
      <footer><button class="secondary" type="button" :disabled="busy" @click="close">取消</button>
        <button :class="['remove','rotate','drain','sync'].includes(action)?'danger':'primary'" :disabled="busy">{{ titles[action] }}</button>
      </footer>
    </form>
    <p v-if="failure" class="alert" role="alert">{{ failure }}</p>
  </Modal>
</template>

<style scoped>
.filters,.actions,footer,.toolbar,.toolbar > div,.choose,.meta { display:flex; align-items:center; gap:10px }
.filters label { flex:1 }
.filters select { max-width:30% }
.toolbar { flex-wrap:wrap; margin-top:calc(var(--gap) * -0.5) }
.toolbar > div { margin-left:auto; max-width:100% }
.toolbar select { min-width:0 }
.toolbar button { flex:none }
.selected { color:var(--accent); font-size:.92rem }
.choose { cursor:pointer; min-height:42px; min-width:0 }
.choose input { width:18px; height:18px; margin:0; flex:none; accent-color:var(--accent); cursor:pointer }
.choose input:focus-visible,form input:focus-visible { outline:2px solid var(--accent); outline-offset:2px }
.nodes { display:grid; gap:var(--gap); grid-template-columns:repeat(auto-fit,minmax(min(360px,100%),1fr)) }
article { display:flex; flex-direction:column; min-width:0 }
article.chosen { border-color:var(--accent) }
article .choose { flex:1; font-size:1.1rem }
article header { margin-bottom:0; gap:6px }
.meta { flex-wrap:wrap; gap:5px 10px }
.group { background:var(--tint); color:var(--accent); border-radius:6px; padding:3px 7px }
.warn { color:var(--amber) }
.totals { display:grid; grid-template-columns:repeat(4,minmax(0,1fr)); gap:8px; padding:14px 0; margin:12px 0 0; border-block:1px solid var(--line); color:var(--muted); font-size:max(13px,.9rem) }
.totals strong { font-size:1.1rem; color:var(--ink); display:block }
dl { font-size:max(13px,.92rem) }
dl div { padding:8px 0; min-height:40px }
summary { cursor:pointer; color:var(--accent); padding:12px 0; font-size:.93rem }
details { border-top:1px solid var(--line) }
.actions,footer { flex-wrap:wrap }
.actions { margin-top:8px }
footer { justify-content:flex-end; margin-top:18px }
article footer { margin-top:auto; padding-top:12px; gap:20px }
.link { min-height:36px }
.remove { color:var(--red) }
.empty { text-align:center; padding:36px var(--pad) }
.empty p { max-width:440px; margin:12px auto }
form label { display:block; margin-bottom:12px }
form input { margin-top:4px; color:var(--ink) }
code { white-space:pre-wrap; user-select:all }
@media(max-width:620px) {
  .filters { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)) }
  .filters label { grid-column:1/-1 }
  .filters select { min-width:0; max-width:100% }
  .toolbar { gap:4px 10px }
  .toolbar > div { flex:1 1 100% }
  .toolbar select { flex:1 }
  .link,.actions button { min-height:44px }
  .actions button { flex:1 }
}
@media(max-width:420px) {
  .totals { grid-template-columns:1fr 1fr }
}
</style>
