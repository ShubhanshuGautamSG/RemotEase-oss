import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { App } from './App'
import { ErrorBoundary } from './ErrorBoundary'
import { Toaster } from './ui'
import { initTheme } from './theme'
import { registerServiceWorker, UpdateReady } from './pwa'
import './ui/tokens.css'
import './styles.css'

initTheme()

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
    <Toaster />
    <UpdateReady />
  </StrictMode>,
)

registerServiceWorker()
