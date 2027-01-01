<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue'
import {
  Activity, ArrowRight, ChartNoAxesCombined, CircleGauge, Clock3, Database, HardDrive,
  Layers, LayoutDashboard, LoaderCircle, LockKeyhole, LogOut, Moon, Pause, Play, RefreshCw,
  Server, Settings2, Sun, Timer, Users, Monitor, ScrollText, Smartphone, Wrench, ShieldCheck,
} from '@lucide/vue'
import { bytes, duration, fmt, time, useDashboard } from './dashboard'
import MobileNav from './MobileNav.vue'
import MobileStatus from './MobileStatus.vue'
import Cache from './Cache.vue'
import RequestStats from './RequestStats.vue'
import Instances from './Instances.vue'
import OverviewCards from './OverviewCards.vue'
import Notifications from './Notifications.vue'
import QuickSearch from './QuickSearch.vue'
import Trend from './Trend.vue'
import Devices from './Devices.vue'
import Logs from './Logs.vue'
import Settings from './Settings.vue'
import System from './System.vue'
import Operations from './Operations.vue'
import Security from './Security.vue'
import MonitorPage from './Monitor.vue'

const nav = [
  { id: 'overview', group: '概览', name: '运行概览', icon: LayoutDashboard, keywords: '首页 卡片 趋势 安装面板' },
  { id: 'monitor', group: '概览', name: '监控看板', icon: Activity, keywords: '请求 流量 延迟 上游 资源 可用率 趋势' },
  { id: 'instances', group: '资源管理', name: '实例管理', icon: Layers, keywords: '访问策略 限流 封禁 备注' },
  { id: 'devices', group: '资源管理', name: '设备池', icon: Smartphone, keywords: '设备池监控 设备状态 健康 容量 补充 趋势 事件日志 诊断' },
  { id: 'requests', group: '监控与运维', name: '请求统计', icon: ChartNoAxesCombined, keywords: '历史对比 接口性能 上游调用 熔断器 错误分析 流量 资源排行' },
  { id: 'cache', group: '资源管理', name: '缓存管理', icon: HardDrive, keywords: '媒体 清理 磁盘空间' },
  { id: 'system', group: '监控与运维', name: '系统监控', icon: Monitor, keywords: 'CPU 内存 磁盘 网络' },
  { id: 'logs', group: '监控与运维', name: '日志中心', icon: ScrollText, keywords: '请求日志 异常日志 告警历史 通知记录 操作审计' },
  { id: 'operations', group: '监控与运维', name: '运维中心', icon: Wrench, keywords: '服务可用率 排空 过载 诊断 备份 恢复 迁移 自动化任务 重启记录' },
  { id: 'security', group: '系统设置', name: '管理员安全', icon: ShieldCheck, keywords: '密码 两步验证 会话 登录保护 IP 封禁 解封' },
  { id: 'settings', group: '系统设置', name: '服务设置', icon: Settings2, keywords: '停用服务 限流 并发 排队 超时 告警 配置版本 Telegram 日报 每日运行报告 出口 IP 代理 HTTP HTTPS SOCKS5 SOCKS5h' },
]
const sections = [...new Set(nav.map(page => page.group))].map(name => ({
  name, pages:nav.filter(page => page.group === name),
}))
const narrow = window.matchMedia('(max-width:980px)')
const mobile = ref(narrow.matches)
function resize() { mobile.value = narrow.matches }
narrow.addEventListener('change', resize)
onUnmounted(() => narrow.removeEventListener('change', resize))

const route = ref(location.hash.slice(1))
const current = computed(() => nav.find(n => n.id === route.value) ?? nav[0])
window.addEventListener('hashchange', () => {
  route.value = location.hash.slice(1)
  window.scrollTo(0, 0)
})

function initialDarkMode() {
  try {
    const theme = localStorage.getItem('theme')
    if (theme === 'dark' || theme === 'light') return theme === 'dark'
  } catch { /* The browser may block local storage. */ }
  return matchMedia('(prefers-color-scheme: dark)').matches
}
const dark = ref(initialDarkMode())
watch(dark, value => {
  document.documentElement.classList.toggle('dark', value)
  try { localStorage.setItem('theme', value ? 'dark' : 'light') }
  catch { /* Keep the selected theme for this page. */ }
}, {immediate: true})

