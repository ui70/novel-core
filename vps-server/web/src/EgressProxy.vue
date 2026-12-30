<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { AdminError, message, useApi } from './dashboard'
import Modal from './Modal.vue'

interface Egress {
  version: number
  enabled: boolean
  scheme: 'http' | 'https' | 'socks5' | 'socks5h'
  host: string
  port: number
  authenticated: boolean
}
interface Probe { ip: string; elapsed_ms: number; version: number }
type Auth = 'none' | 'keep' | 'replace'

const { request } = useApi()
const saved = ref<Egress>()
const enabled = ref(false)
const scheme = ref<Egress['scheme']>('http')
const host = ref('')
const port = ref<number | ''>('')
const auth = ref<Auth>('none')
const changed = computed(() => scheme.value !== saved.value?.scheme ||
  host.value !== saved.value?.host || Number(port.value) !== saved.value?.port)
const mode = computed<Auth>({
  get: () => auth.value === 'keep' && changed.value ? 'replace' : auth.value,
  set: value => auth.value = value,
})
const dirty = computed(() => changed.value || enabled.value !== saved.value?.enabled ||
  mode.value !== (saved.value?.authenticated ? 'keep' : 'none'))
const clearing = computed(() => !enabled.value && !host.value && !port.value && mode.value === 'none')
const username = ref('')
const proxyPassword = ref('')
const password = ref('')
const code = ref('')
const review = ref(false)
const busy = ref<'load' | 'save' | 'test'>()
const stale = ref(false)
const failure = ref('')
const notice = ref('')

function edit(config?: Egress) {
  enabled.value = config?.enabled ?? false
  scheme.value = config?.scheme ?? 'http'
  host.value = config?.host ?? ''
  port.value = config?.port || ''
  auth.value = config?.authenticated ? 'keep' : 'none'
  failure.value = notice.value = ''
}

function resetSecrets() {
  username.value = proxyPassword.value = password.value = code.value = ''
}

function close() {
  resetSecrets()
  review.value = false
}

function fail(error: unknown) {
  if (error instanceof AdminError && error.status === 409) stale.value = true
  else failure.value = message(error)
}

async function load() {
  if (busy.value) return
  busy.value = 'load'
  try {
    saved.value = await request<Egress>('egress')
    edit(saved.value)
    stale.value = false
  } catch (e) { failure.value = message(e) }
  finally { busy.value = undefined }
}
onMounted(load)

async function save() {
  if (!saved.value || busy.value || stale.value || !dirty.value) return
  busy.value = 'save'
  failure.value = notice.value = ''
  try {
    const pending = request<Egress>('egress', {
      expected: saved.value.version, enabled: enabled.value, scheme: scheme.value,
      host: host.value, port: Number(port.value), auth_mode: mode.value,
      username: mode.value === 'replace' ? username.value : undefined,
      proxy_password: mode.value === 'replace' ? proxyPassword.value : undefined,
      password: password.value, code: code.value || undefined,
    })
    resetSecrets()
    saved.value = await pending
    edit(saved.value)
    notice.value = '出口代理设置已保存，新请求将使用当前设置。'
  } catch (e) { fail(e) }
  finally {
    close()
    busy.value = undefined
  }
}

async function test() {
  if (!saved.value || busy.value || stale.value || dirty.value) return
  busy.value = 'test'
  failure.value = notice.value = ''
  try {
    const result = await request<Probe>('egress/test', { expected: saved.value.version })
    if (result.version !== saved.value.version) stale.value = true
    else notice.value = '出口 IP ' + result.ip + ' · 耗时 ' + result.elapsed_ms + ' ms'
  } catch (e) { fail(e) }
  finally { busy.value = undefined }
}
</script>

