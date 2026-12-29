<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { Clock, HardDrive, Layers, RefreshCw, Search, ShieldCheck } from '@lucide/vue'
import { bytes, dateTime, fmt, message, shortKey, useApi, useResource } from './dashboard'
import DevicePoolCleanup from './DevicePoolCleanup.vue'
import Empty from './Empty.vue'
import Modal from './Modal.vue'
import Pager from './Pager.vue'
import Stat from './Stat.vue'

defineProps<{now:number}>()
interface Item {
  key:string; note:string; loaded:boolean; protected:boolean; orphan:boolean
  status:'regular'|'missing'|'abnormal'; bytes:number; modified:number; last_seen:number
  idle_days:number|null; eligible:boolean; reason:string
}
interface Storage {
  time:number; partial:boolean; invalid:number; total:number; items:Item[]
  summary:{
    files:number; loaded:number; unloaded:number; bytes:number; abnormal:number; orphan:number; protected:number
    idle7:number; idle30:number; idle90:number; eligible:number; eligible_bytes:number
  }
}
const filters = {
  all:'全部实例', idle:'闲置实例', eligible:'可清理', protected:'已保护',
  loaded:'已加载', unloaded:'未加载', abnormal:'文件异常', orphan:'孤立目录',
}
const days = ref<7|30|90>(30)
const filter = ref('all')
const sort = ref('idle')
const input = ref('')
const query = ref('')
const page = ref(1)
watch([days,filter,sort,query], () => page.value = 1)
const { data, error, reload } = useResource<Storage>(() => 'pools/storage?' + new URLSearchParams({
  days:String(days.value), filter:filter.value, sort:sort.value, q:query.value, page:String(page.value),
}), () => 0)
const summary = computed(() => data.value?.summary)
const pages = computed(() => Math.ceil((data.value?.total ?? 0) / 30))
watch(data, result => {
  if (result && page.value > pages.value) page.value = Math.max(1,pages.value)
})

