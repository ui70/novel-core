<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { bytes, fmt, message, useApi } from './dashboard'
import Modal from './Modal.vue'

interface Result { files: number; bytes: number; skipped: number }
const { instance } = defineProps<{instance: string | null}>()
const emit = defineEmits<{close: []}>()
const api = useApi()
const preview = ref<Result & {token: string}>()
const result = ref<Result>()
const busy = ref(false)
const error = ref('')

async function load() {
  busy.value = true
  error.value = ''
  try {
    preview.value = await api.request('cache/preview', {key: instance})
  } catch (e) { error.value = message(e) }
  finally { busy.value = false }
}

async function clean() {
  if (busy.value || !preview.value?.token || !preview.value.files) return
  busy.value = true
  try {
    result.value = await api.request('cache/clean', {key: instance, token: preview.value.token})
    await api.refresh()
  } catch (e) {
    preview.value = undefined
    error.value = message(e)
  } finally { busy.value = false }
}
onMounted(load)
</script>

<template>
  <Modal :title="result ? '清理结果' : '缓存清理预览'" :locked="busy" @close="emit('close')">
    <code v-if="instance">{{ instance }}</code>
    <p v-else>范围涵盖所有实例，包括未加载的实例。</p>
    <div v-if="error" class="alert" role="alert">{{ error }}</div>
    <p v-else-if="!preview">正在检查可清理的媒体文件…</p>
    <template v-else>
      <dl>
        <div><dt>{{ result ? '已清理' : '待清理' }}</dt><dd>{{ fmt((result ?? preview).files) }} 个文件</dd></div>
        <div><dt>{{ result ? '已释放' : '预计释放' }}</dt><dd>{{ bytes((result ?? preview).bytes) }}</dd></div>
        <div><dt>跳过文件</dt><dd>{{ fmt((result ?? preview).skipped) }} 个</dd></div>
      </dl>
      <p v-if="!result && preview.files">删除后无法撤销。再次访问时可能需要重新下载。预览有效期为 2 分钟。</p>
      <p v-else-if="!result">暂无可清理的媒体缓存。</p>
    </template>
    <footer>
      <button class="secondary" :disabled="busy" @click="emit('close')">{{ result ? '完成' : '取消' }}</button>
      <button v-if="error" class="primary" @click="load">重新预览</button>
      <button v-else-if="!result && preview?.files" class="danger" :disabled="busy" @click="clean">{{ busy ? '正在清理…' : '确认清理' }}</button>
    </footer>
  </Modal>
</template>
