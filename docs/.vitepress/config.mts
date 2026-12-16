import { copyFileSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { defineConfig } from 'vitepress'
import neoSyntax from "../../vscode-extension/syntaxes/neo.tmLanguage.json"
import neoDiagSyntax from "./theme/neoDiag.tmLanguage.json"
import { findRepoRoot, initNeoHoverBackend } from "./theme/neoHoverBackend.mts"
import { createNeoDocHoverTransformer } from "./theme/neoHoverTransformer.mts"

const installScripts = ['install.sh', 'install.ps1'] as const

// https://vitepress.dev/reference/site-config
export default defineConfig({
  title: "Neo HDL",
  description: "A modern HDL for building hardware you can trust",
  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/logo.svg' }],
    ['link', { rel: 'preconnect', href: 'https://fonts.googleapis.com' }],
    ['link', { rel: 'preconnect', href: 'https://fonts.gstatic.com', crossorigin: '' }],
    [
      'link',
      {
        rel: 'stylesheet',
        href: 'https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600&family=Space+Grotesk:wght@500;600;700&display=swap',
      },
    ],
  ],
  vite: {
    plugins: [
      {
        name: 'neo-install-scripts',
        configureServer(server) {
          server.middlewares.use((req, res, next) => {
            if (req.method !== 'GET' && req.method !== 'HEAD') {
              return next()
            }
            const pathname = (req.url ?? '').split('?')[0]
            const scriptName = installScripts.find((name) => pathname === '/' + name)
            if (!scriptName) {
              return next()
            }
            try {
              const content = readFileSync(resolve(findRepoRoot(), scriptName))
              res.statusCode = 200
              res.setHeader('Content-Type', 'text/plain; charset=utf-8')
              res.setHeader('Content-Length', String(content.byteLength))
              res.end(req.method === 'HEAD' ? undefined : content)
            } catch (err) {
              next(err)
            }
          })
        }
      }
    ],
    worker: {
      format: 'es'
    },
    server: {
      // The waveform demo runs code from ../vscode-extension
      fs: { allow: ['..'] }
    }
  },
  buildEnd(siteConfig) {
    const repoRoot = findRepoRoot()
    for (const scriptName of installScripts) {
      copyFileSync(resolve(repoRoot, scriptName), resolve(siteConfig.outDir, scriptName))
    }
  },
  markdown: {
    languages: [neoSyntax, neoDiagSyntax],
    shikiSetup: async () => {
      await initNeoHoverBackend()
    },
    codeTransformers: [createNeoDocHoverTransformer()]
  },
  themeConfig: {
    // https://vitepress.dev/reference/default-theme-config
    logo: '/logo.svg',
    search: {
      provider: 'local'
    },
    outline: {
      level: [2, 3]
    },
    nav: [
      { text: 'Guide', link: '/guide/', activeMatch: '/guide/' },
      { text: 'Language Reference', link: '/language-reference/', activeMatch: '/language-reference/' },
      { text: 'Playground', link: '/playground' },
      { text: 'Doom Demo', link: '/doom' },
    ],

    sidebar: {
      "/guide": [
        {
          text: 'Getting Started',
          items: [
            { text: 'Introduction', link: '/guide/' },
            { text: 'Installation & CLI', link: '/guide/installation' },
            { text: 'Comparison With Other HDLs', link: '/guide/comparison' },
          ]
        },
        {
          text: 'Language Guide',
          items: [
            { text: 'Modules', link: '/guide/modules' },
            { text: 'Logic Values & Control Flow', link: '/guide/logic-values' },
            { text: 'Bits and Int', link: '/guide/bits-and-int' },
            { text: 'Timing & Clock Domains', link: '/guide/timing-and-clocks' },
            { text: 'Registers & Resets', link: '/guide/registers-and-resets' },
            { text: 'Enums', link: '/guide/enums' },
            { text: 'Structs', link: '/guide/structs' },
            { text: 'Unions & Option', link: '/guide/unions' },
            { text: 'Arrays & Tuples', link: '/guide/arrays-and-tuples' },
            { text: 'Parameterization & Generate Loops', link: '/guide/parameterization' },
            { text: 'Interfaces & Decoupled', link: '/guide/decoupled' },
            { text: 'Projects & Imports', link: '/guide/projects-and-imports' },
          ]
        },
        {
          text: 'Simulation & Testing',
          items: [
            { text: 'Simulation, Waveforms & Rust Testing', link: '/guide/simulation-and-testing' },
          ]
        },
        {
          text: 'Case Studies & Benchmarks',
          items: [
            { text: 'Out-of-Order Processor', link: '/guide/processor' },
            { text: 'RV32IM CPU & Doom', link: '/guide/riscv-cpu' },
          ]
        },
      ],
      "/language-reference": [
        {
          text: 'Language Design',
          items: [
            { text: 'Overview', link: '/language-reference/' },
            { text: 'Compilation Overview', link: '/language-reference/compilation' },
            { text: 'Type System', link: '/language-reference/type-system' },
            { text: 'Control Flow & Generate Loops', link: '/language-reference/control-flow' },
            { text: 'Timing & Clock Domains', link: '/language-reference/timing' },
            { text: 'Registers & Resets', link: '/language-reference/registers-and-resets' },
            { text: 'Static Validation', link: '/language-reference/verification' },
            { text: 'Memory & External Modules', link: '/language-reference/hardware-modules' },
            { text: 'Code Generation', link: '/language-reference/code-generation' },
          ]
        },
        {
          text: 'Logic Types Reference',
          items: [
            { text: 'Bits', link: '/language-reference/logic-types/bits' },
            { text: 'Int', link: '/language-reference/logic-types/int' },
            { text: 'Enums', link: '/language-reference/logic-types/enums' },
            { text: 'Structs', link: '/language-reference/logic-types/structs' },
            { text: 'Unions & Option', link: '/language-reference/logic-types/unions' },
            { text: 'Arrays, Tuples & Interfaces', link: '/language-reference/logic-types/collections' },
          ]
        }
      ],
    },

    socialLinks: [
      { icon: 'github', link: 'https://github.com/nklayman/neo' }
    ]
  }
})
