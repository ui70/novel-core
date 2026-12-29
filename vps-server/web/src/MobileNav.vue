<script setup lang="ts">
import { computed, ref, watch, type Component } from 'vue'
import { Ellipsis, LogOut, Moon, Sun } from '@lucide/vue'
import InstallPanel from './InstallPanel.vue'
import Modal from './Modal.vue'

type Page = {id:string; name:string; icon:Component}
const { pages, current } = defineProps<{pages:Page[]; current:string; dark:boolean; busy:boolean; version:string}>()
const emit = defineEmits<{theme:[]; logout:[]}>()
const open = ref(false)
const primary = new Map([['overview','概览'], ['instances','实例'], ['requests','请求'], ['operations','运维']])
const tabs = computed(() => pages.filter(item => primary.has(item.id)))
const more = computed(() => pages.filter(item => !primary.has(item.id)))
function scrollTop() { window.scrollTo(0,0) }
watch(() => current, () => open.value = false)
</script>

<template>
  <nav class="dock" aria-label="主导航">
    <a v-for="page in tabs" :key="page.id" :href="'#' + page.id" :aria-label="page.name"
      @click="current === page.id && scrollTop()" :aria-current="current === page.id ? 'page' : undefined">
      <component :is="page.icon" />{{ primary.get(page.id) }}
    </a>
    <button aria-haspopup="dialog" :aria-expanded="open" :class="{selected:!primary.has(current) || open}" @click="open = true">
      <Ellipsis />更多
    </button>
  </nav>
  <Modal v-if="open" title="更多功能" @close="open = false">
    <div class="shortcuts">
      <a v-for="page in more" :key="page.id" :href="'#' + page.id" @click="open = false"
        :aria-current="current === page.id ? 'page' : undefined">
        <component :is="page.icon" />{{ page.name }}
      </a>
    </div>
    <div class="options">
      <button aria-label="切换明暗主题" @click="emit('theme')">
        <component :is="dark ? Sun : Moon" />{{ dark ? '浅色模式' : '深色模式' }}
      </button>
      <InstallPanel labeled />
      <button class="signout" :disabled="busy" @click="open = false; emit('logout')"><LogOut />退出登录</button>
    </div>
    <small>Novel Core · v{{ version }}</small>
  </Modal>
</template>

<style scoped>
.dock { display:grid; grid-template-columns:repeat(5,minmax(0,1fr)); position:fixed; inset:auto 0 0; z-index:5;
  padding:5px max(5px,env(safe-area-inset-right)) calc(5px + env(safe-area-inset-bottom)) max(5px,env(safe-area-inset-left));
  border-top:1px solid var(--line); background:var(--panel); box-shadow:0 -4px 20px #16274305 }
.dock :is(a,button) { min-height:53px; color:var(--muted); font-size:max(12px,.82rem); padding:4px; gap:4px; flex-direction:column; line-height:1.25; background:transparent }
.dock svg { width:22px; height:22px }
.dock :is([aria-current],.selected) { color:var(--accent); font-weight:700 }
.dock [aria-current] svg, .dock .selected svg { stroke-width:2.3; fill:var(--tint) }
.shortcuts { display:grid; grid-template-columns:repeat(3,minmax(0,1fr)); gap:10px }
.shortcuts a { background:var(--bg); padding:16px 3px 13px; border-radius:16px; flex-direction:column; font-size:.92rem; text-align:center; font-weight:550 }
.shortcuts a[aria-current] { background:var(--tint); color:var(--accent) }
.shortcuts svg { width:24px; height:24px; color:var(--accent) }
.options { display:grid; margin:16px 0 10px }
.options :deep(button) { min-height:50px; justify-content:start; border-bottom:1px solid var(--line); gap:13px }
.options .signout { color:var(--red) }
small { display:block; text-align:center }
</style>
