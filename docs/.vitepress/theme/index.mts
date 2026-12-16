import DefaultTheme from 'vitepress/theme'
import HomePage from './HomePage.vue'
import NeoPlayground from '../playground/NeoPlayground.vue'
import DoomCompare from '../doom/DoomCompare.vue'
import NeoSimShowcase from './NeoSimShowcase.vue'
import './override.css'

export default {
  extends: DefaultTheme,
  enhanceApp({ app }: { app: { component: (name: string, comp: unknown) => void } }) {
    app.component('HomePage', HomePage)
    app.component('NeoPlayground', NeoPlayground)
    app.component('NeoSimShowcase', NeoSimShowcase)
    app.component('DoomCompare', DoomCompare)
  },
}
