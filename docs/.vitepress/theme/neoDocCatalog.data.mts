import {
  getNeoDocCatalogSync,
  initNeoHoverBackend,
  type NeoDocLink,
  type NeoHoverEntry,
} from './neoHoverBackend.mts'

export type { NeoDocLink, NeoHoverEntry }

declare const data: Record<string, NeoHoverEntry>
export { data }

export default {
  async load(): Promise<Record<string, NeoHoverEntry>> {
    await initNeoHoverBackend()
    return getNeoDocCatalogSync()
  },
}