<template>
  <section class="panel egress">
    <header>
      <h2>出口 IP 代理</h2>
      <span v-if="saved" class="badge" :class="{ idle: !saved.enabled || stale }">
        {{ stale ? '待刷新' : saved.enabled ? '代理已启用' : '系统默认出口' }}
      </span>
    </header>
    <p v-if="!saved && busy" role="status">正在读取出口代理设置…</p>
    <template v-if="saved">
      <p>仅影响本机业务请求。启用后代理故障时请求会失败，不会改为直连。管理登录、备份和 Telegram 通知不受影响。</p>
      <form method="post" @submit.prevent="review = true" @input="failure = notice = ''">
        <fieldset :disabled="!!busy || stale || review">
          <label class="toggle"><input type="checkbox" v-model="enabled">启用出口代理</label>
          <div class="fields">
            <label>代理协议
              <select v-model="scheme">
                <option value="http">HTTP</option>
                <option value="https">HTTPS</option>
                <option value="socks5">SOCKS5</option>
                <option value="socks5h">SOCKS5h</option>
              </select>
            </label>
            <label>代理主机
              <span class="search">
                <input v-model.trim="host" :required="!clearing" autocomplete="off" autocapitalize="off" spellcheck="false"
                  pattern="[^\/\\@?#\s]+" title="只填写 IP 或域名，不含协议、端口和账号" placeholder="IP 或域名">
              </span>
            </label>
            <label>代理端口
              <span class="search"><input v-model.number="port" type="number" min="1" max="65535" inputmode="numeric" :required="!clearing" placeholder="1–65535"></span>
            </label>
            <label>代理认证
              <select v-model="mode">
                <option value="none">无认证</option>
                <option v-if="saved.authenticated && !changed" value="keep">保留已有凭据</option>
                <option value="replace">填写账号密码</option>
              </select>
            </label>
          </div>
          <p v-if="clearing && saved.host" role="status">保存后将清空代理地址和凭据，恢复系统默认出口。</p>
          <p v-else-if="mode === 'replace'">保存时填写代理账号和密码。更换协议、主机或端口后，需要重新填写凭据。</p>
          <p v-else-if="saved.authenticated && mode === 'none'">保存后将删除原代理凭据。</p>
          <p v-else-if="host && !enabled">关闭后沿用系统默认出口，保留当前代理设置。</p>
          <footer>
            <button v-if="saved.host" type="button" class="link" @click="edit()">清空代理</button>
            <button type="button" class="secondary" :disabled="!dirty" @click="edit(saved)">放弃修改</button>
            <button class="primary" :disabled="!dirty || (clearing && !saved.host)">保存代理设置</button>
          </footer>
        </fieldset>
      </form>
      <div v-if="stale" role="alert" class="alert">
        出口设置已变化。
        <button class="link" :disabled="!!busy" @click="load">放弃修改并重新载入</button>
      </div>
      <div class="probe">
        <p>手动检测会按已保存的设置访问 api.ipify.org，第三方可见出口 IP。{{ dirty ? '请先保存或放弃修改。' : '' }}</p>
        <button class="secondary" :disabled="!!busy || dirty || stale" @click="test">{{ busy === 'test' ? '正在检测…' : '检测出口 IP' }}</button>
      </div>
      <p v-if="notice" role="status" class="success">{{ notice }}</p>
    </template>
    <p v-if="failure" role="alert" class="alert">
      {{ failure }} <button v-if="!saved" class="link" :disabled="!!busy" @click="load">重试</button>
    </p>
  </section>
  <Modal v-if="review" title="确认出口代理设置" :locked="!!busy" @close="close">
    <p v-if="clearing">将清空代理地址和凭据，恢复系统默认出口。</p>
    <template v-else>
      <p>{{ enabled ? '新业务请求将使用以下代理。' : '将使用系统默认出口，并保留以下代理设置。' }}</p>
      <code>{{ scheme.toUpperCase() }} · {{ host }} · {{ port }}</code>
      <p v-if="mode === 'keep'">保留已有代理凭据。</p>
      <p v-else-if="saved?.authenticated && mode === 'none'">将删除原代理凭据。</p>
    </template>
    <form method="post" class="confirm" @submit.prevent="save">
      <template v-if="mode === 'replace'">
        <label>代理用户名<span class="search"><input v-model="username" autocomplete="off" autocapitalize="off" spellcheck="false" required :disabled="!!busy"></span></label>
        <label>代理密码<span class="search"><input v-model="proxyPassword" type="password" autocomplete="new-password" required :disabled="!!busy"></span></label>
      </template>
      <label>当前管理员密码<span class="search"><input v-model="password" type="password" autocomplete="current-password" required :disabled="!!busy"></span></label>
      <label>动态验证码（启用两步验证后填写）
        <span class="search"><input v-model="code" inputmode="numeric" autocomplete="one-time-code" pattern="[0-9]{6}" maxlength="6" placeholder="6 位验证码" :disabled="!!busy"></span>
      </label>
      <footer>
        <button type="button" class="secondary" :disabled="!!busy" @click="close">取消</button>
        <button class="primary" :disabled="!!busy">{{ busy ? '正在保存…' : '确认保存' }}</button>
      </footer>
    </form>
  </Modal>
</template>

<style scoped>
.egress { margin-top:var(--gap) }
fieldset { border:0; padding:0; min-width:0; margin:0 }
.toggle { display:inline-flex; align-items:center; gap:9px; cursor:pointer; margin-bottom:14px }
.toggle input { width:18px; height:18px; accent-color:var(--accent); margin:0 }
.toggle input:focus-visible { outline:2px solid var(--accent); outline-offset:2px }
.fields { grid-template-columns:minmax(0,1fr) minmax(0,2fr) minmax(0,.85fr) minmax(0,1.25fr) }
.fields label, .confirm label { display:grid; grid-template-columns:minmax(0,1fr); gap:6px }
.confirm label { margin-top:12px }
.confirm .search { min-height:42px }
.link { min-height:36px; margin-right:auto }
.alert, .probe { margin-top:16px }
.probe { border-top:1px solid var(--line); padding-top:16px; display:flex; align-items:center; justify-content:space-between; gap:12px }
.probe p { margin:0 }
@media(max-width:960px) {
  .fields { grid-template-columns:repeat(2,minmax(0,1fr)) }
}
@media(max-width:560px) {
  .fields, .probe { display:grid; grid-template-columns:minmax(0,1fr); gap:12px }
  .egress footer { gap:8px; margin-top:16px }
  .egress footer button { flex:1 1 auto; white-space:normal }
}
</style>
