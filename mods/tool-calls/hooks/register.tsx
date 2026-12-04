// tool-calls: a pane counting this session's tool calls, opened by
// `/tool-calls`. The count and the last calls live in `$.state`, so a
// reload keeps them and the pane draws again whenever one is written.
import { atom, read, update } from 'claude-code'
import type { Register } from 'claude-code'

import type { Call } from '../types'

const PANE = 'tool-calls'
const KEEP = 100
const calls = atom({ plugin: 'tool-calls', key: 'calls' } as const, [] as Call[])
const count = atom({ plugin: 'tool-calls', key: 'count' } as const, 0)

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({
      name: 'tool-calls',
      description: "Show this session's tool calls in a pane",
    })

    return next(e)
  })

  on('command.run', { command: 'tool-calls' }, async $ => {
    const seat = await $.ui.open({ id: PANE, title: 'Tool calls' })

    return { text: seat.isPlaced ? 'Tool calls pane opened.' : `Not placed: ${seat.reason}` }
  })

  // Counts every call, then marks how it ended. An observer: should the
  // hook itself fail, its `.catch` lets the call run as if it were not here.
  on('tool.call', async ($, e, next) => {
    await update($, count, n => n + 1)
    await update($, calls, list =>
      [...list, { id: e.tool_use_id, tool: e.tool, state: 'runs' as const }].slice(-KEEP),
    )
    const ran = await next(e)
    const state = ran.deny !== undefined ? 'denied' : ran.isError === true ? 'failed' : 'done'
    await update($, calls, list =>
      list.map(one => (one.id === e.tool_use_id ? { ...one, state } : one)),
    )

    return ran
  }).catch(($, e, next) => next(e))

  on('ui.render', { component: 'Pane', requestId: PANE }, async ($, e) => {
    const { Box, Text } = $.ui.resolve(e)
    const total = await read($, count)
    const list = await read($, calls)
    const room = Math.max(1, (e.viewport?.rows ?? 24) - 3)

    return (
      <Box flexDirection="column">
        <Text bold>
          {total} {total === 1 ? 'tool call' : 'tool calls'}
        </Text>
        {list.length === 0 && <Text dimColor>No tool calls yet.</Text>}
        {list.slice(-room).map(call => (
          <Text
            key={call.id}
            dimColor={call.state === 'done'}
            color={call.state === 'failed' || call.state === 'denied' ? 'error' : undefined}
          >
            {call.state} {call.tool}
          </Text>
        ))}
      </Box>
    )
  })
}