const api = useApi()
const unprotect = ref<Item>()
const selected = ref('')
const saving = ref('')
const failure = ref('')
const notice = ref('')
function scan() {
  failure.value = ''
  error.value = ''
  data.value = undefined
  reload()
}
async function protect(item:Item) {
  if (saving.value) return
  saving.value = item.key
  notice.value = failure.value = ''
  try {
    await api.request('pools/storage/protect', {key:item.key, protected:!item.protected})
    notice.value = shortKey(item.key) + (item.protected ? ' 已取消保护。' : ' 已启用保护。')
    scan()
  } catch (e) { failure.value = message(e) }
  finally {
    saving.value = ''
    unprotect.value = undefined
  }
}
function cleaned(size:number) {
  notice.value = shortKey(selected.value) + ' 已删除设备池文件，大小 ' + bytes(size) + '。'
  selected.value = failure.value = ''
  scan()
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>设备池存储</h2>
      <button class="link" :disabled="!!saving || (!data && !error)" @click="notice = ''; scan()"><RefreshCw />重新扫描</button>
    </header>
    <form class="filters" @submit.prevent="query = input.trim()">
      <div class="search">
        <input v-model="input" type="search" placeholder="实例标识或备注" aria-label="搜索存储实例" />
        <button v-if="query || input" type="button" class="link" @click="input = query = ''">清除</button>
        <button class="link" aria-label="搜索"><Search /></button>
      </div>
      <select v-model="days" aria-label="闲置阈值">
        <option v-for="n in [7,30,90]" :key="n" :value="n">闲置满 {{ n }} 天</option>
      </select>
      <select v-model="filter" aria-label="筛选存储实例">
        <option v-for="(label,id) in filters" :key="id" :value="id">{{ label }}</option>
      </select>
      <select v-model="sort" aria-label="存储排序">
        <option value="idle">闲置最长</option>
        <option value="size">文件最大</option>
        <option value="modified">最近修改</option>
      </select>
    </form>
    <small v-if="data" class="meta">本机全部扫描结果 · {{ dateTime(data.time) }}</small>
    <p v-if="data?.partial || data?.invalid" class="alert" role="alert">
      <span v-if="data.partial">扫描未完成，统计仅覆盖已扫描部分。</span>
      <span v-if="data.invalid">已跳过 {{ fmt(data.invalid) }} 个无效条目。</span>
    </p>
    <p v-if="error || failure" class="alert" role="alert">{{ error || failure }}</p>
    <p v-if="notice" class="success" role="status">{{ notice }}</p>
    <Empty v-if="!data && !error">正在扫描本机设备池文件…</Empty>
  </section>
  <div v-if="summary" class="stats">
    <Stat :icon="HardDrive" label="文件占用" :value="bytes(summary.bytes)">共 {{ fmt(summary.files) }} 个正常文件</Stat>
    <Stat :icon="Layers" label="已加载" :value="fmt(summary.loaded)" color="violet">另有 {{ fmt(summary.unloaded) }} 个文件未加载</Stat>
    <Stat :icon="Clock" label="闲置实例" :value="fmt(summary[`idle${days}`])" color="orange">至少 {{ days }} 天未访问</Stat>
    <Stat :icon="ShieldCheck" label="可清理" :value="bytes(summary.eligible_bytes)" color="green">{{ fmt(summary.eligible) }} 个实例符合条件</Stat>
  </div>
  <section v-if="data" class="panel">
    <header>
      <h2>实例文件<small>匹配 {{ fmt(data.total) }} 个<span v-if="query"> · 搜索「{{ query }}」</span></small></h2>
      <small>本机已保护 {{ fmt(data.summary.protected) }} 个 · 异常 {{ fmt(data.summary.abnormal) }} 个 · 孤立 {{ fmt(data.summary.orphan) }} 个</small>
    </header>
    <p>闲置按最近访问时间计算。只有未加载、未保护且文件也满 {{ days }} 天未修改的闲置实例，才可手动清理。</p>
    <Empty v-if="!data.items.length">暂无符合条件的实例</Empty>
    <article v-for="item in data.items" :key="item.key" class="entry">
      <div class="identity">
        <b v-if="item.note">{{ item.note }}</b>
        <code :title="item.key">{{ shortKey(item.key) }}</code>
        <div class="tags">
          <span class="badge" :class="{idle:!item.loaded}">{{ item.loaded ? '已加载' : '未加载' }}</span>
          <span v-if="item.protected" class="badge protected">已保护</span>
          <span v-if="item.orphan" class="badge warn">孤立</span>
        </div>
      </div>
      <div>
        <b>{{ item.idle_days === null ? '闲置时间未知' : '闲置 ' + fmt(item.idle_days) + ' 天' }}</b>
        <small>最近访问 {{ dateTime(item.last_seen) }}</small>
      </div>
      <div>
        <b :class="{issue:item.status === 'abnormal'}">{{ item.status === 'regular' ? bytes(item.bytes) : item.status === 'missing' ? '无文件' : '文件异常' }}</b>
        <small>文件修改 {{ dateTime(item.modified) }}</small>
      </div>
      <div class="actions">
        <small v-if="!item.eligible">{{ item.reason }}</small>
        <div class="buttons">
          <button class="secondary" :disabled="!!saving" @click="item.protected ? unprotect = item : protect(item)">
            {{ saving === item.key ? '保存中…' : item.protected ? '取消保护' : '设为保护' }}
          </button>
          <button v-if="item.eligible" class="secondary" :disabled="!!saving" @click="selected = item.key">预览清理</button>
        </div>
      </div>
    </article>
    <Pager v-model="page" :pages="pages" />
  </section>
  <Modal v-if="unprotect" title="取消保护" :locked="!!saving" @close="unprotect = undefined">
    <b v-if="unprotect.note">{{ unprotect.note }}</b>
    <code>{{ unprotect.key }}</code>
    <p>取消保护后，符合闲置条件时可手动清理此实例的设备池文件。此次操作不会删除文件。</p>
    <footer>
      <button class="secondary" :disabled="!!saving" @click="unprotect = undefined">返回</button>
      <button class="primary" :disabled="!!saving" @click="protect(unprotect)">确认取消保护</button>
    </footer>
  </Modal>
  <DevicePoolCleanup v-if="selected" :instance="selected" :days="days" :now="now" @close="selected = ''" @cleaned="cleaned" />
</template>

<style scoped>
.filters { display:grid; grid-template-columns:minmax(0,1fr) repeat(3,auto); gap:9px }
.search button { flex-shrink:0; min-width:28px; min-height:26px }
.search svg { width:18px }
.meta, .entry small { display:block }
.meta { margin-top:10px }
.entry { display:grid; grid-template-columns:minmax(0,1fr) repeat(2,minmax(0,1.1fr)) minmax(190px,1fr); align-items:center; gap:14px; padding:16px 0; border-top:1px solid var(--line) }
.entry:last-child { padding-bottom:0 }
.entry small { font-size:max(12px,.83rem) }
.identity { display:grid; gap:3px }
.identity code { color:var(--muted) }
.tags, .buttons { display:flex; gap:6px; flex-wrap:wrap }
.protected { color:var(--accent) }
.issue { color:var(--red) }
.actions { text-align:right }
.actions small { margin-bottom:6px }
.buttons { justify-content:flex-end }
@media(max-width:780px) {
  .filters { grid-template-columns:repeat(3,minmax(0,1fr)) }
  .search, .actions { grid-column:1/-1 }
  .filters select { width:100%; min-width:0 }
  .entry { grid-template-columns:repeat(2,minmax(0,1fr)); gap:10px }
  .identity { grid-column:1/-1; grid-template-columns:1fr auto; align-items:center }
  .identity b { grid-column:1/-1 }
  .tags { justify-content:flex-end }
  .actions { text-align:left }
  .buttons button { flex:1 }
}
@media(max-width:32rem) {
  .filters { grid-template-columns:repeat(2,minmax(0,1fr)) }
  select:first-of-type { grid-column:1/-1 }
  .identity { grid-template-columns:1fr }
  .tags { justify-content:flex-start }
}
</style>
