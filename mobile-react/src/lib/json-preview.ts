import { utf8ByteLength } from './workspace-file-editing'

// Re-serializing a parsed value can round identifiers, drop duplicate keys and reorder numeric keys.
// Validate first, then change only whitespace outside strings.
export function formatJsonPreview(source: string, maxBytes: number) {
  const input = source.replace(/^\uFEFF/, '')
  try {
    JSON.parse(input)
  } catch {
    return { value: source, error: 'Invalid JSON. Showing the original text.' }
  }
  const tooLarge = { value: source, error: 'Formatted JSON exceeds the preview limit. Showing the original text.' }
  let result = ''
  let depth = 0
  let previous = ''
  const tokens = /"(?:[^"\\]|\\.)*"|[{}\[\],:]|[^\s{}\[\],:"]+/g
  let match: RegExpExecArray | null
  while ((match = tokens.exec(input))) {
    const token = match[0]
    const closing = token === '}' || token === ']'
    const opened = previous === '{' || previous === '['
    if (closing) depth--
    if (previous === ',' || opened !== closing) result += '\n' + '  '.repeat(depth)
    if (previous === ':') result += ' '
    result += token
    if (token === '{' || token === '[') depth++
    if (result.length > maxBytes) return tooLarge
    previous = token
  }
  return utf8ByteLength(result) > maxBytes ? tooLarge : { value: result, error: null }
}
