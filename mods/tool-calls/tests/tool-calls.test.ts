import { engine, expect, test } from 'claude-code/test'

const count = { plugin: 'tool-calls', key: 'count' }
const calls = { plugin: 'tool-calls', key: 'calls' }

test('counts each call and marks how it ended', async () => {
  const $ = engine()
  await $.dispatch('tool.call', { tool: 'Read', tool_use_id: 't1', file_path: 'a.txt' })
  await $.dispatch('tool.call', { tool: 'Bash', tool_use_id: 't2', command: 'ls' }, () => ({ isError: true, text: 'no' }))
  await $.dispatch('tool.call', { tool: 'Edit', tool_use_id: 't3', file_path: '.env' }, () => ({ deny: 'no' }))
  expect($.state.get(count)).toBe(3)
  const list: { state: string; tool: string }[] = $.state.get(calls)
  expect(list.map(c => `${c.state} ${c.tool}`)).toEqual(['done Read', 'failed Bash', 'denied Edit'])
})

test('/tool-calls opens the pane', async () => {
  const $ = engine()
  const answer = await $.dispatch('command.run', { command: 'tool-calls', args: '' })
  expect(answer).toEqual({ text: 'Tool calls pane opened.' })
  expect($.calls.map(c => c.op)).toContain('ui.open')
})

test('the pane draws the count and the calls', async () => {
  const $ = engine()
  await $.dispatch('tool.call', { tool: 'Read', tool_use_id: 't1', file_path: 'a.txt' })
  const tree = await $.dispatch('ui.render', { component: 'Pane', requestId: 'tool-calls', props: {}, viewport: { columns: 60, rows: 20 } })
  expect(tree.children[0].children).toEqual(['1', ' ', 'tool call'])
  expect(tree.children[1].children).toEqual(['done', ' ', 'Read'])
})

test('the pane says when there is nothing yet', async () => {
  const $ = engine()
  const tree = await $.dispatch('ui.render', { component: 'Pane', requestId: 'tool-calls', props: {}, viewport: { columns: 60, rows: 20 } })
  expect(tree.children[1].children).toEqual(['No tool calls yet.'])
})
