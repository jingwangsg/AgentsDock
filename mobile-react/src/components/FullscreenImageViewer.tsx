import { useCallback, useEffect, useMemo, type ReactNode } from 'react'
import { Pressable, StyleSheet, View, type LayoutChangeEvent, type StyleProp, type ViewStyle } from 'react-native'
import { Gesture, GestureDetector, GestureHandlerRootView } from 'react-native-gesture-handler'
import Animated, { cancelAnimation, runOnJS, useAnimatedStyle, useSharedValue, withSpring, withTiming } from 'react-native-reanimated'
import { X } from 'lucide-react-native'
import {
  clampImageViewerScale,
  clampImageViewerTranslation,
  IMAGE_VIEWER_DOUBLE_TAP_SCALE,
  IMAGE_VIEWER_MIN_SCALE,
  imageViewerIsZoomed,
  imageViewerPinchTranslation,
  shouldDismissImageViewer,
} from '../lib/image-viewer-gesture'
import { usePalette } from '../theme'

const SPRING_BACK = { damping: 22, stiffness: 240 }
const ZOOM_TIMING = { duration: 160 }

export function SwipeDismissImage({
  children,
  onDismiss,
  testID,
  gestureTestID,
  style,
  resetKey,
}: {
  children: ReactNode
  onDismiss?: () => void
  testID: string
  gestureTestID: string
  style?: StyleProp<ViewStyle>
  resetKey?: string
}) {
  const viewportWidth = useSharedValue(0)
  const viewportHeight = useSharedValue(0)
  const scale = useSharedValue(IMAGE_VIEWER_MIN_SCALE)
  const translateX = useSharedValue(0)
  const translateY = useSharedValue(0)
  const dismissY = useSharedValue(0)
  const pinchStartScale = useSharedValue(IMAGE_VIEWER_MIN_SCALE)
  const pinchScaleAnchor = useSharedValue(1)
  const pinchStartX = useSharedValue(0)
  const pinchStartY = useSharedValue(0)
  const pinchStartFocalX = useSharedValue(0)
  const pinchStartFocalY = useSharedValue(0)
  const pinchActive = useSharedValue(false)
  const pinchPaused = useSharedValue(false)
  const panStartX = useSharedValue(0)
  const panStartY = useSharedValue(0)
  const panOwnsZoom = useSharedValue(false)
  const dismissEnabled = Boolean(onDismiss)
  const dismiss = useCallback(() => onDismiss?.(), [onDismiss])
  const resetZoom = useCallback((animated: boolean) => {
    cancelAnimation(scale)
    cancelAnimation(translateX)
    cancelAnimation(translateY)
    cancelAnimation(dismissY)
    scale.value = animated ? withTiming(IMAGE_VIEWER_MIN_SCALE, ZOOM_TIMING) : IMAGE_VIEWER_MIN_SCALE
    translateX.value = animated ? withTiming(0, ZOOM_TIMING) : 0
    translateY.value = animated ? withTiming(0, ZOOM_TIMING) : 0
    dismissY.value = animated ? withSpring(0, SPRING_BACK) : 0
    pinchActive.value = false
    pinchPaused.value = false
  }, [dismissY, pinchActive, pinchPaused, scale, translateX, translateY])
  const handleLayout = useCallback((event: LayoutChangeEvent) => {
    const width = Math.max(0, event.nativeEvent.layout.width)
    const height = Math.max(0, event.nativeEvent.layout.height)
    if (Math.abs(viewportWidth.value - width) <= 0.5 && Math.abs(viewportHeight.value - height) <= 0.5) return
    viewportWidth.value = width
    viewportHeight.value = height
    resetZoom(false)
  }, [resetZoom, viewportHeight, viewportWidth])

  useEffect(() => {
    resetZoom(false)
  }, [resetKey, resetZoom])

  const pinchGesture = useMemo(() => Gesture.Pinch()
    .withTestId(`${gestureTestID}-pinch`)
    .cancelsTouchesInView(false)
    .onStart(event => {
      cancelAnimation(scale)
      cancelAnimation(translateX)
      cancelAnimation(translateY)
      cancelAnimation(dismissY)
      pinchActive.value = true
      pinchPaused.value = false
      dismissY.value = 0
      pinchStartScale.value = scale.value
      pinchScaleAnchor.value = Number.isFinite(event.scale) && event.scale > 0 ? event.scale : 1
      pinchStartX.value = translateX.value
      pinchStartY.value = translateY.value
      pinchStartFocalX.value = event.focalX
      pinchStartFocalY.value = event.focalY
    })
    .onUpdate(event => {
      if (!pinchActive.value) return
      if (event.numberOfPointers === 1) {
        // Android keeps PinchGestureHandler active after one finger lifts and
        // snaps focalX/focalY to the remaining finger; hold the 2-finger frame.
        pinchPaused.value = true
        return
      }
      const eventScale = Number.isFinite(event.scale) && event.scale > 0 ? event.scale : 1
      if (pinchPaused.value) {
        pinchPaused.value = false
        pinchStartScale.value = scale.value
        pinchScaleAnchor.value = eventScale
        pinchStartX.value = translateX.value
        pinchStartY.value = translateY.value
        pinchStartFocalX.value = event.focalX
        pinchStartFocalY.value = event.focalY
        return
      }
      const nextScale = clampImageViewerScale(pinchStartScale.value * (eventScale / pinchScaleAnchor.value))
      translateX.value = imageViewerPinchTranslation(
        pinchStartX.value,
        event.focalX,
        viewportWidth.value,
        pinchStartScale.value,
        nextScale,
        pinchStartFocalX.value,
      )
      translateY.value = imageViewerPinchTranslation(
        pinchStartY.value,
        event.focalY,
        viewportHeight.value,
        pinchStartScale.value,
        nextScale,
        pinchStartFocalY.value,
      )
      scale.value = nextScale
    })
    .onEnd(() => {
      pinchActive.value = false
      pinchPaused.value = false
      if (!imageViewerIsZoomed(scale.value)) {
        scale.value = withSpring(IMAGE_VIEWER_MIN_SCALE, SPRING_BACK)
        translateX.value = withSpring(0, SPRING_BACK)
        translateY.value = withSpring(0, SPRING_BACK)
        return
      }
      translateX.value = withSpring(clampImageViewerTranslation(translateX.value, viewportWidth.value, scale.value), SPRING_BACK)
      translateY.value = withSpring(clampImageViewerTranslation(translateY.value, viewportHeight.value, scale.value), SPRING_BACK)
    })
    .onFinalize((_event, success) => {
      if (success || !pinchActive.value) return
      pinchActive.value = false
      pinchPaused.value = false
      cancelAnimation(scale)
      cancelAnimation(translateX)
      cancelAnimation(translateY)
      dismissY.value = withSpring(0, SPRING_BACK)
      if (!imageViewerIsZoomed(scale.value)) {
        scale.value = withSpring(IMAGE_VIEWER_MIN_SCALE, SPRING_BACK)
        translateX.value = withSpring(0, SPRING_BACK)
        translateY.value = withSpring(0, SPRING_BACK)
        return
      }
      translateX.value = withSpring(clampImageViewerTranslation(translateX.value, viewportWidth.value, scale.value), SPRING_BACK)
      translateY.value = withSpring(clampImageViewerTranslation(translateY.value, viewportHeight.value, scale.value), SPRING_BACK)
    }), [
    dismissY,
    gestureTestID,
    pinchActive,
    pinchPaused,
    pinchScaleAnchor,
    pinchStartFocalX,
    pinchStartFocalY,
    pinchStartScale,
    pinchStartX,
    pinchStartY,
    scale,
    translateX,
    translateY,
    viewportHeight,
    viewportWidth,
  ])

  const doubleTapGesture = useMemo(() => Gesture.Tap()
    .withTestId(`${gestureTestID}-double-tap`)
    .numberOfTaps(2)
    .maxDistance(24)
    .cancelsTouchesInView(false)
    .onEnd((event, success) => {
      if (!success || pinchActive.value || event.numberOfPointers > 1) return
      cancelAnimation(scale)
      cancelAnimation(translateX)
      cancelAnimation(translateY)
      cancelAnimation(dismissY)
      dismissY.value = withSpring(0, SPRING_BACK)
      if (imageViewerIsZoomed(scale.value)) {
        scale.value = withTiming(IMAGE_VIEWER_MIN_SCALE, ZOOM_TIMING)
        translateX.value = withTiming(0, ZOOM_TIMING)
        translateY.value = withTiming(0, ZOOM_TIMING)
        return
      }
      scale.value = withTiming(IMAGE_VIEWER_DOUBLE_TAP_SCALE, ZOOM_TIMING)
      translateX.value = withTiming(
        imageViewerPinchTranslation(0, event.x, viewportWidth.value, IMAGE_VIEWER_MIN_SCALE, IMAGE_VIEWER_DOUBLE_TAP_SCALE),
        ZOOM_TIMING,
      )
      translateY.value = withTiming(
        imageViewerPinchTranslation(0, event.y, viewportHeight.value, IMAGE_VIEWER_MIN_SCALE, IMAGE_VIEWER_DOUBLE_TAP_SCALE),
        ZOOM_TIMING,
      )
    }), [dismissY, gestureTestID, pinchActive, scale, translateX, translateY, viewportHeight, viewportWidth])

  const panGesture = useMemo(() => Gesture.Pan()
    .withTestId(gestureTestID)
    .minPointers(1)
    .maxPointers(1)
    .minDistance(6)
    .cancelsTouchesInView(false)
    .onStart(() => {
      if (pinchActive.value) return
      cancelAnimation(translateX)
      cancelAnimation(translateY)
      cancelAnimation(dismissY)
      panOwnsZoom.value = imageViewerIsZoomed(scale.value)
      panStartX.value = translateX.value
      panStartY.value = translateY.value
      dismissY.value = 0
    })
    .onUpdate(event => {
      if (pinchActive.value) {
        // A second finger can join after this one-finger recognizer became
        // active. Pinch exclusively owns transforms until it finalizes.
        dismissY.value = 0
        return
      }
      if (panOwnsZoom.value) {
        translateX.value = clampImageViewerTranslation(panStartX.value + event.translationX, viewportWidth.value, scale.value)
        translateY.value = clampImageViewerTranslation(panStartY.value + event.translationY, viewportHeight.value, scale.value)
        return
      }
      dismissY.value = dismissEnabled ? Math.max(0, event.translationY) : 0
    })
    .onEnd(event => {
      if (pinchActive.value) {
        dismissY.value = withSpring(0, SPRING_BACK)
        return
      }
      if (panOwnsZoom.value || imageViewerIsZoomed(scale.value)) {
        translateX.value = withSpring(clampImageViewerTranslation(translateX.value, viewportWidth.value, scale.value), SPRING_BACK)
        translateY.value = withSpring(clampImageViewerTranslation(translateY.value, viewportHeight.value, scale.value), SPRING_BACK)
        return
      }
      if (dismissEnabled && shouldDismissImageViewer(event.translationX, event.translationY, event.velocityY)) {
        runOnJS(dismiss)()
        return
      }
      dismissY.value = withSpring(0, SPRING_BACK)
    })
    .onFinalize((_event, success) => {
      if (!success) dismissY.value = withSpring(0, SPRING_BACK)
    }), [dismiss, dismissEnabled, dismissY, gestureTestID, panOwnsZoom, panStartX, panStartY, pinchActive, scale, translateX, translateY, viewportHeight, viewportWidth])

  const imageGesture = useMemo(
    () => Gesture.Simultaneous(pinchGesture, Gesture.Race(panGesture, doubleTapGesture)),
    [doubleTapGesture, panGesture, pinchGesture],
  )
  const animatedStyle = useAnimatedStyle(() => ({
    opacity: Math.max(0.45, 1 - dismissY.value / 360),
    transform: [
      { translateX: translateX.value },
      { translateY: translateY.value + dismissY.value },
      { scale: scale.value },
    ],
  }))

  // load-bearing: Android React Native <Modal> opens a separate native Dialog
  // window outside App.tsx's root, so RNGH gestures inside modals need a local
  // GestureHandlerRootView (no-op when already nested under a root view).
  return <GestureHandlerRootView onLayout={handleLayout} style={[style, styles.zoomViewport]}>
    <GestureDetector gesture={imageGesture}>
      {/* Attach GestureDetector to an untransformed viewport view so focalX/Y stay in stable viewport coordinates. */}
      <View collapsable={false} style={StyleSheet.absoluteFill}>
        <Animated.View collapsable={false} testID={testID} style={[StyleSheet.absoluteFill, animatedStyle]}>
          {children}
        </Animated.View>
      </View>
    </GestureDetector>
  </GestureHandlerRootView>
}

