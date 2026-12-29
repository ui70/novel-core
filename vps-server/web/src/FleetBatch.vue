<script setup lang="ts">
import { computed, ref } from 'vue'
import Modal from './Modal.vue'
import { message, useApi } from './dashboard'
import { batchTitles, online, target, type BatchAction, type Peer } from './fleet'

const { action, nodes, source, groups, reserved } = defineProps<{
  action:BatchAction; nodes:Peer[]; source:number; groups:string[]
  reserved:(id:number)=>boolean
}>()
const emit = defineEmits<{close:[]; applied:[]}>()
const { request } = useApi()
const busy = ref(false)
const failure = ref('')
const group = ref(nodes[0].group)
const version = computed(() => nodes[0].sample?.staged)
function blocked(p:Peer) {
  if (reserved(p.id)) return '已加入升级计划'
  if (action==='group') return ''
  if (!online(p)) return '未连接'
  const s = p.sample
  if (!s.control) return '仅上报'
  if (p.pending) return '有操作待执行'
  if (action==='resume' && !s.draining) return '尚未排空'
  if ((action==='drain' || action==='upgrade') && s.draining) return '已在排空'
  if (action==='upgrade') {
    if (s.disabled || s.overloaded) return '已停用或过载'
    if (!s.staged) return '未准备升级版本'
    if (s.staged !== version.value) return '预置版本不同'
    if (s.staged === s.version) return '版本相同'
  }
  return ''
}
const invalid = computed(() => nodes.some(blocked))
async function submit() {
  if (invalid.value || busy.value) return
  busy.value = true
  failure.value = ''
  try {
    const targets = nodes.map(target)
    if (action==='upgrade') {
      await request('fleet/rollout', {action:'start', version:version.value, targets})
    } else {
      await request('fleet/batch', {action, targets, group:action==='group' ? group.value : undefined,
        source:action==='sync' ? source : undefined})
    }
    emit('applied')
  } catch (e) { failure.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <Modal :title="batchTitles[action]" :locked="busy" @close="emit('close')">
    <form @submit.prevent="submit">
      <label v-if="action==='group'">目标分组（留空移至未分组）
        <input class="search" v-model.trim="group" autocomplete="off" list="batch-groups" maxlength="32" placeholder="输入或选择分组" />
        <datalist id="batch-groups"><option v-for="name in groups" :key="name" :value="name" /></datalist>
      </label>
      <p v-else-if="action==='sync'">本机配置 #{{ source }} 将覆盖下列节点的完整运行配置，包括限流、超时、日志、缓存、稳定性和告警阈值。生效后保留版本记录，凭据及业务数据不参与同步。</p>
      <p v-else-if="action==='drain'">将同时停止下列节点接收新业务请求。已有请求会继续处理，请先确认其余节点容量足够。</p>
      <p v-else-if="action==='resume'">下列节点将退出排空。停用开关和过载保护仍然生效。</p>
      <template v-else>
        <p>按勾选顺序逐台排空、升级{{ version ? '至 '+version : '' }}并验证。升级中断时请核对节点版本与排空状态。</p>
        <p>所有节点需开启 NOVEL_CORE_NODE_UPGRADE=true，并按 deploy/vps/rollout.md 预置相同的更高版本。</p>
      </template>
      <strong>已选 {{ nodes.length }} 台</strong>
      <ol>
        <li v-for="p in nodes" :key="p.id">
          {{ p.name }} <small v-if="action==='upgrade'">{{ p.sample?.version }} → {{ p.sample?.staged || '—' }}</small>
          <small v-if="action==='sync' && p.sample">配置 #{{ p.sample.revision }}</small>
          <small v-if="action==='group'">{{ p.group || '未分组' }}</small>
          <small v-if="blocked(p)" class="warn">{{ blocked(p) }}</small>
        </li>
      </ol>
      <p v-if="invalid" class="warn" role="alert">部分节点不符合操作条件，请返回调整选择。</p>
      <p v-if="failure" class="alert" role="alert">{{ failure }}</p>
      <footer>
        <button type="button" class="secondary" :disabled="busy" @click="emit('close')">取消</button>
        <button :class="action==='group'||action==='resume'?'primary':'danger'" :disabled="busy || invalid">确认{{ batchTitles[action] }}</button>
      </footer>
    </form>
  </Modal>
</template>

<style scoped>
label { display:block; margin-bottom:16px }
label input { color:var(--ink); margin-top:6px }
ol { background:var(--bg); padding:10px 12px 10px 36px; line-height:1.8; max-height:28dvh; overflow:auto; border-radius:10px }
small { margin-left:6px }
.warn { color:var(--amber) }
</style>
