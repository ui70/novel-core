<script setup lang="ts">
import { computed, ref } from 'vue'
import { KeyRound, ShieldCheck } from '@lucide/vue'
import { dateTime, message, useApi, useResource } from './dashboard'
import Credentials from './Credentials.vue'
import Pager from './Pager.vue'
import Empty from './Empty.vue'
import Modal from './Modal.vue'
import LoginProtection, { type Protection } from './LoginProtection.vue'

interface Session {
  id: string
  current: boolean
  created_at: number
  last_seen: number
  expires_at: number
}
interface Security {
  totp_enabled: boolean
  sessions: Session[]
  logins: {time: number; success: boolean; ip: string | null}[]
  login_protection: Protection
}

const { now } = defineProps<{now: number}>()
const api = useApi()
const { data, error, reload } = useResource<Security>(() => 'security', () => now)
const action = ref<'password' | 'bind' | 'unbind'>()
const target = ref<Session | 'others'>()
const busy = ref(false)
const notice = ref('')
const revokeError = ref('')
const failedOnly = ref(false)
const page = ref(1)
const logins = computed(() => data.value?.logins.filter(item => !failedOnly.value || !item.success) ?? [])
const pageSize = 15

async function revoke() {
  if (!target.value || busy.value) return
  busy.value = true
  notice.value = ''
  revokeError.value = ''
  try {
    const id = target.value === 'others' ? 'others' : target.value.id
    await api.request('security/revoke', {id})
    target.value = undefined
    notice.value = id === 'others' ? '其他会话已撤销' : '已撤销所选会话'
    reload()
  } catch (e) { revokeError.value = message(e) }
  finally { busy.value = false }
}
</script>

<template>
  <div v-if="error" role="alert" class="alert">{{ error }}</div>
  <Empty v-if="!data && !error">正在查询安全设置…</Empty>
  <template v-if="data">
    <div class="columns">
      <section class="panel">
        <header><h2><KeyRound />登录密码</h2></header>
        <p>修改密码后，所有已登录的管理员会话都将失效。</p>
        <footer><button class="secondary" @click="action = 'password'">修改密码</button></footer>
      </section>
      <section class="panel">
        <header>
          <h2><ShieldCheck />两步验证</h2>
          <span class="badge" :class="{idle:!data.totp_enabled}">{{ data.totp_enabled ? '已启用' : '未启用' }}</span>
        </header>
        <p>使用验证器应用生成 6 位动态验证码，每 30 秒更新一次。</p>
        <footer>
          <button v-if="data.totp_enabled" class="secondary" @click="action = 'unbind'">解除绑定</button>
          <button v-else class="primary" @click="action = 'bind'">绑定验证器</button>
        </footer>
      </section>
    </div>
    <LoginProtection :protection="data.login_protection" :now="now" @changed="reload" />
    <section class="panel table-panel">
      <header>
        <h2>登录会话<small>共 {{ data.sessions.length }} 个</small></h2>
        <button class="secondary" :disabled="busy || !data.sessions.some(row => !row.current)" @click="target = 'others'; revokeError = ''">
          撤销其他会话
        </button>
      </header>
      <p v-if="notice" class="success" role="status">{{ notice }}</p>
      <div class="sessions">
        <article v-for="session in data.sessions" :key="session.id">
          <span v-if="session.current" class="badge">当前会话</span>
          <span v-else class="badge idle">其他会话</span>
          <div><small>登录时间</small>{{ dateTime(session.created_at) }}</div>
          <div><small>最近活动</small>{{ dateTime(session.last_seen) }}</div>
          <div><small>到期时间</small>{{ dateTime(session.expires_at) }}</div>
          <button v-if="!session.current" class="link" :disabled="busy" @click="target = session; revokeError = ''">撤销</button>
        </article>
      </div>
    </section>
    <section class="panel table-panel">
      <header>
        <h2>登录记录</h2>
        <select v-model="failedOnly" aria-label="登录结果" @change="page = 1">
          <option :value="false">全部记录</option><option :value="true">仅失败</option>
        </select>
      </header>
      <div v-if="logins.length" class="table-scroll">
        <table>
          <thead><tr><th>时间</th><th>来源 IP</th><th>结果</th></tr></thead>
          <tbody>
            <tr v-for="(row, index) in logins.slice((page-1)*pageSize, page*pageSize)" :key="index">
              <td>{{ dateTime(row.time) }}</td>
              <td class="ip">{{ row.ip ?? '—' }}</td>
              <td><span class="badge" :class="{warn:!row.success}">{{ row.success ? '成功' : '失败' }}</span></td>
            </tr>
          </tbody>
        </table>
      </div>
      <Empty v-else>暂无相关登录记录</Empty>
      <Pager v-model="page" :pages="Math.ceil(logins.length / pageSize)" />
    </section>
    <Credentials v-if="action" :action="action" :totp-enabled="data.totp_enabled" :now="now" @close="action = undefined" />
    <Modal v-if="target" title="撤销会话" :locked="busy" @close="target = undefined">
      <p v-if="target === 'others'">除当前会话外，所有已登录的管理员会话都将失效。</p>
      <p v-else>确认撤销于 {{ dateTime(target.created_at) }} 登录的会话？该设备需要重新登录。</p>
      <div v-if="revokeError" class="alert" role="alert">{{ revokeError }}</div>
      <footer>
        <button class="secondary" :disabled="busy" @click="target = undefined">取消</button>
        <button class="danger" :disabled="busy" @click="revoke">确认撤销</button>
      </footer>
    </Modal>
  </template>
</template>

<style scoped>
h2 { display:flex; gap:8px; align-items:center }
h2 svg { color:var(--accent); width:20px }
.columns .panel { display:flex; flex-direction:column }
.columns header { margin-bottom:0 }
.columns p { flex:1 }
.sessions article { display:grid; grid-template-columns:auto repeat(3,minmax(0,1fr)) 44px; align-items:center; gap:16px; padding-block:14px; border-top:1px solid var(--line) }
.sessions article:last-child { padding-bottom:0 }
.sessions small { display:block; margin-bottom:4px }
.ip { overflow-wrap:anywhere; white-space:normal; font-variant-numeric:tabular-nums }
@media (min-width:741px) { .columns { grid-template-columns:repeat(2,minmax(0,1fr)) } }
@media (max-width:740px) {
  table { table-layout:fixed; white-space:normal }
  td, th { padding-inline:6px; overflow-wrap:anywhere }
  th:last-child { width:74px }
  td:first-child, th:first-child { padding-left:var(--pad) }
  td:last-child, th:last-child { padding-right:var(--pad) }
  .sessions article { display:flex; flex-wrap:wrap; justify-content:space-between; gap:8px }
  .sessions article div { display:flex; justify-content:space-between; gap:12px; width:100%; order:2; font-size:13px }
  .sessions small { flex-shrink:0; margin:0 }
  .sessions button { min-height:34px }
}
</style>
