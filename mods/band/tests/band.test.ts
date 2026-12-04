import { engine, expect, test } from 'claude-code/test'

const band = (props: unknown) => ({ component: 'AbovePrompt', requestId: 's1', props })

test('a brief: prompt is rewritten and a toast says so', async () => {
  const $ = engine()
  const out = await $.dispatch('prompt.submit', { text: 'brief: what is a monad?', origin: 'person' })
  expect(out).toEqual({ text: 'Answer in three sentences or fewer. what is a monad?' })
  expect($.calls.map(c => c.op)).toContain('ui.toast')
})

test('any other prompt passes as it is', async () => {
  const $ = engine()
  const out = await $.dispatch('prompt.submit', { text: 'hello', origin: 'person' })
  expect(out).toEqual({ text: 'hello' })
})

test('the band draws the last turn and Hide hides it', async () => {
  const $ = engine()
  const before = await $.dispatch('ui.render', band({ hasSurvey: false }))
  expect(before.type).toBe('engine')
  await $.dispatch('prompt.submit', { text: 'brief: hi', origin: 'person' })
  await $.dispatch('tool.call', { tool: 'Read', tool_use_id: 't1', file_path: 'a.txt' })
  await $.dispatch('turn.complete', { answer: 'ok', turnId: 't', durationMs: 1, isAborted: false, reason: 'answer' })
  expect($.state.get({ plugin: 'band', key: 'last' })).toEqual({ seconds: 0, tools: 1, isBrief: true })
  const tree = await $.dispatch('ui.render', band({ hasSurvey: false }))
  expect(tree.children[1].children).toEqual(['0', 's, ', '1', ' ', 'tool call', ', brief'])
  await tree.children[2].props.onPress()
  const hidden = await $.dispatch('ui.render', band({ hasSurvey: false }))
  expect(hidden.type).toBe('engine')
})

test('a survey keeps the band away', async () => {
  const $ = engine()
  await $.dispatch('turn.complete', { answer: 'ok', turnId: 't', durationMs: 1, isAborted: false, reason: 'answer' })
  const tree = await $.dispatch('ui.render', band({ hasSurvey: true }))
  expect(tree.type).toBe('engine')
})
