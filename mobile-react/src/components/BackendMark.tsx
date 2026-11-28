import { Image, StyleSheet } from 'react-native'
import type { Backend } from '../types'

const BACKEND_MARK_SRC = {
  claude: require('../../assets/backend-claude.png'),
  codex: require('../../assets/backend-codex.png'),
  cursor: require('../../assets/backend-cursor.png'),
  gemini: require('../../assets/backend-gemini.png'),
} as const

export function BackendMark({ backend, size = 22 }: { backend: Backend; size?: number }) {
  return <Image source={BACKEND_MARK_SRC[backend]} resizeMode="contain" accessibilityIgnoresInvertColors style={[styles.mark, { width: size, height: size }]} />
}

const styles = StyleSheet.create({
  mark: { borderRadius: 6 },
})
