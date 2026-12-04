import { engine, expect, test } from 'claude-code/test'

const check = (command: unknown) =>
  engine().dispatch('tool.check', { tool: 'Bash', tool_use_id: 't', input: { command } })

test('denies every spelling of a recursive forced removal', async () => {
  for (const command of [
    'rm -rf build', 'rm -fr build', 'rm -r -f build', 'sudo rm -Rf /', 'ls && rm -rf x', '/bin/rm --recursive --force x',
    '(rm -rf x)', "sh -c 'rm -rf x'", 'bash -c "rm -rf x"', '"rm" -rf x', '\\rm -rf x', '$(rm -rf x)', 'echo `rm -rf x`', '{ rm -rf x; }',
    'rm --recur --force x', 'rm.exe -rf x', '/usr/bin/rm.exe -rf x', 'rm --rec -f x', 'rm --re --fo x', 'rm --r --f x', 'RM -rf x',
  ]) {
    expect(await check(command)).toEqual({ decision: 'deny', reason: 'guard: a recursive forced removal is refused here.' })
  }
})

test('lets other commands through', async () => {
  for (const command of ['rm notes.txt', 'rm -r empty', 'rm -f one.txt', 'git status', 'grep -rf list .', 'rm --r x', 'rm -rF x', 'rm -- -rf']) {
    expect(await check(command)).toEqual({ decision: 'allow' })
  }
})

test('fails closed when its own check throws', async () => {
  const answer = await engine().dispatch('tool.check', { tool: 'Bash', tool_use_id: 't', input: null })
  expect(answer).toEqual({ decision: 'deny', reason: 'guard: its check failed, so the call is refused.' })
})

test('notes each PreToolUse and passes the answer on', async () => {
  const $ = engine()
  const answer = await $.dispatch('classic.PreToolUse', { tool_name: 'Bash', tool_input: { command: 'ls' } })
  expect(answer).toEqual({})
  expect($.calls).toContain({ op: 'ui.log', args: ['saw Bash'] })
})
