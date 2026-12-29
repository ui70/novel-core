<script setup lang="ts">
import { ref } from 'vue'
import { dateTime, duration, useResource } from './dashboard'
import Pager from './Pager.vue'
import Empty from './Empty.vue'

interface Run {
  id: number
  started_at: number
  ended_at: number | null
  duration_secs: number
  status: 'running' | 'clean' | 'interrupted' | 'failed'
  version: string
}
const { now } = defineProps<{now:number}>()
const { data, error } = useResource<{items:Run[]}>(() => 'restarts', () => now)
const label = {running:'运行中', clean:'正常退出', interrupted:'意外中断', failed:'异常退出'}
const page = ref(1)
const pageSize = 8
</script>

<template>
  <section class="panel">
    <header><h2>重启记录</h2><small>最近启动的进程排在前面</small></header>
    <p>服务的两个端口均绑定成功后才记录启动。意外中断的结束时间和运行时长根据最后一次心跳估算。</p>
    <div v-if="error" class="alert" role="alert">{{ error }}</div>
    <template v-if="data?.items.length">
      <article v-for="run in data.items.slice((page-1)*pageSize, page*pageSize)" :key="run.id">
        <span class="badge" :class="{warn:run.status === 'interrupted' || run.status === 'failed', idle:run.status === 'clean'}">{{ label[run.status] }}</span>
        <div><small>版本</small>{{ run.version }}</div>
        <div><small>启动时间</small>{{ dateTime(run.started_at) }}</div>
        <div><small>结束时间</small>{{ run.ended_at ? dateTime(run.ended_at) : '—' }}</div>
        <div><small>运行时长</small>{{ duration(run.duration_secs) }}</div>
      </article>
      <Pager v-model="page" :pages="Math.ceil(data.items.length/pageSize)" />
    </template>
    <Empty v-else-if="!error">{{ data ? '暂无记录' : '读取记录中…' }}</Empty>
  </section>
</template>

<style scoped>
article { display:grid; grid-template-columns:84px 1fr 1.4fr 1.4fr 1fr; gap:12px; align-items:center; font-size:13px; border-top:1px solid var(--line); padding:14px 0 }
article:last-of-type { padding-bottom:0 }
.badge { justify-self:start }
article small { display:block; margin-bottom:3px }
@media (max-width:760px) {
  article { grid-template-columns:1fr 1fr; gap:8px }
  .badge { grid-column:1 / -1 }
}
</style>
