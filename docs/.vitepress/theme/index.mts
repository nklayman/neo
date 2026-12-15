import { defineComponent, h } from 'vue'
import { useData } from 'vitepress'
import DefaultTheme from 'vitepress/theme'
import NeoPlayground from '../playground/NeoPlayground.vue'
import DoomCompare from '../doom/DoomCompare.vue'
import HeroCode from './HeroCode.vue'
import NeoSimShowcase from './NeoSimShowcase.vue'
import './override.css'

const Layout = defineComponent({
  name: 'NeoLayout',
  setup() {
    const { frontmatter } = useData()
    return () =>
      h(DefaultTheme.Layout, null, {
        'home-hero-actions-after': () =>
          frontmatter.value.heroDetails
            ? h('p', { class: 'neo-hero-details' }, frontmatter.value.heroDetails)
            : null,
        'home-hero-image': () => h(HeroCode),
        'home-features-after': () => h(NeoPlayground),
      })
  },
})

export default {
  extends: DefaultTheme,
  Layout,
  enhanceApp({ app }: { app: { component: (name: string, comp: unknown) => void } }) {
    app.component('NeoSimShowcase', NeoSimShowcase)
    app.component('DoomCompare', DoomCompare)
  },
}
