<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { AdminError, bytes, dateTime, fmt, message, useApi, useResource, type Dashboard, type InstanceList, type Policy } from './dashboard'
import History from './History.vue'
import Traffic from './Traffic.vue'
import Modal from './Modal.vue'
import CleanCache from './CleanCache.vue'

const { data, instance } = defineProps<{data: Dashboard; instance: string}>()
const emit = defineEmits<{close: []; saved: []}>()
const api = useApi()
const { data: list, error: lookupError, reload } = useResource<InstanceList>(
  () => 'instances?q=' + encodeURIComponent(instance), () => data.now
)
const record = computed(() => list.value?.items.find(row => row.key === instance))
const live = computed(() => data.instances.find(row => row.key === instance))
const usage = computed(() => data.cache.entries.find(e => e.key === instance))
const policy = computed<Policy | undefined>(() => {
  const item = record.value
  if (!item) return
  const { key, note, banned, rps, burst } = item
  return {key, note, banned, rps, burst}
})
const initial = ref('')
const note = ref('')
const inherit = ref(true)
const rps = ref(1)
const burst = ref(1)
const confirming = ref(false)
const clean = ref(false)
const traffic = ref(false)
const busy = ref(false)
const error = ref('')
const notice = ref('')
const stale = computed(() => initial.value !== JSON.stringify(policy.value))

function load() {
  const rule = policy.value
  if (!rule) return
  initial.value = JSON.stringify(rule)
  note.value = rule.note
  inherit.value = rule.rps === null
  rps.value = rule.rps ?? data.settings.rate_limit_rps
  burst.value = rule.burst ?? data.settings.rate_limit_burst
  error.value = ''
  notice.value = ''
}
watch(policy, rule => { if (rule && !initial.value) load() }, {immediate:true})
watch([note, rps, burst, inherit], () => notice.value = '', {flush:'sync'})

async function save(toggle: boolean) {
  const current = policy.value
  if (busy.value || stale.value || !current) return
  // A ban is independent of unsaved edits to the note and rate limit.
  const next = toggle ? {...current, banned: !current.banned} : {
    ...current,
    note: note.value.trim(),
    rps: inherit.value ? null : rps.value,
    burst: inherit.value ? null : burst.value,
  }
  busy.value = true
  error.value = ''
  notice.value = ''
  try {
    await api.request('policy', { expected: current, policy: next })
    initial.value = JSON.stringify(next)
    if (!toggle) note.value = next.note
    if (record.value) Object.assign(record.value, next)
    emit('saved')
    reload()
    await api.refresh()
    notice.value = toggle ? (next.banned ? '实例已封禁' : '已解除封禁') : '实例策略已保存'
  } catch (e) {
    error.value = message(e)
    if (e instanceof AdminError && e.status === 409) reload()
  }
  finally {
    confirming.value = false
    busy.value = false
  }
}
</script>

