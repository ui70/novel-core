<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import Modal from './Modal.vue'
import { AdminError, message, useApi } from './dashboard'

export interface RetentionPolicy {
  recent:number
  daily:number
  weekly:number
  monthly:number
  auto_upload:boolean
  remote_prune:boolean
}

const { policy, configured, busy } = defineProps<{policy:RetentionPolicy; configured:boolean; busy:boolean}>()
const emit = defineEmits<{saved:[policy:RetentionPolicy]; reload:[]}>()
const api = useApi()
const fields = [
  ['recent', '最近快照', '份', 2, 30],
  ['daily', '每日保留', '天', 0, 31],
  ['weekly', '每周保留', '周', 0, 12],
  ['monthly', '每月保留', '个月', 0, 12],
] as const
const initial = ref({...policy})
const draft = ref({...policy})
const dirty = computed(() => JSON.stringify(initial.value) !== JSON.stringify(draft.value))
const stale = computed(() => JSON.stringify(initial.value) !== JSON.stringify(policy))
const reduced = computed(() => fields.some(([key]) => draft.value[key] < initial.value[key]))
const invalid = computed(() => !configured && (draft.value.auto_upload || draft.value.remote_prune))
const confirming = ref(false)
const saving = ref(false)
const error = ref('')
const saved = ref(false)
function reset(values:RetentionPolicy) {
  draft.value = {...values}
  initial.value = {...values}
  error.value = ''
  saved.value = false
}
watch(() => policy, values => {
  if (stale.value && !dirty.value && !confirming.value) reset(values)
})
watch(draft, () => saved.value = false, {deep:true,flush:'sync'})

async function save() {
  if (saving.value || stale.value || busy || invalid.value) return
  error.value = ''
  saving.value = true
  try {
    await api.request('backups/retention', {expected:initial.value, policy:draft.value})
    reset(draft.value)
    saved.value = true
    confirming.value = false
    emit('saved', {...draft.value})
  } catch (e) {
    error.value = message(e)
    if (e instanceof AdminError && e.status === 409) emit('reload')
  }
  finally { saving.value = false }
}
</script>

<template>
  <form @submit.prevent="error = ''; confirming = true">
    <p>始终保留最近指定份数，另按 UTC 自然日、周、月各取一份最新快照。每周从周一开始，周期填 0 即关闭。重复命中的快照只保留一份。</p>
    <div class="fields">
      <label v-for="[key,label,unit,min,max] in fields" :key="key">
        {{ label }}
        <div class="search">
          <input v-model.number="draft[key]" :aria-label="label" type="number" required :min="min" :max="max" :placeholder="min+'–'+max">
          <small>{{ unit }}</small>
        </div>
        <small>{{ min }} 至 {{ max }} {{ unit }}</small>
      </label>
    </div>
    <p>本机创建新备份后执行保留策略。通过远程下载和迁移包导入的快照单独保留最近 2 份。</p>
    <label class="option">
      <input v-model="draft.auto_upload" type="checkbox" :disabled="!configured && !initial.auto_upload">
      每天自动上传最新的原生快照
    </label>
    <label class="option">
      <input v-model="draft.remote_prune" type="checkbox" :disabled="!configured && !initial.remote_prune">
      在远端执行保留策略
    </label>
    <p v-if="!configured">请先配置异地存储，再开启远端选项。</p>
    <p v-if="draft.remote_prune">上传并验证成功后，仅清理本机确认上传的同类远端快照。原生快照按上述策略轮转，导入快照单独保留最近 2 份。</p>
    <p v-if="invalid || stale" role="alert" class="alert">{{ invalid ? '异地存储不可用，请先关闭远端选项再保存。' : '策略已变化，请重新加载后再编辑。' }}</p>
    <p v-else-if="saved" role="status" class="success">保留策略已保存</p>
    <footer>
      <button class="secondary" type="button" :disabled="saving || (!dirty && !stale)" @click="reset(policy)">{{ stale ? '重新加载' : '放弃修改' }}</button>
      <button class="primary" :disabled="saving || !dirty || stale || busy || invalid">保存策略</button>
    </footer>
  </form>
  <Modal v-if="confirming" title="确认保留策略" :locked="saving" @close="confirming = false">
    <dl>
      <div v-for="[key,label,unit] in fields" :key="key"><dt>{{ label }}</dt><dd>{{ initial[key] }} → {{ draft[key] }} {{ unit }}</dd></div>
      <div><dt>自动上传</dt><dd>{{ draft.auto_upload ? '开启' : '关闭' }}</dd></div>
      <div><dt>远端清理</dt><dd>{{ draft.remote_prune ? '开启' : '关闭' }}</dd></div>
    </dl>
    <p v-if="reduced" class="alert">保留范围缩小。下次创建本地备份时可能删除现有快照，删除后无法撤销。</p>
    <p v-if="draft.remote_prune" class="alert">每次上传验证成功后，将永久删除本机确认上传且超出保留范围的同类远端快照。导入快照单独保留最近 2 份。请确认仍有可恢复的副本。</p>
    <p v-if="draft.auto_upload && !initial.auto_upload">每天将最新原生快照中的管理数据加密上传到已配置的远端存储。</p>
    <p v-if="error || stale || invalid" class="alert" role="alert">{{ error || '策略或存储状态已变化，请重新加载。' }}</p>
    <footer>
      <button class="secondary" :disabled="saving" @click="confirming = false">取消</button>
      <button :class="reduced || draft.remote_prune ? 'danger' : 'primary'" :disabled="busy || saving || stale || invalid" @click="save">{{ saving ? '保存中…' : '确认保存' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
.fields { grid-template-columns:repeat(auto-fit, minmax(min(160px,100%),1fr)); gap:12px }
.option { display:flex; align-items:center; gap:9px; cursor:pointer; margin:10px 0 }
.option input { width:17px; height:17px; margin:0; flex-shrink:0; accent-color:var(--accent) }
.option input:focus-visible { outline:2px solid var(--accent); outline-offset:2px }
</style>
