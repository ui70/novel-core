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
.tabs { display:flex; gap:20px; overflow-x:auto; border-bottom:1px solid var(--line); scrollbar-width:thin }
button { flex:none; padding:8px 0 12px; font-weight:500; color:var(--muted); border-bottom:2px solid transparent }
button:focus-visible { outline-offset:-2px }
button[aria-pressed="true"] { color:var(--ink); border-color:var(--accent) }
.short { display:none }
@media(max-width:650px) {
  .tabs { gap:16px }
  button { min-height:44px }
  .full { display:none }
  .short { display:inline }
}
</style>
