/**
 * A tool's input the way a person would write it, instead of the JSON object
 * the provider sent: a Bash command, a file path with its line range, an Edit
 * as removed and added lines. Any other tool lists its fields one per line.
 * Mirrors the desktop renderer's lib/tool-input.ts.
 */
// Claude and current Codex name the shell tool Bash; older Codex rows say exec; Antigravity uses run_command.
const SHELL_TOOLS = new Set(['bash', 'exec', 'shell', 'sh', 'zsh', 'commandexecution', 'run_command'])

export function readableToolInput(name: string | undefined, input: unknown): string {
  if (typeof input === 'string') return input
  if (!input || typeof input !== 'object' || Array.isArray(input)) return readableValue(input)
  const fields = input as Record<string, unknown>
  const leaf = (name ?? '').split(/[/.]/).pop()?.toLowerCase() ?? ''
  const shellCommand = typeof fields.command === 'string' ? fields.command : typeof fields.CommandLine === 'string' ? fields.CommandLine : null
  if (SHELL_TOOLS.has(leaf) && shellCommand !== null) {
    const commandKey = typeof fields.command === 'string' ? 'command' : 'CommandLine'
    const descriptionKey = typeof fields.description === 'string' ? 'description' : typeof fields.toolSummary === 'string' ? 'toolSummary' : null
    const description = descriptionKey ? String(fields[descriptionKey]).trim() : ''
    return [...(description ? [description] : []), `$ ${shellCommand}`, ...fieldLines(fields, [commandKey, ...(descriptionKey ? [descriptionKey] : [])])].join('\n')
  }
  const filePath = typeof fields.file_path === 'string' ? fields.file_path : typeof fields.Path === 'string' ? fields.Path : null
  if ((leaf === 'read' || leaf === 'read_file') && filePath !== null) {
    const pathKey = typeof fields.file_path === 'string' ? 'file_path' : 'Path'
    const startLine = typeof fields.StartLine === 'number' ? fields.StartLine : typeof fields.start_line === 'number' ? fields.start_line : undefined
    const endLine = typeof fields.EndLine === 'number' ? fields.EndLine : typeof fields.end_line === 'number' ? fields.end_line : undefined
    const offset = typeof fields.offset === 'number' ? fields.offset : undefined
    const limit = typeof fields.limit === 'number' ? fields.limit : undefined
    const range = startLine != null && endLine != null ? ` (lines ${startLine}-${endLine})`
      : startLine != null ? ` (from line ${startLine})`
        : endLine != null ? ` (through line ${endLine})`
          : offset != null && limit != null ? ` (lines ${offset}-${offset + limit - 1})`
            : offset != null ? ` (from line ${offset})`
              : limit != null ? ` (first ${limit} lines)` : ''
    return [`${filePath}${range}`, ...fieldLines(fields, [pathKey, 'offset', 'limit', 'StartLine', 'EndLine', 'start_line', 'end_line'])].join('\n')
  }
  if (leaf === 'edit' || leaf === 'edit_file') {
    const pathKey = typeof fields.file_path === 'string' ? 'file_path' : 'Path'
    const oldText = typeof fields.old_string === 'string' ? fields.old_string : typeof fields.Target === 'string' ? fields.Target : null
    const newText = typeof fields.new_string === 'string' ? fields.new_string : typeof fields.Replacement === 'string' ? fields.Replacement : null
    if (oldText !== null && newText !== null && (filePath !== null || leaf === 'edit_file')) {
      const header = filePath !== null
        ? [fields.replace_all === true ? `${filePath} (replace all)` : filePath]
        : []
      const removed = oldText ? oldText.split('\n').map(line => `- ${line}`) : []
      const added = newText ? newText.split('\n').map(line => `+ ${line}`) : []
      return [...header, ...removed, ...added, ...fieldLines(fields, [pathKey, 'old_string', 'new_string', 'Target', 'Replacement', 'replace_all'])].join('\n')
    }
    if (Array.isArray(fields.Edits)) {
      const edits = fields.Edits.filter((item): item is Record<string, unknown> => Boolean(item) && typeof item === 'object' && !Array.isArray(item))
      if (edits.length && edits.every(item => typeof item.Target === 'string' && typeof item.Replacement === 'string')) {
        const blocks = edits.flatMap((item, index) => [
          ...(index > 0 ? [''] : []),
          ...(item.Target ? String(item.Target).split('\n').map(line => `- ${line}`) : []),
          ...(item.Replacement ? String(item.Replacement).split('\n').map(line => `+ ${line}`) : []),
        ])
        return [...(filePath !== null ? [filePath] : []), ...blocks, ...fieldLines(fields, [pathKey, 'Edits'])].join('\n')
      }
    }
  }
  const writeContent = typeof fields.content === 'string' ? fields.content : typeof fields.Content === 'string' ? fields.Content : null
  if ((leaf === 'write' || leaf === 'write_file') && writeContent !== null && (filePath !== null || leaf === 'write_file')) {
    const pathKey = typeof fields.file_path === 'string' ? 'file_path' : 'Path'
    const contentKey = typeof fields.content === 'string' ? 'content' : 'Content'
    return [...(filePath !== null ? [filePath, ''] : []), writeContent, ...fieldLines(fields, [pathKey, contentKey])].join('\n')
  }
  if (leaf === 'apply_patch' && Array.isArray(fields.changes)) {
    const changes = fields.changes.filter((change): change is Record<string, unknown> => Boolean(change) && typeof change === 'object' && !Array.isArray(change))
    if (changes.length && changes.every(change => typeof change.path === 'string' && typeof change.diff === 'string')) {
      return changes.map(change => {
        const kind = change.kind && typeof change.kind === 'object' ? (change.kind as Record<string, unknown>).type : change.kind
        const verb = kind === 'add' ? 'Add' : kind === 'delete' ? 'Delete' : 'Update'
        return `*** ${verb} File: ${change.path}\n${String(change.diff).trimEnd()}`
      }).join('\n\n')
    }
  }
  return readableValue(fields)
}

