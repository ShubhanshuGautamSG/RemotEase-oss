import type { ChatEvent } from '../api'

const MAX_EVENT_CHARS = 1_000_000

function decodeEvent(data: string): ChatEvent | undefined {
  try {
    const value: unknown = JSON.parse(data)
    if (!value || typeof value !== 'object') return undefined
    const event = value as Record<string, unknown>
    if (event.type === 'delta' && typeof event.text === 'string')
      return { type: 'delta', text: event.text }
    if (event.type === 'done') return { type: 'done' }
    if (event.type === 'error' && typeof event.message === 'string')
      return { type: 'error', message: event.message }
  } catch {
    // Ignore malformed or unsupported frames; never interpret model markup.
  }
  return undefined
}

export async function parseChatStream(
  reader: ReadableStreamDefaultReader<Uint8Array>,
  onEvent: (event: ChatEvent) => void,
): Promise<void> {
  const decoder = new TextDecoder()
  let buffer = ''
  let dataLines: string[] = []
  let eventChars = 0
  let oversized = false

  const dispatch = () => {
    if (!oversized && dataLines.length > 0) {
      const event = decodeEvent(dataLines.join('\n'))
      if (event) onEvent(event)
    }
    dataLines = []
    eventChars = 0
    oversized = false
  }

  const processLine = (rawLine: string) => {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine
    if (line === '') {
      dispatch()
      return
    }
    if (line.startsWith(':')) return

    const separator = line.indexOf(':')
    const field = separator < 0 ? line : line.slice(0, separator)
    if (field !== 'data' || oversized) return
    let value = separator < 0 ? '' : line.slice(separator + 1)
    if (value.startsWith(' ')) value = value.slice(1)
    eventChars += value.length
    if (eventChars > MAX_EVENT_CHARS) {
      oversized = true
      dataLines = []
      return
    }
    dataLines.push(value)
  }

  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done) break
      buffer += decoder.decode(value, { stream: true })
      let newline = buffer.indexOf('\n')
      while (newline >= 0) {
        processLine(buffer.slice(0, newline))
        buffer = buffer.slice(newline + 1)
        newline = buffer.indexOf('\n')
      }
      if (buffer.length > MAX_EVENT_CHARS) {
        buffer = ''
        dataLines = []
        oversized = true
      }
    }

    buffer += decoder.decode()
    if (buffer.length > 0) processLine(buffer)
    dispatch()
  } finally {
    reader.releaseLock()
  }
}
