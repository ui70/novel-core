<script setup lang="ts">
import { ref } from 'vue'
import { dateTime, message, useApi } from './dashboard'
import { upgrading, type Plan } from './fleet'
import Modal from './Modal.vue'

const { plan } = defineProps<{plan:Plan}>()
const emit = defineEmits<{refresh:[]}>()
const { request } = useApi()
const phases = {
  draining:'排空中', installing:'正在升级', verifying:'正在验证',
  failed:'升级失败', cancelled:'已取消', completed:'已完成',
}
const confirm = ref<Plan>()
const busy = ref(false)
const error = ref('')

async function cancel() {
  if (!confirm.value || busy.value) return
  busy.value = true
  try {
    await request('fleet/rollout', {action:'cancel', id:confirm.value.id})
    confirm.value = undefined
    emit('refresh')
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <section class="panel rollout">
    <header>
      <h2>滚动升级 · {{ plan.version }}</h2>
      <span class="badge" :class="{warn:plan.state==='failed',idle:plan.state==='cancelled'}">{{ phases[plan.state] }}</span>
    </header>
    <div role="status">
      <progress :value="plan.completed" :max="plan.total" aria-label="滚动升级进度" />
      <strong>{{ plan.completed }} / {{ plan.total }}</strong>
    </div>
    <p><b v-if="plan.current">{{ plan.current }} · </b>{{ plan.message }}</p>
    <footer>
      <small>更新于 {{ dateTime(plan.updated) }}</small>
      <button v-if="upgrading(plan)" class="secondary" @click="confirm=plan; error=''">取消升级</button>
    </footer>
  </section>
  <Modal v-if="confirm" title="取消滚动升级" :locked="busy" @close="confirm=undefined">
    <p>停止为 {{ confirm.version }} 派发后续操作。已下发的操作无法撤回，请核对版本并手动恢复仍在排空的节点。</p>
    <p v-if="error" class="alert" role="alert">{{ error }}</p>
    <footer>
      <button class="secondary" :disabled="busy" @click="confirm=undefined">返回</button>
      <button class="danger" :disabled="busy || confirm.id!==plan.id || !upgrading(plan)" @click="cancel">确认取消升级</button>
    </footer>
  </Modal>
</template>

<style scoped>
[role=status] { display:flex; align-items:center; gap:8px }
progress { flex:1; min-width:0 }
.rollout footer { justify-content:space-between; margin-top:10px }
.rollout p { margin:10px 0 }
</style>
