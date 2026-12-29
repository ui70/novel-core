<script setup lang="ts">
import { watch } from 'vue'

const page = defineModel<number>({required: true})
const {pages} = defineProps<{pages: number}>()
watch(() => pages, count => page.value = Math.max(1, Math.min(count, page.value)))
</script>

<template>
  <footer v-if="pages > 1">
    <button class="secondary" :disabled="page === 1" @click="page--">上一页</button>
    <span>{{ page }} / {{ pages }}</span>
    <button class="secondary" :disabled="page >= pages" @click="page++">下一页</button>
  </footer>
</template>
