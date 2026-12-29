<script setup lang="ts">
import { onMounted, ref, shallowRef, watch } from 'vue'
import { AdminError, bytes, dateTime, fmt, message, useApi } from './dashboard'
import Modal from './Modal.vue'

interface Preview {
  key:string; note:string; bytes:number; modified:number; last_seen:number
  idle_days:number; days:number; token:string; expires_at:number
}
const { instance, days, now } = defineProps<{instance:string; days:number; now:number}>()
const emit = defineEmits<{close:[]; cleaned:[size:number]}>()
const api = useApi()
const preview = shallowRef<Preview>()
const password = ref('')
const code = ref('')
const busy = ref(false)
const error = ref('')

function reset() {
  preview.value = undefined
  password.value = ''
  code.value = ''
}
function expired() {
  if (!preview.value || preview.value.expires_at > now) return false
  reset()
  error.value = '预览已过期，请重新预览。'
  return true
}
watch(() => now, () => { if (!busy.value) expired() })

async function check() {
  if (busy.value) return
  busy.value = true
  error.value = ''
  reset()
  try {
    const result = await api.request<Preview>('pools/storage/preview', {key:instance, days})
    if (result.key !== instance || result.days !== days || !result.token) throw new Error('预览与所选实例或闲置天数不符。')
    preview.value = result
    expired()
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}
onMounted(check)

async function clean() {
  if (busy.value || expired() || !preview.value || !password.value) return
  busy.value = true
  error.value = ''
  const request = api.request<{bytes:number}>('pools/storage/clean', {
    key:instance, token:preview.value.token, password:password.value, code:code.value || undefined,
  })
  password.value = ''
  code.value = ''
  try {
    const result = await request
    emit('cleaned', result.bytes)
  } catch (e) {
    reset()
    error.value = e instanceof AdminError && e.status === 409
      ? '实例状态已变化或预览已失效，请重新预览。' : message(e)
  } finally { busy.value = false }
}
</script>

<template>
  <Modal title="清理预览" :locked="busy" @close="emit('close')">
    <b v-if="preview?.note">{{ preview.note }}</b>
    <code>{{ instance }}</code>
    <p v-if="busy" role="status">{{ preview ? '正在清理，请勿关闭页面…' : '正在核对实例与文件…' }}</p>
    <p v-else-if="error" class="alert" role="alert">{{ error }}</p>
    <form v-if="preview && !busy" method="post" @submit.prevent="clean">
      <dl>
        <div><dt>已闲置</dt><dd>{{ fmt(preview.idle_days) }} 天</dd></div>
        <div><dt>最近访问</dt><dd>{{ dateTime(preview.last_seen) }}</dd></div>
        <div><dt>文件修改</dt><dd>{{ dateTime(preview.modified) }}</dd></div>
        <div><dt>文件大小</dt><dd>{{ bytes(preview.bytes) }}</dd></div>
      </dl>
      <p class="alert">只删除此实例的 device_pool.json。设备绑定数据将丢失，操作不可撤销。缓存、策略、统计和其他配置均保留。</p>
      <small>预览有效至 {{ dateTime(preview.expires_at) }}</small>
      <label for="pool-password">当前管理员密码</label>
      <div class="search"><input id="pool-password" v-model="password" type="password" autocomplete="current-password" required /></div>
      <label for="pool-code">动态验证码 <small>启用两步验证后填写</small></label>
      <div class="search"><input id="pool-code" v-model="code" inputmode="numeric" autocomplete="one-time-code" pattern="[0-9]{6}" maxlength="6" placeholder="6 位验证码" /></div>
      <footer>
        <button type="button" class="secondary" @click="emit('close')">取消</button>
        <button class="danger" :disabled="!password">确认删除文件</button>
      </footer>
    </form>
    <footer v-else-if="!busy">
      <button class="secondary" @click="emit('close')">取消</button>
      <button class="primary" @click="check">重新预览</button>
    </footer>
  </Modal>
</template>

<style scoped>
dt { flex-shrink:0 }
dl div { padding-block:7px; min-height:38px }
label { display:block; margin:12px 0 6px }
.search { min-height:42px }
</style>
