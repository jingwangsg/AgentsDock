import { unlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const entrypoint = process.argv[2] ?? 'src/lib/history.test.ts'
const nativeMocks = process.argv.includes('--native-mocks')
const outfile = join(tmpdir(), `agentsdock-mobile-test-${process.pid}.mjs`)
const nativeAliases = new Map(Object.entries({
  zustand: 'tests/mocks/zustand.ts',
  'react-native': 'tests/mocks/react-native.ts',
  'expo-file-system': 'tests/mocks/expo-file-system.ts',
  'expo-notifications': 'tests/mocks/expo-notifications.ts',
  '@react-native-async-storage/async-storage': 'tests/mocks/async-storage.ts',
  'expo-secure-store': 'tests/mocks/secure-store.ts',
  '@react-native-community/netinfo': 'tests/mocks/netinfo.ts',
  'agentsdock-rust-core': 'tests/mocks/agentsdock-rust-core.ts',
}).map(([specifier, target]) => [specifier, resolve(target)]))
const alwaysAliases = new Map(Object.entries({
  'agentsdock-rust-core': 'tests/mocks/agentsdock-rust-core.ts',
}).map(([specifier, target]) => [specifier, resolve(target)]))
try {
  await build({
    entryPoints: [entrypoint],
    outfile,
    bundle: true,
    format: 'esm',
    platform: 'node',
    logLevel: 'silent',
    plugins: [{
      name: 'agentsdock-native-test-mocks',
      setup(context) {
        context.onResolve({ filter: /.*/ }, args => {
          const table = nativeMocks ? nativeAliases : alwaysAliases
          const path = table.get(args.path)
          return path ? { path } : undefined
        })
      },
    }],
  })
  await import(pathToFileURL(outfile).href)
} finally {
  await unlink(outfile).catch(() => undefined)
}
