import { useEffect, useRef, useState } from 'react'
import { Terminal as XTerm } from '@xterm/xterm'
import { FitAddon } from '@xterm/addon-fit'
import '@xterm/xterm/css/xterm.css'
import { ApiError, api, type CliKind } from '../api'

const CLIS: { kind: CliKind; label: string }[] = [
  { kind: 'claude', label: 'Claude Code' },
  { kind: 'devin', label: 'Devin' },
  { kind: 'aider', label: 'Aider' },
  { kind: 'sh', label: 'sh' },
]

/** Agent shell: pick a CLI, `POST /api/shells` spawns it under a PTY, and
 * `WS /ws/shells/{id}` bridges binary frames to xterm.js. A missing CLI
 * comes back `cli_not_installed` with an install hint. */
export function Terminal() {
  const [cli, setCli] = useState<CliKind>('claude')
  const [shellId, setShellId] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [hint, setHint] = useState<string | null>(null)
  const hostRef = useRef<HTMLDivElement>(null)
  const termRef = useRef<XTerm | null>(null)
  const socketRef = useRef<WebSocket | null>(null)

  // Clean up the live shell when the view unmounts or a new one opens.
  useEffect(() => {
    return () => {
      socketRef.current?.close()
      socketRef.current = null
      termRef.current?.dispose()
      termRef.current = null
    }
  }, [])

  async function open() {
    setError(null)
    setHint(null)
    socketRef.current?.close()
    termRef.current?.dispose()
    termRef.current = null
    if (shellId) {
      void api.closeShell(shellId).catch(() => {})
      setShellId(null)
    }
    try {
      const { id } = await api.openShell(cli)
      setShellId(id)
      attach(id)
    } catch (e) {
      if (e instanceof ApiError) {
        setError(e.message)
        if (e.code === 'cli_not_installed' && typeof e.details.install_hint === 'string') {
          setHint(e.details.install_hint)
        }
      } else {
        setError(String(e))
      }
    }
  }

  function attach(id: string) {
    const host = hostRef.current
    if (!host) return
    const term = new XTerm({ convertEol: true })
    const fit = new FitAddon()
    term.loadAddon(fit)
    term.open(host)
    fit.fit()
    termRef.current = term

    const socket = api.shellSocket(id)
    socket.binaryType = 'arraybuffer'
    socket.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        term.write(ev.data)
      } else {
        term.write(new Uint8Array(ev.data as ArrayBuffer))
      }
    }
    socket.onclose = () => term.write('\r\n[connection closed]\r\n')
    socket.onerror = () => setError('terminal connection failed')
    term.onData((data) => socket.send(data))
    socketRef.current = socket

    const sendSize = () => {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(JSON.stringify({ resize: { cols: term.cols, rows: term.rows } }))
      }
    }
    const onResize = () => {
      fit.fit()
      sendSize()
    }
    socket.onopen = () => sendSize()
    window.addEventListener('resize', onResize)
    socket.addEventListener('close', () => window.removeEventListener('resize', onResize))
  }

  return (
    <section>
      <h2>Agent shell</h2>
      <div className="terminal-picker">
        {CLIS.map((c) => (
          <label key={c.kind}>
            <input
              type="radio"
              name="cli"
              value={c.kind}
              checked={cli === c.kind}
              onChange={() => setCli(c.kind)}
            />
            {c.label}
          </label>
        ))}
        <button onClick={open}>{shellId ? 'Reconnect' : 'Open shell'}</button>
      </div>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {hint && <p className="notice">{hint}</p>}
      <div ref={hostRef} className="terminal-host" />
    </section>
  )
}
