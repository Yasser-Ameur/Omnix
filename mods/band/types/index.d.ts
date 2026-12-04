// The state this mod keeps in `$.state` (docs/omnix.md 4.18).
export type Turn = { seconds: number; tools: number; isBrief: boolean }

declare module 'claude-code' {
  interface PluginState {
    band: { last: Turn | null; isHidden: boolean }
  }
}
