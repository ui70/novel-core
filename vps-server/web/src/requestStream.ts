import { ref, shallowRef, watch } from 'vue'

export interface RequestLog {
  id: string
  time: number
  category: string
  route: string
  method: string
  key: string | null
  status: number
  reason: string | null
  elapsed_ms: number
  stages: { name: string; elapsed_ms: number }[]
  upstream: { name: string; status: number | null; elapsed_ms: number; result: string }[]
}

const limit = 200
const valid = (entry: RequestLog) => entry && typeof entry.id === 'string'
  && Array.isArray(entry.stages) && Array.isArray(entry.upstream)

export function useRequestStream(active: () => boolean) {
  const rows = shallowRef<RequestLog[]>([])
  const connection = ref<'connecting'|'live'|'retrying'|'closed'>('connecting')
  const revision = ref(0)
  const reconnect = () => revision.value++

  watch([active, revision], ([enabled], _, onCleanup) => {
    if (!enabled) return
    connection.value = 'connecting'
    const source = new EventSource('/api/logs/stream')
    let buffer: RequestLog[] = []
    let timer: number | undefined
    const close = () => {
      source.close()
      window.clearTimeout(timer)
      connection.value = 'closed'
    }
    onCleanup(close)
    source.onerror = () => {
      connection.value = source.readyState === EventSource.CLOSED ? 'closed' : 'retrying'
    }

    // A reconnect or lag reset replaces the entire window. Batch high request
    // rates so Vue never needs to update a 200-row table for each response.
    function receive(event: MessageEvent) {
      try {
        const payload = JSON.parse(event.data)
        if (event.type === 'reset') {
          if (!Array.isArray(payload) || !payload.every(valid)) return close()
          buffer = payload.slice(0, limit)
        } else {
          if (!valid(payload)) return close()
          buffer.unshift(payload)
          if (buffer.length > limit) buffer.pop()
        }
        connection.value = 'live'
        timer ??= window.setTimeout(() => {
          rows.value = buffer.slice()
          timer = undefined
        }, 150)
      } catch { close() }
    }
    source.addEventListener('reset', receive)
    source.onmessage = receive
  }, {immediate: true})
  return {rows, connection, reconnect}
}
