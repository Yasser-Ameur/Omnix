// band: a line above the prompt with the last turn's time and tool calls,
// and a Hide button; a prompt starting `brief:` is rewritten to ask for a
// short answer, with a toast saying so.
import { atom, read, update } from 'claude-code'
import type { Register } from 'claude-code'

import type { Turn } from '../types'

const BRIEF = /^brief:\s*/i
const ASK = 'Answer in three sentences or fewer.'
const last = atom({ plugin: 'band', key: 'last' } as const, null as Turn | null)
const isHidden = atom({ plugin: 'band', key: 'isHidden' } as const, false)

export const register: Register = on => {
  let startedAt = 0
  let tools = 0
  let isBrief = false

  on('prompt.submit', async ($, e, next) => {
    startedAt = await $.clock.now()
    tools = 0
    isBrief = BRIEF.test(e.text)
    if (!isBrief) {
      return next(e)
    }
    void $.ui.toast('asking for a brief answer')

    return next({ ...e, text: `${ASK} ${e.text.replace(BRIEF, '')}` })
  })

  on('tool.call', ($, e, next) => {
    tools += 1

    return next(e)
  })

  // The band shows again after every turn, the last one's numbers in it.
  on('turn.complete', async ($, e, next) => {
    const seconds = Math.round(((await $.clock.now()) - startedAt) / 1000)
    await update($, last, () => ({ seconds, tools, isBrief }))
    await update($, isHidden, () => false)

    return next(e)
  })

  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const turn = await read($, last)
    if (e.props.hasSurvey || turn === null || (await read($, isHidden))) {
      return next(e)
    }
    const { Box, Button, Text } = $.ui.resolve(e)

    return (
      <Box gap={1}>
        <Text dimColor>Last turn:</Text>
        <Text>
          {turn.seconds}s, {turn.tools} {turn.tools === 1 ? 'tool call' : 'tool calls'}
          {turn.isBrief ? ', brief' : ''}
        </Text>
        <Button key="hide" label="Hide" onPress={() => update($, isHidden, () => true)} />
      </Box>
    )
  })
}
