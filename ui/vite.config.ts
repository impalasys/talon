import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { realpathSync } from 'node:fs';

const __dirname = realpathSync(path.dirname(fileURLToPath(import.meta.url)));
const repoRoot = path.resolve(__dirname, '..');

export default defineConfig({
  // Keep Rolldown's HTML input and project root in the same path space.
  root: __dirname,
  plugins: [react()],
  build: {
    // The canonical source root can be read-only in a Bazel Linux sandbox.
    outDir: process.env.BAZEL_BINDIR ? path.resolve(process.cwd(), 'dist') : 'dist',
  },
  resolve: {
    // Linked chat sources and Bazel runfiles must share the app's React runtime.
    dedupe: ['react', 'react-dom'],
    alias: {
      '@': __dirname,
      '@impalasys/talon-chat': path.resolve(repoRoot, 'packages/talon-chat/src/index.ts'),
    },
  },
  server: {
    host: '0.0.0.0',
    port: 3000,
    allowedHosts: ['.trycloudflare.com'],
    fs: {
      allow: [repoRoot],
    },
  },
  preview: {
    host: '0.0.0.0',
    port: 3000,
  },
  define: {
    'process.env.NEXT_PUBLIC_GATEWAY_URL': JSON.stringify(
      process.env.VITE_GATEWAY_URL ?? process.env.NEXT_PUBLIC_GATEWAY_URL ?? '',
    ),
    'process.env.NEXT_PUBLIC_TALON_OBJECT_API_URL': JSON.stringify(
      process.env.VITE_TALON_OBJECT_API_URL ?? process.env.NEXT_PUBLIC_TALON_OBJECT_API_URL ?? '',
    ),
  },
});