export function SwipeDismissVideoSurface({
  onDismiss,
  testID,
  gestureTestID,
  style,
}: {
  onDismiss: () => void
  testID: string
  gestureTestID: string
  style?: StyleProp<ViewStyle>
}) {
  const dismissGesture = useMemo(() => Gesture.Pan()
    .withTestId(gestureTestID)
    .minPointers(1)
    .maxPointers(1)
    .activeOffsetY(8)
    .failOffsetY(-12)
    .failOffsetX([-96, 96])
    .cancelsTouchesInView(false)
    .onEnd(event => {
      if (shouldDismissImageViewer(event.translationX, event.translationY, event.velocityY)) {
        runOnJS(onDismiss)()
      }
    }), [gestureTestID, onDismiss])

  return <GestureDetector gesture={dismissGesture}>
    <View collapsable={false} testID={testID} style={style} />
  </GestureDetector>
}

export function FullscreenViewerCloseButton({ onPress, label, testID }: { onPress: () => void; label: string; testID: string }) {
  const colors = usePalette()
  return <Pressable
    accessibilityRole="button"
    accessibilityLabel={label}
    testID={testID}
    hitSlop={6}
    onPress={onPress}
    style={({ pressed }) => [styles.close, { backgroundColor: colors.raised, borderColor: colors.border, opacity: pressed ? 0.65 : 1 }]}
  >
    <X size={22} color={colors.text} strokeWidth={2.2} />
  </Pressable>
}

const styles = StyleSheet.create({
  close: { width: 48, height: 48, flexShrink: 0, borderRadius: 24, borderWidth: StyleSheet.hairlineWidth, alignItems: 'center', justifyContent: 'center' },
  zoomViewport: { overflow: 'hidden' },
})
