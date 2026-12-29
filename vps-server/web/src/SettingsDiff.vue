<script setup lang="ts">
import { computed } from 'vue'
import { fmt, type Settings } from './dashboard'
import { fields, stabilityFields, cacheFields, alertFields, quietFields, clock } from './settingsFields'

const { current, target } = defineProps<{current:Settings; target:Settings}>()
const changes = computed(() => {
  const list: [string, string, string][] = []
  const compare = (label:string, before:number, after:number, unit:string) => {
    if (before !== after) list.push([label, fmt(before) + ' ' + unit, fmt(after) + ' ' + unit])
  }
  for (const [key, label, unit] of fields) compare(label, current[key], target[key], unit)
  for (const [key, label, unit] of stabilityFields) compare(label, current.stability[key], target.stability[key], unit)
  for (const [key, label, unit] of cacheFields) compare(label, current.cache[key], target.cache[key], unit)
  if (!!target.cache.pressure_cleanup !== !!current.cache.pressure_cleanup) {
    list.push(['磁盘空间不足时自动清理', current.cache.pressure_cleanup ? '开启' : '关闭', target.cache.pressure_cleanup ? '开启' : '关闭'])
  }
  for (const [key, label, unit] of alertFields) compare(label, current.alerts[key], target.alerts[key], unit)
  for (const [key, label] of quietFields) {
    if (current.alerts[key] !== target.alerts[key]) list.push([label, clock(current.alerts[key]), clock(target.alerts[key])])
  }
  if (target.log_level !== current.log_level) list.push(['日志等级', current.log_level, target.log_level])
  return list
})
const cleanup = computed(() => {
  const a = current.cache, b = target.cache
  return b.instance_mib < a.instance_mib ||
    (b.pressure_cleanup && b.min_free_mib > 0 && (!a.pressure_cleanup || b.min_free_mib > a.min_free_mib)) ||
    (b.global_mib && (!a.global_mib || b.global_mib < a.global_mib)) ||
    (b.idle_days && (!a.idle_days || b.idle_days < a.idle_days))
})
</script>

<template>
  <table v-if="changes.length">
    <thead><tr><th>配置项</th><th>当前</th><th>生效后</th></tr></thead>
    <tbody>
      <tr v-for="[label, before, after] in changes" :key="label">
        <td>{{ label }}</td><td>{{ before }}</td><td>{{ after }}</td>
      </tr>
    </tbody>
  </table>
  <p v-else>各项配置值与当前一致。</p>
  <p v-if="cleanup" class="alert">此缓存策略可能自动删除媒体文件，删除后无法撤销。</p>
</template>

<style scoped>
th, td { padding:10px 6px; white-space:normal }
td:nth-child(2) { color:var(--muted) }
td:last-child { font-weight:600 }
</style>
