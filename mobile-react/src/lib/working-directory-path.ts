export function parentDirectory(path: string): string {
  const trimmed = path.trim()
  if (!trimmed) return trimmed

  // Preserve filesystem roots so the caller can disable navigation there.
  if (/^[A-Za-z]:[\\/]?$/.test(trimmed) || /^[\\/]{2}[^\\/]+[\\/]+[^\\/]+[\\/]*$/.test(trimmed)) return trimmed

  const drive = trimmed.match(/^([A-Za-z]:)([\\/])/)
  const withoutTrailingSeparators = trimmed.replace(/[\\/]+$/, '')
  const lastSeparator = Math.max(
    withoutTrailingSeparators.lastIndexOf('/'),
    withoutTrailingSeparators.lastIndexOf('\\')
  )
  if (lastSeparator < 0) return trimmed
  if (drive && lastSeparator === drive[1].length) return `${drive[1]}${drive[2]}`
  if (lastSeparator === 0) return withoutTrailingSeparators[0]
  return withoutTrailingSeparators.slice(0, lastSeparator)
}

function normalizeCandidateCwd(path: string | null | undefined): string {
  const trimmed = path?.trim() ?? ''
  if (!trimmed) return ''
  if (trimmed === '/' || /^[A-Za-z]:[\\/]?$/.test(trimmed)) return trimmed
  return trimmed.replace(/[\\/]+$/, '')
}

export function workingDirectoryCandidateLabel(path: string): string {
  const normalized = normalizeCandidateCwd(path)
  if (!normalized || normalized === '/') return normalized || path
  const parts = normalized.split(/[\\/]/).filter(Boolean)
  return parts[parts.length - 1] || normalized
}

export function collectWorkingDirectoryCandidates(
  preferred: ReadonlyArray<string | null | undefined>,
  chats: ReadonlyArray<{ cwd?: string | null; archived?: boolean | null; updated_at?: string | null }>,
  defaultCwd?: string | null,
  limit = 12,
): string[] {
  const out: string[] = []
  const seen = new Set<string>()
  const add = (raw?: string | null) => {
    const normalized = normalizeCandidateCwd(raw)
    if (!normalized || seen.has(normalized)) return
    seen.add(normalized)
    out.push(normalized)
  }
  for (const raw of preferred) add(raw)
  const orderedChats = chats
    .filter(chat => !chat.archived && Boolean(chat.cwd?.trim()))
    .slice()
    .sort((a, b) => (b.updated_at ?? '').localeCompare(a.updated_at ?? ''))
  for (const chat of orderedChats) add(chat.cwd)
  add(defaultCwd)
  return out.slice(0, limit)
}

export function filterWorkingDirectoryCandidates(candidates: readonly string[], query: string): string[] {
  const trimmed = normalizeCandidateCwd(query)
  if (!trimmed || candidates.includes(trimmed)) return [...candidates]
  const needle = trimmed.toLowerCase()
  return candidates.filter(candidate => candidate.toLowerCase().includes(needle))
}
