// The state this mod keeps in `$.state` (docs/omnix.md 4.18), so a reader
// of the mod, and `tsc`, know its shape.
export type Call = { id: string; tool: string; state: 'runs' | 'done' | 'failed' | 'denied' }

declare module 'claude-code' {
  interface PluginState {
    'tool-calls': { calls: Call[]; count: number }
  }
}