function fieldLines(fields: Record<string, unknown>, skip: string[]): string[] {
  const rest = Object.fromEntries(Object.entries(fields).filter(([key, value]) => !skip.includes(key) && value !== undefined))
  return Object.keys(rest).length ? [readableValue(rest)] : []
}

/**
 * Nested data as indented `key: value` lines (lists as `- ` items, multi-line
 * text as an indented block), so a tool's input or result never reads as JSON.
 */
export function readableValue(value: unknown, depth = 0): string {
  const pad = '  '.repeat(depth)
  if (Array.isArray(value)) {
    if (!value.length) return `${pad}[]`
    return value.map(item => (item && typeof item === 'object' && !isEmpty(item))
      ? `${pad}- ${readableValue(item, depth + 1).trimStart()}`
      : `${pad}- ${scalar(item).replaceAll('\n', `\n${pad}  `)}`).join('\n')
  }
  if (value && typeof value === 'object') {
    const entries = Object.entries(value as Record<string, unknown>)
    if (!entries.length) return `${pad}{}`
    return entries.map(([key, item]) => {
      if (item && typeof item === 'object') {
        return isEmpty(item) ? `${pad}${key}: ${Array.isArray(item) ? '[]' : '{}'}` : `${pad}${key}:\n${readableValue(item, depth + 1)}`
      }
      if (typeof item === 'string' && item.includes('\n')) return `${pad}${key}:\n${item.split('\n').map(line => `${pad}  ${line}`).join('\n')}`
      return `${pad}${key}: ${scalar(item)}`
    }).join('\n')
  }
  return `${pad}${scalar(value)}`
}

function isEmpty(value: object): boolean {
  return Array.isArray(value) ? value.length === 0 : Object.keys(value).length === 0
}

function scalar(value: unknown): string {
  return value === null ? 'null' : typeof value === 'string' ? value : String(value)
}

