<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { dateTime, message, useApi, useResource, type Dashboard, type Settings } from './dashboard'
import Modal from './Modal.vue'
import Pager from './Pager.vue'
import Empty from './Empty.vue'
import SettingsDiff from './SettingsDiff.vue'

interface Version {
  id: number
  time: number
  action: string
  settings: Settings
  override_enabled: boolean
}
const { data, dirty, revision } = defineProps<{data:Dashboard; dirty:boolean; revision:number}>()
const api = useApi()
const { data: versions, error, reload } = useResource<{items: Version[]}>(
  () => 'settings/versions', () => data.now
)
const entries = computed(() => versions.value?.items ?? [])
const page = ref(1)
const pageSize = 8
const selected = shallowRef<Version>()
const expected = ref(0)
const current = computed(() => entries.value[0]?.id)
const stale = computed(() => expected.value !== current.value || expected.value !== data.settings_version)
const busy = ref(false)
const failure = ref('')
const notice = ref('')
watch(() => revision, () => {
  page.value = 1
  notice.value = ''
  reload()
})

function compare(item: Version) {
  selected.value = item
  expected.value = current.value
  failure.value = ''
  notice.value = ''
}
async function rollback() {
  if (busy.value || stale.value || dirty || !selected.value || selected.value.id === current.value) return
  failure.value = ''
  busy.value = true
  try {
    await api.request('settings/rollback', {id:selected.value.id, expected:expected.value})
    notice.value = '已回滚到版本 #' + selected.value.id + '，并保存为新版本'
    selected.value = undefined
    page.value = 1
    await api.refresh()
  } catch (e) { failure.value = message(e) }
  finally {
    busy.value = false
    reload()
  }
}
</script>

<template>
  <section class="panel table-panel">
    <header><h2>配置版本</h2><small>回滚会生成新版本</small></header>
    <div v-if="error" class="alert" role="alert">{{ error }}</div>
    <div v-if="notice" class="success" role="status">{{ notice }}</div>
    <div v-if="entries.length" class="versions">
      <article v-for="item in entries.slice((page-1)*pageSize, page*pageSize)" :key="item.id">
        <strong>#{{ item.id }}</strong>
        <div><b>{{ item.action }}</b><small>{{ dateTime(item.time) }}</small></div>
        <span>{{ item.override_enabled ? '自定义值' : '环境默认值' }}</span>
        <span v-if="item.id === current" class="badge">当前</span>
        <button v-else class="secondary" @click="compare(item)">比较</button>
      </article>
    </div>
    <Empty v-else-if="!error">{{ versions ? '暂无配置版本' : '正在读取版本…' }}</Empty>
    <Pager v-model="page" :pages="Math.ceil(entries.length / pageSize)" />
  </section>
  <Modal v-if="selected" :title="'比较配置版本 #' + selected.id" wide :locked="busy" @close="selected = undefined">
    <p>{{ selected.action }} · {{ dateTime(selected.time) }}</p>
    <p v-if="!selected.override_enabled">该版本使用环境默认值。回滚后将采用当前服务启动时的环境配置。</p>
    <SettingsDiff :current="data.settings" :target="selected.override_enabled ? { ...data.defaults, ...selected.settings } : data.defaults" />
    <p>确认回滚后配置立即生效，并写入一个新版本。历史记录仍会保留。</p>
    <div v-if="dirty" class="alert">请先保存或放弃尚未提交的编辑。</div>
    <div v-else-if="stale && !busy" class="alert" role="alert">最新版本已变化，请关闭并重新比较。</div>
    <div v-else-if="failure" class="alert" role="alert">{{ failure }}</div>
    <footer>
      <button class="secondary" :disabled="busy" @click="selected = undefined">取消</button>
      <button class="danger" :disabled="busy || stale || dirty" @click="rollback">{{ busy ? '回滚中…' : '确认回滚' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
article { display:grid; align-items:center; grid-template-columns:52px minmax(0,1fr) 120px 65px; gap:12px; padding:12px 0; border-top:1px solid var(--line) }
article:last-child { padding-bottom:0 }
article span { justify-self:end }
article small { display:block }
article b { font-weight:550 }
article span:not(.badge) { color:var(--muted); font-size:13px }
@media(max-width:540px) {
  article { grid-template-columns:auto minmax(0,1fr) auto; gap:6px 10px }
  article span:not(.badge) { grid-column:2; justify-self:start }
  article span.badge, article button { grid-column:3; grid-row:1/3 }
}
</style>
