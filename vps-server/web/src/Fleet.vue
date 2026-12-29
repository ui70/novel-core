<script setup lang="ts">
import { computed, ref, shallowRef } from 'vue'
import { Copy, ExternalLink, Plus, Search, Server } from '@lucide/vue'
import Modal from './Modal.vue'
import { bytes, dateTime, fmt, message, useApi, useResource, type Dashboard } from './dashboard'

interface Sample {
  boot:string; version:string; revision:number; control:boolean
  disabled:boolean; draining:boolean; overloaded:boolean
  cpu:number|null; memory:number|null; disk_free:number|null
  active:number; queued:number; requests:number; errors:number; warnings:number
}
interface Peer {
  id:number; name:string; url:string; revision:number; seen:number|null
  sample:Sample|null; online:boolean; pending:boolean; result:string|null
}
const titles = {add:'添加节点', rename:'编辑节点', rotate:'重新配对', remove:'移除节点', drain:'开始排空', resume:'结束排空', sync:'同步运行配置'}
type Action = keyof typeof titles
const { data } = defineProps<{data:Dashboard}>()
const { request } = useApi()
const { data:group, error, reload } = useResource<{items:Peer[];limit:number}>(()=>'fleet', ()=>data.now)
const peers = computed(()=>group.value?.items ?? [])
const online = computed(()=>peers.value.filter(p=>p.online))
const search = ref('')
const filter = ref('all')
const visible = computed(()=>peers.value.filter(p=>
  (filter.value==='all' || (filter.value==='online')===p.online) &&
  (p.name+' '+p.url).toLowerCase().includes(search.value.trim().toLowerCase())))
