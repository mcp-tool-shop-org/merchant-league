// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import tailwindcss from '@tailwindcss/vite';

// https://astro.build/config
const site = 'https://mcp-tool-shop-org.github.io';
const base = '/merchant-league';
const basePath = base === '/' ? '/' : `${base}/`;
const ogImageUrl = new URL(`${basePath}logo.png`, site).href;

export default defineConfig({
  site,
  base,
  trailingSlash: 'always',
  integrations: [
    starlight({
      title: 'Merchant League',
      description: 'The Merchant League handbook: the game, its design, how it is built and how to build it.',
      disable404Route: true,
      logo: {
        src: './src/assets/logo-mark.svg',
        alt: 'Merchant League',
        href: basePath,
        replacesTitle: false,
      },
      head: [
        {
          tag: 'meta',
          attrs: { property: 'og:image', content: ogImageUrl },
        },
        {
          tag: 'meta',
          attrs: { name: 'twitter:card', content: 'summary' },
        },
        {
          tag: 'meta',
          attrs: { name: 'twitter:image', content: ogImageUrl },
        },
      ],
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/mcp-tool-shop-org/merchant-league' },
      ],
      sidebar: [
        {
          label: 'Handbook',
          items: [{ autogenerate: { directory: 'handbook' } }],
        },
      ],
      customCss: ['./src/styles/starlight-custom.css'],
    }),
  ],
  vite: {
    plugins: [tailwindcss()],
  },
});
