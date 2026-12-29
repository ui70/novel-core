<script setup lang="ts">
import { computed, ref } from 'vue'
import { Activity, CheckCheck, Database, Timer } from '@lucide/vue'
import { bytes, fmt, percent, type Dashboard } from './dashboard'
import Analytics from './Analytics.vue'
import Empty from './Empty.vue'
import History from './History.vue'
import Rankings from './Rankings.vue'
import Stat from './Stat.vue'
import Tabs from './Tabs.vue'
import Traffic from './Traffic.vue'
import Trend from './Trend.vue'

const { data } = defineProps<{ data:Dashboard }>()
const now = computed(() => data.now)
const metrics = computed(() => data.metrics)
const tab = ref('总览')
</script>

<template>
  <Tabs v-model="tab" label="请求统计视图"
    :compact="{'接口性能':'接口','上游调用':'上游','错误分析':'错误','流量分析':'流量','资源排行':'排行'}" :options="['总览','接口性能','上游调用','错误分析','流量分析','资源排行']" />
  <Traffic v-if="tab === '流量分析'" :now="now" />
  <Rankings v-else-if="tab === '资源排行'" :data="data" />
  <Analytics v-else-if="tab !== '总览'" :key="tab" :tab="tab" :now="now" />
  <template v-else>
    <p class="hint">实时数据从服务启动时开始计算，不含健康检查和管理接口。下方历史统计跨重启保留。</p>
    <div class="stats">
      <Stat :icon="Activity" label="累计请求" :value="fmt(metrics.requests)">失败 {{ fmt(metrics.errors) }} 次</Stat>
      <Stat :icon="CheckCheck" label="成功率" color="green" :value="percent(metrics.success, metrics.requests)">成功 {{ fmt(metrics.success) }} 次</Stat>
      <Stat :icon="Timer" label="平均响应" color="violet" :value="metrics.requests ? fmt(metrics.avg_ms) + ' ms' : '—'">
        P95 上界 {{ metrics.requests ? fmt(metrics.p95_ms) + ' ms' : '—' }}
      </Stat>
      <Stat :icon="Database" label="媒体传输" color="orange" :value="bytes(metrics.media_bytes)">累计发送量</Stat>
    </div>
    <div class="columns">
      <Trend :series="metrics.series" :now="now" />
      <section class="panel">
        <header><h2>异常与限制</h2></header>
        <dl>
          <div><dt>未授权</dt><dd>{{ fmt(metrics.unauthorized) }}</dd></div>
          <div><dt>全局限流</dt><dd>{{ fmt(metrics.global_limited) }}</dd></div>
          <div><dt>实例限流</dt><dd>{{ fmt(metrics.instance_limited) }}</dd></div>
          <div><dt>请求超时</dt><dd>{{ fmt(metrics.timeouts) }}</dd></div>
          <div><dt>服务停用</dt><dd>{{ fmt(metrics.disabled) }}</dd></div>
        </dl>
      </section>
    </div>
    <History :now="now" />
    <section class="panel table-panel">
      <header><h2>请求分类</h2></header>
      <div v-if="metrics.requests" class="table-scroll">
        <table>
          <thead><tr><th>分类</th><th>总请求</th><th>失败数</th><th>成功率</th><th>请求占比</th></tr></thead>
          <tbody>
            <tr v-for="row in metrics.categories" :key="row.name">
              <td>{{ row.name }}</td><td>{{ fmt(row.requests) }}</td><td>{{ fmt(row.errors) }}</td>
              <td>{{ percent(row.requests - row.errors, row.requests) }}</td>
              <td><progress :value="row.requests" :max="metrics.requests" /> {{ percent(row.requests, metrics.requests) }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <Empty v-else>暂无业务请求</Empty>
    </section>
  </template>
</template>
