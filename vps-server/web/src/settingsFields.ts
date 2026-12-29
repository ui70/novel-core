export const fields = [
  ['global_rate_limit_rps', '全局请求上限', '次 / 秒', 1000000],
  ['global_rate_limit_burst', '全局突发容量', '次', 1000000],
  ['rate_limit_rps', '默认单实例上限', '次 / 秒', 1000000],
  ['rate_limit_burst', '默认单实例突发容量', '次', 1000000],
  ['max_instances', '最大加载实例数', '个', 4096],
  ['request_timeout_secs', '基础请求超时', '秒', 600],
] as const
export const cacheFields = [
  ['global_mib', '全局缓存上限', 'MiB', 0, 16777216],
  ['instance_mib', '单实例缓存上限', 'MiB', 1, 16777216],
  ['idle_days', '闲置清理期限', '天', 0, 3650],
  ['min_free_mib', '可用空间预警', 'MiB', 0, 16777216],
] as const

export const alertFields = [
  ['error_count', '60 秒内服务错误数', '次', 0, 1000000],
  ['cpu_percent', 'CPU 使用率', '%', 0, 100],
  ['memory_percent', '内存使用率', '%', 0, 100],
  ['cooldown_minutes', '告警冷却时间', '分钟', 1, 1440],
] as const


export const quietFields = [['quiet_start', '静默开始（UTC）'], ['quiet_end','静默结束（UTC）']] as const
export function clock(minutes: number) {
  const two = (n:number) => String(n).padStart(2,'0')
  return two(Math.floor(minutes / 60)) + ':' + two(minutes % 60)
}

export const stabilityFields = [
  ['max_concurrent', '最大业务并发', '个', 0, 4096],
  ['queue_capacity', '排队容量', '个', 0, 4096],
  ['queue_timeout_ms', '最长排队时间', '毫秒', 1, 60000],
  ['circuit_failures', '熔断连续失败数', '次', 0, 100],
  ['circuit_cooldown_secs', '熔断冷却时间', '秒', 1, 3600],
  ['cpu_percent', 'CPU 过载保护', '%', 0, 100],
  ['memory_percent', '内存过载保护', '%', 0, 100],
] as const
