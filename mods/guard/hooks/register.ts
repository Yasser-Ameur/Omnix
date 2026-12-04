// guard: refuses a recursive forced removal (`rm -rf` and its spellings)
// in Bash, failing closed: should its check itself fail, the call is
// refused too. It also notes, in the transcript, every PreToolUse it sees.
import type { Register } from 'claude-code'

// Where one command ends and another begins: `;`, `&&`, `||`, `|`, a line,
// and the openings and closings of `( )`, `{ }`, `$( )` and backticks, so
// `(rm -rf x)` and `$(rm -rf x)` are commands of their own.
const BETWEEN = /;|&&|\|\||\||\n|\$\(|`|\(|\)|\{|\}/

// Whether `command` runs `rm` with both a recursive and a forced flag in
// any of its parts. Quotes and backslashes are dropped first, so `"rm"`,
// `\rm` and `sh -c 'rm -rf x'` read as the `rm` they run; an `rm` anywhere
// in a part counts (`sudo rm`, `sh -c rm ...`), erring toward refusing.
const removes = (command: string): boolean =>
  command
    .replace(/["'\\]/g, '')
    .split(BETWEEN)
    .some(part => {
      const words = part.trim().split(/\s+/)
      // `rm`, `/bin/rm`, Windows' `rm.exe` and `RM` alike.
      const at = words
        .map(w => w.toLowerCase().replace(/[.]exe$/, ''))
        .findIndex(w => w === 'rm' || w.endsWith('/rm'))
      if (at < 0) {
        return false
      }
      // Flags until `--`, after which every word is a file.
      const after = words.slice(at + 1)
      const end = after.indexOf('--')
      const flags = (end < 0 ? after : after.slice(0, end)).filter(w => w.startsWith('-'))
      // A long flag in full or as any prefix (`--r`, `--recur`: GNU takes
      // each `rm` names uniquely), a short one inside any cluster (`-r` or
      // `-R` recursive, `-f` alone forced).
      const has = (shorts: string, long: string) =>
        flags.some(f =>
          f.startsWith('--')
            ? f.length >= 3 && long.startsWith(f)
            : [...f.slice(1)].some(c => shorts.includes(c)),
        )

      return has('rR', '--recursive') && has('f', '--force')
    })

export const register: Register = on => {
  on('tool.check', { tool: 'Bash' }, ($, e, next) => {
    const command = (e.input as { command?: unknown } | null)?.command
    if (typeof command !== 'string') {
      throw new Error('a Bash call with no command')
    }

    return removes(command)
      ? { decision: 'deny', reason: `${$.plugin.name}: a recursive forced removal is refused here.` }
      : next(e)
  }).catch($ => ({ decision: 'deny', reason: `${$.plugin.name}: its check failed, so the call is refused.` }))

  on('classic.PreToolUse', async ($, e, next) => {
    const answer = await next(e)
    void $.ui.log(`saw ${e.tool_name}`)

    return answer
  })
}
