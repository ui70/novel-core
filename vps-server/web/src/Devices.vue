<script setup lang="ts">
import { computed, ref } from 'vue'
import { CircleGauge, Layers, TriangleAlert } from '@lucide/vue'
import { fmt, shortKey, type Dashboard } from './dashboard'
import InstanceDetail from './InstanceDetail.vue'
import Stat from './Stat.vue'
import Empty from './Empty.vue'

const { data } = defineProps<{data: Dashboard}>()
const selected = ref('')
const lowOnly = ref(false)
const low = computed(() => data.instances.filter(row => row.devices < row.min_devices))
const rows = computed(() => lowOnly.value ? low.value : data.instances)
const devices = computed(() => data.instances.reduce((sum, row) => sum + row.devices, 0))
</script>

<template>
  <div class="stats three">
    <Stat :icon="Layers" label="已加载设备池" :value="fmt(data.instances.length)">每个实例独立维护</Stat>
    <Stat :icon="CircleGauge" label="池内设备总数" color="green" :value="fmt(devices)">仅统计内存中的实例</Stat>
    <Stat :icon="TriangleAlert" label="低于下限" color="orange" :value="fmt(low.length)">按设备数量判断</Stat>
  </div>
  <section class="panel table-panel">
    <header>
      <h2>设备池容量</h2>
      <select v-model="lowOnly" aria-label="筛选设备池">
        <option :value="false">全部设备池</option><option :value="true">低于下限</option>
      </select>
    </header>
    <div v-if="rows.length" class="table-scroll">
      <table>
        <thead><tr><th>实例标识</th><th>设备数</th><th>容量范围</th><th>状态</th></tr></thead>
        <tbody>
          <tr v-for="row in rows" :key="row.key">
            <td><button class="key" @click="selected = row.key">{{ shortKey(row.key) }}</button></td>
            <td><progress :value="row.devices" :max="row.max_devices" />{{ row.devices }}</td>
            <td>{{ row.min_devices }} – {{ row.max_devices }}</td>
            <td><span class="badge" :class="{warn:row.devices < row.min_devices}">{{ row.devices < row.min_devices ? '偏低' : '正常' }}</span></td>
          </tr>
        </tbody>
      </table>
    </div>
    <Empty v-else>暂无符合条件的设备池</Empty>
    <InstanceDetail v-if="selected" :instance="selected" :data="data" @close="selected = ''"/>
  </section>
</template>
