import { describe, expect, it, vi } from 'vitest'
import type { ChatEvent } from '../api'
import { parseChatStream } from './stream'

function readerFrom(chunks: Uint8Array[]): ReadableStreamDefaultReader<Uint8Array> {
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(chunk)
      controller.close()
    },
  })
  return stream.getReader()
}

describe('parseChatStream', () => {
  it('parses frames split across arbitrary UTF-8 chunk boundaries', async () => {
    const bytes = new TextEncoder().encode(
      'data: {"type":"delta","text":"héllo 🌿"}\r\n\r\ndata: {"type":"done"}\r\n\r\n',
    )
    const chunks = Array.from(bytes, (_, index) => bytes.slice(index, index + 1))
    const events: ChatEvent[] = []

    await parseChatStream(readerFrom(chunks), (event) => events.push(event))

    expect(events).toEqual([
      { type: 'delta', text: 'héllo 🌿' },
      { type: 'done' },
    ])
  })

  it('dispatches multiple events from one chunk and flushes an unterminated final frame', async () => {
    const reader = readerFrom([
      new TextEncoder().encode(
        'data: {"type":"delta","text":"first"}\n\ndata: {"type":"error","message":"stopped"}',
      ),
    ])
    const events: ChatEvent[] = []

    await parseChatStream(reader, (event) => events.push(event))

    expect(events).toEqual([
      { type: 'delta', text: 'first' },
      { type: 'error', message: 'stopped' },
    ])
  })

  it('ignores malformed and undocumented event frames', async () => {
    const reader = readerFrom([
      new TextEncoder().encode(
        'data: not-json\n\n' +
          'data: {"type":"tool_call","tool":"remotease"}\n\n' +
          'event: ignored\n\n' +
          'data: {"type":"done"}\n\n',
      ),
    ])
    const onEvent = vi.fn()

    await parseChatStream(reader, onEvent)

    expect(onEvent).toHaveBeenCalledTimes(1)
    expect(onEvent).toHaveBeenCalledWith({ type: 'done' })
  })
})
