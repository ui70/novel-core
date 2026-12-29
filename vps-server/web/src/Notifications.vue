<script setup lang="ts">
import { computed, ref } from 'vue'
import { Bell } from '@lucide/vue'
import { dateTime, useResource, type Dashboard } from './dashboard'
import { outcomes, type AlertEntry, type Delivery } from './alerts'
import Modal from './Modal.vue'

const { data } = defineProps<{ data:Dashboard }>()
const open = ref(false)
const tick = () => open.value ? data.now : 0
const { data:alerts, error:alertError } = useResource<{items:AlertEntry[]}>(() => open.value ? 'alerts' : '', tick)
const { data:deliveries, error:deliveryError } = useResource<{items:Delivery[]}>(() => open.value ? 'alerts/deliveries' : '', tick)
const warnings = computed(() => [
  ...(data.admission.draining ? [data.admission.active ? '服务排空中，暂停接收新请求' : '服务已排空，等待手动恢复或重启'] : []),
  ...data.warnings,
])
const events = computed(() => {
  const history = (alerts.value?.items ?? []).map(item => ({
    label:item.state === 'resolved' ? '已恢复' : item.state === 'disabled' ? '已关闭' : item.severity === 'critical' ? '严重' : '警告',
    warn:item.state === 'firing', time:item.time, message:item.message,
  }))
  const failures = (deliveries.value?.items ?? []).filter(d => d.status === 'failed' || d.status === 'retrying').map(d => ({
    label:outcomes[d.status], warn:true, time:d.time, message:d.message + (d.detail ? ' · ' + d.detail : ''),
  }))
  return history.concat(failures).sort((a,b) => b.time - a.time).slice(0,10)
})
</script>

<template>
  <button class="icon bell" title="通知中心" aria-label="通知中心" @click="open = true">
    <Bell /><span v-if="warnings.length">{{ warnings.length }}</span>
  </button>
  <Modal v-if="open" title="通知中心" @close="open = false">
    <div v-if="warnings.length" class="alert" role="status">
      <div v-for="warning in warnings" :key="warning">{{ warning }}</div>
    </div>
    <p v-else class="success">当前没有活动告警</p>
    <small>最近 10 条告警变化及发送异常 · 随面板刷新</small>
    <p v-if="alertError || deliveryError" class="alert" role="alert">{{ alertError || deliveryError }}</p>
    <p v-else-if="!alerts || !deliveries">正在读取通知…</p>
    <p v-else-if="!events.length">暂无近期通知</p>
    <article v-for="(event, i) in events" :key="i">
      <span class="badge" :class="{warn:event.warn}">{{ event.label }}</span> <small>{{ dateTime(event.time) }}</small>
      <div>{{ event.message }}</div>
    </article>
    <footer>
      <a class="link" href="#settings" @click="open = false">告警设置</a>
      <a class="secondary" href="#logs" @click="open = false">日志中心</a>
    </footer>
  </Modal>
</template>

<style scoped>
.bell { position:relative }
.bell span { position:absolute; top:0; right:0; padding:1px 4px; min-width:16px; font:600 11px/14px sans-serif; border-radius:12px; background:#bd3341; color:white }
article { margin-top:10px; padding-top:10px; border-top:1px solid var(--line) }
article div { margin-top:4px }
</style>
