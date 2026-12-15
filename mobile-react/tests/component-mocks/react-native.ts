// Only the native rendering boundary is replaced. Components, React effects,
// and the subscribing application-store interface still run in these tests.
import { createElement } from 'react'

export const View = 'View'
export const Text = 'Text'
export const TextInput = 'TextInput'
export const Pressable = 'Pressable'
export const ScrollView = 'ScrollView'
export const RefreshControl = 'RefreshControl'
export const Switch = 'Switch'
export const ActivityIndicator = 'ActivityIndicator'
export const KeyboardAvoidingView = 'KeyboardAvoidingView'
export const Image = 'Image'
export const TouchableOpacity = 'TouchableOpacity'

export function FlatList<T>({ data = [], renderItem, keyExtractor, ListEmptyComponent, ListFooterComponent, ...props }: {
  data?: readonly T[]
  renderItem?: (info: { item: T; index: number }) => unknown
  keyExtractor?: (item: T, index: number) => string
  ListEmptyComponent?: unknown
  ListFooterComponent?: unknown
  [key: string]: unknown
}) {
  const items = data.length && renderItem
    ? data.map((item, index) => createElement('FlatListItem', { key: keyExtractor ? keyExtractor(item, index) : String(index) }, renderItem({ item, index }) as never))
    : ListEmptyComponent ?? null
  return createElement('FlatList', props, items as never, ListFooterComponent as never)
}

export function Modal({ visible = true, ...props }: Record<string, unknown>) {
  return visible ? createElement('Modal', props) : null
}

export const Platform = {
  OS: 'ios',
  select<T>(choices: { ios?: T; default?: T }): T | undefined { return choices.ios ?? choices.default },
}
export const StyleSheet = {
  create<T>(styles: T): T { return styles },
  flatten(style: unknown): Record<string, unknown> | undefined {
    if (Array.isArray(style)) return Object.assign({}, ...style.map(value => StyleSheet.flatten(value)))
    return style && typeof style === 'object' ? style as Record<string, unknown> : undefined
  },
  hairlineWidth: 1,
  absoluteFillObject: { position: 'absolute', top: 0, right: 0, bottom: 0, left: 0 },
}
export const useColorScheme = () => 'dark'
let windowSize = { width: 390, height: 844 }
export const useWindowDimensions = () => ({ ...windowSize, scale: 3, fontScale: 1 })
/** Tests that size content to the window (a phone in landscape) set it before rendering. */
export function __setWindowSize(size: { width: number; height: number }) { windowSize = size }
export const Keyboard = {
  dismiss() {},
  isVisible: () => false,
  metrics: () => undefined,
  addListener(_event: string, _callback: unknown) { return { remove() {} } },
}
export const BackHandler = {
  addEventListener(_event: string, _callback: () => boolean) { return { remove() {} } },
}
export const PanResponder = { create: () => ({ panHandlers: {} }) }
// Animations finish at once; Animated.View is a host like View.
class AnimatedValue { constructor(public value: number) {} }
const finished = { start(callback?: (result: { finished: boolean }) => void) { callback?.({ finished: true }) } }
export const Animated = { Value: AnimatedValue, View: 'Animated.View', timing: () => finished, parallel: () => finished }
export const Easing = { linear: (t: number) => t, bezier: () => (t: number) => t }
export const Linking = { async openURL(_url: string) {} }

type AlertButton = { text?: string; style?: string; onPress?: () => void }
type AlertOptions = { cancelable?: boolean; onDismiss?: () => void }
type AlertCall = { title: string; message?: string; buttons?: AlertButton[]; options?: AlertOptions }
const alerts: AlertCall[] = []
export const Alert = {
  alert(title: string, message?: string, buttons?: AlertButton[], options?: AlertOptions) {
    alerts.push({ title, message, buttons, options })
  },
  __calls: alerts,
  __reset() { alerts.length = 0 },
}

const announcements: string[] = []
export const AccessibilityInfo = {
  announceForAccessibility(message: string) { announcements.push(message) },
  __calls: announcements,
  __reset() { announcements.length = 0 },
}

const appStateListeners = new Set<(state: string) => void>()
export const AppState = {
  currentState: 'active',
  addEventListener(_event: string, callback: (state: string) => void) {
    appStateListeners.add(callback)
    return { remove() { appStateListeners.delete(callback) } }
  },
  __emitAppState(state: string) {
    AppState.currentState = state
    for (const callback of appStateListeners) callback(state)
  },
}

const deviceEventListeners = new Map<string, Set<(payload: unknown) => void>>()
export const DeviceEventEmitter = {
  addListener(event: string, callback: (payload: unknown) => void) {
    let listeners = deviceEventListeners.get(event)
    if (!listeners) deviceEventListeners.set(event, listeners = new Set())
    listeners.add(callback)
    return { remove() { listeners.delete(callback) } }
  },
  emit(event: string, payload?: unknown) {
    for (const callback of deviceEventListeners.get(event) ?? []) callback(payload)
  },
}
