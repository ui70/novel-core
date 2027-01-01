<script setup lang="ts">
import { computed } from 'vue'
import { duration, fmt, percent, time, type Dashboard } from './dashboard'

const { data, status } = defineProps<{data: Dashboard; status:string}>()
const memory = computed(() => data.system.memory_used == null ? '—' :
  percent(data.system.memory_used, data.system.memory_total ?? 0))
</script>

<template>
  <section class="health" aria-label="服务状态">
    <div class="summary">
      <span class="badge" :class="{warn:status !== '服务运行中'}" role="status">{{ status }}</span>
      <small>更新于 {{ time(data.now) }}</small>
    </div>
    <dl>
      <div><dt>运行时长</dt><dd>{{ duration(data.uptime_secs) }}</dd></div>
      <div><dt>CPU</dt><dd>{{ data.system.cpu_percent == null ? '—' : fmt(data.system.cpu_percent) + '%' }}</dd></div>
      <div><dt>内存</dt><dd>{{ memory }}</dd></div>
    </dl>
  </section>
</template>

<style scoped>
.health { padding:16px; background:var(--sidebar-bg); border-radius:12px }
.summary { display:flex; justify-content:space-between; align-items:center; gap:8px }
dl { display:grid; grid-template-columns:1.5fr 1fr 1fr; margin-top:16px }
dl div { display:grid; align-content:start; gap:4px; min-height:0; padding:0; border:0 }
dl div + div { border-left:1px solid var(--line); padding-left:12px }
dt { font-size:12px }
dd { text-align:left; font-size:16px; font-weight:600 }
</style>
