<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { ArrowRight, ChevronRight, Layers, Search } from '@lucide/vue'
import { bytes, duration, fmt, shortKey, useResource, type Dashboard, type InstanceList } from './dashboard'
import Empty from './Empty.vue'
import InstanceDetail from './InstanceDetail.vue'
import Pager from './Pager.vue'

const { data, compact } = defineProps<{data: Dashboard; compact?: boolean}>()
const query = ref('')
const search = ref('')
const filter = ref('all')
const page = ref(1)
const selected = ref('')
watch(query, (text, _, cleanup) => {
  const timer = setTimeout(() => search.value = text.trim(), 250)
  cleanup(() => clearTimeout(timer))
})
watch([filter, search], () => page.value = 1)
const loadedOnly = computed(() => compact || ['loaded', 'active', 'idle'].includes(filter.value))
const { data: records, error, reload } = useResource<InstanceList>(() => {
  if (loadedOnly.value) return ''
  return 'instances?' + new URLSearchParams({
    q: search.value, page: String(page.value), banned: String(filter.value === 'banned'),
    unloaded: String(filter.value === 'unloaded')
  })
}, () => data.now)
const loaded = computed(() => new Map(data.instances.map(i => [i.key, i])))
const storage = computed(() => new Map(data.cache.entries.map(e => [e.key, e.bytes])))
const activity = (key: string) => {
  const live = loaded.value.get(key)
  return !live ? '未加载' : data.now - live.last_seen < 300 ? '活跃' : '空闲'
}
const liveRows = computed(() => data.instances
  .filter(row => (row.key.includes(search.value.toLowerCase()) || row.note.toLowerCase().includes(search.value.toLowerCase())) &&
    (filter.value !== 'active' || activity(row.key) === '活跃') &&
    (filter.value !== 'idle' || activity(row.key) === '空闲'))
  .sort((a, b) => b.last_seen - a.last_seen))
const count = computed(() => loadedOnly.value ? liveRows.value.length : records.value?.total)
const rows = computed(() => {
  if (loadedOnly.value) {
    const start = (page.value - 1) * 50
    return liveRows.value.slice(start, start + (compact ? 5 : 50)).map(row => ({
      ...row, media_bytes: null,
    }))
  }
  return records.value?.items ?? []
})
function usage(key: string) {
  const size = storage.value.get(key)
  return size === undefined ? '—' : bytes(size)
}
</script>

<template>
  <section class="panel table-panel">
    <header>
      <h2>{{ compact ? '最近访问' : '实例列表' }}<small v-if="!compact && count !== undefined">
        共 {{ fmt(count) }} 个
      </small></h2>
      <a v-if="compact" class="link" href="#instances">查看全部 <ArrowRight :size="15" /></a>
      <div v-else class="tools">
        <label class="search">
          <Search :size="16" />
          <input v-model="query" type="search" placeholder="搜索实例标识或备注" aria-label="搜索实例标识" maxlength="128" />
        </label>
        <select v-model="filter" aria-label="实例状态">
          <option value="all">全部记录</option>
          <option value="banned">仅封禁</option>
          <option value="loaded">已加载</option>
          <option value="active">活跃</option>
          <option value="idle">空闲</option>
          <option value="unloaded">未加载</option>
        </select>
      </div>
    </header>
    <p v-if="!compact">{{ loadedOnly ? '实时列表显示本次加载后的请求数，访问策略可在详情查看。' : '显示持久化的累计请求和媒体传输量，数据可能延迟数秒。' }}</p>
    <div v-if="error && !loadedOnly" class="alert" role="alert">{{ error }}</div>
    <div v-if="rows.length" class="instance-rows">
      <button v-for="row in rows" :key="row.key" :aria-label="'实例详情 ' + (row.note || shortKey(row.key))" @click="selected = row.key">
        <span class="instance-icon"><Layers /></span>
        <span class="instance-summary">
          <b>{{ row.note || shortKey(row.key) }}</b>
          <small>{{ fmt(row.requests) }} 次请求 · {{ !row.last_seen ? '未访问' : data.now - row.last_seen < 10 ? '刚刚' : duration(data.now - row.last_seen) + '前' }}</small>
        </span>
        <span class="badge" :class="{idle: !row.banned && activity(row.key) !== '活跃', bad:row.banned}">{{ row.banned ? '已封禁' : activity(row.key) }}</span>
        <ChevronRight class="chevron" />
      </button>
    </div>
    <div v-if="rows.length" class="table-scroll">
      <table class="instances">
        <thead><tr><th>实例标识</th><th>状态</th><th>请求数</th><th>{{ loadedOnly ? '设备数' : '媒体传输' }}</th><th>缓存</th><th>最近访问</th><th></th></tr></thead>
        <tbody>
          <tr v-for="row in rows" :key="row.key">
            <td>
              <button class="key" @click="selected = row.key">{{ shortKey(row.key) }}</button>
              <small v-if="row.note" :title="row.note">{{ row.note }}</small>
            </td>
            <td><span class="badge" :class="{idle: !row.banned && activity(row.key) !== '活跃', bad:row.banned}">{{ row.banned ? '已封禁' : activity(row.key) }}</span></td>
            <td>{{ fmt(row.requests) }}</td>
            <td>{{ loadedOnly ? loaded.get(row.key)?.devices : bytes(row.media_bytes) }}</td>
            <td>{{ usage(row.key) }}</td>
            <td>{{ !row.last_seen ? '—' : data.now - row.last_seen < 10 ? '刚刚' : duration(data.now - row.last_seen) + '前' }}</td>
            <td><button class="link" @click="selected = row.key">详情 <ChevronRight :size="15" /></button></td>
          </tr>
        </tbody>
      </table>
    </div>
    <Empty v-else-if="!error || loadedOnly">{{ count === undefined ? '正在查询实例…' : '暂无符合条件的实例' }}</Empty>
    <Pager v-if="!compact && count !== undefined" v-model="page" :pages="Math.ceil(count / 50)" />
    <InstanceDetail v-if="selected" :instance="selected" :data="data" @saved="reload" @close="selected = ''" />
  </section>
</template>

<style scoped>
.instances :is(th,td):nth-child(n+3) { text-align:right }
.key { font-weight:500 }

td small { display:block; max-width:14ch; overflow:hidden; white-space:nowrap; text-overflow:ellipsis }
.instance-rows { display:none }
@media(max-width:740px) {
  .tools .search { flex:1 1 150px }
  .tools select { flex:0 1 auto }
  .table-scroll { display:none }
  .instance-rows { display:block }
  .instance-rows button { display:flex; text-align:left; width:100%; padding:14px 0; gap:10px; border-top:1px solid var(--line) }
  .instance-rows button:last-child { padding-bottom:2px }
  .instance-icon { display:grid; place-items:center; background:var(--tint); color:var(--accent); border-radius:12px; width:38px; height:38px; flex:none }
  .instance-summary { display:grid; flex:1; min-width:0; gap:3px }
  .instance-summary b { white-space:nowrap; overflow:hidden; text-overflow:ellipsis; font-weight:600 }
  .chevron { color:var(--muted); width:16px; margin-left:-6px }
}
@media(max-width:355px) {
  .instance-icon { display:none }
}
</style>
