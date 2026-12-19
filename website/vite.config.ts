import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';
import { svedocsPreprocess, svedocsSvelteExtensions } from 'svedocs/svelte';
import { svedocs } from 'svedocs/vite';
import svedocsConfig from './svedocs.config.ts';

export default defineConfig({
  plugins: [
    svedocs({
      config: svedocsConfig,
      theme: {
        components: {
          Brand: '#lib/theme/Brand.svelte',
          Sidebar: '#lib/theme/DocumentationNav.svelte'
        }
      }
    }),
    tailwindcss(),
    sveltekit({
      adapter: adapter(),
      extensions: [...svedocsSvelteExtensions],
      preprocess: [vitePreprocess(), svedocsPreprocess()],
      prerender: { entries: ['*'] }
    })
  ]
});
