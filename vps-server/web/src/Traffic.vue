<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { ArrowLeft } from '@lucide/vue'
import { bytes, percent, shortKey, useResource } from './dashboard'
import Empty from './Empty.vue'

interface Traffic {
  days: number
  total_bytes: number
  dates: {date:string; bytes:number}[]
  routes: {route:string; bytes:number}[]
  instances: {key:string|null; bytes:number}[]
}
const { now, instance } = defineProps<{now:number; instance?:string}>()
const days = ref(7)
const selected = ref('')
const scope = computed(() => instance || selected.value)
const selection = ref<number>()
const { data, error } = useResource<Traffic>(
  () => 'traffic?days=' + days.value + (scope.value ? '&key=' + encodeURIComponent(scope.value) : ''),
  () => now
)
watch([days, scope], () => selection.value = undefined)
const daily = computed(() => data.value?.dates ?? [])
const maximum = computed(() => Math.max(...daily.value.map(day => day.bytes), 1))
const day = computed(() => daily.value[selection.value ?? daily.value.length - 1])
</script>

<template>
  <section class="panel">
    <header>
      <h2>{{ scope ? '实例出站流量' : '全局出站流量' }}</h2>
      <select v-model="days" aria-label="流量统计时间范围">
        <option :value="1">今天</option><option :value="7">近 7 天</option><option :value="30">近 30 天</option>
      </select>
    </header>
    <div v-if="selected" class="scope">
      <button class="link" @click="selected = ''"><ArrowLeft />全部实例</button>
      <code>{{ selected }}</code>
    </div>
    <p>按 UTC 自然日统计出站响应体大小，包含今天，不计响应头或网络协议开销。</p>
    <div v-if="error" class="alert" role="alert">{{ error }}</div>
    <Empty v-else-if="!data">正在统计流量…</Empty>
    <template v-else>
      <header class="total">
        <strong>{{ bytes(data.total_bytes) }}</strong>
        <small v-if="day">{{ day.date }} · {{ bytes(day.bytes) }}</small>
      </header>
      <div v-if="daily.length > 1" class="bars" @pointerleave="selection = undefined">
        <button v-for="(item,i) in daily" :key="item.date" :class="{selected:item === day}"
          :aria-label="item.date + ' ' + bytes(item.bytes)" @focus="selection = i" @blur="selection = undefined"
          @pointerenter="selection = i" @click="selection = i">
          <span :style="{height:item.bytes / maximum * 100 + '%'}"></span>
        </button>
      </div>
      <div v-if="daily.length > 1" class="axis">
        <small v-for="n in [0,1,2,3]" :key="n">{{ daily[Math.round(n*(daily.length-1)/3)].date.slice(5) }}</small>
      </div>
    </template>
  </section>
  <div v-if="data" class="rankings" :class="{single:scope}">
    <section class="panel">
      <header><h2>接口流量</h2><small>按流量降序</small></header>
      <ul v-if="data.routes.length">
        <li v-for="row in data.routes" :key="row.route">
          <code>{{ row.route }}</code><b>{{ bytes(row.bytes) }}</b>
          <meter min="0" :max="data.total_bytes || 1" :value="row.bytes" :aria-label="row.route" />
          <small>{{ percent(row.bytes,data.total_bytes) }}</small>
        </li>
      </ul>
      <Empty v-else>尚无接口流量</Empty>
    </section>
    <section v-if="!scope" class="panel">
      <header><h2>实例流量</h2><small>前 50 项</small></header>
      <ul v-if="data.instances.length">
        <li v-for="row in data.instances" :key="row.key ?? 'other'">
          <button v-if="row.key" class="key link" :title="row.key" @click="selected = row.key">{{ shortKey(row.key) }}</button>
          <span v-else>未关联实例</span>
          <b>{{ bytes(row.bytes) }}</b>
          <meter min="0" :max="data.total_bytes || 1" :value="row.bytes" :aria-label="row.key || '未关联实例'" />
          <small>{{ percent(row.bytes,data.total_bytes) }}</small>
        </li>
      </ul>
      <Empty v-else>尚无实例流量</Empty>
    </section>
  </div>
</template>

<style scoped>
.scope, .axis { display:flex; gap:8px; align-items:center; justify-content:space-between; flex-wrap:wrap }
.scope code { font-size:12px }
.total strong { font-size:24px; line-height:1.25 }
.total small { font-variant-numeric:tabular-nums }
.bars { display:flex; height:124px; border-bottom:1px solid var(--line); background:linear-gradient(var(--line) 1px, transparent 1px) 0 0/100% 50% }
.bars button { flex:1; min-width:0; align-items:end; padding:0 1px }
.bars span { width:min(100%,48px); min-height:2px; background:var(--accent); opacity:.45; border-radius:4px 4px 0 0 }
.bars .selected span { opacity:1 }
.axis { margin-top:6px }
.rankings { display:grid; gap:var(--gap); grid-template-columns:repeat(2,minmax(0,1fr)); align-items:start }
.single { grid-template-columns:minmax(0,1fr) }
ul { list-style:none; margin:0; padding:0 }
li { display:grid; grid-template-columns:minmax(0,1fr) auto; gap:5px 16px; align-items:center; padding:12px 0; border-top:1px solid var(--line) }
li:last-child { padding-bottom:0 }
li small, b { text-align:right }
li button { justify-self:start }
meter { display:block; height:12px; width:100%; accent-color:var(--accent) }
@media (max-width:740px) { .rankings {grid-template-columns:minmax(0,1fr)} }
</style>
