<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, shallowRef } from 'vue'
import { AdminError, fmt, message, useApi, type Settings } from './dashboard'
import Modal from './Modal.vue'
import SettingsDiff from './SettingsDiff.vue'

interface Preview {
  name: string
  token: string
  instances: number
  hours: number
  traffic: number
  settings: Settings
  use_defaults: boolean
  has_config: boolean
}
const { name, current } = defineProps<{name:string; current:Settings}>()
const emit = defineEmits<{close: []; restored:[backup:string]}>()
const api = useApi()
const preview = shallowRef<Preview>()
const checkedSettings = ref('')
const confirming = ref(false)
const busy = ref(false)
const error = ref('')
const confirmation = ref('')
const password = ref('')
const code = ref('')
const stale = computed(() => !!preview.value && checkedSettings.value !== JSON.stringify(current))
const valid = computed(() => !busy.value && !stale.value && confirmation.value === '恢复' && !!password.value)
let timer: number | undefined
function clearInputs() {
  password.value = ''
  code.value = ''
  confirmation.value = ''
}
function reset() {
  window.clearTimeout(timer)
  preview.value = undefined
  confirming.value = false
  clearInputs()
}
async function check() {
  reset()
  busy.value = true
  error.value = ''
  checkedSettings.value = JSON.stringify(current)
  try {
    const data = await api.request<Preview>('backups/preview', {name})
    if (data.name !== name || !data.token) throw new Error('预检结果与所选备份不符')
    preview.value = data
    timer = window.setTimeout(() => {
      if (busy.value) return
      reset()
      error.value = '预检已超过 5 分钟，请重新预检。'
    }, 300000)
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}

async function restore() {
  if (!preview.value || !confirming.value || !valid.value) return
  busy.value = true
  error.value = ''
  const request = api.request<{backup:string}>('backups/restore', {
    name, token:preview.value.token, password:password.value, code:code.value || undefined,
  })
  clearInputs()
  try {
    const result = await request
    emit('restored', result.backup)
    await api.refresh()
  } catch (e) {
    if (!(e instanceof AdminError && [403,429].includes(e.status))) reset()
    error.value = message(e)
  } finally { busy.value = false }
}
onMounted(check)
onUnmounted(reset)
</script>

<template>
  <Modal :title="confirming ? '确认恢复备份' : '备份预检'" :wide="!confirming" :locked="busy" @close="emit('close')">
    <code>{{ name }}</code>
    <p v-if="busy" role="status">{{ confirming ? '正在备份现有数据并恢复，请勿关闭页面。' : '正在核对备份内容，请稍候。' }}</p>
    <div v-if="error" role="alert" class="alert">{{ error }}</div>
    <div v-if="stale && !busy" role="alert" class="alert">预检后运行配置已变化，请重新预检。</div>
    <template v-if="!busy && (stale || !preview)">
      <footer>
        <button class="secondary" @click="emit('close')">取消</button>
        <button class="primary" @click="check">重新预检</button>
      </footer>
    </template>
    <template v-else-if="preview && !confirming">
      <p>恢复将覆盖管理配置、实例及其策略、统计和流量。审计记录、配置版本、重启记录、告警记录和管理员安全库保持不变。</p>
      <dl>
        <div><dt>实例记录</dt><dd>{{ fmt(preview.instances) }} 行</dd></div>
        <div><dt>小时统计</dt><dd>{{ fmt(preview.hours) }} 行</dd></div>
        <div><dt>流量记录</dt><dd>{{ fmt(preview.traffic) }} 行</dd></div>
      </dl>
      <p v-if="preview.traffic === 0" class="alert">此备份没有流量记录，恢复后将清空当前历史流量。</p>
      <p>{{ preview.has_config ? '备份含核心配置，如需应用请手动合并。' : '备份未包含核心配置。' }}本次恢复不会改写核心配置文件。</p>
      <h2>管理配置变更</h2>
      <p v-if="preview.use_defaults" role="alert" class="alert">源服务器的启动参数超出面板允许范围。恢复时将使用本机启动配置，清除当前面板配置覆盖。实例和统计仍按快照恢复。</p>
      <SettingsDiff :current="current" :target="preview.settings" />
      <p>系统会先自动备份当前数据。恢复失败时自动回滚。预检结果 5 分钟内有效。</p>
      <footer>
        <button class="secondary" @click="emit('close')">取消</button>
        <button class="danger" @click="confirming = true">继续恢复</button>
      </footer>
    </template>
    <form v-else-if="preview && confirming && !busy" method="post" @submit.prevent="restore">
      <p>即将用此备份覆盖当前管理配置、实例策略、统计及流量。恢复前会自动备份，失败时自动回滚。</p>
      <label for="restore-confirmation">输入「恢复」以确认操作</label>
      <div class="search"><input id="restore-confirmation" v-model="confirmation" autocomplete="off" required /></div>
      <label for="restore-password">当前管理员密码</label>
      <div class="search"><input id="restore-password" v-model="password" type="password" autocomplete="current-password" required /></div>
      <label for="restore-code">动态验证码 <small>启用两步验证后填写</small></label>
      <div class="search"><input id="restore-code" v-model="code" inputmode="numeric" autocomplete="one-time-code" pattern="[0-9]{6}" maxlength="6" placeholder="6 位验证码" /></div>
      <footer>
        <button type="button" class="secondary" @click="clearInputs(); confirming = false; error = ''">返回预检</button>
        <button class="danger" :disabled="!valid">确认恢复</button>
      </footer>
    </form>
  </Modal>
</template>

<style scoped>
label { display:block; margin:14px 0 6px }
.search { height:42px }
h2 { margin-bottom:12px }
</style>
