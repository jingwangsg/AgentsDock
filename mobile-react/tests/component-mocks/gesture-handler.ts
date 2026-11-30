import React from 'react'

export interface MockGesture {
  kind: 'pinch' | 'pan' | 'tap' | 'simultaneous' | 'race' | 'exclusive'
  testId?: string
  config: Record<string, unknown>
  handlers: Record<string, (...args: any[]) => unknown>
  gestures?: MockGesture[]
  withTestId(id: string): MockGesture
  minPointers(n: number): MockGesture
  maxPointers(n: number): MockGesture
  minDistance(n: number): MockGesture
  maxDistance(n: number): MockGesture
  numberOfTaps(n: number): MockGesture
  activeOffsetY(value: unknown): MockGesture
  failOffsetY(value: unknown): MockGesture
  failOffsetX(value: unknown): MockGesture
  cancelsTouchesInView(value: boolean): MockGesture
  onBegin(fn: (...args: any[]) => unknown): MockGesture
  onStart(fn: (...args: any[]) => unknown): MockGesture
  onUpdate(fn: (...args: any[]) => unknown): MockGesture
  onEnd(fn: (...args: any[]) => unknown): MockGesture
  onFinalize(fn: (...args: any[]) => unknown): MockGesture
}

function makeGesture(kind: MockGesture['kind']): MockGesture {
  const gesture: MockGesture = {
    kind,
    config: {},
    handlers: {},
    withTestId(id) { gesture.testId = id; return gesture },
    minPointers(n) { gesture.config.minPointers = n; return gesture },
    maxPointers(n) { gesture.config.maxPointers = n; return gesture },
    minDistance(n) { gesture.config.minDistance = n; return gesture },
    maxDistance(n) { gesture.config.maxDistance = n; return gesture },
    numberOfTaps(n) { gesture.config.numberOfTaps = n; return gesture },
    activeOffsetY(value) { gesture.config.activeOffsetY = value; return gesture },
    failOffsetY(value) { gesture.config.failOffsetY = value; return gesture },
    failOffsetX(value) { gesture.config.failOffsetX = value; return gesture },
    cancelsTouchesInView(value) { gesture.config.cancelsTouchesInView = value; return gesture },
    onBegin(fn) { gesture.handlers.onBegin = fn; return gesture },
    onStart(fn) { gesture.handlers.onStart = fn; return gesture },
    onUpdate(fn) { gesture.handlers.onUpdate = fn; return gesture },
    onEnd(fn) { gesture.handlers.onEnd = fn; return gesture },
    onFinalize(fn) { gesture.handlers.onFinalize = fn; return gesture },
  }
  return gesture
}

function compose(kind: 'simultaneous' | 'race' | 'exclusive', gestures: MockGesture[]): MockGesture {
  const composed = makeGesture(kind)
  composed.gestures = gestures
  return composed
}

export const Gesture = {
  Pinch: () => makeGesture('pinch'),
  Pan: () => makeGesture('pan'),
  Tap: () => makeGesture('tap'),
  Simultaneous: (...gestures: MockGesture[]) => compose('simultaneous', gestures),
  Race: (...gestures: MockGesture[]) => compose('race', gestures),
  Exclusive: (...gestures: MockGesture[]) => compose('exclusive', gestures),
}

export function GestureDetector(props: { gesture: MockGesture; children?: React.ReactNode }) {
  return React.createElement('GestureDetector', props, props.children)
}

export function GestureHandlerRootView(props: Record<string, unknown> & { children?: React.ReactNode }) {
  return React.createElement('GestureHandlerRootView', props, props.children)
}