function status(p:Peer) {
  if (!p.online || !p.sample) return p.seen ? '离线' : '等待配对'
  const s = p.sample
  return s.disabled ? '已停用' : s.draining ? '排空中' : s.overloaded ? '过载' : s.warnings ? '有告警' : '运行中'
}
const percent = (v:number|null)=>v===null ? '—' : fmt(v)+'%'
const action = ref<Action>()
const current = shallowRef<Peer>()
const name = ref('')
const url = ref('')
const source = ref(0)
const busy = ref(false)
const failure = ref('')
const pairing = ref('')
const copied = ref(false)
function open(next:Action, p?:Peer) {
  current.value = p
  name.value = p?.name ?? ''
  url.value = p?.url ?? ''
  source.value = data.settings_version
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
      action:action.value, id:p?.id, revision:p?.revision, name:name.value, url:url.value,
      boot:p?.sample?.boot, expected:p?.sample?.revision, source:source.value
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
  <section class="panel hub">
    <header>
      <h2><Server /> 本机 · {{ data.version }}</h2>
      <button class="primary" :disabled="!group || peers.length>=group.limit" @click="open('add')"><Plus />添加节点</button>
    </header>
    <div class="totals">
      <div>远程在线<strong>{{ group ? online.length+' / '+peers.length : '—' }}</strong></div>
      <div>远程告警<strong>{{ group ? fmt(online.reduce((n,p)=>n+(p.sample?.warnings ?? 0),0)) : '—' }}</strong></div>
      <div>本机并发<strong>{{ fmt(data.admission.active) }}</strong></div>
      <div>本机 CPU<strong>{{ percent(data.system.cpu_percent) }}</strong></div>
    </div>
    <small>节点每 15 秒上报，60 秒未上报标为离线。离线数据保留最后一次采样。<a class="link" href="#operations">备份与迁移</a></small>
  </section>
  <p v-if="error" class="alert" role="alert">{{ error }}</p>
  <div v-if="peers.length" class="filters">
    <label class="search"><Search :size="16"/><input v-model="search" placeholder="搜索节点名称或地址" aria-label="搜索节点" type="search" /></label>
    <select v-model="filter" aria-label="节点状态"><option value="all">全部状态</option><option value="online">在线</option><option value="offline">未连接</option></select>
  </div>
  <section v-if="group && !visible.length" class="panel empty">
    <h2>{{ peers.length ? '没有匹配的节点' : '接入第一台服务器' }}</h2>
    <p v-if="!peers.length">添加节点后，将配对配置写入该服务器的环境文件并重启。默认只上报状态，节点无需开放管理端口。</p>
  </section>
  <div class="nodes">
    <article v-for="p in visible" :key="p.id" class="panel">
      <header>
        <h2>{{ p.name }}<a v-if="p.url" class="icon" :href="p.url" target="_blank" rel="noopener noreferrer" :aria-label="'打开 '+p.name+' 的面板'"><ExternalLink /></a></h2>
        <b :class="{ok:status(p)==='运行中', warn:p.online}">{{ status(p) }}</b>
      </header>
      <small>{{ p.seen ? '最后上报 '+dateTime(p.seen) : '在节点端配置配对令牌后启动服务' }}</small>
      <template v-if="p.sample">
        <div class="totals">
          <div>CPU<strong>{{ percent(p.sample.cpu) }}</strong></div>
          <div>内存<strong>{{ percent(p.sample.memory) }}</strong></div>
          <div>并发<strong>{{ fmt(p.sample.active) }}</strong></div>
          <div>排队<strong>{{ fmt(p.sample.queued) }}</strong></div>
        </div>
        <dl>
          <div><dt>请求 / 错误</dt><dd>{{ fmt(p.sample.requests) }} / {{ fmt(p.sample.errors) }}</dd></div>
          <div><dt>可用磁盘</dt><dd>{{ bytes(p.sample.disk_free) }}</dd></div>
          <div><dt>版本</dt><dd>{{ p.sample.version }} · 配置 #{{ p.sample.revision }}</dd></div>
          <div><dt>管理权限</dt><dd>{{ p.sample.control ? '远程管理' : '仅上报' }}</dd></div>
        </dl>
      </template>
      <p v-if="p.result" role="status">{{ p.pending ? '等待节点执行 · ' : '' }}{{ p.result }}</p>
      <div v-if="p.sample?.control && p.online" class="actions">
        <button class="secondary" :disabled="p.pending" @click="open(p.sample.draining?'resume':'drain',p)">{{ p.sample.draining ? titles.resume : titles.drain }}</button>
        <button class="secondary" :disabled="p.pending" @click="open('sync',p)">同步运行配置</button>
      </div>
      <footer>
        <button class="link" @click="open('rename',p)">编辑</button>
        <button class="link" @click="open('rotate',p)">重新配对</button>
        <button class="link remove" @click="open('remove',p)">移除</button>
      </footer>
    </article>
  </div>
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
.hub,.filters { margin-bottom:var(--gap) }
.filters,.actions,h2,footer { display:flex; align-items:center; gap:10px }
h2 { min-width:0; flex:1; line-height:1.4 }
h2 svg,.icon { flex:none }
.filters label { flex:1 }
.nodes { display:grid; gap:var(--gap); grid-template-columns:repeat(auto-fit,minmax(min(360px,100%),1fr)) }
article { display:flex; flex-direction:column; min-width:0 }
article header { margin-bottom:0 }
b { color:var(--muted); font-size:13px }
b.warn { color:var(--amber) }
b.ok { color:var(--green) }
b::before { content:""; display:inline-block; width:7px; height:7px; border-radius:50%; background:currentColor; margin-right:6px }
.totals { display:grid; grid-template-columns:repeat(4,minmax(0,1fr)); gap:8px; padding:14px 0; margin:12px 0; border-block:1px solid var(--line); color:var(--muted); font-size:13px }
.totals strong { font-size:1.15rem; color:var(--ink); display:block }
.hub strong { font-size:1.45rem }
dl { font-size:13px; margin-bottom:12px }
dd { text-align:right }
.actions,footer { flex-wrap:wrap }
footer { justify-content:flex-end; margin-top:18px }
article footer { margin-top:auto; padding-top:12px; gap:20px }
.link { min-height:36px }
.hub .link { display:inline; padding-block:10px }
.remove { color:var(--red) }
.empty { text-align:center; padding-block:42px }
.empty h2 { justify-content:center }
.empty p { max-width:440px; margin:12px auto }
form label { display:block; margin-bottom:12px }
form input { margin-top:4px; color:var(--ink) }
code { white-space:pre-wrap; user-select:all }
@media(max-width:520px) {
  .totals { grid-template-columns:1fr 1fr }
  .link,.actions button { min-height:44px }
  .actions button { flex:1 }
}
</style>
