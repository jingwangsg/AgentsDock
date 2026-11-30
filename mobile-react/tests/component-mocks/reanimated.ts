import React, { useRef } from 'react'

export interface MockSharedValue<T> {
  value: T
}

export function useSharedValue<T>(initial: T): MockSharedValue<T> {
  const ref = useRef<MockSharedValue<T> | null>(null)
  if (!ref.current) ref.current = { value: initial }
  return ref.current
}

export function useAnimatedStyle<T>(updater: () => T): () => T {
  return updater
}

export function withSpring<T>(value: T): T {
  return value
}

export function withTiming<T>(value: T): T {
  return value
}

export function cancelAnimation(): void {
  // No-op in synchronous unit tests.
}

export function runOnJS<Args extends unknown[], Result>(fn: (...args: Args) => Result): (...args: Args) => Result {
  return (...args: Args) => fn(...args)
}

const Animated = {
  View(props: Record<string, unknown> & { children?: React.ReactNode }) {
    return React.createElement('AnimatedView', props, props.children)
  },
}

export default Animated
