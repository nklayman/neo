import { defineComponent, h } from 'vue'
import { useData, withBase } from 'vitepress'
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
        'home-hero-info': () => {
          const hero = frontmatter.value.hero
          if (!hero) return null
          return [
            h('div', { class: 'neo-hero-brand' }, [
              h('img', {
                class: 'neo-hero-logo',
                src: withBase('/logo.svg'),
                alt: '',
                'aria-hidden': 'true',
                width: 48,
                height: 48,
              }),
              h('h1', { class: 'heading' }, [
                hero.name ? h('span', { class: 'name clip' }, hero.name) : null,
                hero.text ? h('span', { class: 'text' }, hero.text) : null,
              ]),
            ]),
            hero.tagline ? h('p', { class: 'tagline' }, hero.tagline) : null,
          ]
        },
        'home-hero-info-after': () =>
          frontmatter.value.heroDetails
            ? h('p', { class: 'neo-hero-details' }, frontmatter.value.heroDetails)
            : null,
        'home-hero-image': () => h(HeroCode),
        'home-features-before': () => {
          const header = frontmatter.value.featuresHeader
          if (!header) return null
          return h('div', { class: 'neo-features-header' }, [
            h('div', { class: 'neo-features-header-inner' }, [
              header.eyebrow ? h('p', { class: 'neo-eyebrow' }, header.eyebrow) : null,
              header.title ? h('h2', { class: 'neo-features-title' }, header.title) : null,
              header.lead ? h('p', { class: 'neo-band-lead' }, header.lead) : null,
            ]),
          ])
        },
      })
  },
})

export default {
  extends: DefaultTheme,
  Layout,
  enhanceApp({ app }: { app: { component: (name: string, comp: unknown) => void } }) {
    app.component('NeoPlayground', NeoPlayground)
    app.component('NeoSimShowcase', NeoSimShowcase)
    app.component('DoomCompare', DoomCompare)
  },
}
