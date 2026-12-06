import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import test from 'node:test'

const require = createRequire(import.meta.url)
const {
  applyAndroidSlimBuildGradle,
  applyAndroidSlimProguard,
  GRADLE_TASK_MARKER,
  PROGUARD_MARKER,
} = require('../plugins/withAndroidSlimRelease.cjs')

test('applyAndroidSlimBuildGradle wires syncAndroidWebViewAssets idempotently before preBuild', () => {
  const base = 'dependencies {\n    implementation("com.facebook.react:hermes-android")\n}\n'
  const once = applyAndroidSlimBuildGradle(base)
  assert.match(once, /tasks\.register\("syncAndroidWebViewAssets", Exec\)/)
  assert.match(once, /dependsOn\("syncAndroidWebViewAssets"\)/)
  assert.equal(once.split(GRADLE_TASK_MARKER).length - 1, 1)
  assert.equal(applyAndroidSlimBuildGradle(once), once)
})

test('applyAndroidSlimProguard preserves Rust JNI NativeBridge and Expo native modules idempotently', () => {
  const base = '# Existing proguard rules\n'
  const once = applyAndroidSlimProguard(base)
  assert.match(once, /-keep class com\.agentsdock\.v2\.core\.NativeBridge \{ \*; \}/)
  assert.match(once, /-keep class com\.zhengyiluo\.agentsdock\.\*\* \{ \*; \}/)
  assert.match(once, /-keep class expo\.modules\.\*\* \{ \*; \}/)
  assert.equal(once.split(PROGUARD_MARKER).length - 1, 1)
  assert.equal(applyAndroidSlimProguard(once), once)
})
