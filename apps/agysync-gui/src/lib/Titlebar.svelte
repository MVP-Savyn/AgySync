<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";

  const appWindow = getCurrentWindow();

  function minimizeWindow() {
    void appWindow.minimize().catch(() => {});
  }

  function toggleMaximizeWindow() {
    void appWindow.toggleMaximize().catch(() => {});
  }

  function closeWindow() {
    void appWindow.close().catch(() => {});
  }
</script>

<div
  class="custom-titlebar"
  data-tauri-drag-region
  role="presentation"
  ondblclick={toggleMaximizeWindow}
>
  <div class="titlebar-drag-spacer" data-tauri-drag-region></div>

  <div class="window-controls" role="group" aria-label="Controles de ventana">
    <button
      class="win-dot win-dot-min"
      type="button"
      title="Minimizar"
      aria-label="Minimizar ventana"
      onclick={minimizeWindow}
    >
      <svg width="8" height="8" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.7">
        <path stroke-linecap="round" d="M2 5h6" />
      </svg>
    </button>

    <button
      class="win-dot win-dot-max"
      type="button"
      title="Maximizar o restaurar"
      aria-label="Maximizar ventana"
      onclick={toggleMaximizeWindow}
    >
      <svg width="8" height="8" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.5">
        <path stroke-linecap="round" stroke-linejoin="round" d="M2.2 4.6V2.2h2.4M7.8 5.4v2.4H5.4" />
      </svg>
    </button>

    <button
      class="win-dot win-dot-close"
      type="button"
      title="Cerrar a la bandeja"
      aria-label="Cerrar ventana"
      onclick={closeWindow}
    >
      <svg width="8" height="8" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.7">
        <path stroke-linecap="round" d="M2.5 2.5l5 5M7.5 2.5l-5 5" />
      </svg>
    </button>
  </div>
</div>
