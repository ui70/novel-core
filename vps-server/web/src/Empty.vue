<script setup lang="ts">
import { Inbox } from '@lucide/vue'
</script>

<template>
  <div class="empty"><Inbox :size="28" /><slot /></div>
</template>
