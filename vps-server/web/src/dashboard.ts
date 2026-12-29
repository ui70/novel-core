import { inject, onUnmounted, provide, ref, shallowRef, watch, type InjectionKey } from 'vue'

export interface Instance {
  key: string
  note: string
  banned: boolean
  last_seen: number
  requests: number
  devices: number
  min_devices: number
  max_devices: number
}

export interface Minute {
  minute: number
  requests: number
  errors: number
}

export interface Policy {
  key: string
  note: string
  banned: boolean
  rps: number | null
  burst: number | null
}

export interface RecordRow extends Policy {
  first_seen: number
  last_seen: number
  requests: number
  errors: number
  media_bytes: number
}

export interface InstanceList {
  total: number
  items: RecordRow[]
}

export interface Settings {
  max_instances: number
  rate_limit_rps: number
  rate_limit_burst: number
  global_rate_limit_rps: number
  global_rate_limit_burst: number
  request_timeout_secs: number
  log_level: string
  stability: {
    max_concurrent: number
    queue_capacity: number
    queue_timeout_ms: number
    circuit_failures: number
    circuit_cooldown_secs: number
    cpu_percent: number
    memory_percent: number
  }
  alerts: {
    quiet_start: number
    quiet_end: number
    error_count: number
    cooldown_minutes: number
    cpu_percent: number
    memory_percent: number
  }
  cache: {
    global_mib: number
    instance_mib: number
    idle_days: number
    min_free_mib: number
    pressure_cleanup: boolean
  }
}

export interface Dashboard {
  updates_enabled: boolean
  warnings: string[]
  system: {
    cpu_percent: number | null
    memory_used: number | null
    memory_total: number | null
    disk_free: number | null
    disk_total: number | null
    rx_bytes: number | null
    tx_bytes: number | null
    rx_bps: number | null
    tx_bps: number | null
  }
  concurrent: number
  admission: {
    active: number
    queued: number
    rejected: number
    timed_out: number
    draining: boolean
    overloaded: boolean
  }
  telegram: boolean
  storage_error: boolean
  settings: Settings
  settings_version: number
  defaults: Settings
  version: string
  now: number
  uptime_secs: number
  disabled: boolean
  env_disabled: boolean
  file_disabled: boolean
  config: {
    max_instances: number
    rate_limit_rps: number
    rate_limit_burst: number
    global_rate_limit_rps: number
    global_rate_limit_burst: number
    request_timeout_secs: number
    allow_device_writes: boolean
    allow_account_routes: boolean
    log_level: string
  }
  metrics: {
    requests: number
    success: number
    errors: number
    unauthorized: number
    global_limited: number
    instance_limited: number
    timeouts: number
    disabled: number
    avg_ms: number
    p50_ms: number
    p99_ms: number
    p95_ms: number
    media_bytes: number
    series: Minute[]
    categories: {name: string; requests: number; errors: number}[]
  }
  instances: Instance[]
  cache: {
    low_space: boolean
    scanned_at: number
    partial: boolean
    free_bytes: number | null
    total_bytes: number
    entries: {key: string; bytes: number; files: number}[]
  }
}

interface AdminApi {
  request: <T = void>(path: string, body?: object, signal?: AbortSignal) => Promise<T>
  downloadCsv: (path: string, filename: string) => Promise<void>
  exportArchive: (body: {name:string; passphrase:string; password:string; code?:string}) => Promise<void>
  refresh: () => Promise<void>
  signInAgain: (notice: string) => void
}

const apiKey: InjectionKey<AdminApi> = Symbol('admin')
export const useApi = () => inject(apiKey)!

