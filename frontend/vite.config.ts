import { defineConfig } from 'vite'

export default defineConfig({
  server: {
    proxy: {
      '/health': 'http://127.0.0.1:8765',
      '/v1': 'http://127.0.0.1:8765',
    },
  },
  build: {
    target: 'es2022',
    outDir: 'dist',
    emptyOutDir: true,
  },
})
