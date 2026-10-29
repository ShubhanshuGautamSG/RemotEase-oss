import { useEffect, useState } from 'react'
import { api, type JobEventFrame, type JobView as JobRow, type StepState, errorText } from '../api'

const MAX_LOG_LINES = 2000

/** Replace-or-append the named step entry — the same merge shape `'state'`
 * frames already use for `job.state`, applied to the `steps` array. */
function upsertStep(steps: StepState[], frame: { name: string; status: StepState['status'] }): StepState[] {
  const idx = steps.findIndex((s) => s.name === frame.name)
  return idx >= 0
    ? steps.map((s, i) => (i === idx ? { ...s, status: frame.status } : s))
    : [...steps, { name: frame.name, status: frame.status }]
}

/** Live job stream: mints a `WS /ws/jobs/{id}` ticket, merges the durable
 * log backlog with whatever the socket delivers before the fetch resolves,
 * and tracks the job's state/steps/result as they change. Extracted
 * verbatim from `JobView.tsx`'s original effect — see that file's history
 * for the detailed WS/backlog-overlap reasoning. */
export function useJobStream(jobId: number) {
  const [job, setJob] = useState<JobRow | null>(null)
  const [logs, setLogs] = useState<string[]>([])
  const [result, setResult] = useState<unknown>(null)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    let closed = false
    // The WS only carries lines emitted after subscribe, so anything the
    // job logged before this page opened — like the order details a
    // provision job writes before its `create` approval checkpoint — is
    // backfilled from the durable log. WS lines that arrive before the
    // fetch resolves are buffered and appended after it.
    let backlogReady = false
    let backlog: string[] | null = null
    const buffered: string[] = []
    let socket: WebSocket | null = null
    // The socket needs a single-use ticket minted first — an async hop,
    // so a socket that lands after teardown is closed instead of bound.
    // Subscribe BEFORE reading history: the stream only carries lines
    // emitted after subscribe, so fetching history first would leave a
    // gap (mint round trip included) where lines reach neither source.
    void (async () => {
      try {
        const s = await api.jobSocket(jobId)
        if (closed) {
          s.close()
          return
        }
        socket = s
        s.onmessage = async (ev) => {
          if (closed) return
          let frame: JobEventFrame
          try {
            frame = JSON.parse(String(ev.data)) as JobEventFrame
          } catch {
            return
          }
          switch (frame.kind) {
            case 'snapshot':
              setJob(frame.job)
              break
            case 'log':
              if (backlogReady) {
                setLogs((prev) => [...prev, frame.line].slice(-MAX_LOG_LINES))
              } else {
                buffered.push(frame.line)
              }
              break
            case 'state': {
              setJob((prev) => (prev ? { ...prev, state: frame.state } : prev))
              if (frame.state.state === 'done') {
                try {
                  const r = await api.jobResult(jobId)
                  if (!closed && r.result !== null) setResult(r.result)
                } catch {
                  // a finished job may have no result — fine
                }
              }
              break
            }
            case 'step':
              setJob((prev) => (prev ? { ...prev, steps: upsertStep(prev.steps, frame) } : prev))
              break
            case 'error':
              setError(frame.message ?? frame.code)
              break
          }
        }
      } catch (e) {
        // A failed ticket mint (e.g. expired session) surfaces as an
        // error, not a silently dead stream.
        if (!closed) {
          setError(errorText(e))
        }
      }
      // History reads AFTER the socket is bound, so lines emitted during
      // the mint reach the buffered stream and lines before the fetch are
      // in the backlog — the overlap merge drops whatever sits in both.
      // On mint failure history still loads: the static log is better
      // than nothing.
      api
        .jobLog(jobId)
        .then((r) => {
          if (closed) return
          const hist = r.lines
          let overlap = 0
          for (let k = Math.min(hist.length, buffered.length); k > 0; k--) {
            if (hist.slice(-k).join('\n') === buffered.slice(0, k).join('\n')) {
              overlap = k
              break
            }
          }
          backlog = [...hist, ...buffered.slice(overlap)].slice(-MAX_LOG_LINES)
          backlogReady = true
          setLogs(backlog)
        })
        .catch(() => {
          // The backlog is best-effort: the live stream still shows new lines.
          backlogReady = true
          backlog = buffered.slice(-MAX_LOG_LINES)
          if (!closed && backlog.length > 0) setLogs(backlog)
        })
    })()
    api.getJob(jobId).then(setJob).catch((e) => {
      setError(errorText(e))
    })
    // A job that finished before this page opened keeps its result in
    // `result:<id>` — fetch it once so the preview renders without a stream.
    api.jobResult(jobId)
      .then((r) => {
        if (!closed && r.result !== null) setResult(r.result)
      })
      .catch(() => {})
    return () => {
      closed = true
      socket?.close()
    }
  }, [jobId])

  return { job, logs, result, error, setError }
}
