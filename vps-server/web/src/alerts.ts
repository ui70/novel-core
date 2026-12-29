export interface Delivery {
  time: number
  kind: string
  message: string
  status: 'sent' | 'failed' | 'muted' | 'retrying'
  attempt: number
  detail: string
}
export const outcomes = {sent:'已发送', failed:'发送失败', muted:'已静默', retrying:'等待重试'}
export interface AlertEntry {
  time: number
  kind: string
  message: string
  state: 'firing' | 'resolved' | 'disabled'
  severity: 'critical' | 'warning'
  duration_secs: number | null
}
