// An escape sequence starting at `lastIndex`: CSI, OSC or DCS/APC/PM/SOS strings, nF (ESC + intermediates + final), or two-byte ESC.
const SEQUENCE_AT = /(?:\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[P_^X][^\x1b]*\x1b\\|\x1b(?:[\x20-\x2f]+[\x30-\x7e]|[\x30-\x7e]))/y

function matchesExactlyTo(data: string, start: number, end: number): boolean {
  SEQUENCE_AT.lastIndex = start
  return SEQUENCE_AT.test(data) && SEQUENCE_AT.lastIndex === end
}

/**
 * Where the run of escape sequences that ends a replayed scrollback begins. Queries before it were
 * followed by more output, so the program already had its answer; queries in it may still be
 * waiting, like the device-attributes probe a shell sends before its first prompt.
 */
export function trailingSequencesStart(data: string): number {
  let end = data.length
  while (end >= 2) {
    const esc = data.lastIndexOf('\x1b', end - 2)
    if (esc === -1) break
    // An OSC/DCS/APC/PM/SOS string terminated by ST (\x1b\\) begins at the ESC before \x1b\\.
    if (esc === end - 2 && data.charCodeAt(end - 1) === 0x5c && esc > 0) {
      const prevEsc = data.lastIndexOf('\x1b', esc - 1)
      if (prevEsc !== -1 && matchesExactlyTo(data, prevEsc, end)) {
        end = prevEsc
        continue
      }
    }
    if (!matchesExactlyTo(data, esc, end)) break
    end = esc
  }
  return end
}
