const UTF8_DECODE_CHUNK_UNITS = 16_384

/**
 * Linear-time UTF-8 decoder for React Native / Hermes.
 *
 * load-bearing: Expo's winter TextDecoder polyfill copies the input into a boxed
 * JS Array, reverses it, and concatenates `s += String.fromCharCode(cp)` per
 * code point, which allocated ~4 GB and OOM-killed the app on a 2 MiB slice.
 */
export function decodeUtf8(bytes: Uint8Array): string {
  const len = bytes.length
  if (len === 0) return ''
  let i = len >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf ? 3 : 0
  const chunks: string[] = []
  let units: number[] = []
  const flush = () => {
    if (units.length === 0) return
    chunks.push(String.fromCharCode.apply(null, units))
    units = []
  }

  while (i < len) {
    const b0 = bytes[i]
    if (b0 < 0x80) {
      units.push(b0)
      i += 1
    } else if (b0 >= 0xc2 && b0 <= 0xdf) {
      if (i + 1 < len && (bytes[i + 1] & 0xc0) === 0x80) {
        units.push(((b0 & 0x1f) << 6) | (bytes[i + 1] & 0x3f))
        i += 2
      } else {
        units.push(0xfffd)
        i += 1
      }
    } else if (b0 >= 0xe0 && b0 <= 0xef) {
      const b1 = i + 1 < len ? bytes[i + 1] : -1
      const b2 = i + 2 < len ? bytes[i + 2] : -1
      const b1Min = b0 === 0xe0 ? 0xa0 : 0x80
      const b1Max = b0 === 0xed ? 0x9f : 0xbf
      if (b1 >= b1Min && b1 <= b1Max && b2 >= 0x80 && b2 <= 0xbf) {
        units.push(((b0 & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (b2 & 0x3f))
        i += 3
      } else {
        units.push(0xfffd)
        i += b1 >= b1Min && b1 <= b1Max ? 2 : 1
      }
    } else if (b0 >= 0xf0 && b0 <= 0xf4) {
      const b1 = i + 1 < len ? bytes[i + 1] : -1
      const b2 = i + 2 < len ? bytes[i + 2] : -1
      const b3 = i + 3 < len ? bytes[i + 3] : -1
      const b1Min = b0 === 0xf0 ? 0x90 : 0x80
      const b1Max = b0 === 0xf4 ? 0x8f : 0xbf
      if (b1 >= b1Min && b1 <= b1Max && b2 >= 0x80 && b2 <= 0xbf && b3 >= 0x80 && b3 <= 0xbf) {
        const cp = (((b0 & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((b2 & 0x3f) << 6) | (b3 & 0x3f)) - 0x10000
        units.push(0xd800 | (cp >> 10), 0xdc00 | (cp & 0x3ff))
        i += 4
      } else {
        units.push(0xfffd)
        if (b1 >= b1Min && b1 <= b1Max) {
          i += b2 >= 0x80 && b2 <= 0xbf ? 3 : 2
        } else {
          i += 1
        }
      }
    } else {
      units.push(0xfffd)
      i += 1
    }

    if (units.length >= UTF8_DECODE_CHUNK_UNITS) flush()
  }

  flush()
  return chunks.length <= 1 ? (chunks[0] ?? '') : chunks.join('')
}

/** Slice a JS string to the longest prefix whose UTF-8 encoding fits in `maxBytes`, never splitting a surrogate pair. */
export function sliceUtf8Prefix(value: string, maxBytes: number): string {
  if (maxBytes <= 0 || value.length === 0) return ''
  let bytes = 0
  let i = 0
  while (i < value.length) {
    const code = value.charCodeAt(i)
    let step = 1
    let charBytes = 1
    if (code < 0x80) {
      charBytes = 1
    } else if (code < 0x800) {
      charBytes = 2
    } else if (code >= 0xd800 && code <= 0xdbff && i + 1 < value.length) {
      const next = value.charCodeAt(i + 1)
      if (next >= 0xdc00 && next <= 0xdfff) {
        step = 2
        charBytes = 4
      } else {
        charBytes = 3
      }
    } else {
      charBytes = 3
    }
    if (bytes + charBytes > maxBytes) break
    bytes += charBytes
    i += step
  }
  return i === value.length ? value : value.slice(0, i)
}
