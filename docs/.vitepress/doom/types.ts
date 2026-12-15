export type EngineId = 'neo' | 'verilator'

export interface DoomStats {
  cycles: number
  retired: number
  frames: number
  redirects: number
  dualIssues: number
  oooIssues: number
  pc: number
  mcyclesPerSec: number
  fps: number
  ipc: number
  dualIssuePct: number
}

export type DoomWorkerRequest =
  | {
      type: 'init'
      engine: EngineId
      baseUrl: string
      romBytes: ArrayBuffer
      wadBytes: ArrayBuffer
      cyclesPerMs: number
    }
  | { type: 'start' }
  | { type: 'pause' }
  | {
      type: 'reset'
      wadBytes?: ArrayBuffer
      cyclesPerMs?: number
    }
  | {
      type: 'key'
      key: number
      pressed: boolean
    }
  | { type: 'dispose' }

export type DoomWorkerResponse =
  | {
      type: 'status'
      stage: 'downloading' | 'initializing'
    }
  | {
      type: 'ready'
      stats: DoomStats
    }
  | {
      type: 'frame'
      buffer: ArrayBuffer
      stats: DoomStats
      uart: string
    }
  | {
      type: 'stats'
      stats: DoomStats
      uart: string
    }
  | {
      type: 'halted'
      stats: DoomStats
      uart: string
    }
  | {
      type: 'error'
      message: string
    }

export function emptyDoomStats(): DoomStats {
  return {
    cycles: 0,
    retired: 0,
    frames: 0,
    redirects: 0,
    dualIssues: 0,
    oooIssues: 0,
    pc: 0,
    mcyclesPerSec: 0,
    fps: 0,
    ipc: 0,
    dualIssuePct: 0,
  }
}
