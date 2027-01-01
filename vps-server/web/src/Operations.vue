<script setup lang="ts">
import { computed, ref } from 'vue'
import { ArrowUpRight, Download, RefreshCw, Stethoscope } from '@lucide/vue'
import Reliability from './Reliability.vue'
import Tabs from './Tabs.vue'
import Jobs from './Jobs.vue'
import Restarts from './Restarts.vue'
import Backups from './Backups.vue'
import { dateTime, downloadJson, message, useApi, type Dashboard } from './dashboard'

interface Diagnostics {
  time: number
  checks: {name: string; status: 'ok'|'warn'|'error'; detail: string}[]
}
interface Update {
  time: number
  current: string
  latest: string | null
  newer: boolean
  notes: string
  url: string | null
  published_at: string | null
}

const { data } = defineProps<{data: Dashboard; mobile:boolean}>()
const view = ref('状态')
const api = useApi()
const diagnostics = ref<Diagnostics>()
const diagnosing = ref<'run'|'report'>()
const diagnosticError = ref('')
const status = {ok:'正常', warn:'注意', error:'异常'}
const update = ref<Update>()
const checking = ref(false)
const updateError = ref('')
const releaseLink = computed(() => {
  const url = update.value?.url
  if (!url) return
  let link: URL
  try { link = new URL(url) } catch { return }
  if (link.origin === 'https://github.com' && !link.username && !link.password) return link.href
})

async function diagnose(action:'run'|'report') {
  diagnosticError.value = ''
  diagnosing.value = action
  try {
    const payload = await api.request<Diagnostics>(action === 'run' ? 'diagnostics' : 'diagnostics/report', {})
    diagnostics.value = {time:payload.time, checks:payload.checks}
    if (action === 'report') downloadJson(payload, 'novel-core-diagnostics-' + payload.time + '.json')
  } catch (e) { diagnosticError.value = message(e) }
  finally { diagnosing.value = undefined }
}

async function checkForUpdates() {
  checking.value = true
  updateError.value = ''
  try { update.value = await api.request('updates', {}) }
  catch (e) { updateError.value = message(e) }
  finally { checking.value = false }
}
</script>

<template>
  <Tabs v-if="mobile" v-model="view" label="运维视图" :options="['状态','备份','任务','重启']" />
  <div v-show="!mobile || view === '状态'" class="operation-group">
    <Reliability :data="data" :mobile="mobile" />
    <section class="panel">
      <header>
        <h2>服务诊断</h2>
        <div class="tools">
          <button class="secondary" :disabled="!!diagnosing" @click="diagnose('report')">
            <Download />{{ diagnosing === 'report' ? '正在生成…' : '导出诊断报告' }}
          </button>
          <button class="primary" :disabled="!!diagnosing" @click="diagnose('run')">
            <Stethoscope />{{ diagnosing === 'run' ? '诊断中…' : '运行诊断' }}
          </button>
        </div>
      </header>
      <div v-if="diagnosticError" role="alert" class="alert">{{ diagnosticError }}</div>
      <template v-if="diagnostics">
        <small>上次诊断 {{ dateTime(diagnostics.time) }}</small>
        <ul class="checks">
          <li v-for="check in diagnostics.checks" :key="check.name">
            <div>
              <b>{{ check.name }}</b>
              <span class="badge" :class="{warn:check.status === 'warn', failed:check.status === 'error'}">{{ status[check.status] }}</span>
            </div>
            <p>{{ check.detail }}</p>
          </li>
        </ul>
      </template>
      <p v-else>检查服务、存储、缓存、备份和上游状态。导出时会重新检查并下载脱敏的 JSON 报告。</p>
    </section>
  </div>
  <div v-show="!mobile || view === '任务'" class="operation-group">
    <Jobs :now="data.now" :limits="data.settings.cache" />
  </div>
  <div v-show="!mobile || view === '备份'" class="operation-group">
    <Backups :now="data.now" :settings="data.settings" />
  </div>
  <div v-show="!mobile || view === '重启'" class="operation-group">
    <Restarts :now="data.now" />
  </div>
  <div v-show="!mobile || view === '状态'" class="operation-group">
    <section class="panel">
      <header>
        <h2>版本更新</h2>
        <button v-if="data.updates_enabled" class="secondary" :disabled="checking" @click="checkForUpdates">
          <RefreshCw :class="{spin:checking}" />{{ checking ? '正在检查…' : '检查更新' }}
        </button>
        <span v-else class="badge idle">未配置</span>
      </header>
      <p v-if="!data.updates_enabled">在服务器的 <code>server.env</code> 设置 <code>NOVEL_CORE_REPO</code> 后重启服务。私有仓库还需要配置 <code>NOVEL_CORE_UPDATE_TOKEN</code>。</p>
      <p v-else>手动检查 GitHub 发布记录。检查只读取版本信息，不会下载或安装更新。</p>
      <div v-if="updateError" class="alert" role="alert">{{ updateError }}</div>
      <dl>
        <div><dt>当前版本</dt><dd>{{ update?.current || data.version }}</dd></div>
        <template v-if="update">
          <div><dt>最近检查</dt><dd>{{ dateTime(update.time) }}</dd></div>
          <div><dt>最新版本</dt><dd>{{ update.latest || '未找到可用版本' }}
            <span v-if="update.newer" class="badge">有新版本</span>
          </dd></div>
          <div v-if="update.published_at"><dt>发布时间</dt><dd>{{ new Date(update.published_at).toLocaleString('zh-CN') }}</dd></div>
        </template>
      </dl>
      <template v-if="update?.latest">
        <header>
          <h2>更新日志</h2>
          <a v-if="releaseLink" class="link" :href="releaseLink" rel="noreferrer noopener" target="_blank">查看发布页 <ArrowUpRight /></a>
        </header>
        <div class="notes">{{ update.notes || '此版本没有附带更新说明。' }}</div>
      </template>
    </section>
  </div>
</template>

<style scoped>
.operation-group { display:contents }
.checks { list-style:none; padding:0; margin:14px 0 0; display:grid; grid-template-columns:repeat(auto-fit,minmax(min(260px,100%),1fr)); gap:12px }
.checks li, .notes { border:1px solid var(--line); border-radius:10px; padding:12px; background:var(--surface) }
.checks li div { display:flex; justify-content:space-between; align-items:center; gap:8px }
.checks p { margin:8px 0 0; font-size:13px }
.failed { color:var(--red) }
.notes { white-space:pre-wrap; max-height:25em; overflow:auto }
.alert,.success { margin-bottom:14px }
dd .badge { margin-left:6px }
</style>
