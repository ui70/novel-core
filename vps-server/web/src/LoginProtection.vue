<script lang="ts">
interface Ban {
  ip: string
  expires_at: number
}
export interface Protection {
  threshold: number
  window_seconds: number
  ban_seconds: number
  trust_real_ip: boolean
  bans: Ban[]
}
</script>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { dateTime, message, useApi } from './dashboard'
import Modal from './Modal.vue'
import Pager from './Pager.vue'

const { protection, now } = defineProps<{ protection: Protection; now: number }>()
const emit = defineEmits<{changed: []}>()
const api = useApi()
const page = ref(1)
const pageSize = 8
const selected = ref<Ban>()
const busy = ref(false)
const error = ref('')
const notice = ref('')
const active = computed(() => protection.bans.filter(ban => ban.expires_at > now))
const current = computed(() => active.value.some(ban =>
  ban.ip === selected.value?.ip && ban.expires_at === selected.value?.expires_at))

async function unban() {
  const target = selected.value
  if (!target || !current.value || busy.value) return
  busy.value = true
  error.value = ''
  try {
    await api.request('security/unban', target)
    notice.value = `已解除 ${target.ip} 的登录封禁`
    selected.value = undefined
    emit('changed')
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>登录保护</h2>
      <span class="badge" :class="{ warn: active.length }">{{ active.length ? `已封禁 ${active.length} 个 IP` : '无封禁' }}</span>
    </header>
    <p>同一 IP 在 {{ protection.window_seconds / 60 }} 分钟内连续登录失败 {{ protection.threshold }} 次，暂停登录 {{ protection.ban_seconds / 60 }} 分钟。登录成功后清零，已登录会话不受影响。</p>
    <small v-if="protection.trust_real_ip">已启用可信反代。请确认本机反代覆盖 X-Real-IP，否则登录可能共用回环地址。</small>
    <small v-else>按直连地址统计。通过隧道或反代访问时，多人可能共用同一回环地址，一人触发封禁会影响其他人登录。</small>
    <div v-if="notice" role="status" class="success">{{ notice }}</div>
    <article v-for="ban in active.slice((page - 1) * pageSize, page * pageSize)" :key="ban.ip">
      <div>
        <strong>{{ ban.ip }}</strong>
        <small>{{ dateTime(ban.expires_at) }} 自动解除</small>
      </div>
      <button class="secondary" :aria-label="`解除 ${ban.ip} 的封禁`" :disabled="busy"
        @click="selected = ban; notice = ''; error = ''">解封</button>
    </article>
    <Pager v-model="page" :pages="Math.ceil(active.length / pageSize)" />
    <Modal v-if="selected" title="解除登录封禁" :locked="busy" @close="selected = undefined">
      <p v-if="current">解除后，{{ selected.ip }} 可重新尝试登录。全局登录频率限制仍生效。</p>
      <p v-else>该封禁已到期或状态已变化，请关闭后检查最新列表。</p>
      <div v-if="error" class="alert" role="alert">{{ error }}</div>
      <footer>
        <button class="secondary" :disabled="busy" @click="selected = undefined">取消</button>
        <button class="primary" :disabled="!current || busy" @click="unban">确认解封</button>
      </footer>
    </Modal>
  </section>
</template>

<style scoped>
article { display:flex; align-items:center; justify-content:space-between; gap:12px; margin-top:14px; padding-top:14px; border-top:1px solid var(--line) }
article div { min-width:0 }
article button { flex-shrink:0 }
small { display:block; margin-top:4px; line-height:1.6 }
strong, p, .success { overflow-wrap:anywhere }
.success { margin-top:12px }
</style>
