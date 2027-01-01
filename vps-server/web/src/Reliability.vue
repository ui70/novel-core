<script setup lang="ts">
import { computed, ref } from 'vue'
import { duration, fmt, message, useApi, useResource, type Dashboard } from './dashboard'
import Modal from './Modal.vue'

interface Availability {
  up_secs: number
  down_secs: number
  maintenance_secs: number
  unobserved_secs: number
  incidents: number
  percent: number | null
}

const { data, mobile } = defineProps<{data: Dashboard; mobile:boolean}>()
const gate = computed(() => data.admission)
const limits = computed(() => data.settings.stability)
const note = '按本机约 5 秒一次的心跳估算。过载和重启间隔计入不可用，排空、主动停用及未观测时间从分母剔除。外网和上游连通性需单独监测。'
const api = useApi()
const days = ref(7)
const { data: history, error: historyError } = useResource<Availability>(
  () => 'availability?days=' + days.value, () => data.now
)
const target = ref<boolean>()
const busy = ref(false)
const error = ref('')
const status = computed(() => gate.value.draining
  ? gate.value.active ? '排空中' : '已排空'
  : data.disabled ? '已停用' : gate.value.overloaded ? '过载保护中' : '接收请求')

async function apply() {
  if (target.value === undefined || busy.value) return
  busy.value = true
  error.value = ''
  try {
    await api.request('drain', {draining: target.value})
    target.value = undefined
    await api.refresh()
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <section class="panel admission">
    <header>
      <h2>业务请求 <span class="badge" :class="{idle:gate.draining || data.disabled || gate.overloaded}" role="status">{{ status }}</span></h2>
      <div class="tools">
        <a v-if="!mobile" class="link" href="#settings">请求保护设置</a>
        <button class="secondary" @click="target = !gate.draining; error = ''">{{ gate.draining ? '结束排空' : '开始排空' }}</button>
      </div>
    </header>
    <dl>
      <div><dt>处理中</dt><dd>{{ fmt(gate.active) }} <span>/ {{ limits.max_concurrent || '不限' }}</span></dd>
        <meter v-if="mobile && limits.max_concurrent" min="0" :max="Math.max(gate.active,limits.max_concurrent)" :value="gate.active" aria-label="业务并发占用" />
      </div>
      <div><dt>排队中</dt><dd>{{ fmt(gate.queued) }} <span>/ {{ limits.queue_capacity }}</span></dd>
        <meter v-if="mobile && limits.queue_capacity" min="0" :max="limits.queue_capacity" :value="gate.queued" aria-label="队列占用" />
      </div>
      <div><dt>累计拒绝</dt><dd>{{ fmt(gate.rejected) }}</dd></div>
      <div><dt>排队超时</dt><dd>{{ fmt(gate.timed_out) }}</dd></div>
    </dl>
    <p v-if="gate.draining">{{ gate.active ? '正在等待已接收的请求和媒体传输结束。' : '所有已接收的业务请求均已结束。' }}手动结束排空或重启前，服务将继续拒绝新业务。</p>
    <div v-if="mobile" class="policy">
      <small>最长等待 {{ limits.queue_timeout_ms / 1000 }} 秒</small>
      <a class="link" href="#settings">请求保护设置</a>
    </div>
    <p v-else-if="!gate.draining">队列按先到先服务处理，最多等待 {{ fmt(limits.queue_timeout_ms) }} 毫秒。拒绝与超时分别从本次启动开始累计。</p>
  </section>
  <section class="panel availability">
    <header>
      <h2>服务可用率</h2>
      <select v-model="days" aria-label="可用率时间范围">
        <option v-for="n in [1,7,30]" :key="n" :value="n">近 {{ n }} 天</option>
      </select>
    </header>
    <div v-if="historyError" role="alert" class="alert">{{ historyError }}</div>
    <div v-if="mobile && history" class="summary">
      <div class="ring" aria-hidden="true" :style="{'--availability':(history.percent ?? 0) + '%'}">
        <svg viewBox="0 0 28 28"><path d="M2 15h6l4-10 5 18 3-8h6"/></svg>
      </div>
      <div><small>本机可用率</small>
        <strong>{{ history.percent === null ? '—' : history.percent.toFixed(3) + '%' }}</strong>
      </div>
    </div>
    <dl v-if="history">
      <div v-if="!mobile"><dt>本机可用率</dt><dd class="ratio">{{ history.percent === null ? '—' : history.percent.toFixed(3) + '%' }}</dd></div>
      <div><dt>可用时间</dt><dd>{{ duration(history.up_secs) }}</dd></div>
      <div><dt>不可用时间</dt><dd>{{ duration(history.down_secs) }} · {{ history.incidents }} 次</dd></div>
      <div><dt>计划维护</dt><dd>{{ duration(history.maintenance_secs) }}</dd></div>
      <div><dt>未观测</dt><dd>{{ duration(history.unobserved_secs) }}</dd></div>
    </dl>
    <details v-if="mobile">
      <summary>可用率如何计算</summary>
      <p>{{ note }}</p>
    </details>
    <p v-else>{{ note }}</p>
  </section>
  <Modal v-if="target !== undefined" :title="target ? '开始排空' : '结束排空'" :locked="busy" @close="target = undefined">
    <p v-if="target">将拒绝队列中及新到的业务请求，健康检查返回 503。已接收的请求和媒体传输可以继续，管理面板保持可用。</p>
    <p v-else>服务将重新接收业务请求。主动停用和过载保护仍然有效。</p>
    <p v-if="error" role="alert" class="alert">{{ error }}</p>
    <footer>
      <button class="secondary" :disabled="busy" @click="target = undefined">取消</button>
      <button class="primary" :disabled="busy" @click="apply">{{ target ? '确认排空' : '确认结束' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
.ratio { color:var(--accent); font-size:1.35rem; font-variant-numeric:tabular-nums }
h2 .badge { vertical-align:middle; margin-left:5px }
@media (max-width:980px) {
  .admission .tools { width:auto }
  .admission header h2 { display:flex; flex-wrap:wrap; align-items:center; gap:5px; flex:1 }
  .admission h2 .badge { margin:0 }
  .admission .secondary { color:var(--accent); background:var(--tint); border:0; min-height:38px }
  .admission dl,.availability dl { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:12px }
  dl div { align-items:flex-start; justify-content:start; flex-direction:column; gap:3px; border:none; padding:0 }
  dt { font-size:.91rem }
  dd { text-align:left; font-weight:650 }
  .admission dl div { background:var(--surface); padding:12px; border-radius:10px }
  .admission dd { font-size:1.42rem; line-height:1.3 }
  dd span { color:var(--muted); font-size:.91rem; font-weight:450 }
  meter { appearance:none; border:none; width:100%; height:5px; border-radius:6px; overflow:hidden; background:var(--line); margin:6px 0 1px }
  meter::-webkit-meter-bar { background:var(--line); border:0 }
  meter::-webkit-meter-optimum-value { background:var(--accent); border-radius:6px }
  meter::-moz-meter-bar { background:var(--accent) }
  .policy,.summary { display:flex; align-items:center; gap:12px }
  .policy { justify-content:space-between; margin:7px 0 -7px }
  .policy a,summary { min-height:41px; line-height:41px }
  .summary { margin:6px 0 17px; gap:16px }
  .summary strong { display:block; font-size:1.78rem; line-height:1.3; letter-spacing:-.6px }
  .ring { display:grid; place-items:center; width:65px; height:65px; border-radius:50%; background:conic-gradient(var(--green) var(--availability),var(--line) 0) }
  .ring svg { background:var(--panel); border-radius:50%; padding:13px; width:53px; height:53px; fill:none; stroke:var(--green); stroke-width:2; stroke-linejoin:round; stroke-linecap:round }
  .availability dl { padding:14px 0; border-block:1px solid var(--line) }
  .availability dt { gap:7px }
  .availability dt::before { content:""; width:7px; height:7px; border-radius:50%; background:var(--green) }
  .availability dl div:nth-child(2) dt::before { background:var(--red) }
  .availability dl div:nth-child(3) dt::before { background:var(--amber) }
  .availability dl div:nth-child(4) dt::before { background:var(--muted) }
  .availability dd { padding-left:14px }
  details { margin-bottom:-8px; font-size:.92rem }
  summary { color:var(--muted); cursor:pointer }
  details p { margin:0 0 12px }
}
</style>
