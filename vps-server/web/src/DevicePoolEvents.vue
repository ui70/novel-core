<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { dateTime, fmt, shortKey, useResource } from './dashboard'
import Empty from './Empty.vue'
import Pager from './Pager.vue'

const { now, instance } = defineProps<{now:number; instance:string}>()
const names = {
  loaded:'已加载', unloaded:'已卸载', capacity:'容量变化', refill_start:'开始补充',
  refill_end:'补充请求结束', refill_failed:'补充请求异常', save_failed:'存储异常',
  load_failed:'加载失败', removed:'设备数减少', low:'低于下限', empty:'设备池为空', recovered:'已恢复',
}
interface Event { time:number; key:string; kind:keyof typeof names; count:number | null }
const kind = ref('')
const hours = ref(24)
const key = ref(instance)
const page = ref(1)
watch([kind, hours, key], () => page.value = 1)
const valid = computed(() => !key.value || /^[a-f0-9]{32}$/.test(key.value))
const { data, error, reload } = useResource<{total:number; items:Event[]}>(
  () => valid.value ? 'pools/events?' + new URLSearchParams({
    key:key.value, kind:kind.value, hours:String(hours.value), page:String(page.value),
  }) : '',
  () => Math.floor(now / 10)
)
const pages = computed(() => Math.ceil((data.value?.total ?? 0) / 30))
watch(data, result => {
  if (result && page.value > pages.value) page.value = Math.max(1,pages.value)
})
</script>

<template>
  <section class="panel">
    <header>
      <h2>事件日志<small v-if="data">共 {{ fmt(data.total) }} 条</small></h2>
      <button class="link" :disabled="!valid" @click="reload">刷新</button>
    </header>
    <div class="filters">
      <div class="search">
        <input v-model.trim="key" type="search" placeholder="按完整实例标识筛选" aria-label="筛选实例标识" :aria-invalid="!valid" />
        <button v-if="key" class="link" @click="key = ''">清除</button>
      </div>
      <select v-model="kind" aria-label="事件类型">
        <option value="">全部事件</option>
        <option v-for="(label,id) in names" :key="id" :value="id">{{ label }}</option>
      </select>
      <select v-model="hours" aria-label="事件时间范围">
        <option :value="1">近 1 小时</option>
        <option :value="24">近 24 小时</option>
        <option :value="168">近 7 天</option>
      </select>
    </div>
    <p v-if="!valid" role="alert" class="alert">请输入完整的 32 位小写十六进制实例标识。</p>
    <p v-else>保留近 7 天内最新的 10,000 条事件。点击实例标识可筛选该实例。</p>
    <p v-if="error" role="alert" class="alert">{{ error }}</p>
    <template v-if="data?.items.length">
      <div v-for="(item,i) in data.items" :key="i" class="event">
        <b :class="{issue:item.kind.endsWith('_failed') || item.kind === 'empty', recovered:item.kind === 'recovered'}">{{ names[item.kind] }}</b>
        <button class="link key" :title="item.key" @click="key = item.key">{{ shortKey(item.key) }}</button>
        <small>{{ item.count === null ? '数量未知' : '池内 ' + fmt(item.count) + ' 台' }}</small>
        <small>{{ dateTime(item.time) }}</small>
      </div>
      <Pager v-model="page" :pages="pages" />
    </template>
    <Empty v-else-if="valid && !error">{{ data ? '暂无符合条件的事件' : '正在读取事件…' }}</Empty>
  </section>
</template>

<style scoped>
.filters, .event { display:grid; align-items:center; gap:10px }
.filters { grid-template-columns:minmax(0,1fr) auto auto }
.event { grid-template-columns:1fr 1fr 1fr auto; border-top:1px solid var(--line); padding:8px 0 }
.event button { justify-self:start; min-height:40px }
.issue { color:var(--red) }
.recovered { color:var(--green) }
@media(max-width:740px) {
  .filters { grid-template-columns:repeat(auto-fit,minmax(min(115px,100%),1fr)) }
  .search { grid-column:1/-1 }
  .search .link { min-height:26px }
  .filters select { width:100%; min-width:0 }
  .event { grid-template-columns:minmax(0,1fr) auto; gap:0 8px; padding:10px 0 14px }
  .event > :nth-child(even) { justify-self:end }
  .event small { font-size:max(12px,.8rem) }
}
</style>
