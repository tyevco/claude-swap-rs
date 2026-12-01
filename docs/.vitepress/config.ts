import { defineConfig } from 'vitepress'

const repo = 'https://github.com/tyevco/claude-swap-rs'

// GitHub Pages serves a project site under /<repo>/; DOCS_BASE overrides it
// (for example '/' for a custom domain or a local preview).
const base = process.env.DOCS_BASE ?? '/claude-swap-rs/'

export default defineConfig({
  title: 'cswap',
  description: 'Switch Claude Code between several accounts',
  base,
  cleanUrls: true,
  // Shared fragments pulled into several pages with <!--@include-->.
  srcExclude: ['**/parts/**'],
  lastUpdated: true,
  head: [['link', { rel: 'icon', href: `${base}icon.png` }]],
  themeConfig: {
    logo: '/icon.png',
    nav: [
      { text: 'Guide', link: '/guide/what-is-it', activeMatch: '/guide/' },
      { text: 'Install', link: '/install/', activeMatch: '/install/' },
      { text: 'Use', link: '/use/cli', activeMatch: '/use/' },
      { text: 'Reference', link: '/reference/auto-switch', activeMatch: '/reference/' },
    ],
    sidebar: [
      {
        text: 'Guide',
        items: [
          { text: 'What it is', link: '/guide/what-is-it' },
          { text: 'Accounts and slots', link: '/guide/concepts' },
          { text: 'Auto-switch', link: '/guide/auto-switch' },
          { text: 'Fallback accounts', link: '/guide/fallback-accounts' },
          { text: 'Session mode', link: '/guide/session-mode' },
        ],
      },
      {
        text: 'Install',
        items: [
          { text: 'Overview', link: '/install/' },
          { text: 'macOS', link: '/install/macos' },
          { text: 'Windows', link: '/install/windows' },
          {
            text: 'Linux',
            items: [
              { text: 'Ubuntu and Debian', link: '/install/linux-debian' },
              { text: 'Fedora and RHEL', link: '/install/linux-fedora' },
              { text: 'Arch', link: '/install/linux-arch' },
              { text: 'Any distribution (musl)', link: '/install/linux-generic' },
            ],
          },
        ],
      },
      {
        text: 'Use',
        items: [
          { text: 'CLI', link: '/use/cli' },
          { text: 'Tray app and dashboard', link: '/use/tray' },
          { text: 'Background service', link: '/use/service' },
        ],
      },
      {
        text: 'Reference',
        items: [
          { text: 'Auto-switch rules', link: '/reference/auto-switch' },
          { text: 'JSON output', link: '/reference/json-output' },
          { text: 'Architecture', link: '/reference/architecture' },
          { text: 'Releasing', link: '/reference/releasing' },
          { text: 'Troubleshooting and FAQ', link: '/reference/troubleshooting' },
        ],
      },
    ],
    search: { provider: 'local' },
    socialLinks: [{ icon: 'github', link: repo }],
    editLink: {
      pattern: `${repo}/edit/main/docs/:path`,
      text: 'Edit this page on GitHub',
    },
    outline: [2, 3],
  },
})
