<script lang="ts">
  import type { OsKind } from "./api";

  interface Props {
    os: OsKind | string;
    size?: number;
  }

  let { os, size = 13 }: Props = $props();

  const normalized = $derived(os.toLowerCase());
</script>

{#if normalized === "windows"}
  <!-- Monochrome minimalist Windows 4-pane mark -->
  <svg
    class="os-icon"
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <rect x="2.5" y="2.5" width="8.6" height="8.6" rx="1.1" />
    <rect x="12.9" y="2.5" width="8.6" height="8.6" rx="1.1" />
    <rect x="2.5" y="12.9" width="8.6" height="8.6" rx="1.1" />
    <rect x="12.9" y="12.9" width="8.6" height="8.6" rx="1.1" />
  </svg>
{:else if normalized === "macos"}
  <!-- Monochrome minimalist Apple silhouette -->
  <svg
    class="os-icon"
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path
      d="M15.65 3.1c.15 1.38-.42 2.74-1.26 3.68-.83.95-2.17 1.69-3.49 1.58-.17-1.34.48-2.73 1.29-3.62.87-.97 2.27-1.66 3.46-1.64zm3.58 14.37c-.45 1.01-.99 1.95-1.71 2.86-.89 1.13-1.91 2.27-3.29 2.29-1.23.02-1.56-.74-3.23-.74-1.68 0-2.06.72-3.28.76-1.36.05-2.39-1.23-3.29-2.36-1.8-2.29-3.17-6.48-1.32-9.31.91-1.4 2.55-2.29 4.33-2.32 1.35-.03 2.63.91 3.45.91.82 0 2.37-1.13 3.99-.96.68.03 2.59.27 3.81 2.06-.1.06-2.28 1.33-2.25 3.97.03 3.15 2.77 4.2 2.8 4.21-.03.08-.44 1.51-1.01 2.63z"
    />
  </svg>
{:else if normalized === "linux"}
  <!-- Monochrome minimalist Tux penguin silhouette -->
  <svg
    class="os-icon"
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path
      fill-rule="evenodd"
      clip-rule="evenodd"
      d="M12 2.2c-2.55 0-4.3 1.85-4.3 4.55 0 .95.18 1.8.42 2.55-.95 1.1-2.52 3.18-2.82 5.45-.18 1.34.45 2.15 1.48 2.15.42 0 .82-.12 1.15-.35.22.92.62 1.72 1.22 2.32-.65.28-1.58.78-1.65 1.48-.08.78.75 1.15 2.15 1.15 1.05 0 1.82-.32 2.35-.72.53.4 1.3.72 2.35.72 1.4 0 2.23-.37 2.15-1.15-.07-.7-1-1.2-1.65-1.48.6-.6 1-1.4 1.22-2.32.33.23.73.35 1.15.35 1.03 0 1.66-.81 1.48-2.15-.3-2.27-1.87-4.35-2.82-5.45.24-.75.42-1.6.42-2.55 0-2.7-1.75-4.55-4.3-4.55zm-1.45 4.25a.75.75 0 110 1.5.75.75 0 010-1.5zm2.9 0a.75.75 0 110 1.5.75.75 0 010-1.5zM12 9.15c-.88 0-1.58-.48-1.58-.86 0-.28.58-.44 1.58-.44s1.58.16 1.58.44c0 .38-.7.86-1.58.86zm0 1.75c-2.08 0-3.45 2.02-3.45 4.48 0 1.85 1.1 3.12 3.45 3.12s3.45-1.27 3.45-3.12c0-2.46-1.37-4.48-3.45-4.48z"
    />
  </svg>
{:else}
  <!-- Fallback monochrome desktop monitor -->
  <svg
    class="os-icon"
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="2"
    aria-hidden="true"
  >
    <rect x="3" y="4" width="18" height="12" rx="2.5" />
    <path stroke-linecap="round" d="M8 20h8M12 16v4" />
  </svg>
{/if}
