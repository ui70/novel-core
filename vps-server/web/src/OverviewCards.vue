<script setup lang="ts">
import { computed, ref } from 'vue'
import { Activity, ArrowDown, ArrowUp, CheckCheck, Cpu, Database, Layers, LayoutGrid, ListOrdered, MemoryStick, MoveHorizontal, SlidersHorizontal } from '@lucide/vue'
import { bytes, fmt, percent, type Dashboard } from './dashboard'
import Modal from './Modal.vue'
import Stat from './Stat.vue'
import InstallPanel from './InstallPanel.vue'

const { data, active, mobile } = defineProps<{data: Dashboard; active: number; mobile:boolean}>()
const cards = computed(() => {
  const { metrics, cache, admission, system } = data
  return {
    instances: { icon:Layers, color:'', label:'已加载实例', value:fmt(data.instances.length), hint:'近 5 分钟活跃 ' + active + ' 个' },
    requests: { icon:Activity, label:'累计请求', color:'violet', value:fmt(metrics.requests), hint:'启动以来 · 失败 ' + fmt(metrics.errors) + ' 次' },
    success: { icon:CheckCheck, label:'成功率', color:'green', value:percent(metrics.success, metrics.requests),
      hint:metrics.requests ? '平均响应 ' + fmt(metrics.avg_ms) + ' ms' : '等待业务请求' },
    cache: { icon:Database, label:'媒体缓存', color:'orange', value:cache.scanned_at ? bytes(cache.total_bytes) : '—',
      hint:cache.partial ? '扫描结果不完整' : '磁盘可用 ' + bytes(cache.free_bytes) },
    active: { icon:MoveHorizontal, color:'', label:'处理中', value:fmt(admission.active), hint:'累计拒绝 ' + fmt(admission.rejected) + ' 次' },
    queue: { icon:ListOrdered, label:'排队中', color:'violet', value:fmt(admission.queued), hint:'累计排队超时 ' + fmt(admission.timed_out) + ' 次' },
    cpu: { icon:Cpu, label:'CPU 使用率', color:'green', value:system.cpu_percent == null ? '—' : fmt(system.cpu_percent) + '%', hint:'服务器实时采样' },
    memory: { icon:MemoryStick, label:'内存使用率', color:'orange',
      value:system.memory_used == null ? '—' : percent(system.memory_used, system.memory_total ?? 0),
      hint:bytes(system.memory_used) + ' / ' + bytes(system.memory_total) },
  }
})
type Card = keyof typeof cards.value
const all = Object.keys(cards.value) as Card[]
const defaults: Card[] = ['instances','requests','success','cache']
const key = 'novel-core.overview.cards'
function read(): Card[] {
  try {
    const ids = JSON.parse(localStorage.getItem(key) ?? 'null')
    if (Array.isArray(ids) && ids.length && ids.every(id => all.includes(id))) return [...new Set<Card>(ids)]
  } catch { /* Storage may be disabled or contain invalid JSON. */ }
  return defaults
}
const visible = ref(read())
const editing = ref(false)
const order = ref<Card[]>([])
const enabled = ref<Card[]>([])
const warning = ref('')
function reset(ids: Card[]) {
  order.value = [...ids, ...all.filter(id => !ids.includes(id))]
  enabled.value = [...ids]
}
function move(i: number, step: number) {
  const [item] = order.value.splice(i, 1)
  order.value.splice(i + step, 0, item)
}
function save() {
  visible.value = order.value.filter(id => enabled.value.includes(id))
  warning.value = ''
  try { localStorage.setItem(key, JSON.stringify(visible.value)) }
  catch { warning.value = '浏览器禁止本地存储，卡片设置仅在当前页面有效。' }
  editing.value = false
}
</script>

<template>
  <header class="overview-title">
    <h1>运行概览</h1>
    <div>
      <InstallPanel v-if="!mobile" labeled />
      <button :class="mobile ? 'link' : 'primary'" aria-label="自定义卡片" @click="reset(visible); editing = true">
        <component :is="mobile ? SlidersHorizontal : LayoutGrid" />{{ mobile ? '自定义' : '自定义卡片' }}
      </button>
    </div>
  </header>
  <small v-if="warning" role="status">{{ warning }}</small>
  <div class="stats">
    <Stat v-for="id in visible" :key="id" :icon="cards[id].icon" :value="cards[id].value"
      :label="cards[id].label" :color="cards[id].color">{{ cards[id].hint }}</Stat>
  </div>
  <Modal v-if="editing" title="自定义卡片" @close="editing = false">
    <p>选择至少一张卡片，设置只保存在当前浏览器。</p>
    <div v-for="(id, i) in order" :key="id" class="card-row">
      <label><input v-model="enabled" type="checkbox" :value="id" />{{ cards[id].label }}</label>
      <button class="icon" :aria-label="'上移' + cards[id].label" :disabled="i === 0" @click="move(i,-1)"><ArrowUp /></button>
      <button class="icon" :aria-label="'下移' + cards[id].label" :disabled="i === order.length-1" @click="move(i,1)"><ArrowDown /></button>
    </div>
    <footer>
      <button class="link" @click="reset(defaults)">恢复默认</button>
      <button class="secondary" @click="editing = false">取消</button>
      <button class="primary" :disabled="!enabled.length" @click="save">保存布局</button>
    </footer>
  </Modal>
</template>

<style scoped>
.overview-title { margin:0 }
.overview-title div, .card-row, label { display:flex; align-items:center; gap:8px }
.card-row { padding-block:3px; border-bottom:1px solid var(--line) }
label { flex:1; cursor:pointer }
input { width:17px; height:17px; accent-color:var(--accent) }
input:focus-visible { outline:2px solid var(--accent) }
.link { margin-right:auto }
</style>
