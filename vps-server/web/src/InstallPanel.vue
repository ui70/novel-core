<script lang="ts">
import { ref, shallowRef } from 'vue'

interface InstallEvent extends Event {
  prompt: () => Promise<void>
}
const installed = ref(matchMedia('(display-mode: standalone)').matches)
const promptEvent = shallowRef<InstallEvent>()
window.addEventListener('beforeinstallprompt', event => {
  event.preventDefault()
  promptEvent.value = event as InstallEvent
})
window.addEventListener('appinstalled', () => installed.value = true)
</script>

<script setup lang="ts">
import { Download } from '@lucide/vue'
import Modal from './Modal.vue'

defineProps<{labeled?:boolean}>()
const help = ref(false)
const secure = window.isSecureContext
async function install() {
  const prompt = promptEvent.value
  promptEvent.value = undefined
  if (prompt) {
    try { await prompt.prompt(); return }
    catch { /* The browser may revoke a previously offered install prompt. */ }
  }
  help.value = true
}
</script>

<template>
  <button v-if="!installed" :class="{icon:!labeled}" aria-label="安装面板" title="安装面板" @click="install"><Download /><template v-if="labeled">安装面板</template></button>
  <Modal v-if="help" title="安装面板" @close="help = false">
    <p v-if="!secure" class="alert">安装需要安全连接，请通过 HTTPS 或本机回环地址打开面板。</p>
    <p>在浏览器菜单中选择「安装应用」或「添加到主屏幕」。使用 iPhone 或 iPad 时，可从 Safari 的分享菜单添加。</p>
    <p>若没有安装选项，请检查浏览器支持情况或是否已安装。管理操作需要连接服务器。</p>
  </Modal>
</template>
