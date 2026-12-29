<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { Database, Folder, HardDrive, Search } from '@lucide/vue'
import { bytes, fmt, mib, percent, shortKey, time, type Dashboard } from './dashboard'
import CleanCache from './CleanCache.vue'
import Pager from './Pager.vue'
import Stat from './Stat.vue'
import Empty from './Empty.vue'

const { cache, instances, limits } = defineProps<Pick<Dashboard, 'cache' | 'instances'> & {limits: Dashboard['settings']['cache']}>()
const target = ref<string | null>()
const query = ref('')
const page = ref(1)
const pageSize = 25
const rows = computed(() => cache.entries.filter(e => e.key.includes(query.value.trim().toLowerCase()))
  .sort((a, b) => b.bytes - a.bytes || a.key.localeCompare(b.key)))
const pages = computed(() => Math.max(1, Math.ceil(rows.value.length / pageSize)))
const loaded = computed(() => new Set(instances.map(i => i.key)))
watch(query, () => page.value = 1)
</script>

<template>
  <div v-if="cache.partial" class="alert">部分目录读取失败或条目超出显示上限，统计结果可能不完整。</div>
  <div class="stats three">
    <Stat :icon="Database" label="媒体缓存" :value="cache.scanned_at ? bytes(cache.total_bytes) : '—'">
      {{ cache.scanned_at ? '最近扫描 ' + time(cache.scanned_at) : '正在扫描目录' }}
    </Stat>
    <Stat :icon="Folder" label="实例目录" color="violet" :value="cache.scanned_at ? fmt(cache.entries.length) : '—'">
      含未加载的实例
    </Stat>
    <Stat :icon="HardDrive" label="磁盘可用空间" color="green" :value="bytes(cache.free_bytes)">数据目录所在分区</Stat>
  </div>
  <section class="panel">
    <header><h2>自动清理</h2><a href="#settings" class="link">调整策略</a></header>
    <dl>
      <div><dt>全局上限</dt><dd>{{ mib(limits.global_mib) }}</dd></div>
      <div><dt>单实例上限</dt><dd>{{ mib(limits.instance_mib) }}</dd></div>
      <div><dt>闲置清理</dt><dd>{{ limits.idle_days ? limits.idle_days + ' 天' : '未启用' }}</dd></div>
      <div><dt>可用空间预警</dt><dd>{{ mib(limits.min_free_mib) }}</dd></div>
      <div><dt>空间不足时清理</dt><dd>{{ limits.pressure_cleanup && limits.min_free_mib ? '清理闲置至少 24 小时的媒体' : '未启用' }}</dd></div>
    </dl>
    <footer><button class="secondary" @click="target = null">预览全局清理</button></footer>
  </section>
  <section class="panel table-panel">
    <header>
      <h2>缓存占用排行</h2>
      <label class="search">
        <Search :size="16" />
        <input v-model="query" type="search" placeholder="搜索实例标识" aria-label="搜索实例标识" />
      </label>
    </header>
    <div v-if="rows.length" class="table-scroll">
      <table class="cache">
        <thead><tr><th>实例标识</th><th>加载状态</th><th>文件数</th><th>占用空间</th><th>缓存占比</th><th>操作</th></tr></thead>
        <tbody>
          <tr v-for="row in rows.slice((page - 1) * pageSize, page * pageSize)" :key="row.key">
            <td><code :title="row.key">{{ shortKey(row.key) }}</code></td>
            <td>{{ loaded.has(row.key) ? '已加载' : '未加载' }}</td>
            <td>{{ fmt(row.files) }}</td>
            <td>{{ bytes(row.bytes) }}<small class="mobile-files">{{ fmt(row.files) }} 个文件</small></td>
            <td><progress :value="row.bytes" :max="cache.total_bytes || 1" /> {{ percent(row.bytes, cache.total_bytes) }}</td>
            <td><button class="link" :disabled="!row.files" @click="target = row.key">清理</button></td>
          </tr>
        </tbody>
      </table>
    </div>
    <Empty v-else>{{ !cache.scanned_at ? '正在扫描目录' : query ? '没有符合条件的实例' : '暂无缓存目录' }}</Empty>
    <Pager v-model="page" :pages="pages" />
    <CleanCache v-if="target !== undefined" :instance="target" @close="target = undefined" />
  </section>
</template>

<style scoped>
@media(max-width:560px) { .cache :is(th,td):nth-child(5) {display:none} }
</style>
