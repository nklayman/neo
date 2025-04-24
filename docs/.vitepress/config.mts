import { defineConfig } from 'vitepress'
import neoSyntax from "../../vscode-extension/syntaxes/neo.tmLanguage.json"


// const neoSyntax = JSON.parse(fs.readFileSync('my-lang.json', 'utf8'))

// https://vitepress.dev/reference/site-config
export default defineConfig({
  title: "Neo HDL",
  description: "A modern HDL for building hardware you can trust",
  markdown: {
    languages: [neoSyntax]
  },
  themeConfig: {
    // https://vitepress.dev/reference/default-theme-config
    nav: [
      { text: 'Home', link: '/' },
      { text: 'Guide', link: '/guide/', activeMatch: '/guide/' },
      { text: 'Language Reference', link: '/language-reference/', activeMatch: '/language-reference/' },
    ],

    sidebar: {
      "/guide": [
        {
          text: 'Getting Started',
          items: [
            { text: 'Introduction', link: '/guide/' },
            { text: 'Installation', link: '/guide/installation' },
          ]
        },
        {
          text: 'Documentation',
          items: [
            { text: 'Modules', link: '/guide/modules' },
            { text: 'Logic Values', link: '/guide/logic-values' },
            { text: 'Bits and Int', link: '/guide/bits-and-int' },
            { text: 'Enums', link: '/guide/enums' },
            { text: 'Structs', link: '/guide/structs' },
            { text: 'Unions', link: '/guide/unions' },
            { text: 'Parameterization', link: '/guide/parameterization' },
            { text: 'Decoupled Pipelines', link: '/guide/decoupled' },
          ]
        },
      ],
      "/language-reference": [
        {
          text: 'Language Design',
          items: [
            { text: 'Introduction', link: '/language-reference/' },
            { text: 'Interpreter Architecture', link: '/language-reference/interpreter-architecture' },
            { text: 'Type System', link: '/language-reference/type-system' },
            { text: 'Validator', link: '/language-reference/validator' },
            { text: 'Generator', link: '/language-reference/generator' },
            { text: 'Timing', link: '/language-reference/timing' },
          ]
        },
        {
          text: 'Logic Types Reference',
          items: [
            { text: 'Bits', link: '/language-reference/logic-types/bits' },
            { text: 'Int', link: '/language-reference/logic-types/int' },
            { text: 'Enums', link: '/language-reference/logic-types/enums' },
            { text: 'Structs', link: '/language-reference/logic-types/structs' },
            { text: 'Unions', link: '/language-reference/logic-types/unions' },
          ]
        }
      ],
    },

    socialLinks: [
      { icon: 'github', link: 'https://github.com/nklayman/neo' }
    ]
  }
})