export function useResource<T>(path: () => string, tick: () => number) {
  const { request } = useApi()
  const data = shallowRef<T>()
  const error = ref('')
  const revision = ref(0)
  function reload() { revision.value++ }

  let pending: AbortController | undefined
  onUnmounted(() => pending?.abort())
  watch([path, tick, revision], async ([url, , rev], previous) => {
    // A poll must not cancel a slow request for the same resource. A changed
    // query or an explicit reload after a write supersedes the pending read.
    if (pending && url === previous?.[0] && rev === previous?.[2]) return
    pending?.abort()
    pending = undefined
    if (url !== previous?.[0]) {
      data.value = undefined
      error.value = ''
    }
    if (!url) return
    const controller = pending = new AbortController()
    try {
      const result = await request<T>(url, undefined, controller.signal)
      if (!controller.signal.aborted) {
        data.value = result
        error.value = ''
      }
    } catch (e) {
      if (!controller.signal.aborted) error.value = message(e)
    } finally {
      if (pending === controller) pending = undefined
    }
  }, {immediate: true})
  return { data, error, reload }
}

export class AdminError extends Error {
  constructor(public status:number, detail:string) {
    super(detail)
  }
}

export function message(e: unknown) {
  return e instanceof Error ? e.message : '操作失败，请刷新后重试'
}

function download(blob: Blob, filename: string) {
  const file = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = file
  link.download = filename
  link.click()
  window.setTimeout(() => URL.revokeObjectURL(file), 60000)
}

export function downloadJson(data: unknown, filename: string) {
  download(new Blob([JSON.stringify(data, null, 2)], {type: 'application/json'}), filename)
}

function requestSignal(ms: number, parent?: AbortSignal): AbortSignal {
  if (parent?.aborted) return parent
  if (typeof AbortSignal.timeout === 'function') {
    if (!parent) return AbortSignal.timeout(ms)
    if (typeof AbortSignal.any === 'function') return AbortSignal.any([parent, AbortSignal.timeout(ms)])
  }
  // Older browsers need both the deadline and navigation cancellation during body reads.
  const controller = new AbortController()
  const cancel = () => {
    clearTimeout(timer)
    parent?.removeEventListener('abort', cancel)
    controller.abort()
  }
  const timer = window.setTimeout(cancel, ms)
  parent?.addEventListener('abort', cancel, {once: true})
  return controller.signal
}

