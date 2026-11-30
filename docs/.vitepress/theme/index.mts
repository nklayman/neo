import { h } from 'vue'
import DefaultTheme from 'vitepress/theme'
import NeoPlayground from '../playground/NeoPlayground.vue'
import './override.css'

export default {
  extends: DefaultTheme,
  Layout() {
    return h(DefaultTheme.Layout, null, {
      'home-features-after': () => h(NeoPlayground),
    })
  },
}
