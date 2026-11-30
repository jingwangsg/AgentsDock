export const IMAGE_VIEWER_DISMISS_DISTANCE = 96
export const IMAGE_VIEWER_DISMISS_FLING_DISTANCE = 24
export const IMAGE_VIEWER_DISMISS_VELOCITY = 850
export const IMAGE_VIEWER_MIN_SCALE = 1
export const IMAGE_VIEWER_MAX_SCALE = 4
export const IMAGE_VIEWER_DOUBLE_TAP_SCALE = 2.5
export const IMAGE_VIEWER_ZOOM_EPSILON = 0.02

export function clampImageViewerScale(value: number): number {
  'worklet'
  if (!Number.isFinite(value)) return IMAGE_VIEWER_MIN_SCALE
  return Math.max(IMAGE_VIEWER_MIN_SCALE, Math.min(IMAGE_VIEWER_MAX_SCALE, value))
}

export function imageViewerIsZoomed(value: number): boolean {
  'worklet'
  return Number.isFinite(value) && value > IMAGE_VIEWER_MIN_SCALE + IMAGE_VIEWER_ZOOM_EPSILON
}

/** Keep a viewport-sized image from exposing empty space while it is panned. */
export function clampImageViewerTranslation(
  translation: number,
  viewportDimension: number,
  scale: number,
): number {
  'worklet'
  if (!Number.isFinite(translation) || !Number.isFinite(viewportDimension) || viewportDimension <= 0) return 0
  const maximum = viewportDimension * (clampImageViewerScale(scale) - 1) / 2
  return Math.max(-maximum, Math.min(maximum, translation))
}

/** Keep the image point initially beneath the user's fingers aligned with their current midpoint as a pinch scales or pans. */
export function imageViewerPinchTranslation(
  startTranslation: number,
  focalPoint: number,
  viewportDimension: number,
  startScale: number,
  nextScale: number,
  startFocalPoint = focalPoint,
): number {
  'worklet'
  if (!Number.isFinite(viewportDimension) || viewportDimension <= 0) return 0
  const initialScale = clampImageViewerScale(startScale)
  const resolvedScale = clampImageViewerScale(nextScale)
  const initialTranslation = Number.isFinite(startTranslation) ? startTranslation : 0
  const center = viewportDimension / 2
  const currentFocal = Number.isFinite(focalPoint) ? focalPoint : center
  const initialFocal = Number.isFinite(startFocalPoint) ? startFocalPoint : currentFocal
  const ratio = resolvedScale / initialScale
  const desired = (currentFocal - center) - (initialFocal - center - initialTranslation) * ratio
  return clampImageViewerTranslation(desired, viewportDimension, resolvedScale)
}

export function shouldDismissImageViewer(
  translationX: number,
  translationY: number,
  velocityY: number,
): boolean {
  'worklet'
  if (!Number.isFinite(translationX) || !Number.isFinite(translationY) || !Number.isFinite(velocityY)) return false
  if (translationY <= 0 || translationY <= Math.abs(translationX)) return false
  return translationY >= IMAGE_VIEWER_DISMISS_DISTANCE
    || (translationY >= IMAGE_VIEWER_DISMISS_FLING_DISTANCE && velocityY >= IMAGE_VIEWER_DISMISS_VELOCITY)
}
