<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { X } from '@lucide/vue'

const { locked } = defineProps<{title: string; wide?: boolean; locked?: boolean}>()
const emit = defineEmits<{close: []}>()
const dialog = ref<HTMLDialogElement>()
onMounted(() => dialog.value?.showModal())
</script>

<template>
  <dialog ref="dialog" :class="{wide}" :aria-label="title" @cancel.prevent="!locked && emit('close')">
    <header>
      <h2>{{ title }}</h2>
      <button class="icon" type="button" aria-label="关闭" :disabled="locked" @click="emit('close')"><X /></button>
    </header>
    <slot />
  </dialog>
</template>

<style scoped>
dialog { max-height:90dvh; overscroll-behavior:contain }
.wide { width:min(720px, calc(100% - 28px)) }
@media(max-width:520px) { dialog { padding:16px } }
</style>
