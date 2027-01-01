<script setup lang="ts">
import { computed, ref, shallowRef } from 'vue'
import { bytes, dateTime, message, useApi } from './dashboard'
import Modal from './Modal.vue'

const { mode, items } = defineProps<{mode:'import'|'export'; items:{name:string; time:number}[]}>()
const emit = defineEmits<{close:[]; imported:[name:string]; exported:[]}>()
const api = useApi()
const name = ref(items[0]?.name ?? '')
const file = shallowRef<File>()
const passphrase = ref('')
const repeat = ref('')
const password = ref('')
const code = ref('')
const busy = ref(false)
const error = ref('')
const exporting = mode === 'export'
const invalidFile = computed(() => {
  if (!file.value) return ''
  return file.value.size === 0 || file.value.size > 64 * 1024 * 1024 ? '请选择非空且不超过 64 MiB 的迁移包。' : ''
})

function selectFile(event: Event) {
  file.value = (event.target as HTMLInputElement).files?.[0]
  error.value = ''
}

async function submit() {
  if (busy.value) return
  if (exporting && repeat.value !== passphrase.value) {
    error.value = '两次输入的迁移口令不一致。'
    return
  }
  if (exporting && password.value === passphrase.value) {
    error.value = '请使用与管理员密码不同的迁移口令。'
    return
  }
  const secret = new TextEncoder().encode(passphrase.value)
  if (secret.length < 12 || secret.length > 256 || !passphrase.value.trim()) {
    error.value = '迁移口令需要 12 至 256 个 UTF-8 字节，且不能全为空白。'
    secret.fill(0)
    return
  }
  busy.value = true
  error.value = ''
  try {
    if (exporting) {
      if (!items.some(i => i.name === name.value)) throw new Error('请重新选择本地快照。')
      await api.exportArchive({name:name.value, passphrase:passphrase.value, password:password.value, code:code.value || undefined})
      emit('exported')
    } else {
      if (!file.value || invalidFile.value) throw new Error(invalidFile.value || '请选择迁移包。')
      // The length prefix counts UTF-8 bytes and is big-endian. Keep the
      // passphrase out of the URL, filename and request headers.
      const prefix = new Uint8Array([secret.length >> 8, secret.length & 255])
      const body = new Blob([prefix, secret, file.value])
      const result = await api.request<{name:string}>('backups/import', body)
      emit('imported', result.name)
    }
  } catch (e) { error.value = message(e) }
  finally {
    secret.fill(0)
    busy.value = false
    password.value = code.value = passphrase.value = repeat.value = ''
  }
}
</script>

<template>
  <Modal :title="exporting ? '导出迁移包' : '导入迁移包'" :locked="busy" @close="emit('close')">
    <form method="post" @submit.prevent="submit">
      <template v-if="exporting">
        <label for="source-name">本地快照</label>
        <select id="source-name" v-model="name" :disabled="busy" required>
          <option v-for="item in items" :key="item.name" :value="item.name">{{ dateTime(item.time) }} · {{ item.name.slice(-8) }}</option>
        </select>
        <small>{{ name }}</small>
        <p>请单独保存迁移口令。口令遗失后无法解密迁移包。请勿复用管理员密码。</p>
      </template>
      <template v-else>
        <p>仅导入可信来源的加密迁移包。校验通过后会新增本地快照并打开预检。下载和导入的快照共保留最近 2 份，更早的会被删除。需要确认恢复才会覆盖现有数据。</p>
        <label for="migration-file">迁移包 <small>.ncb，最大 64 MiB</small></label>
        <input id="migration-file" type="file" accept=".ncb" :disabled="busy" required @change="selectFile">
        <small v-if="file">{{ file.name }} · {{ bytes(file.size) }}</small>
      </template>
      <label for="migration-passphrase">迁移口令 <small>12 至 256 个 UTF-8 字节</small></label>
      <div class="search"><input id="migration-passphrase" v-model="passphrase" :disabled="busy" type="password" :autocomplete="exporting ? 'new-password' : 'off'" required></div>
      <template v-if="exporting">
        <label for="migration-repeat">确认迁移口令</label>
        <div class="search"><input id="migration-repeat" v-model="repeat" :disabled="busy" type="password" autocomplete="new-password" required></div>
        <label for="migration-password">当前管理员密码</label>
        <div class="search"><input id="migration-password" v-model="password" :disabled="busy" type="password" autocomplete="current-password" required></div>
        <label for="migration-code">动态验证码 <small>启用两步验证后填写新验证码</small></label>
        <div class="search"><input id="migration-code" v-model="code" :disabled="busy" inputmode="numeric" pattern="[0-9]{6}" maxlength="6" autocomplete="one-time-code" placeholder="6 位验证码"></div>
      </template>
      <p v-if="error || invalidFile" class="alert" role="alert">{{ invalidFile || error }}</p>
      <footer>
        <button class="secondary" type="button" :disabled="busy" @click="emit('close')">取消</button>
        <button class="primary" :disabled="busy || !!invalidFile">{{ busy ? '正在处理…' : exporting ? '加密并下载' : '导入并预检' }}</button>
      </footer>
    </form>
  </Modal>
</template>

<style scoped>
label { display:block; margin:14px 0 6px }
select { width:100%; margin-bottom:6px }
.search { min-height:42px }
input[type=file] { font-size:13px; margin-bottom:6px }
input[type=file]:focus-visible { outline:2px solid var(--accent); outline-offset:2px }
input::file-selector-button { border:1px solid var(--line); background:var(--surface); color:var(--ink); padding:8px 10px; border-radius:8px; cursor:pointer }
</style>
