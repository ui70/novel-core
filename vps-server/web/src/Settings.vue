<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import SettingsDiff from './SettingsDiff.vue'
import SettingsVersions from './SettingsVersions.vue'
import DailyReport from './DailyReport.vue'
import EgressProxy from './EgressProxy.vue'
import { fields, stabilityFields, cacheFields, alertFields, quietFields, clock } from './settingsFields'
import { AdminError, message, useApi, type Dashboard, type Settings } from './dashboard'
import Modal from './Modal.vue'

const { data } = defineProps<{data: Dashboard}>()
const api = useApi()
const form = ref(structuredClone(data.settings))
const initial = ref(JSON.stringify(data.settings))
const expected = ref(data.settings_version)
const stale = computed(() => expected.value !== data.settings_version || initial.value !== JSON.stringify(data.settings))
const dirty = computed(() => initial.value !== JSON.stringify(form.value))
const busy = ref(false)
const error = ref('')
const notice = ref('')
const review = ref<'reset'|'save'>()
const proposed = computed(() => review.value === 'reset' ? data.defaults : form.value)
const revision = ref(0)
const testing = ref(false)
const sending = ref(false)
const result = ref('')
const testError = ref('')

function updateTime(key: 'quiet_start' | 'quiet_end', event: Event) {
  const input = event.target as HTMLInputElement
  if (input.value && input.validity.valid) form.value.alerts[key] = input.valueAsNumber / 60000
}

async function test() {
  if (!data.telegram || sending.value) return
  sending.value = true
  testError.value = ''
  result.value = ''
  try {
    await api.request('alerts/test', {})
    result.value = '测试通知已提交，请在日志中心的通知记录中查看投递结果。'
  } catch (e) { testError.value = message(e) }
  finally {
    sending.value = false
    testing.value = false
  }
}

function load(values: Settings) {
  expected.value = data.settings_version
  initial.value = JSON.stringify(values)
  form.value = structuredClone(values)
  notice.value = ''
  error.value = ''
}
watch(() => data.settings, values => {
  if (!dirty.value && !review.value && stale.value) load(values)
})
watch(form, () => notice.value = '', {deep: true, flush: 'sync'})

async function save() {
  if (busy.value || stale.value) return
  const reset = review.value === 'reset'
  const values = JSON.parse(JSON.stringify(proposed.value)) as Settings
  busy.value = true
  error.value = ''
  try {
    await api.request('settings', { expected: expected.value, settings: values })
    await api.refresh()
    load(values)
    revision.value++
    notice.value = reset ? '已恢复启动配置' : '已保存配置'
    review.value = undefined
  } catch (e) {
    error.value = message(e)
    if (e instanceof AdminError && e.status === 409) await api.refresh()
  }
  finally { busy.value = false }
}
</script>

