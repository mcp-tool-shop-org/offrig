// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import tailwindcss from '@tailwindcss/vite';

/**
 * Expressive Code plugin ensuring rendered `<pre>` blocks are keyboard-focusable
 * and expose a semantic scrollable region role and label.
 */
function focusableCodeBlocksPlugin() {
  return {
    name: 'focusable-code-blocks',
    hooks: {
      postprocessRenderedBlock: (/** @type {{ codeBlock?: { language?: string; meta?: string }; renderData: { blockAst: any } }} */ { codeBlock, renderData }) => {
        /** @param {any} node */
        const visit = (node) => {
          if (!node || typeof node !== 'object') return;
          if (node.type === 'element' && node.tagName === 'pre') {
            node.properties = node.properties ?? {};
            if (node.properties.tabindex === undefined) node.properties.tabindex = 0;
            if (node.properties.role === undefined) node.properties.role = 'region';
            if (
              node.properties.ariaLabel === undefined &&
              node.properties['aria-label'] === undefined
            ) {
              const lang =
                codeBlock?.language && codeBlock.language !== 'plaintext'
                  ? codeBlock.language
                  : '';
              const title = codeBlock?.meta?.match(/title="([^"]+)"/)?.[1] ?? '';
              node.properties['aria-label'] = title
                ? `Code example: ${title}`
                : lang
                  ? `Code example (${lang})`
                  : 'Code example';
            }
          }
          if (Array.isArray(node.children)) node.children.forEach(visit);
        };
        visit(renderData.blockAst);
      },
    },
  };
}

// https://astro.build/config
export default defineConfig({
  site: 'https://mcp-tool-shop-org.github.io',
  base: '/offrig',
  integrations: [
    starlight({
      title: 'offrig',
      logo: {
        src: './src/assets/logo.png',
        alt: '',
        href: '/offrig/',
        replacesTitle: false,
      },
      description: 'Run big models on rented RunPod GPUs, never your own: app, CLI and MCP side-car.',
      disable404Route: true,
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/mcp-tool-shop-org/offrig' },
      ],
      sidebar: [
        {
          label: 'Handbook',
          items: [{ autogenerate: { directory: 'handbook' } }],
        },
      ],
      components: {
        Search: './src/components/Search.astro',
        MarkdownContent: './src/components/MarkdownContent.astro',
      },
      expressiveCode: {
        plugins: [focusableCodeBlocksPlugin()],
      },
      customCss: ['./src/styles/starlight-custom.css'],
    }),
  ],
  vite: {
    plugins: [tailwindcss()],
  },
});
