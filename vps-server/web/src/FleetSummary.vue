<script setup lang="ts">
import { computed } from 'vue'
import { Network, Plus } from '@lucide/vue'
import { bytes, fmt, type Dashboard } from './dashboard'
import { online, percent, type Fleet } from './fleet'

const { data, fleet } = defineProps<{data:Dashboard; fleet:Fleet}>()
const emit = defineEmits<{add:[]; differences:[]}>()
const gateway = computed(() => fleet.gateway)
const missing = computed(() => gateway.value.backends
  .filter(b => !fleet.items.some(p => p.id===b.id)).map(b => '#'+b.id))
const totals = computed(() => {
  const peers = fleet.items.filter(online)
  const samples = peers.map(p => p.sample)
  const local = data.system
  const memory = local.memory_used != null && local.memory_total
    ? local.memory_used * 100 / local.memory_total : null
  const values = (group:(number|null)[]) => group.filter((n):n is number => n != null)
  const load = (group:(number|null)[]) => {
    const measured = values(group)
    return percent(measured.length ? measured.reduce((a,b) => a+b,0)/measured.length : null)
  }
  const network = (key:'rx_bps'|'tx_bps') => {
    const rates = values([local[key], ...samples.map(s => s[key])])
    return rates.length ? bytes(rates.reduce((a,b) => a+b,0))+'/s' : '—'
  }
  const sum = (key:'requests'|'errors'|'warnings'|'active'|'queued', local:number) =>
    fmt(samples.reduce((n,s)=> n+s[key],local))
  return {
    connected:peers.length,
    cpu:load([local.cpu_percent, ...samples.map(s => s.cpu)]),
    memory:load([memory, ...samples.map(s => s.memory)]),
    rx:network('rx_bps'), tx:network('tx_bps'),
    requests:sum('requests',data.metrics.requests), errors:sum('errors',data.metrics.errors),
    alerts:sum('warnings',data.warnings.length),
    active:sum('active',data.admission.active), waiting:sum('queued',data.admission.queued),
    changed:peers.filter(p => p.consistent === false).length,
    unknown:peers.filter(p => p.consistent == null).length,
  }
})
</script>

<template>
  <section class="panel hub">
    <header>
      <h2><Network :size="20"/>集群概览</h2>
      <button class="primary" :disabled="fleet.items.length>=fleet.limit" @click="emit('add')"><Plus/>添加节点</button>
    </header>
    <div class="metrics">
      <div><small>在线成员</small><strong>{{ totals.connected }} / {{ fleet.items.length }}</strong>
        <span :class="{warn:totals.alerts!=='0'}">全局告警 {{ totals.alerts }}</span>
      </div>
      <div><small>当前并发</small><strong>{{ totals.active }}</strong><span>排队 {{ totals.waiting }}</span></div>
      <div><small>累计请求</small><strong>{{ totals.requests }}</strong><span>错误 {{ totals.errors }}</span></div>
      <div><small>平均 CPU</small><strong>{{ totals.cpu }}</strong><span>内存 {{ totals.memory }}</span></div>
      <div><small>网卡上行</small><strong>{{ totals.tx }}</strong><span>下行 {{ totals.rx }}</span></div>
      <div><small>成员配置差异</small><strong :class="{warn:totals.changed}">{{ totals.changed }}</strong>
        <button v-if="totals.changed" class="link" @click="emit('differences')">查看差异节点</button>
        <span v-else>{{ totals.unknown ? '未比对 '+totals.unknown+' 台' : '基准 #'+fleet.source }}</span>
      </div>
    </div>
    <div class="gateway">
      <span class="badge" :class="{idle:!gateway.enabled}">
        {{ gateway.enabled ? '智能调度' : '调度未启用' }}
      </span>
      <template v-if="gateway.enabled">
        <span>可调度 <b>{{ gateway.backends.filter(b => b.eligible).length }} / {{ gateway.backends.length }}</b></span>
        <span>远端返回 <b>{{ fmt(gateway.forwarded) }}</b></span>
        <span>切换 <b>{{ fmt(gateway.failovers) }}</b></span>
        <span>本机兜底 <b>{{ fmt(gateway.local) }}</b></span>
      </template>
      <span v-else>请求由本机处理</span>
    </div>
    <p v-if="missing.length" class="warn">调度配置包含未登记的节点 {{ missing.join('、') }}，请核对中心环境文件。</p>
    <details>
      <summary>本机 · {{ data.version }} · CPU {{ percent(data.system.cpu_percent) }}</summary>
      <p>本机并发 {{ fmt(data.admission.active) }} · 请求 {{ fmt(data.metrics.requests) }} · 错误 {{ fmt(data.metrics.errors) }} · 告警 {{ data.warnings.length }}</p>
      <p>汇总本机与在线成员，负载均值和网速总和仅使用有效样本。请求和错误从各自启动起累计，入口与成员分别计数，同一请求可能计入两次。配置对比仅统计在线成员。</p>
      <p>每 15 秒上报，60 秒未上报标为离线。离线卡片显示最后一次采样。调度仅适用于支持的只读业务，调度计数从本机启动起累计。</p>
      <p>在中心环境文件中配置 NOVEL_CORE_CLUSTER_BACKENDS 并重启。每项填写节点编号和对应的 HTTPS 业务地址，例如 1=https://api.example.com，多项用英文逗号分隔。管理地址只用于打开面板。</p>
      <a class="link" href="#operations">备份与迁移</a>
    </details>
  </section>
</template>

<style scoped>
h2,.gateway { display:flex; align-items:center; gap:9px }
h2 svg { color:var(--accent) }
.metrics { display:grid; grid-template-columns:repeat(6,minmax(0,1fr)); gap:14px 8px; border-top:1px solid var(--line); padding-block:16px }
.metrics > div { min-width:0 }
small,span,summary,p { font-size:max(12px,.9rem); color:var(--muted) }
strong { display:block; font-size:1.38rem; line-height:1.28; margin-block:5px }
.warn { color:var(--amber) }
.gateway { flex-wrap:wrap; gap:8px 20px; padding:10px 12px; border-radius:12px; background:var(--bg) }
.gateway .badge:not(.idle) { color:var(--green) }
b { color:var(--ink); font-weight:600 }
summary { cursor:pointer; padding-block:12px; margin-bottom:-12px }
p { margin:10px 0 }
.link { font-size:max(12px,.9rem); padding:10px 0; margin:-10px 0 }
@media(max-width:1200px) {
  .metrics { grid-template-columns:repeat(3,minmax(0,1fr)) }
}
@media(max-width:620px) {
  .metrics { grid-template-columns:1fr 1fr }
  strong { font-size:1.2rem }
  .gateway { gap:6px 14px }
  .gateway .badge { justify-self:start }
}
</style>
