<script setup lang="ts">
import type { Component } from 'vue'
defineProps<{ icon: Component; label: string; value: string; color?: string }>()
</script>

<template>
  <article class="panel stat" :class="color">
    <div><span><component :is="icon" :size="18" /></span>{{ label }}</div>
    <strong>{{ value }}</strong>
    <p><slot /></p>
  </article>
</template>
