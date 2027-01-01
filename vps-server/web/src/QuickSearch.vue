<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { Search } from '@lucide/vue'
import { shortKey, useResource, type Dashboard, type InstanceList } from './dashboard'
import InstanceDetail from './InstanceDetail.vue'
import Modal from './Modal.vue'

const { data, pages } = defineProps<{data:Dashboard; pages:{id:string; name:string; keywords:string}[]}>()
const open = ref(false)
const query = ref('')
const term = computed(() => query.value.trim().toLowerCase())
const search = ref('')
const index = ref(0)
const instance = ref('')
const { data:list, error } = useResource<InstanceList>(
  () => search.value ? 'instances?q=' + encodeURIComponent(search.value) + '&page=1' : '', () => 0
)
watch(term, (text, _, cleanup) => {
  index.value = 0
  search.value = ''
  if (!text) return
  const timer = setTimeout(() => search.value = text, 250)
  cleanup(() => clearTimeout(timer))
})
const items = computed(() => {
  const links = pages.filter(page => (page.name + page.keywords).toLowerCase().includes(term.value))
    .map(page => ({ page:page.id, label:page.name, detail:page.keywords, key:'' }))
  const records = search.value !== term.value ? [] : list.value?.items.slice(0, 8) ?? []
  return links.concat(records.map(row => ({
    page:'', label:row.note || '实例', detail:shortKey(row.key) + (row.banned ? ' · 已封禁' : ''), key:row.key,
  })))
})
function close() {
  open.value = false
  query.value = ''
}
function select(i: number) {
  const result = items.value[i]
  if (!result) return
  close()
  if (result.page) location.hash = result.page
  else instance.value = result.key
}
function enter(event: KeyboardEvent) {
  if (event.isComposing) return
  // Opening the detail dialog transfers focus to its close button before keyup.
  event.preventDefault()
  select(index.value)
}
function move(step:number) {
  const n = items.value.length
  if (!n) return
  index.value = (index.value + n + step) % n
  nextTick(() => document.getElementById('quick-' + index.value)?.scrollIntoView({block:'nearest'}))
}
function shortcut(event: KeyboardEvent) {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k' && !document.querySelector('dialog[open]')) {
    event.preventDefault()
    open.value = true
  }
}
onMounted(() => window.addEventListener('keydown', shortcut))
onUnmounted(() => window.removeEventListener('keydown', shortcut))
</script>

<template>
  <button class="icon quick" aria-label="全局搜索" title="全局搜索 (Ctrl / ⌘ + K)" aria-keyshortcuts="Control+k Meta+k" @click="open = true">
    <Search /><span>搜索 <kbd>⌘ / Ctrl K</kbd></span>
  </button>
  <Modal v-if="open" title="全局搜索" @close="close">
    <label class="search">
      <Search :size="18" />
      <input v-model="query" role="combobox" aria-label="搜索页面、功能或实例" placeholder="页面、功能、实例标识或备注" maxlength="128"
        autofocus autocomplete="off" aria-expanded="true" aria-controls="matches" :aria-activedescendant="items.length ? 'quick-' + index : undefined"
        @keydown.down.prevent="move(1)" @keydown.up.prevent="move(-1)" @keydown.enter="enter" />
    </label>
    <div id="matches" role="listbox" aria-label="搜索结果">
      <button v-for="(item, i) in items" :id="'quick-' + i" :key="item.page || item.key" :title="item.key || item.detail"
        role="option" :aria-selected="index === i" tabindex="-1" @click="select(i)">
        {{ item.label }}<small>{{ item.detail }}</small>
      </button>
    </div>
    <p v-if="term && search && error" class="alert" role="alert">{{ error }}</p>
    <small v-else-if="term && (!search || !list)" role="status">正在查询实例…</small>
    <small v-else-if="!items.length" role="status">未找到匹配项</small>
    <small v-else-if="list && list.total > 8">共 {{ list.total }} 个实例，显示前 8 个，请缩小搜索范围。</small>
    <small v-else>↑ ↓ 选择 · Enter 打开 · Esc 关闭</small>
  </Modal>
  <InstanceDetail v-if="instance" :instance="instance" :data="data" @close="instance = ''" />
</template>

<style scoped>
#matches { margin:10px 0; max-height:48dvh; overflow:auto }
#matches button { text-align:left; display:block; width:100%; padding:8px 12px; border-radius:8px }
#matches button[aria-selected=true] { color:var(--accent); background:var(--tint) }
#matches small { display:block }
.quick span { display:none }
@media(min-width:981px) {
  .quick { width:clamp(200px,20vw,320px); padding:0 12px; background:var(--surface); font-size:13px }
  .quick span { display:flex; align-items:center; justify-content:space-between; flex:1 }
  kbd { background:var(--panel); padding:2px 6px; border:1px solid var(--line); border-radius:4px; font:11px Inter,sans-serif }
}
</style>
