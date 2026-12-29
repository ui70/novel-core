<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { CalendarClock, ShieldCheck } from '@lucide/vue'
import { dateTime, duration, message, mib, useApi, useResource, type Settings } from './dashboard'
import Modal from './Modal.vue'
import Pager from './Pager.vue'
import Empty from './Empty.vue'

const names = {cache:'缓存维护', backup:'创建备份', verify:'备份校验'}
const statuses = {ok:'已完成', failed:'失败', interrupted:'已中断', running:'执行中'}
type Kind = keyof typeof names
interface Job {
  id:number
  kind:Kind
  manual:boolean
  started_at:number
  finished_at:number | null
  status:keyof typeof statuses
  detail:string
}
const { now, limits } = defineProps<{now:number; limits:Settings['cache']}>()
const api = useApi()
const { data, error, reload } = useResource<{running:Kind|null; items:Job[]}>(() => 'jobs', () => now)
const confirming = ref(false)
const running = ref<Kind>()
const active = computed(() => running.value || data.value?.running)
const notice = ref('')
const failure = ref('')
const filter = ref<Kind | ''>('')
const items = computed(() => data.value?.items.filter(row => !filter.value || row.kind === filter.value) ?? [])
const page = ref(1)
const size = 5
watch(filter, () => page.value = 1)

async function run(kind:'cache'|'verify') {
  if (active.value) return
  confirming.value = false
  running.value = kind
  failure.value = ''
  notice.value = ''
  try {
    await api.request('jobs/run', {kind})
    notice.value = names[kind] + '已完成'
  } catch (e) { failure.value = message(e) }
  finally {
    filter.value = kind
    page.value = 1
    running.value = undefined
    reload()
    await api.refresh()
  }
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>维护任务</h2>
      <div class="buttons">
        <button class="secondary" :disabled="!data || !!active" @click="confirming = true"><CalendarClock />执行缓存维护</button>
        <button class="secondary" :disabled="!data || !!active" @click="run('verify')"><ShieldCheck />校验备份</button>
      </div>
    </header>
    <p>每分钟按<a class="link" href="#cache">缓存策略</a>清理。按 UTC 日期每日备份，启动时及每日备份后校验本地快照。校验不会恢复或覆盖数据。</p>
    <div v-if="error || failure" class="alert" role="alert">{{ failure || error }}</div>
    <div v-else-if="active" role="status" class="badge warn">{{ names[active] }}执行中…</div>
    <div v-else-if="notice" role="status" class="success">{{ notice }}</div>
    <header class="records">
      <b>执行记录</b>
      <select v-model="filter" aria-label="维护任务类型">
        <option value="">全部任务</option>
        <option v-for="(label,kind) in names" :key="kind" :value="kind">{{ label }}</option>
      </select>
    </header>
    <article v-for="job in items.slice((page - 1) * size, page * size)" :key="job.id">
      <span class="badge" :class="{failed:job.status === 'failed', warn:job.status === 'interrupted', idle:job.status === 'running'}">{{ statuses[job.status] }}</span>
      <b>{{ names[job.kind] }}</b>
      <small>{{ job.manual ? '手动' : '自动' }} · {{ dateTime(job.started_at) }}</small>
      <small v-if="job.finished_at !== null">耗时 {{ duration(job.finished_at - job.started_at) }}</small>
      <p v-if="job.detail">{{ job.detail }}</p>
    </article>
    <Empty v-if="!items.length">{{ data || error ? '暂无执行记录' : '正在读取执行记录…' }}</Empty>
    <Pager v-model="page" :pages="Math.ceil(items.length / size)" />
  </section>
  <Modal v-if="confirming" title="执行缓存维护" @close="confirming = false">
    <p>立即按当前策略淘汰媒体缓存，文件删除后无法撤销。</p>
    <dl>
      <div><dt>全局上限</dt><dd>{{ mib(limits.global_mib) }}</dd></div>
      <div><dt>单实例上限</dt><dd>{{ mib(limits.instance_mib) }}</dd></div>
      <div><dt>闲置期限</dt><dd>{{ limits.idle_days ? limits.idle_days + ' 天' : '未启用' }}</dd></div>
    </dl>
    <p v-if="limits.pressure_cleanup && limits.min_free_mib">可用空间低于 {{ mib(limits.min_free_mib) }} 时，还会清理闲置至少 24 小时的媒体缓存。</p>
    <footer>
      <button class="secondary" @click="confirming = false">取消</button>
      <button class="danger" :disabled="!!active" @click="run('cache')">{{ active ? '已有任务执行中' : '确认执行' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
.buttons, article { display:flex; align-items:center; flex-wrap:wrap; gap:8px 12px }
.records { margin-top:15px }
article { border-top:1px solid var(--line); padding:12px 0 }
article p { margin:0; flex-basis:100%; font-size:13px }
.failed { color:var(--red) }
</style>
