import { defineConfig } from 'vitest/config'
import react from '@vitejs/plugin-react'

// Dev mode: run `remotease serve` (binds 127.0.0.1:7480), start `npm run dev`
// here, and open the app via REMOTEASE_UI_DEV=http://localhost:5173 — the API
// server redirects non-/api requests to Vite, and Vite proxies /api + /ws
// back to the API server.
export default defineConfig({
  plugins: [react()],
  server: {
    proxy: {
      '/api': 'http://127.0.0.1:7480',
      '/ws': { target: 'ws://127.0.0.1:7480', ws: true },
    },
  },
  test: {
    environment: 'jsdom',
    globals: true,
    setupFiles: ['./src/test/setup.ts'],
    css: false,
  },
})
