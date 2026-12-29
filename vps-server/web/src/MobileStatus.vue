<script setup lang="ts">
import { computed } from 'vue'
import { duration, fmt, percent, time, type Dashboard } from './dashboard'

const { data, status } = defineProps<{data: Dashboard; status:string}>()
const memory = computed(() => data.system.memory_used == null ? '—' :
  percent(data.system.memory_used, data.system.memory_total ?? 0))
</script>

<template>
  <section class="health" aria-label="服务状态">
    <svg viewBox="0 0 180 150" aria-hidden="true">
      <defs>
        <linearGradient id="front" x1="0" y1="0" x2=".9" y2=".6">
          <stop stop-color="#90b8ff"/><stop offset="1" stop-color="#4463d5"/>
        </linearGradient>
        <linearGradient id="lid" x2=".85" y2=".85">
          <stop stop-color="#d6ecff"/><stop offset="1" stop-color="#82acff"/>
        </linearGradient>
        <g id="rack">
          <path d="M37 35 93 9 145 34 145 52 89 79 37 53Z" fill="#203eaa" stroke="#9fc4ff"/>
          <path d="M37 35 89 60V79L37 53Z" fill="url(#front)"/>
          <path d="M37 35 93 9 145 34 89 60Z" fill="url(#lid)" stroke="#c7ddff"/>
          <path d="M45 47 63 56" stroke="#def2ff" stroke-width="2.5" stroke-linecap="round"/>
          <path d="M99 64 123 53" stroke="#162f8e" stroke-width="3" stroke-linecap="round"/>
          <circle cx="135" cy="47" r="2.3" fill="#65ffdf"/>
        </g>
      </defs>
      <g fill="none" stroke="#bbe5ff" stroke-width=".9" opacity=".45">
        <path d="M0 114 69 81M113 112l60 29M76 57 171 12M127 83l53-25M54 75 8 53M0 60 171 140"/>
        <circle cx="8" cy="53" r="2.4"/><circle cx="171" cy="12" r="2.4"/>
      </g>
      <path d="M19 103 94 68 161 101 89 136Z" fill="#203ba7" stroke="#86b7ff"/>
      <path d="M30 101 94 70 153 100 89 130Z" fill="#73d4ff"/>
      <use href="#rack" y="46"/><use href="#rack" y="23"/><use href="#rack"/>
      <path d="M69 34 90 44 113 33 93 23Z" fill="#ebf6ff"/>
      <path d="M79 34 90 39 103 33 93 28Z" fill="#668dff"/>
    </svg>
    <div class="state" :class="{warn:status !== '服务运行中'}" role="status">{{ status }}</div>
    <div class="stamp">更新于 {{ time(data.now) }}</div>
    <dl>
      <div><dt>运行时长</dt><dd>{{ duration(data.uptime_secs) }}</dd></div>
      <div><dt>CPU</dt><dd>{{ data.system.cpu_percent == null ? '—' : fmt(data.system.cpu_percent) + '%' }}</dd></div>
      <div><dt>内存</dt><dd>{{ memory }}</dd></div>
    </dl>
  </section>
</template>

<style scoped>
.health { position:relative; isolation:isolate; overflow:hidden; border-radius:21px; padding:21px 20px 19px; color:white;
  background:radial-gradient(ellipse at 95% 8%,#597df7 0,transparent 58%),linear-gradient(115deg,#1a369f,#3459df);
  box-shadow:0 8px 20px -10px #254ccb60 }
.dark .health { background:radial-gradient(ellipse at 95% 8%,#4364d0,transparent 56%),linear-gradient(115deg,#192c77,#223eaa) }
.health::before { content:""; position:absolute; inset:0; z-index:-2; opacity:.2;
  background:repeating-linear-gradient(26deg,#b8daff 0 1px,transparent 1px 27px),repeating-linear-gradient(-26deg,#b8daff 0 1px,transparent 1px 27px);
  mask-image:linear-gradient(100deg,transparent 28%,black 135%) }
svg { z-index:-1; position:absolute; top:4px; right:2%; width:min(39%,165px); height:62%; filter:drop-shadow(0 7px 8px #072a9c75) }
.state { display:flex; align-items:center; gap:11px; font-size:1.47rem; font-weight:700; line-height:1.36; width:68% }
.state::before { content:""; width:9px; height:9px; background:#62f5bf; border-radius:50%; box-shadow:0 0 0 5px #65ffcb25; margin-left:4px; flex:none }
.state.warn::before { background:#ffd48b; box-shadow:0 0 0 5px #ffc37133 }
.stamp, dt { font-size:max(.85rem,12px); color:#dce6ff }
.stamp { margin-top:5px }
dl { display:grid; grid-template-columns:1.4fr 1fr 1fr; margin-top:23px; align-items:start }
dl div { padding:0 0 0 16px; min-height:0; gap:2px; flex-direction:column; align-items:start; border:none; border-left:1px solid #ffffff36 }
dl div:first-child { padding-left:0; border:0 }
dd { font-size:1.13rem; font-weight:620; text-align:left; line-height:1.32 }
@media(max-width:359px) {
  .health { padding:18px 15px }
  .state { font-size:min(1.47rem,7.5vw) }
  dd { font-size:min(1.13rem,5.4vw) }
  dl div { padding-left:9px }
}
</style>
