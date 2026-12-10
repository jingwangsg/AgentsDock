import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { TimelineRowView } from './TimelineRows'
import { projectTimeline, renderTimelineItems } from '../lib/timeline'
import { useAppStore } from '../store/app-store'
import type { Event } from '@shared/types'

const SHA = 'b'.repeat(64)

function toolEvent(seq: number, type: Event['type'], extra: Partial<Event> = {}): Event {
  return {
    id: `ev-${seq}`,
    seq,
    session_id: 'chat-1',
    run_id: 'run-1',
    ts: '2026-12-10T00:00:00Z',
    type,
    ...extra
  }
}

describe('ToolEvent skeleton output_blob expansion', () => {
  const originalAgentsDock = window.agentsDock

  beforeEach(() => {
    useAppStore.setState({ profileGeneration: 1 })
  })

  afterEach(() => {
    cleanup()
    Object.defineProperty(window, 'agentsDock', { configurable: true, value: originalAgentsDock })
  })

  it('shows head+tail preview for skeleton output_blob and loads full text on demand', async () => {
    const blob = vi.fn().mockResolvedValue({ text: 'FULL_EXPANDED_TOOL_OUTPUT_BODY', truncated: false })
    Object.defineProperty(window, 'agentsDock', {
      configurable: true,
      value: {
        timeline: {
          trace: vi.fn().mockResolvedValue({ events: [], has_more: false, next_after: null }),
          blob
        }
      }
    })

    const events: Event[] = [
      toolEvent(1, 'user_message', { prompt: 'run check' }),
      toolEvent(2, 'turn_started'),
      toolEvent(3, 'tool_started', { tool_id: 't1', tool: { id: 't1', name: 'run_command', input: { command: 'cargo test' } } }),
      toolEvent(4, 'tool_finished', {
        tool_id: 't1',
        tool: { id: 't1', name: 'run_command' },
        exit_code: 0,
        output_blob: {
          sha256: SHA,
          byte_size: 48 * 1024,
          head_preview: 'HEAD_PREVIEW_LINE',
          tail_preview: 'TAIL_PREVIEW_LINE'
        }
      }),
      toolEvent(5, 'assistant_text', { text: 'Done.' }),
      toolEvent(6, 'turn_finished')
    ]

    const items = renderTimelineItems(projectTimeline(events, []))
    const progressItem = items.find(item => item.kind === 'progress')
    expect(progressItem).toBeDefined()

    render(
      <TimelineRowView
        item={progressItem!}
        sessionId="chat-1"
        profileScope={{ profileId: 'mirror-hub', profileGeneration: 1, serverIdentity: 'ident-hub' }}
        onFindFile={() => undefined}
        pinnedItemIds={new Set()}
      />
    )

    // Expand run activity, expand tool group, then expand tool row
    const summaryBtn = screen.getByRole('button')
    fireEvent.click(summaryBtn)
    const groupToggle = await screen.findByRole('button', { name: /1 tool call/i })
    fireEvent.click(groupToggle)
    const toolToggle = await screen.findByRole('button', { name: /run_command/i })
    fireEvent.click(toolToggle)

    expect(screen.getByText(/HEAD_PREVIEW_LINE/)).toBeInTheDocument()
    expect(screen.getByText(/TAIL_PREVIEW_LINE/)).toBeInTheDocument()

    const loadBtn = screen.getByRole('button', { name: /Load full output \(48 KB\)/i })
    fireEvent.click(loadBtn)

    await waitFor(() => {
      expect(blob).toHaveBeenCalledWith(SHA)
      expect(screen.getByText('FULL_EXPANDED_TOOL_OUTPUT_BODY')).toBeInTheDocument()
    })
    expect(screen.queryByRole('button', { name: /Load full output/i })).not.toBeInTheDocument()
  })
})