export function useDashboard() {
  const dashboard = shallowRef<Dashboard>()
  const busy = ref(false)
  const refreshing = ref(false)
  const error = ref('')
  const starting = ref(true)
  const loginNotice = ref('')
  let poll: number
  let pending: AbortController | undefined

  function cancelRefresh() {
    clearTimeout(poll)
    pending?.abort()
    pending = undefined
    refreshing.value = false
  }
  onUnmounted(cancelRefresh)

  async function fetchAdmin(path: string, body?: object, signal?: AbortSignal) {
    const longTask = path.startsWith('backups') || path === 'jobs/run'
    const timeout = body && longTask ? 300000 : body ? 45000 : 12000
    const binary = body instanceof Blob
    const response = await fetch('/api/' + path, {
      method: body ? 'POST' : 'GET',
      headers: body ? { 'Content-Type': binary ? 'application/octet-stream' : 'application/json', 'X-Admin-Request': '1' } : {},
      body: binary ? body : JSON.stringify(body),
      signal: requestSignal(timeout, signal),
      cache: 'no-store',
    }).catch(() => {
      throw new Error(body ? '无法确认操作结果，请刷新查看' : '暂时无法获取数据，请检查网络')
    })
    if (response.status === 401) {
      cancelRefresh()
      error.value = '会话已过期，请重新登录'
      dashboard.value = undefined
    }
    if (!response.ok) {
      const failure = await response.json().catch(() => null)
      throw new AdminError(response.status, failure?.error || '操作失败，请刷新后重试')
    }
    return response
  }
  async function request<T>(path: string, body?: object, signal?: AbortSignal): Promise<T> {
    const response = await fetchAdmin(path, body, signal)
    return response.status === 204 ? undefined as T : response.json()
  }
  async function downloadCsv(path: string, filename: string) {
    const response = await fetchAdmin(path)
    if (!response.headers.get('Content-Type')?.startsWith('text/csv')) throw new Error('导出格式异常，请重试')
    download(await response.blob(), filename)
  }
  const exportArchive: AdminApi['exportArchive'] = async body => {
    const response = await fetchAdmin('backups/export', body)
    if (!response.headers.get('Content-Type')?.startsWith('application/octet-stream')) throw new Error('迁移包格式异常，请重试')
    download(await response.blob(), body.name + '.ncb')
  }
  function signInAgain(notice: string) {
    cancelRefresh()
    dashboard.value = undefined
    error.value = ''
    loginNotice.value = notice
  }
  provide(apiKey, {request, refresh, downloadCsv, exportArchive, signInAgain})

  async function refresh() {
    cancelRefresh()
    refreshing.value = true
    const controller = pending = new AbortController()
    try {
      const response = await fetch('/api/dashboard', {
        signal: requestSignal(12000, controller.signal),
        cache: 'no-store',
      })
      if (controller.signal.aborted) return
      if (response.status === 401) {
        error.value = dashboard.value ? '会话已过期，请重新登录' : ''
        dashboard.value = undefined
        return
      }
      if (!response.ok) throw new Error()
      const data: Dashboard = await response.json()
      if (controller.signal.aborted) return
      dashboard.value = data
      error.value = ''
    } catch {
      if (!controller.signal.aborted) error.value = '暂时无法获取服务状态，请检查连接后刷新'
    } finally {
      if (!controller.signal.aborted) {
        refreshing.value = false
        starting.value = false
        if (dashboard.value) poll = window.setTimeout(refresh, 5000)
      }
    }
  }

  async function submit(action: 'login' | 'logout' | 'disabled', body: object = {}) {
    if (busy.value) return
    busy.value = true
    cancelRefresh()
    error.value = ''
    loginNotice.value = ''
    try {
      const response = await fetch('/api/' + action, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'X-Admin-Request': '1' },
        body: JSON.stringify(body),
        signal: requestSignal(15000),
      })
      if (!response.ok) {
        if (response.status === 401) dashboard.value = undefined
        const failure = await response.json()
        error.value = failure.error || (response.status === 429 ? '操作过于频繁，请稍后再试' : '操作失败')
        return
      }
      if (action === 'logout') dashboard.value = undefined
      else await refresh()
    } catch {
      error.value = '无法确认操作结果，请检查连接后刷新'
    } finally {
      busy.value = false
      if (dashboard.value && error.value && !pending) poll = window.setTimeout(refresh, 10000)
    }
  }

  refresh()
  return { dashboard, starting, refresh, refreshing, submit, busy, error, loginNotice }
}

const number = new Intl.NumberFormat('zh-CN', {maximumFractionDigits: 1})
export const fmt = (value: number) => number.format(value)
export const shortKey = (key: string) => key.slice(0, 7) + '…' + key.slice(-5)
export const percent = (count: number, total: number) => total ? fmt(count * 100 / total) + '%' : '—'
export const time = (unix: number, seconds = true) =>
  new Date(unix * 1000).toTimeString().slice(0, seconds ? 8 : 5)
export const dateTime = (unix: number) => unix ? new Date(unix * 1000).toLocaleString('zh-CN', {hour12:false}) : '—'
export const mib = (value: number) => value ? bytes(value * 1024 * 1024) : '未启用'

export function bytes(value: number | null) {
  if (value === null) return '—'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB']
  let unit = 0
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024
    unit++
  }
  return fmt(value) + ' ' + units[unit]
}

export function duration(seconds: number) {
  if (seconds < 60) return Math.max(0, seconds) + ' 秒'
  if (seconds < 3600) return Math.floor(seconds / 60) + ' 分钟'
  if (seconds < 86400) return Math.floor(seconds / 3600) + ' 小时 ' + Math.floor(seconds / 60) % 60 + ' 分钟'
  return Math.floor(seconds / 86400) + ' 天 ' + Math.floor(seconds / 3600) % 24 + ' 小时'
}
