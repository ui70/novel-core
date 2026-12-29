<script setup lang="ts">
import { computed, onUnmounted, ref } from 'vue'
import { dateTime, message, useApi } from './dashboard'
import Modal from './Modal.vue'

const { action, totpEnabled, now } = defineProps<{action:'password'|'bind'|'unbind'; totpEnabled:boolean; now:number}>()
const emit = defineEmits<{close: []}>()
const api = useApi()
const titles = {password:'修改密码', bind:'绑定验证器', unbind:'解除绑定'}
const submitLabels = {password:'确认修改', bind:'确认绑定', unbind:'确认解除'}
const password = ref('')
const nextPassword = ref('')
const confirmPassword = ref('')
const code = ref('')
const enrollment = ref<{secret:string; expires_at:number}>()
const starting = computed(() => action === 'bind' && !enrollment.value)
const busy = ref(false)
const error = ref('')
const needsCode = computed(() => !!enrollment.value || action === 'unbind' || (action === 'password' && totpEnabled))
let expires: number | undefined
const controller = new AbortController()

function clearInputs() {
  password.value = ''
  nextPassword.value = ''
  confirmPassword.value = ''
  code.value = ''
}
function clearEnrollment() {
  clearInputs()
  enrollment.value = undefined
  window.clearTimeout(expires)
}
onUnmounted(() => {
  controller.abort()
  clearEnrollment()
})

async function submit() {
  if (busy.value) return
  if (action === 'password') {
    const length = new TextEncoder().encode(nextPassword.value).length
    if (length < 12 || length > 256 || nextPassword.value !== confirmPassword.value) {
      error.value = nextPassword.value !== confirmPassword.value ? '两次输入的新密码不一致' : '新密码需为 12 至 256 个 UTF-8 字节'
      clearInputs()
      return
    }
  }
  busy.value = true
  error.value = ''
  const path = action === 'password' ? 'password' : starting.value ? 'totp/start' : action === 'bind' ? 'totp/enable' : 'totp/disable'
  const request = api.request<{secret:string; expires_at:number}>('security/' + path, {
    password: password.value,
    new_password: action === 'password' ? nextPassword.value : undefined,
    code: needsCode.value ? code.value : undefined,
  }, controller.signal)
  clearInputs()
  try {
    const result = await request
    if (controller.signal.aborted) return
    if (path === 'totp/start') {
      enrollment.value = result
      expires = window.setTimeout(() => {
        clearEnrollment()
        error.value = '绑定密钥已过期，请重新生成'
      }, Math.max(0, Math.min(300, result.expires_at - now)) * 1000)
      return
    }
    clearEnrollment()
    const notice = action === 'bind' ? '验证器已绑定' : action === 'unbind' ? '已解除绑定' : '密码已更新'
    const nextCode = action === 'bind' || (action === 'password' && totpEnabled)
    api.signInAgain(notice + (nextCode ? '。请等待下一组动态验证码再登录。' : '，请重新登录。'))
  } catch (e) {
    error.value = message(e)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <Modal :title="titles[action]" :locked="busy" @close="emit('close')">
    <form @submit.prevent="submit" method="post">
      <p v-if="starting">请先验证当前密码，再将生成的密钥手动添加到验证器应用。</p>
      <template v-else-if="enrollment">
        <p>在验证器中新建基于时间的账户，输入以下 Base32 密钥。选择 SHA-1、6 位数字和 30 秒周期。</p>
        <code>{{ enrollment.secret }}</code>
        <small>有效至 {{ dateTime(enrollment.expires_at) }}。切勿将密钥发给他人。</small>
        <p>请再次输入管理员密码和验证器中的动态验证码。</p>
      </template>
      <p v-else-if="action === 'unbind'">解除后，登录只需管理员密码。所有会话都将失效。</p>
      <p v-else>新密码需为 12 至 256 个 UTF-8 字节。保存后需重新登录。</p>
      <label for="current-password">当前密码</label>
      <div class="search"><input id="current-password" v-model="password" type="password" :disabled="busy" autocomplete="current-password" required /></div>
      <template v-if="action === 'password'">
        <label for="next-password">新密码</label>
        <div class="search"><input id="next-password" v-model="nextPassword" type="password" :disabled="busy" autocomplete="new-password" required /></div>
        <label for="confirm-password">确认新密码</label>
        <div class="search"><input id="confirm-password" v-model="confirmPassword" type="password" :disabled="busy" autocomplete="new-password" required /></div>
      </template>
      <template v-if="needsCode">
        <label for="current-code">动态验证码</label>
        <div class="search">
          <input id="current-code" v-model="code" :disabled="busy" autocomplete="one-time-code" inputmode="numeric" pattern="[0-9]{6}" maxlength="6" placeholder="6 位验证码" required />
        </div>
        <small>请使用尚未验证过的新验证码。</small>
      </template>
      <div v-if="error" role="alert" class="alert">{{ error }}</div>
      <footer>
        <button type="button" class="secondary" :disabled="busy" @click="emit('close')">取消</button>
        <button type="submit" :class="action === 'unbind' ? 'danger' : 'primary'" :disabled="busy">
          {{ busy ? '正在处理…' : starting ? '生成绑定密钥' : submitLabels[action] }}
        </button>
      </footer>
    </form>
  </Modal>
</template>

<style scoped>
label { display:block; margin:14px 0 6px }
.search { height:42px }
code { letter-spacing:1px; font-size:15px }
small { display:block; margin-top:6px }
</style>
