<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { AdminError, message, useApi, useResource, type Dashboard } from './dashboard'
import { clock } from './settingsFields'
import Modal from './Modal.vue'

interface Schedule {
  enabled: boolean
  minute: number
  revision: number
  last_day: number | null
  last_status: string | null
}
interface Report { schedule: Schedule; next_at: number | null; day: number; text: string }
const { data } = defineProps<{ data: Dashboard }>()
const { request } = useApi()
const { data: report, error, reload } = useResource<Report>(() => 'reports/daily', () => Math.floor(data.now / 60))
const labels: Record<string,string> = {
  queued: '等待发送', retrying: '重试中', sent: '已发送', failed: '发送失败', interrupted: '投递中断，结果未知',
}
const utc = (t: number) => new Date(t * 1000).toISOString().slice(0,16).replace('T',' ')
const original = ref<Schedule>()
const enabled = ref(false)
const time = ref('')
const busy = ref(false)
const notice = ref('')
const failure = ref('')
const confirm = ref<Report>()
const dirty = computed(() => original.value && (original.value.enabled !== enabled.value || clock(original.value.minute) !== time.value))
const stale = computed(() => report.value?.schedule.revision !== original.value?.revision)

function load(schedule: Schedule) {
  original.value = schedule
  enabled.value = schedule.enabled
  time.value = clock(schedule.minute)
}
watch(report, value => {
  if (value && !dirty.value) load(value.schedule)
})

async function submit(manual: boolean) {
  if (busy.value || !original.value) return
  busy.value = true
  failure.value = notice.value = ''
  try {
    if (manual) {
      await request('reports/daily/send', { day: confirm.value?.day })
      notice.value = '日报已排队，请在通知记录中查看投递结果。'
    } else {
      const [hours, minutes] = time.value.split(':').map(Number)
      const minute = hours * 60 + minutes
      await request('reports/daily', { enabled: enabled.value, minute, expected: original.value.revision })
      load({ ...original.value, minute, enabled: enabled.value, revision: original.value.revision + 1 })
      notice.value = '日报设置已保存。'
    }
    reload()
  } catch (e) {
    failure.value = message(e)
    if (e instanceof AdminError && e.status === 409) reload()
  } finally {
    busy.value = false
    confirm.value = undefined
  }
}
</script>

<template>
  <section class="panel daily">
    <header>
      <h2>Telegram 每日运行报告</h2>
      <span v-if="report" class="badge" :class="{ idle: !report.schedule.enabled || !data.telegram }">
        {{ !report.schedule.enabled ? '已关闭' : data.telegram ? '定时发送' : '暂停发送' }}
      </span>
    </header>
    <p v-if="error" class="alert" role="alert">{{ error }} <button class="link" @click="reload">重试</button></p>
    <p v-else-if="!report">正在汇总昨日数据…</p>
    <template v-if="report">
      <p>汇总本机上一 UTC 自然日的数据，独立于告警静默时段。默认 00:05 UTC 对应北京时间 08:05。</p>
      <p v-if="!data.telegram">可预览日报。发送前请在服务器配置 Telegram 通知。</p>
      <form @submit.prevent="submit(false)">
        <label class="toggle"><input type="checkbox" v-model="enabled" :disabled="busy || (!data.telegram && !report.schedule.enabled)">每日自动发送</label>
        <label class="timing">发送时间（UTC）
          <span class="search"><input v-model="time" type="time" required :disabled="busy"></span>
        </label>
        <button class="primary" :disabled="busy || !dirty || stale || (enabled && !data.telegram)">保存日报设置</button>
      </form>
      <div v-if="stale" class="alert" role="alert">
        日报设置已变化。
        <button class="link" :disabled="busy" @click="load(report.schedule); failure = ''">放弃修改并重新载入</button>
      </div>
      <p v-if="data.telegram && report.next_at">下次计划 {{ utc(report.next_at) }} UTC</p>
      <p v-if="report.schedule.last_day !== null && report.schedule.last_status">
        上次自动投递 · {{ utc(report.schedule.last_day).slice(0,10) }} 日报 · {{ labels[report.schedule.last_status] }}
      </p>
      <details>
        <summary>预览 {{ utc(report.day).slice(0,10) }} 日报</summary>
        <pre>{{ report.text }}</pre>
        <button class="secondary" :disabled="busy || !data.telegram" @click="confirm = report">手动发送</button>
      </details>
      <p v-if="notice" role="status" class="success">{{ notice }}</p>
      <p v-if="failure" role="alert" class="alert">{{ failure }}</p>
    </template>
  </section>
  <Modal v-if="confirm" title="发送运行报告" :locked="busy" @close="confirm = undefined">
    <p>将向已配置的 Telegram 会话发送以下日报。手动发送不会取消定时投递。</p>
    <pre>{{ confirm.text }}</pre>
    <footer>
      <button class="secondary" :disabled="busy" @click="confirm = undefined">取消</button>
      <button class="primary" :disabled="busy" @click="submit(true)">{{ busy ? '正在提交…' : '确认发送' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
.daily { margin-block:var(--gap) }
.daily header, form, label { display:flex; align-items:center; gap:12px; flex-wrap:wrap }
form { margin-block:16px; gap:18px }
form button { margin-inline-start:auto }
.toggle input { width:18px; height:18px; accent-color:var(--accent); margin:0 }
.timing .search { width:132px }
.timing input { min-width:0 }
details { margin-top:14px; padding-top:12px; border-top:1px solid var(--line) }
summary { color:var(--accent); cursor:pointer; padding-block:8px }
pre { white-space:pre-wrap; overflow-wrap:anywhere; font:inherit; line-height:1.9; border-radius:10px; padding:12px; background:var(--surface) }
@media(max-width:560px) {
  form { display:grid; gap:12px }
  form button { width:100% }
  .timing { justify-content:space-between; gap:6px }
}
</style>
