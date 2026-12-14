import { buildWaveWebviewHtml } from '../../../vscode-extension/src/wave_webview_html'

// The VS Code extension's waveform viewer as a page for an iframe, with the
// parts VS Code normally provides: theme colors and `acquireVsCodeApi`.
const css = `
  :root {
    color-scheme: light;
    --vscode-editor-background: #ffffff;
    --vscode-editor-font-family: ui-monospace, Menlo, Monaco, Consolas, 'Liberation Mono', 'Courier New', monospace;
    --vscode-editor-foreground: #3c3c43;
    --vscode-panel-border: #e2e2e3;
    --vscode-sideBarSectionHeader-background: #f6f6f7;
    --vscode-input-background: #ffffff;
    --vscode-input-foreground: #3c3c43;
    --vscode-button-background: #0b6670;
    --vscode-button-foreground: #ffffff;
    --vscode-button-hoverBackground: #0d7782;
    --vscode-button-secondaryBackground: #e7e7ea;
    --vscode-button-secondaryForeground: #3c3c43;
    --vscode-focusBorder: #0b6670;
    --vscode-descriptionForeground: #67676c;
  }
  :root.dark {
    color-scheme: dark;
    --vscode-editor-background: #1b1b1f;
    --vscode-editor-foreground: #dfdfd6;
    --vscode-panel-border: #2e2e32;
    --vscode-sideBarSectionHeader-background: #161618;
    --vscode-input-background: #1b1b1f;
    --vscode-input-foreground: #dfdfd6;
    --vscode-button-secondaryBackground: #32363f;
    --vscode-button-secondaryForeground: #dfdfd6;
    --vscode-focusBorder: #6cc9d2;
    --vscode-descriptionForeground: #98989f;
  }
`

const script = `
  function acquireVsCodeApi() {
    return { postMessage: (message) => parent.postMessage(message, '*') };
  }
  addEventListener('message', (event) => {
    if (event.data.type === 'theme') {
      document.documentElement.classList.toggle('dark', event.data.dark);
    }
  });
`

declare const data: string
export { data }

export default {
  watch: ['../../../vscode-extension/src/wave_webview_html.ts'],
  load(): string {
    return buildWaveWebviewHtml('viewer', 'Neo waveform', { css, script, nonce: 'neo-docs' })
  },
}
