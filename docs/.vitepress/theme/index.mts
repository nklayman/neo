import { h } from 'vue'
import DefaultTheme from 'vitepress/theme'
import HomePage from './HomePage.vue'
import NeoPlayground from '../playground/NeoPlayground.vue'
import DoomCompare from '../doom/DoomCompare.vue'
import NeoSimShowcase from './NeoSimShowcase.vue'
import NeoDocHover from './NeoDocHover.vue'
import './override.css'

export default {
  extends: DefaultTheme,
  Layout: () =>
    h(DefaultTheme.Layout, null, {
      'layout-bottom': () => h(NeoDocHover),
    }),
  enhanceApp({ app }: { app: { component: (name: string, comp: unknown) => void } }) {
    app.component('HomePage', HomePage)
    app.component('NeoPlayground', NeoPlayground)
    app.component('NeoSimShowcase', NeoSimShowcase)
    app.component('DoomCompare', DoomCompare)
  },
}
