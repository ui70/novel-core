import { fmt } from './dashboard'

export interface Sample {
  boot:string; version:string; revision:number; control:boolean
  disabled:boolean; draining:boolean; overloaded:boolean
  cpu:number|null; memory:number|null; disk_free:number|null
  active:number; queued:number; requests:number; errors:number; warnings:number
  p95_ms:number|null; tx_bps:number|null; rx_bps:number|null; staged?:string|null
}

export interface Peer {
  id:number; name:string; url:string; revision:number; seen:number|null
  sample:Sample|null; online:boolean; pending:boolean; result:string|null
  group:string; consistent:boolean|null
}

export interface Backend {
  id:number; eligible:boolean; inflight:number; latency_ms:number|null
  requests:number; failures:number; cooldown:number
}

export interface Fleet {
  items:Peer[]; limit:number; source:number
  gateway:{enabled:boolean; forwarded:number; failovers:number; local:number; backends:Backend[]}
}

export interface Plan {
  id:string; version:string; message:string; completed:number; total:number; current:string
  ids:number[]; updated:number
  state:'draining'|'installing'|'verifying'|'failed'|'cancelled'|'completed'
}

export type OnlinePeer = Peer & {sample:Sample}
export const online = (p:Peer): p is OnlinePeer => p.online && !!p.sample

export function status(p:Peer) {
  if (!online(p)) return p.seen ? '离线' : '等待配对'
  const s = p.sample
  return s.disabled ? '已停用' : s.draining ? '排空中' : s.overloaded ? '过载' : s.warnings ? '有告警' : '运行中'
}

export const percent = (v:number|null) => v===null ? '—' : fmt(v)+'%'

export const upgrading = (plan?:Plan|null) =>
  !!plan && ['draining','installing','verifying'].includes(plan.state)

export const batchTitles = {
  group:'调整分组', drain:'批量排空', resume:'批量结束排空', sync:'批量同步运行配置', upgrade:'滚动升级',
}
export type BatchAction = keyof typeof batchTitles

export function target(p:Peer) {
  return {id:p.id, revision:p.revision, boot:p.sample?.boot, expected:p.sample?.revision}
}
