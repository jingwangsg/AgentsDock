import assert from 'node:assert/strict'
import React from 'react'
import { act, create, type ReactTestInstance, type ReactTestRenderer } from 'react-test-renderer'
import { SwipeDismissImage } from '../src/components/FullscreenImageViewer'
import type { MockGesture } from './component-mocks/gesture-handler'

function collectGestures(gesture: MockGesture): MockGesture[] {
  if (!gesture.gestures) return [gesture]
  return gesture.gestures.flatMap(collectGestures)
}

function readTransform(renderer: ReactTestRenderer, testID: string): { translateX: number; translateY: number; scale: number; opacity: number } {
  const animated = renderer.root.find(node => node.type === 'AnimatedView' && node.props.testID === testID)
  const styleEntries = Array.isArray(animated.props.style) ? animated.props.style : [animated.props.style]
  const resolver = styleEntries.find((entry): entry is () => { opacity: number; transform: Array<Record<string, number>> } => typeof entry === 'function')
  assert.ok(resolver, 'AnimatedView must receive an animated style resolver')
  const resolved = resolver()
  const merged = Object.assign({}, ...resolved.transform)
  return {
    translateX: merged.translateX,
    translateY: merged.translateY,
    scale: merged.scale,
    opacity: resolved.opacity,
  }
}

function findGesture(renderer: ReactTestRenderer, testId: string): MockGesture {
  const detector = renderer.root.find(node => node.type === 'GestureDetector')
  const found = collectGestures(detector.props.gesture as MockGesture).find(gesture => gesture.testId === testId)
  assert.ok(found, `expected gesture ${testId}`)
  return found
}