<template>
  <form class="settings" @submit.prevent="review = 'save'">
    <section class="panel">
      <header><h2>运行配置</h2><small>保存后即时生效</small></header>
      <div class="fields">
        <label v-for="[key, label, unit, max] in fields" :key="key">
          {{ label }}<div class="search"><input v-model.number="form[key]" :aria-label="label" type="number" min="1" :max="max" required><small>{{ unit }}</small></div>
        </label>
        <label>日志等级
          <select v-model="form.log_level">
            <option v-for="level in ['error', 'warn', 'info', 'debug', 'trace']" :key="level">{{ level }}</option>
          </select>
        </label>
      </div>
      <p>单独设置限流的实例继续使用各自的规则。调低加载上限会淘汰较久未访问的实例。</p>
    </section>
    <section class="panel">
      <header><h2>请求保护</h2><a href="#operations" class="link">查看队列和排空</a></header>
      <div class="fields">
        <label v-for="[key, label, unit, min, max] in stabilityFields" :key="key">
          {{ label }}<div class="search"><input v-model.number="form.stability[key]" :aria-label="label" type="number" :min="min" :max="max" required><small>{{ unit }}</small></div>
        </label>
      </div>
      <p>并发填 0 不限数量，排队容量填 0 时超出并发立即拒绝。媒体传输也占用并发。缩减队列会拒绝队尾超出部分。</p>
      <p>同类上游在 60 秒内连续发生网络错误、超时或 5xx 时熔断。冷却后仅放行一次探测，失败数填 0 关闭熔断。</p>
      <p>CPU 或内存连续 3 次达到阈值时暂停接收新业务。每 5 秒采样，所有启用指标连续 3 次回落到阈值以下至少 5 个百分点时恢复。填 0 关闭对应保护。</p>
    </section>
    <section class="panel">
      <header><h2>缓存策略</h2><small>1 GiB = 1,024 MiB</small></header>
      <div class="fields">
        <label v-for="[key, label, unit, min, max] in cacheFields" :key="key">
          {{ label }}<div class="search"><input v-model.number="form.cache[key]" :aria-label="label" type="number" :min="min" :max="max" required><small>{{ unit }}</small></div>
        </label>
      </div>
      <p>单实例上限至少为 1 MiB。其余三项填 0 可关闭。降低容量或缩短闲置期限可能自动删除媒体缓存。</p>
      <label class="pressure">
        <input type="checkbox" v-model="form.cache.pressure_cleanup">
        磁盘空间不足时自动清理
      </label>
      <p>低于可用空间预警值时，额外清理已闲置至少 24 小时的媒体缓存，达到预警值后停止。预警值为 0 时不触发。</p>
    </section>
    <section class="panel">
      <header>
        <h2>告警规则</h2>
        <span class="badge" :class="{idle: !data.telegram}">{{ data.telegram ? 'Telegram 已启用' : '仅面板提示' }}</span>
      </header>
      <div class="fields">
        <label v-for="[key, label, unit, min, max] in alertFields" :key="key">
          {{ label }}<div class="search"><input v-model.number="form.alerts[key]" :aria-label="label" type="number" :min="min" :max="max" required><small>{{ unit }}</small></div>
        </label>
      </div>
      <p>达到阈值时告警，填 0 可关闭对应项。服务错误只统计 5xx 响应，排除主动停用和本机请求保护。磁盘阈值沿用缓存策略中的可用空间预警。冷却时间控制重复通知的间隔。</p>
      <div class="fields">
        <label v-for="[key, label] in quietFields" :key="key">
          {{ label }}<div class="search"><input type="time" :aria-label="label" :value="clock(form.alerts[key])" @input="updateTime(key, $event)" required></div>
        </label>
      </div>
      <p>通知静默时段采用 UTC。结束时间早于开始时间时跨午夜，两个时间相同则关闭静默。面板仍会显示告警。</p>
      <button type="button" class="secondary" :disabled="!data.telegram || sending" @click="testing = true">发送测试通知</button>
      <p v-if="!data.telegram">请先在服务器配置 Telegram 通知。</p>
      <p v-if="result" role="status" class="success">{{ result }}</p>
      <p v-if="testError" role="alert" class="alert">{{ testError }}</p>
      <div v-if="stale" class="alert" role="alert">服务器配置已变化。请放弃本地修改并重新编辑。</div>
      <div v-else-if="notice" role="status" class="success">{{ notice }}</div>
      <div v-if="error && !review" class="alert" role="alert">{{ error }}</div>
      <footer :class="{pending:dirty || stale}">
        <button type="button" class="link" :disabled="busy || stale" @click="review = 'reset'">恢复默认</button>
        <button type="button" class="secondary" :disabled="(!dirty && !stale) || busy" @click="load(data.settings)">放弃修改</button>
        <button class="primary" :disabled="busy || !dirty || stale">保存配置</button>
      </footer>
    </section>
    <section class="panel">
      <header><h2>环境配置</h2><small>只读</small></header>
      <dl>
        <div><dt>设备写操作</dt><dd>{{ data.config.allow_device_writes ? '允许' : '禁止' }}</dd></div>
        <div><dt>账号接口</dt><dd>{{ data.config.allow_account_routes ? '允许' : '禁止' }}</dd></div>
        <div><dt>Telegram 告警</dt><dd>{{ data.telegram ? '已启用' : '未启用' }}</dd></div>
      </dl>
    </section>
  </form>
  <EgressProxy />
  <DailyReport :data="data" />
  <SettingsVersions :data="data" :dirty="dirty" :revision="revision" />
  <Modal v-if="testing" title="发送测试通知" :locked="sending" @close="testing = false">
    <p>将向服务器配置的 Telegram 会话提交一条真实测试通知。静默时段内也会发送。</p>
    <footer>
      <button class="secondary" :disabled="sending" @click="testing = false">取消</button>
      <button class="primary" :disabled="sending" @click="test">{{ sending ? '正在提交…' : '确认发送' }}</button>
    </footer>
  </Modal>
  <Modal v-if="review" :title="review === 'reset' ? '恢复默认配置' : '确认配置变更'" :locked="busy" @close="review = undefined">
    <p v-if="review === 'reset'">将恢复为本次启动时的环境配置，放弃未保存的修改。</p>
    <SettingsDiff :current="data.settings" :target="proposed" />
    <div v-if="stale || error" class="alert" role="alert">{{ stale ? '配置已变化，请取消并重新编辑' : error }}</div>
    <footer>
      <button class="secondary" :disabled="busy" @click="review = undefined">取消</button>
      <button class="primary" :disabled="busy || stale" @click="save">{{ review === 'reset' ? '确认恢复' : '确认保存' }}</button>
    </footer>
  </Modal>
</template>

<style scoped>
.settings { display:grid; gap:var(--gap) }
.pressure { display:flex; align-items:center; gap:8px; cursor:pointer }
.pressure input { width:17px; height:17px; margin:0; accent-color:var(--accent) }
.pressure input:focus-visible { outline:2px solid var(--accent); outline-offset:2px }
footer .link { margin-right:auto }
@media(max-width:740px) {
  .settings .fields { display:block }
  .fields .search:focus-within,.fields select:focus-visible { background:var(--panel) }
  .fields label { display:grid; grid-template-columns:minmax(0,1fr) minmax(116px,45%); gap:12px; align-items:center;
    padding-block:8px; border-top:1px solid var(--line); font-size:.96rem }
  .fields label:first-child { border:none }
  .fields .search,.fields select { background:var(--surface); border-color:transparent; padding-inline:8px; gap:4px }
  .fields input,.fields select { text-align:right }
  .fields input[type=time] { min-width:0; text-align:center }
  .settings footer { gap:8px }
  .pending { position:fixed; z-index:4; bottom:calc(64px + env(safe-area-inset-bottom));
    left:env(safe-area-inset-left); right:env(safe-area-inset-right); margin:0; background:var(--panel);
    padding:8px var(--edge); border-top:1px solid var(--line) }
  .pending .link { margin-right:auto; min-height:41px }
  .settings:has(.pending) { padding-bottom:68px }
  .settings:has(.pending) :is(input,select,button) { scroll-margin-bottom:95px }
  .pending button { font-size:clamp(13px, .93rem, 3.95vw) }
}
@media(max-width:355px) {
  .pending button { font-size:13px; padding-inline:7px }
}
</style>
