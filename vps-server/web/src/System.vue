<script setup lang="ts">
import { computed } from 'vue'
import { Activity, Cpu, HardDrive, MemoryStick } from '@lucide/vue'
import { bytes, duration, fmt, percent, type Dashboard } from './dashboard'
import Stat from './Stat.vue'
import Resources from './Resources.vue'

const { data } = defineProps<{data: Dashboard}>()
const system = computed(() => data.system)
const diskUsed = computed(() => {
  const {disk_total, disk_free} = system.value
  return disk_total === null || disk_free === null ? null : disk_total - disk_free
})
const rate = (value: number | null) => value === null ? '—' : bytes(value) + '/s'
</script>

<template>
  <p class="hint">每 5 秒刷新。当前平台未提供或尚未完成采样的指标显示为 “—”。</p>
  <div class="stats">
    <Stat :icon="Cpu" label="CPU 使用率" :value="system.cpu_percent === null ? '—' : fmt(system.cpu_percent) + '%'">系统整体负载</Stat>
    <Stat :icon="MemoryStick" label="内存占用" color="violet"
      :value="system.memory_used !== null && system.memory_total ? percent(system.memory_used,system.memory_total) : '—'">
      {{ bytes(system.memory_used) }} / {{ bytes(system.memory_total) }}
    </Stat>
    <Stat :icon="HardDrive" label="磁盘占用" color="orange"
      :value="diskUsed !== null && system.disk_total ? percent(diskUsed,system.disk_total) : '—'">
      可用 {{ bytes(system.disk_free) }}
    </Stat>
    <Stat :icon="Activity" label="并发请求" color="green" :value="fmt(data.concurrent)">业务端处理中</Stat>
  </div>
  <Resources :now="data.now" />
  <div class="columns equal">
    <section class="panel">
      <header><h2>网络流量</h2><small>主机接口汇总</small></header>
      <dl>
        <div><dt>下行速率</dt><dd>{{ rate(system.rx_bps) }}</dd></div>
        <div><dt>上行速率</dt><dd>{{ rate(system.tx_bps) }}</dd></div>
        <div><dt>累计接收</dt><dd>{{ bytes(system.rx_bytes) }}</dd></div>
        <div><dt>累计发送</dt><dd>{{ bytes(system.tx_bytes) }}</dd></div>
      </dl>
    </section>
    <section class="panel">
      <header><h2>服务状态</h2><a class="link" href="#logs">查看日志</a></header>
      <dl>
        <div><dt>运行时长</dt><dd>{{ duration(data.uptime_secs) }}</dd></div>
        <div><dt>磁盘容量</dt><dd>{{ bytes(system.disk_total) }}</dd></div>
        <div><dt>历史数据存储</dt><dd>{{ data.storage_error ? '异常' : '正常' }}</dd></div>
        <div><dt>Telegram 告警</dt><dd>{{ data.telegram ? '已启用' : '未启用' }}</dd></div>
      </dl>
    </section>
  </div>
</template>

<style scoped>
@media(min-width:741px) { .equal { grid-template-columns:1fr 1fr } }
</style>