async function runTests() {
  let dismissed = 0
  let renderer!: ReactTestRenderer
  await act(async () => {
    renderer = create(
      <SwipeDismissImage
        onDismiss={() => { dismissed += 1 }}
        resetKey="image-1"
        testID="artifact-image-dismiss-surface"
        gestureTestID="artifact-image-dismiss-gesture"
      >
        {React.createElement('Image', { testID: 'preview-image' })}
      </SwipeDismissImage>,
    )
  })

  // 1. Structure: Android Modal GestureHandlerRootView + static GestureDetector host + zero zoom buttons
  const rootView = renderer.root.find(node => node.type === 'GestureHandlerRootView')
  const detector = renderer.root.find(node => node.type === 'GestureDetector')
  const detectorChild = detector.children[0] as ReactTestInstance
  assert.equal(detectorChild.type, 'View', 'GestureDetector must attach to an untransformed static View, not the scaled AnimatedView')
  const animated = renderer.root.find(node => node.type === 'AnimatedView' && node.props.testID === 'artifact-image-dismiss-surface')
  assert.ok(animated, 'AnimatedView must preserve the image surface testID')
  for (const suffix of ['zoom-out', 'zoom-reset', 'zoom-in']) {
    const matches = renderer.root.findAll(node => node.props?.testID === `artifact-image-dismiss-surface-${suffix}`)
    assert.equal(matches.length, 0, `floating ${suffix} button must be removed`)
  }

  // Trigger viewport layout
  await act(async () => {
    rootView.props.onLayout({ nativeEvent: { layout: { width: 400, height: 800 } } })
  })

  const pinch = findGesture(renderer, 'artifact-image-dismiss-gesture-pinch')
  const pan = findGesture(renderer, 'artifact-image-dismiss-gesture')
  const doubleTap = findGesture(renderer, 'artifact-image-dismiss-gesture-double-tap')
  assert.equal(pinch.handlers.onBegin, undefined, 'pinch must anchor in onStart rather than onBegin so one-finger touches never block pan')

  // 2. Two-finger pinch zoom + simultaneous two-finger pan + Android single-finger lift guard
  pinch.handlers.onStart({ scale: 1, focalX: 300, focalY: 400, numberOfPointers: 2 })
  pinch.handlers.onUpdate({ scale: 2, focalX: 260, focalY: 360, numberOfPointers: 2 })
  const duringPinch = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(duringPinch.scale, 2)
  // center=(200,400), f0=(300,400), f1=(260,360), t0=(0,0), r=2 -> t1=((260-200)-(300-200)*2, (360-400)-0) = (-140, -40)
  assert.equal(duringPinch.translateX, -140)
  assert.equal(duringPinch.translateY, -40)

  // Android ACTION_POINTER_UP drops pointers to 1 and snaps focal to remaining finger: must NOT jump!
  pinch.handlers.onUpdate({ scale: 2, focalX: 20, focalY: 20, numberOfPointers: 1 })
  const afterOneFingerLift = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterOneFingerLift.scale, 2)
  assert.equal(afterOneFingerLift.translateX, -140)
  assert.equal(afterOneFingerLift.translateY, -40)

  // Re-adding a second finger before lifting the first must re-anchor smoothly with zero jump.
  pinch.handlers.onUpdate({ scale: 2, focalX: 220, focalY: 400, numberOfPointers: 2 })
  const afterReAnchor = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterReAnchor.scale, 2)
  assert.equal(afterReAnchor.translateX, -140)
  assert.equal(afterReAnchor.translateY, -40)
  pinch.handlers.onUpdate({ scale: 3, focalX: 220, focalY: 400, numberOfPointers: 2 })
  const afterResumedPinch = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterResumedPinch.scale, 3)

  pinch.handlers.onEnd({ scale: 3, focalX: 220, focalY: 400, numberOfPointers: 0 }, true)
  const afterPinchEnd = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterPinchEnd.scale, 3)

  // Reset back to 2x at (-140, -40) via pan + pinch for the zoomed-pan assertion below.
  pinch.handlers.onStart({ scale: 1, focalX: 200, focalY: 400, numberOfPointers: 2 })
  pinch.handlers.onUpdate({ scale: 2 / 3, focalX: 200, focalY: 400, numberOfPointers: 2 })
  pinch.handlers.onEnd({ scale: 2 / 3, focalX: 200, focalY: 400, numberOfPointers: 0 }, true)
  const beforePan = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(beforePan.scale, 2)

  // 3. One-finger pan while zoomed pans image and does NOT dismiss
  pan.handlers.onStart({})
  pan.handlers.onUpdate({ translationX: 100, translationY: 160 })
  pan.handlers.onEnd({ translationX: 100, translationY: 160, velocityY: 1200 })
  assert.equal(dismissed, 0, 'swiping down while zoomed must pan, not dismiss')
  const afterPan = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterPan.translateX, Math.max(-200, Math.min(200, beforePan.translateX + 100)))
  assert.equal(afterPan.translateY, Math.max(-400, Math.min(400, beforePan.translateY + 160)))

  // 4. Two-finger pinch back down to 1x resets scale and translation
  pinch.handlers.onStart({ scale: 1, focalX: 200, focalY: 400, numberOfPointers: 2 })
  pinch.handlers.onUpdate({ scale: 0.4, focalX: 200, focalY: 400, numberOfPointers: 2 })
  pinch.handlers.onEnd({ scale: 0.4, focalX: 200, focalY: 400, numberOfPointers: 0 }, true)
  const afterZoomOut = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterZoomOut.scale, 1)
  assert.equal(afterZoomOut.translateX, 0)
  assert.equal(afterZoomOut.translateY, 0)

  // 5. Trackpad pinch (numberOfPointers === 0 on iPadOS) zooms cleanly
  pinch.handlers.onStart({ scale: 1, focalX: 200, focalY: 400, numberOfPointers: 0 })
  pinch.handlers.onUpdate({ scale: 2, focalX: 200, focalY: 400, numberOfPointers: 0 })
  pinch.handlers.onEnd({ scale: 2, focalX: 200, focalY: 400, numberOfPointers: 0 }, true)
  assert.equal(readTransform(renderer, 'artifact-image-dismiss-surface').scale, 2)

  // 6. Double-tap toggles reset (2x -> 1x) and zoom-in (1x -> 2.5x focused at tap point)
  doubleTap.handlers.onEnd({ x: 200, y: 400, numberOfPointers: 1 }, true)
  const afterResetTap = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterResetTap.scale, 1)
  assert.equal(afterResetTap.translateX, 0)
  assert.equal(afterResetTap.translateY, 0)

  doubleTap.handlers.onEnd({ x: 300, y: 400, numberOfPointers: 1 }, true)
  const afterZoomTap = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterZoomTap.scale, 2.5)
  // (300 - 200) * (1 - 2.5) = -150
  assert.equal(afterZoomTap.translateX, -150)

  // 7. resetKey resets zoom immediately
  await act(async () => {
    renderer.update(
      <SwipeDismissImage
        onDismiss={() => { dismissed += 1 }}
        resetKey="image-2"
        testID="artifact-image-dismiss-surface"
        gestureTestID="artifact-image-dismiss-gesture"
      >
        {React.createElement('Image', { testID: 'preview-image' })}
      </SwipeDismissImage>,
    )
  })
  const afterResetKey = readTransform(renderer, 'artifact-image-dismiss-surface')
  assert.equal(afterResetKey.scale, 1)
  assert.equal(afterResetKey.translateX, 0)

  // 8. One-finger swipe down while unzoomed dismisses the viewer
  pan.handlers.onStart({})
  pan.handlers.onUpdate({ translationX: 0, translationY: 140 })
  pan.handlers.onEnd({ translationX: 0, translationY: 140, velocityY: 200 })
  assert.equal(dismissed, 1, 'deliberate downward swipe at 1x must dismiss')

  await act(async () => {
    renderer.unmount()
  })
  console.log('fullscreen image viewer gesture tests passed')
}

await runTests()
