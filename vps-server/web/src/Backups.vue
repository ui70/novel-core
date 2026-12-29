<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { Archive, CloudDownload, CloudUpload, Download, RefreshCw, Upload } from '@lucide/vue'
import { bytes, dateTime, message, useApi, useResource, type Settings } from './dashboard'
import Tabs from './Tabs.vue'
import Modal from './Modal.vue'
import Pager from './Pager.vue'
import Restore from './Restore.vue'
import Migration from './Migration.vue'
import Retention, { type RetentionPolicy } from './Retention.vue'

interface Snapshot { name:string; time:number; bytes?:number; has_config?:boolean }
interface Backups {
  running:boolean
  last_error:string|null
  items:Snapshot[]
  transfer:{
    provider:'s3'|'r2'|'webdav'|null
    configured_error:boolean
    running:boolean
    last:{time:number;ok:boolean;message:string}|null
    policy:RetentionPolicy
  }
}

const { now, settings } = defineProps<{now:number; settings:Settings}>()
const api = useApi()
const { data: backups, error, reload } = useResource<Backups>(() => 'backups', () => now)
const transfer = computed(() => backups.value?.transfer)
const providers = {s3:'S3',r2:'Cloudflare R2',webdav:'WebDAV'}
const provider = computed(() => transfer.value?.provider && !transfer.value.configured_error ? providers[transfer.value.provider] : '')
const tabs = ['本地备份','异地备份','数据迁移','保留策略']
const tab = ref(tabs[0])
const local = computed(() => tab.value === '本地备份')
const remote = computed(() => tab.value === '异地备份')
const listing = shallowRef<Snapshot[]>()
const rows = computed(() => (local.value ? backups.value?.items : listing.value) ?? [])
const page = ref(1)
const size = 7
const target = ref('')
const migration = ref<'import'|'export'>()
const confirm = ref<{name:string;upload:boolean}>()
const pending = ref<'local'|'list'|'transfer'>()
const localBusy = computed(() => pending.value === 'local' || !!backups.value?.running)
const busy = computed(() => localBusy.value || !!pending.value || !!transfer.value?.running)
const notice = ref('')
const failure = ref('')
watch(tab, () => {
  page.value = 1
  clearMessages()
})
watch(provider, () => listing.value = undefined)

function clearMessages() {
  notice.value = ''
  failure.value = ''
}

async function backup() {
  if (localBusy.value || pending.value) return
  pending.value = 'local'
  clearMessages()
  try {
    await api.request('backups', {})
    page.value = 1
    notice.value = '手动备份已完成'
  } catch (e) { failure.value = message(e) }
  finally {
    pending.value = undefined
    reload()
  }
}

async function refreshRemote() {
  if (busy.value || !provider.value) return
  pending.value = 'list'
  clearMessages()
  listing.value = undefined
  try {
    const result = await api.request<{items:Snapshot[]}>('backups/remote/list', {})
    listing.value = result.items.sort((a,b) => b.time - a.time)
    page.value = 1
  } catch (e) { failure.value = message(e) }
  finally { pending.value = undefined }
}

async function transferSnapshot() {
  if (!confirm.value || busy.value || !provider.value) return
  const {name, upload} = confirm.value
  clearMessages()
  pending.value = 'transfer'
  try {
    if (upload) {
      await api.request('backups/remote/upload', {name})
      listing.value = undefined
      notice.value = '上传完成，可到「异地备份」刷新远端列表。'
    } else {
      const result = await api.request<{name:string}>('backups/remote/download', {name})
      imported(result.name)
    }
    confirm.value = undefined
  } catch (e) { failure.value = message(e) }
  finally {
    pending.value = undefined
    reload()
  }
}

function imported(name:string) {
  migration.value = undefined
  target.value = name
  notice.value = '已新增本地快照，当前数据尚未恢复。'
  reload()
}

function policySaved(policy:RetentionPolicy) {
  if (backups.value) {
    backups.value = {...backups.value, transfer:{...backups.value.transfer, policy}}
  }
  reload()
}

function restored(backup:string) {
  target.value = ''
  notice.value = '恢复完成。恢复前自动备份为 ' + backup
  reload()
}
</script>