const {dashboard: data, starting, refresh, refreshing, busy, submit, error, loginNotice} = useDashboard()
const password = ref('')
const code = ref('')
const confirmDialog = ref<HTMLDialogElement>()
const targetDisabled = ref(false)
const active = computed(() => data.value?.instances.filter(i => data.value!.now - i.last_seen < 300).length ?? 0)
const devices = computed(() => data.value?.instances.reduce((n, i) => n + i.devices, 0) ?? 0)
const metrics = computed(() => data.value!.metrics)

const status = computed(() => {
  if (error.value) return '状态待确认'
  if (data.value?.disabled) return '服务已停用'
  if (data.value?.admission.draining) return data.value.admission.active ? '服务排空中' : '服务已排空'
  if (data.value?.admission.overloaded) return '服务过载'
  return '服务运行中'
})

function login() {
  submit('login', {password: password.value, code: code.value || undefined})
  password.value = ''
  code.value = ''
}

function confirmToggle() {
  targetDisabled.value = !data.value!.disabled
  confirmDialog.value?.showModal()
}
</script>

<template>
  <div v-if="starting" class="center"><LoaderCircle class="spin" /> 正在连接服务</div>
  <div v-else :class="data ? 'shell' : 'center'">
    <MobileNav v-if="data && mobile" :pages="nav" :current="current.id" :dark="dark" :busy="busy" :version="data.version"
      @theme="dark = !dark" @logout="submit('logout')" />
    <aside v-else-if="data">
      <div class="brand"><span class="logo"></span>Novel Core</div>
      <nav aria-label="主导航">
        <div v-for="section in sections" :key="section.name" class="nav-group">
          <span>{{ section.name }}</span>
          <a v-for="n in section.pages" :key="n.id" :href="'#' + n.id" :aria-current="current.id === n.id ? 'page' : undefined">
            <component :is="n.icon" />{{ n.name }}
          </a>
        </div>
      </nav>
      <div class="server"><Server /><div>novel-core-server<small>版本 {{ data.version }}</small></div></div>
    </aside>
    <button v-if="!data" class="icon theme" aria-label="切换明暗主题" @click="dark = !dark">
      <component :is="dark ? Sun : Moon" />
    </button>
    <form v-if="!data" class="panel login" method="post" @submit.prevent="login">
      <div class="brand"><span class="logo"></span>Novel Core</div>
      <h1>登录管理面板</h1>
      <p v-if="loginNotice" role="status" class="success">{{ loginNotice }}</p>
      <label for="password">管理员密码</label>
      <div class="search">
        <LockKeyhole :size="18" />
        <input id="password" v-model="password" autocomplete="current-password" type="password" placeholder="请输入密码" :disabled="busy" required />
      </div>
      <label for="login-code">动态验证码 <small>启用两步验证后填写</small></label>
      <div class="search">
        <ShieldCheck :size="18" />
        <input id="login-code" v-model="code" autocomplete="one-time-code" inputmode="numeric" pattern="[0-9]{6}" maxlength="6" placeholder="6 位验证码" :disabled="busy" />
      </div>
      <p v-if="error" role="alert" class="alert">{{ error }}</p>
      <button class="primary" :disabled="busy">{{ busy ? '正在登录…' : '登录' }} <ArrowRight /></button>
    </form>

    <main v-else>
      <div class="topbar">
        <div v-if="mobile && current.id === 'overview'" class="brand"><span class="logo"></span>Novel Core</div>
        <div v-else-if="mobile" class="page-name">
          <h1>{{ current.name }}</h1>
          <span role="status" :class="{warn:status !== '服务运行中'}">{{ status }}</span>
        </div>
        <span v-else class="badge" role="status" :class="{warn: status !== '服务运行中'}">{{ status }}</span>
        <small v-if="!mobile" class="sync">更新于 {{ time(data.now) }}</small>
        <QuickSearch :data="data" :pages="nav" />
        <Notifications :data="data" />
        <button class="icon" title="立即刷新" aria-label="立即刷新" :disabled="refreshing || busy" @click="refresh">
          <RefreshCw :class="{spin: refreshing}" />
        </button>
        <button v-if="!mobile" class="icon" title="切换明暗主题" aria-label="切换明暗主题" @click="dark = !dark">
          <component :is="dark ? Sun : Moon" />
        </button>
        <button v-if="!mobile" class="icon" aria-label="退出登录" title="退出登录" :disabled="busy" @click="submit('logout')"><LogOut /></button>
      </div>
      <div class="content">
        <h1 v-if="!mobile && current.id !== 'overview'">{{ current.name }}</h1>
        <div v-if="error" role="alert" class="alert">{{ error }}</div>
        <div v-if="data.warnings.length" class="alert" role="alert">
          <div v-for="warning in data.warnings" :key="warning">{{ warning }}</div>
          <a href="#settings" class="link">查看告警规则</a>
        </div>
        <template v-if="current.id === 'overview'">
          <MobileStatus v-if="mobile" :data="data" :status="status" />
          <OverviewCards :data="data" :active="active" :mobile="mobile" />
          <div class="columns">
            <Trend :series="metrics.series" :now="data.now" />
            <section class="panel">
              <header><h2>服务信息</h2><a class="link" href="#settings">设置 <ArrowRight :size="15" /></a></header>
              <dl>
                <div><dt><Clock3 />运行时长</dt><dd>{{ duration(data.uptime_secs) }}</dd></div>
                <div><dt><Users />池内设备</dt><dd>{{ fmt(devices) }} 台</dd></div>
                <div><dt><CircleGauge />全局限流</dt><dd>{{ fmt(data.settings.global_rate_limit_rps) }} 次 / 秒</dd></div>
                <div><dt><Timer />P95 响应上界</dt><dd>{{ metrics.requests ? fmt(metrics.p95_ms) + ' ms' : '—' }}</dd></div>
                <div><dt><Database />媒体传输</dt><dd>{{ bytes(metrics.media_bytes) }}</dd></div>
              </dl>
            </section>
          </div>
          <Instances :data="data" compact />
        </template>

        <MonitorPage v-else-if="current.id === 'monitor'" :data="data" />
        <template v-else-if="current.id === 'instances'">
          <p class="hint">已加载 {{ data.instances.length }} / {{ data.settings.max_instances }} 个实例，近 5 分钟有 {{ active }} 个活跃。</p>
          <Instances :data="data" />
        </template>

        <RequestStats v-else-if="current.id === 'requests'" :data="data" />

        <Cache v-else-if="current.id === 'cache'" :cache="data.cache" :instances="data.instances" :limits="data.settings.cache" />
        <Devices v-else-if="current.id === 'devices'" :data="data" />
        <System v-else-if="current.id === 'system'" :data="data" />
        <Logs v-else-if="current.id === 'logs'" :now="data.now" />
        <Operations v-else-if="current.id === 'operations'" :data="data" :mobile="mobile" />
        <Security v-else-if="current.id === 'security'" :now="data.now" />

        <template v-else>
          <section class="panel">
            <header><h2>业务服务</h2>
              <button :disabled="busy || data.env_disabled" :class="data.disabled ? 'primary' : 'danger'" @click="confirmToggle">
                <component :is="data.disabled ? Play : Pause" />{{ data.disabled ? '恢复服务' : '停用服务' }}
              </button>
            </header>
            <p v-if="data.env_disabled">环境变量 NOVEL_CORE_DISABLED 已启用。请先修改服务器配置并重启进程。</p>
            <p v-else>停用后，业务接口和健康检查将返回 503。能否回退到本地核心取决于客户端的路由模式。管理面板仍可访问。</p>
            <dl>
              <div><dt>服务版本</dt><dd>{{ data.version }}</dd></div>
              <div><dt>文件停用开关</dt><dd>{{ data.file_disabled ? '已启用' : '未启用' }}</dd></div>
            </dl>
          </section>
          <Settings :data="data" />
          <dialog ref="confirmDialog" aria-labelledby="confirm-title">
            <h2 id="confirm-title">{{ targetDisabled ? '确定停用业务服务？' : '确定恢复业务服务？' }}</h2>
            <p>{{ targetDisabled ? '新请求将立即收到 503 响应。停用状态在进程重启后仍会保留。' : '将清除文件停用开关，重新接收业务请求。' }}</p>
            <footer>
              <button class="secondary" autofocus @click="confirmDialog?.close()">取消</button>
              <button :class="targetDisabled ? 'danger' : 'primary'" @click="confirmDialog?.close(); submit('disabled', {disabled: targetDisabled})">
                {{ targetDisabled ? '确认停用' : '确认恢复' }}
              </button>
            </footer>
          </dialog>
        </template>
      </div>
    </main>
  </div>
</template>
