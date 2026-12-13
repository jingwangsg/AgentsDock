import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { loadEnv } from 'electron-vite'

// The native shell packages only the renderer. Other Electron builds can replace
// out/renderer, so validate its contents as well as the source and Vite environment.
const stamp = '../v2/target/wk-renderer.sha256'
const output = 'out/renderer'
const inputs = [
  'src/renderer', 'src/shared', 'electron.vite.config.ts', 'tsconfig.json',
  'package.json', 'pnpm-lock.yaml', 'pnpm-workspace.yaml', 'node_modules/.modules.yaml', 'patches',
  'scripts/build-wk-renderer.mjs',
]

function digest(paths) {
  const hash = createHash('sha256')
  function add(path) {
    if (statSync(path).isDirectory()) {
      for (const name of readdirSync(path).sort()) add(join(path, name))
    } else {
      hash.update(path).update('\0').update(createHash('sha256').update(readFileSync(path)).digest())
    }
  }
  for (const path of paths) if (existsSync(path)) add(path)
  return hash.digest('hex')
}

const env = loadEnv('production')
const inputHash = createHash('sha256').update(digest(inputs))
  .update(JSON.stringify([process.version, process.env.NODE_ENV, Object.entries(env).sort()])).digest('hex')
if (existsSync(stamp) && existsSync(output + '/index.html') &&
    readFileSync(stamp, 'utf8') === inputHash + digest([output])) {
  console.log('Reusing verified WKWebView renderer')
} else {
  rmSync(stamp, { force: true })
  execFileSync('./node_modules/.bin/electron-vite', ['build'], { stdio: 'inherit' })
  writeFileSync(stamp, inputHash + digest([output]))
}
