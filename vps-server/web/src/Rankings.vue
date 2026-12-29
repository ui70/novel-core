<script setup lang="ts">
import { computed, ref } from 'vue'
import { ChevronRight } from '@lucide/vue'
import { bytes, dateTime, fmt, shortKey, useResource, type Dashboard } from './dashboard'
import InstanceDetail from './InstanceDetail.vue'
import Empty from './Empty.vue'

interface Row { key:string; value:number }
interface Rankings { requests:Row[]; elapsed_ms:Row[]; media_bytes:Row[] }
const { data } = defineProps<{data:Dashboard}>()
const days = ref(1)
const instance = ref('')
const { data:ranking, error } = useResource<Rankings>(() => 'rankings?days=' + days.value, () => Math.floor(data.now / 60))
const notes = computed(() => new Map(data.instances.map(item => [item.key, item.note])))
const groups = computed(() => [
  { title:'请求量', rows:ranking.value?.requests, format:(n:number) => fmt(n) + ' 次' },
  { title:'累计请求耗时', rows:ranking.value?.elapsed_ms, format:(n:number) => n < 1000 ? fmt(n) + ' ms' : fmt(n / 1000) + ' 秒' },
  { title:'媒体传输', rows:ranking.value?.media_bytes, format:bytes },
  { title:'缓存占用', rows:data.cache.entries.filter(row => row.bytes > 0).sort((a,b) => b.bytes - a.bytes)
      .slice(0,10).map(row => ({key:row.key, value:row.bytes})), format:bytes, snapshot:true },
])
</script>

<template>
  <section class="panel">
    <header>
      <h2>实例资源排行</h2>
      <select v-model="days" aria-label="排行时间范围">
        <option :value="1">近 24 小时</option>
        <option :value="7">近 7 天</option>
        <option :value="30">近 30 天</option>
      </select>
    </header>
    <small>各项显示前 10 个实例，点击查看详情。历史统计按整点汇总，包含当前小时。耗时为各请求处理时长之和，包含等待时间。缓存为最近扫描快照。</small>
    <p v-if="error" class="alert" role="alert">{{ error }}</p>
  </section>
  <div class="rankings">
    <section v-for="group in groups" :key="group.title" class="panel">
      <header><h2>{{ group.title }}</h2><small v-if="group.snapshot">{{ data.cache.scanned_at ? dateTime(data.cache.scanned_at) : '尚未扫描' }}</small></header>
      <small v-if="group.snapshot && data.cache.partial">扫描结果不完整</small>
      <Empty v-if="!group.rows">{{ error ? '排行暂不可用' : '正在读取排行…' }}</Empty>
      <Empty v-else-if="!group.rows.length">暂无记录</Empty>
      <button v-for="(item, i) in group.rows" :key="item.key" :title="item.key" @click="instance = item.key">
        <small>{{ i+1 }}</small>
        <span>
          <b>{{ notes.get(item.key) || shortKey(item.key) }}</b>
          <i :style="{width: (100 * item.value / Math.max(1,group.rows?.[0].value ?? 0)) + '%'}"></i>
        </span>
        {{ group.format(item.value) }}<ChevronRight />
      </button>
    </section>
  </div>
  <InstanceDetail v-if="instance" :instance="instance" :data="data" @close="instance = ''" />
</template>

<style scoped>
.rankings { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:var(--gap) }
button { width:100%; padding:11px 0; font-size:13px; border-top:1px solid var(--line) }
button small { min-width:2ch }
button span { flex:1; min-width:0; text-align:left }
b { display:block; font-weight:500; white-space:nowrap; overflow:hidden; text-overflow:ellipsis }
i { display:block; background:var(--accent); height:4px; border-radius:4px; margin-top:4px }
button svg { width:15px; color:var(--muted) }
@media(max-width:740px) { .rankings { grid-template-columns:minmax(0,1fr) } }
</style>