<template>
  <Modal title="实例详情" wide :locked="busy" @close="emit('close')">
    <code>{{ instance }}</code>
    <div v-if="lookupError" role="alert" class="alert">{{ lookupError }}</div>
    <div v-if="notice" class="success" role="status">{{ notice }}</div>
    <div v-if="error" role="alert" class="alert">{{ error }}</div>
    <template v-if="record">
      <div class="actions">
        <span class="badge" :class="{warn:record.banned, idle:!live && !record.banned}">
          {{ record.banned ? '已封禁' : live ? '已加载' : '未加载' }}
        </span>
        <button :class="record.banned ? 'secondary' : 'danger'" :disabled="busy || stale" @click="confirming = true">
          {{ record.banned ? '解除封禁' : '封禁实例' }}
        </button>
      </div>
      <form @submit.prevent="save(false)">
        <label>实例备注
          <div class="search"><input v-model="note" :disabled="busy" aria-label="实例备注" maxlength="128" placeholder="添加便于识别的名称"></div>
        </label>
        <div class="fields">
          <label>限流方式
            <select v-model="inherit" :disabled="busy">
              <option :value="true">使用默认限流</option><option :value="false">自定义限流</option>
            </select>
          </label>
          <template v-if="!inherit">
            <label>每秒请求上限
              <div class="search"><input v-model.number="rps" :disabled="busy" type="number" min="1" max="1000000" required></div>
            </label>
            <label>突发容量
              <div class="search"><input v-model.number="burst" :disabled="busy" type="number" min="1" max="1000000" required></div>
            </label>
          </template>
          <small v-else>默认每秒 {{ fmt(data.settings.rate_limit_rps) }} 次，突发 {{ fmt(data.settings.rate_limit_burst) }} 次</small>
        </div>
        <div v-if="stale && !busy" class="alert">实例策略已在其他位置修改。<button type="button" class="link" @click="load">载入最新策略</button></div>
        <footer>
          <button type="button" class="secondary" :disabled="busy" @click="clean = true">清理缓存</button>
          <button class="primary" :disabled="busy || stale">保存策略</button>
        </footer>
      </form>
    </template>
    <p v-else-if="!lookupError">{{ list ? '尚未找到实例的持久化记录，等待下次刷新。' : '正在查询实例…' }}</p>
    <dl>
      <template v-if="record">
        <div><dt>首次访问</dt><dd>{{ dateTime(record.first_seen) }}</dd></div>
        <div><dt>最近访问</dt><dd>{{ dateTime(record.last_seen) }}</dd></div>
        <div><dt>累计请求</dt><dd>{{ fmt(record.requests) }} 次 · 失败 {{ fmt(record.errors) }} 次</dd></div>
        <div><dt>媒体传输</dt><dd>{{ bytes(record.media_bytes) }}</dd></div>
      </template>
      <template v-if="live">
        <div><dt>本次加载期间请求</dt><dd>{{ fmt(live.requests) }} 次</dd></div>
        <div><dt>设备池数量</dt><dd>{{ live.devices }} 台 · 容量 {{ live.min_devices }} – {{ live.max_devices }} 台</dd></div>
      </template>
      <div><dt>媒体缓存</dt><dd>{{ usage ? bytes(usage.bytes) : '—' }}</dd></div>
    </dl>
    <History :now="data.now" :instance="instance" />
    <footer>
      <button class="secondary" :aria-expanded="traffic" @click="traffic = !traffic">{{ traffic ? '收起流量' : '查看流量' }}</button>
    </footer>
    <div v-if="traffic" class="traffic">
      <Traffic :now="data.now" :instance="instance" />
    </div>
    <CleanCache v-if="clean" :instance="instance" @close="clean = false" />
    <Modal v-if="confirming && record" :title="record.banned ? '解除封禁' : '封禁实例'" :locked="busy" @close="confirming = false">
      <code>{{ instance }}</code>
      <p>{{ record.banned ? '解除后，此实例可以重新访问业务服务。' : '此实例的新业务请求将被拒绝。封禁状态会在服务重启后保留。' }}</p>
      <footer>
        <button class="secondary" :disabled="busy" @click="confirming = false">取消</button>
        <button :class="record.banned ? 'primary' : 'danger'" :disabled="busy || stale" @click="save(true)">
          {{ record.banned ? '确认解封' : '确认封禁' }}
        </button>
      </footer>
    </Modal>
  </Modal>
</template>

<style scoped>
.actions { display:flex; align-items:center; justify-content:space-between; margin:14px 0 }
.traffic { margin-top:16px; display:grid; gap:var(--gap); grid-template-columns:minmax(0,1fr); --pad:14px }
form { margin-bottom:20px; border-bottom:1px solid var(--line); padding-bottom:20px }
form > label { display:grid; gap:6px }
.fields { margin-top:14px; grid-template-columns:repeat(auto-fit, minmax(min(160px,100%), 1fr)); align-items:end }
</style>
