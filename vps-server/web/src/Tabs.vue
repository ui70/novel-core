<script setup lang="ts">
const current = defineModel<string>({required: true})
defineProps<{options: string[]; label: string; compact?:Record<string,string>}>()
</script>

<template>
  <div role="group" class="tabs" :aria-label="label">
    <button v-for="name in options" :key="name" :aria-label="name" :aria-pressed="name === current" @click="current = name">
      <span class="full">{{ name }}</span><span class="short">{{ compact?.[name] ?? name }}</span>
    </button>
  </div>
</template>

<style scoped>
.tabs { display:flex; gap:4px; flex-wrap:wrap; padding:4px; border-radius:12px; background:color-mix(in srgb,var(--line) 60%,var(--bg)); width:fit-content }
button { font-weight:500; color:var(--muted); font-size:13px; padding:8px 16px; border-radius:9px }
button:hover { color:var(--accent) }
button[aria-pressed="true"] { color:var(--accent); background:var(--panel); font-weight:650; box-shadow:0 1px 4px #16274412 }
.short { display:none }
@media(max-width:980px) {
  .tabs { display:flex; width:100%; min-width:0; flex-wrap:nowrap;
    gap:4px; padding:4px; background:color-mix(in srgb,var(--line) 78%,var(--bg)); border-radius:14px }
  .tabs button { flex:1 1 0; font-size:clamp(13px,.95rem,5vw); padding:8px 1px; min-height:39px; border-radius:11px }
  .tabs button:focus-visible { outline-offset:-2px }
  .tabs button[aria-pressed="true"] { color:var(--accent); background:var(--panel) }
}
@media(max-width:650px) {
  .full { display:none }
  .short { display:inline }
}
</style>
