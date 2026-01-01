import { defineConfig } from 'vite'

export default defineConfig({
  // Relative base: the same build must work at `/`, `/gswiki/`, or any proxy prefix.
  base: './',
  server: {
    host: '127.0.0.1',
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:8080',
        changeOrigin: true
      }
    }
  },
  build: {
    rollupOptions: {
      output: {
        manualChunks: {
          three: ['three']
        }
      }
    }
  }
})