<template>
  <section class="panel">
    <header>
      <h2>备份与迁移</h2>
      <button v-if="local" class="secondary" :disabled="!backups || localBusy || !!pending" @click="backup">
        <Archive />{{ pending === 'local' ? '备份中…' : '立即备份' }}
      </button>
      <button v-if="remote && provider" class="secondary" :disabled="busy" @click="refreshRemote">
        <RefreshCw :class="{spin:pending === 'list'}" />{{ pending === 'list' ? '正在读取…' : '刷新远端' }}
      </button>
    </header>
    <Tabs v-model="tab" label="备份管理"
      :compact="{'本地备份':'本地','异地备份':'异地','数据迁移':'迁移','保留策略':'保留'}" :options="tabs" />
    <p v-if="error" class="alert" role="alert">{{ error }}</p>
    <p v-else-if="!backups">正在读取备份记录…</p>
    <p v-if="failure && !confirm" class="alert" role="alert">{{ failure }}</p>
    <p v-if="notice" class="success" role="status">{{ notice }}</p>
    <template v-if="backups && transfer">
      <p v-if="busy && !pending" role="status">正在处理快照，请稍候。</p>
      <template v-if="local">
        <p>按 UTC 日期每日自动备份。保留最近 {{ transfer.policy.recent }} 份本机创建的快照及周期策略选中的快照。下载和导入的快照另保留最近 2 份。</p>
        <p v-if="backups.last_error" class="alert" role="alert">{{ backups.last_error }}</p>
        <small v-if="!rows.length">暂无本地备份</small>
      </template>
      <template v-else-if="remote">
        <p v-if="transfer.configured_error" class="alert" role="alert">异地存储配置有误。请检查服务器环境配置并重启服务。</p>
        <p v-else-if="!provider">尚未配置异地存储。请参照 <code>deploy/vps/server.env.example</code> 设置存储类型、凭据和加密口令后重启服务。支持 S3、Cloudflare R2 和 WebDAV。</p>
        <template v-else>
          <div class="status">
            <span class="badge">{{ provider }}</span>
            <span class="badge" :class="{idle:!transfer.policy.auto_upload}">自动上传{{ transfer.policy.auto_upload ? '已开启' : '已关闭' }}</span>
            <span class="badge" :class="transfer.policy.remote_prune ? 'warn' : 'idle'">远端清理{{ transfer.policy.remote_prune ? '已开启' : '已关闭' }}</span>
          </div>
          <p>可从「本地备份」选择快照上传，或在「保留策略」开启自动上传。点击「刷新远端」列出已加密的异地快照。</p>
          <p v-if="transfer.last" :class="{alert:!transfer.last.ok}">最近传输 · {{ dateTime(transfer.last.time) }} · {{ transfer.last.message }}</p>
          <small v-if="listing && !rows.length">远端暂无备份</small>
        </template>
      </template>
      <template v-else-if="tab === '数据迁移'">
        <p>从源服务器选择本地快照，下载加密的 <code>.ncb</code> 迁移包。在目标服务器导入后核对差异，再确认恢复。无需配置异地存储。</p>
        <p>包含运行设置、实例及策略、小时统计和出站流量。核心配置、管理员凭据、审计与运维历史、设备池和媒体文件不会迁移。</p>
        <div class="actions">
          <button class="secondary" :disabled="busy || !backups.items.length" @click="clearMessages(); migration = 'export'"><Download />导出迁移包</button>
          <button class="primary" :disabled="busy" @click="clearMessages(); migration = 'import'"><Upload />导入迁移包</button>
        </div>
        <p v-if="!backups.items.length">没有可导出的快照，请先在「本地备份」创建备份。</p>
      </template>
      <div v-show="tab === '保留策略'">
        <Retention :policy="transfer.policy" :configured="!!provider" :busy="busy" @saved="policySaved" @reload="reload" />
      </div>
      <template v-if="(local || remote) && rows.length">
        <article v-for="item in rows.slice((page-1)*size,page*size)" :key="item.name">
          <div>
            <div class="meta">
              <b>{{ dateTime(item.time) }}</b>
              <small v-if="local">{{ item.name.includes('-imported-') ? '导入' : item.name.includes('-auto-') ? '自动' : '手动' }} · {{ bytes(item.bytes ?? null) }}{{ item.has_config ? ' · 含核心配置摘要' : '' }}</small>
            </div>
            <code>{{ item.name }}</code>
          </div>
          <div class="actions">
            <template v-if="local">
              <button v-if="provider" class="secondary" :disabled="busy" @click="clearMessages(); confirm = {name:item.name, upload:true}"><CloudUpload />上传</button>
              <button class="secondary" :disabled="localBusy" @click="clearMessages(); target = item.name">预检</button>
            </template>
            <button v-else class="secondary" :disabled="busy || !provider" @click="clearMessages(); confirm = {name:item.name, upload:false}"><CloudDownload />下载并预检</button>
          </div>
        </article>
        <Pager v-model="page" :pages="Math.ceil(rows.length / size)" />
      </template>
      <Migration v-if="migration" :mode="migration" :items="backups.items" @close="migration = undefined" @imported="imported" @exported="migration = undefined; notice = '已开始下载迁移包，请妥善保管文件和口令。'" />
      <Modal v-if="confirm" :title="confirm.upload ? '上传异地备份' : '下载异地备份'" :locked="!!pending" @close="confirm = undefined; clearMessages()">
        <code>{{ confirm.name }}</code>
        <template v-if="confirm.upload">
          <p>将运行设置、实例策略、统计和流量加密上传至 {{ provider }}。请妥善保存服务器配置的加密口令。</p>
          <p v-if="transfer.policy.remote_prune" class="alert">上传验证成功后，仅清理本机确认上传的同类远端快照。{{ confirm.name.includes('-imported-') ? '导入快照单独保留最近 2 份。' : '原生快照按保留策略轮转。' }}删除后无法撤销。</p>
        </template>
        <p v-else>下载并校验后新增本地快照，随后打开预检。下载和导入的快照共保留最近 2 份，更早的会被删除。只有确认恢复才会覆盖当前数据。</p>
        <p v-if="failure" role="alert" class="alert">{{ failure }}</p>
        <footer>
          <button class="secondary" :disabled="!!pending" @click="confirm = undefined; clearMessages()">取消</button>
          <button class="primary" :disabled="busy || !provider" @click="transferSnapshot">{{ pending ? '传输中…' : confirm.upload ? '确认上传' : '确认下载' }}</button>
        </footer>
      </Modal>
      <Restore v-if="target" :name="target" :current="settings" @close="target = ''" @restored="restored" />
    </template>
  </section>
</template>

<style scoped>
article, .actions, .status, .meta { display:flex; align-items:center; gap:8px 12px; flex-wrap:wrap }
.status { margin-top:16px }
article { border-top:1px solid var(--line); padding:14px 0; gap:12px }
article:last-child { padding-bottom:0 }
article > div:first-child { flex:1 1 350px; min-width:0 }
article code { display:block; color:var(--muted); word-break:break-all; margin-top:4px }
@media(max-width:500px) {
  .actions > button { flex:1 }
  .actions { width:100% }
}
</style>
