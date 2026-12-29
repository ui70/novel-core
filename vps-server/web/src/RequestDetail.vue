<script setup lang="ts">
import { ref } from 'vue'
import { Copy } from '@lucide/vue'
import { dateTime, fmt } from './dashboard'
import type { RequestLog } from './requestStream'
import Modal from './Modal.vue'
import Empty from './Empty.vue'

const { entry } = defineProps<{entry: RequestLog}>()
const emit = defineEmits<{close: []}>()
const copied = ref('')
const id = ref<HTMLElement>()
async function copy() {
  try {
    await navigator.clipboard.writeText(entry.id)
    copied.value = '已复制'
  } catch {
    const selection = getSelection()
    if (selection && id.value) selection.selectAllChildren(id.value)
    copied.value = '浏览器无法自动复制，请手动复制'
  }
}
</script>

<template>
  <Modal title="请求详情" wide @close="emit('close')">
    <header>
      <small>Request ID</small>
      <button class="link" @click="copy"><Copy />复制 Request ID</button>
    </header>
    <code ref="id">{{ entry.id }}</code>
    <small v-if="copied" role="status">{{ copied }}</small>
    <dl>
      <div><dt>请求时间</dt><dd>{{ dateTime(entry.time) }}</dd></div>
      <div><dt>接口</dt><dd>{{ entry.category }} · {{ entry.method }} {{ entry.route }}</dd></div>
      <div><dt>状态码</dt><dd>{{ entry.status }}</dd></div>
      <div v-if="entry.reason"><dt>失败原因</dt><dd>{{ entry.reason }}</dd></div>
      <div><dt>响应耗时</dt><dd>{{ fmt(entry.elapsed_ms) }} ms</dd></div>
      <div><dt>实例标识</dt><dd class="identifier">{{ entry.key ?? '—' }}</dd></div>
    </dl>
    <h2>阶段耗时</h2>
    <div v-for="(stage,index) in entry.stages" :key="index" class="stage">
      <span>{{ stage.name }}</span>
      <progress :aria-label="stage.name" :value="stage.elapsed_ms" :max="Math.max(1, entry.elapsed_ms)" />
      <b>{{ fmt(stage.elapsed_ms) }} ms</b>
    </div>
    <Empty v-if="!entry.stages.length">未记录阶段耗时</Empty>
    <h2>上游调用<small>{{ entry.upstream.length }} 条 · 最多显示 20 条</small></h2>
    <table v-if="entry.upstream.length">
      <thead><tr><th>名称</th><th>状态码</th><th>结果</th><th>耗时</th></tr></thead>
      <tbody>
        <tr v-for="(call, index) in entry.upstream" :key="index">
          <td>{{ call.name }}</td><td>{{ call.status ?? '—' }}</td>
          <td>{{ call.result }}</td><td>{{ fmt(call.elapsed_ms) }} ms</td>
        </tr>
      </tbody>
    </table>
    <Empty v-else>没有上游调用记录</Empty>
  </Modal>
</template>

<style scoped>
header { margin:0 0 4px }
h2 { margin:20px 0 12px }
dt { flex-shrink:0 }
.identifier { font:13px Consolas, monospace; user-select:all }
.stage { display:grid; grid-template-columns:minmax(70px,1fr) minmax(0,2fr) minmax(60px,1fr); gap:10px; align-items:center; margin-block:12px }
.stage progress { display:block; width:100% }
b { text-align:right }
td { white-space:normal }
td, th { padding:10px 5px }
td:last-child, th:last-child { text-align:right }
</style>
