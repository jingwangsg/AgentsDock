import { useState } from 'react'
import { DeviceEventEmitter } from './react-native'

export const SafeAreaView = 'SafeAreaView'
export const useSafeAreaInsets = () => ({ top: 0, right: 0, bottom: 0, left: 0 })
// Selectable AppText renders UITextView on iOS; as a 'Text' host it stays readable to text queries.
export const UITextView = 'Text'
export const Svg = 'Svg'
export default Svg
export const Circle = 'Circle'
export const Path = 'Path'
export const Rect = 'Rect'
export const Line = 'Line'
export const Polyline = 'Polyline'
export const Polygon = 'Polygon'
export const G = 'G'
export const KeyboardController = { async dismiss(_options?: unknown) {}, isVisible: () => false }
export const KeyboardAvoidingView = 'KeyboardAvoidingView'
export const useGenericKeyboardHandler = () => {}
export const useReanimatedKeyboardAnimation = () => ({ height: { value: 0 }, progress: { value: 0 } })
export let mockImagePickerResult: { canceled: boolean; assets: Array<{ uri: string; fileName?: string; mimeType?: string }> } = { canceled: true, assets: [] }
export function setMockImagePickerResult(next: typeof mockImagePickerResult): void { mockImagePickerResult = next }
export async function launchImageLibraryAsync() { return mockImagePickerResult }
export let mockDocumentPickerResult: { canceled: boolean; assets: Array<{ uri: string; name: string; mimeType?: string }> } = { canceled: true, assets: [] }
export function setMockDocumentPickerResult(next: typeof mockDocumentPickerResult): void { mockDocumentPickerResult = next }
export async function getDocumentAsync() { return mockDocumentPickerResult }
// react-native-screens: the material overlay host draws through it.
export const FullWindowOverlay = 'FullWindowOverlay'
// expo-font: the material fonts load at once.
export async function loadAsync(_fonts: unknown) {}
export const VideoView = 'VideoView'
export function useVideoPlayer() {
  const [player] = useState(() => ({
    ...DeviceEventEmitter, status: 'idle', playing: false, duration: 0, pause() {}, async replaceAsync() {},
  }))
  return player
}
// FilePreview's Markdown, zoomable-image and editor children, as host elements.
export const MarkdownContent = 'MarkdownContent'
export const SwipeDismissImage = 'SwipeDismissImage'
export const FullscreenViewerCloseButton = 'FullscreenViewerCloseButton'
export const MobileCodeEditor = 'MobileCodeEditor'
export const SideChatButton = 'SideChatButton'
export const SideChatSheet = 'SideChatSheet'
