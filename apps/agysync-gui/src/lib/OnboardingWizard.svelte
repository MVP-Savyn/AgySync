<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { fly } from "svelte/transition";
  import { cubicOut } from "svelte/easing";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { open as openFolderDialog } from "@tauri-apps/plugin-dialog";
  import {
    api,
    openSafeHttpsUrl,
    type DashboardSnapshot,
    type OnboardingAuthEvent,
  } from "./api";

  interface Props {
    snapshot: DashboardSnapshot;
    onFinished: (updated: DashboardSnapshot) => void;
    onCloseIfExisting?: () => void;
  }

  let { snapshot, onFinished, onCloseIfExisting }: Props = $props();

  type Step = 1 | 2 | 3 | 4 | 5 | 6;
  type TaskState = "idle" | "running" | "done" | "error";

  let step = $state<Step>(1);
  let direction = $state<1 | -1>(1);
  let prefersReducedMotion = $state(false);

  // Step 2 — Permanent computer name
  let machineName = $state("");
  let machineNameLocked = $state(false);
  let machineNameError = $state<string | null>(null);

  // Step 3 — GitHub Login
  let authWaiting = $state(false);
  let authUrl = $state<string | null>(null);
  let authDeviceCode = $state<string | null>(null);
  let authUserCode = $state<string | null>(null);
  let authCodeCopied = $state(false);
  let authError = $state<string | null>(null);
  let signedInUsername = $state<string | null>(null);
  let devicePollTimer: number | null = null;

  // Step 3 — Automatic preparation tasks
  let taskDetectState = $state<TaskState>("idle");
  let taskDetectDetail = $state("Buscamos la carpeta donde Antigravity guarda tu espacio de trabajo.");
  let taskStorageState = $state<TaskState>("idle");
  let taskStorageDetail = $state("Creamos o conectamos tu espacio privado en tu cuenta de GitHub.");
  let taskIntegrateState = $state<TaskState>("idle");
  let taskIntegrateDetail = $state("Activamos la sincronización silenciosa para trabajar sin interrupciones.");
  let prepError = $state<string | null>(null);
  let prepNeedsManualFolder = $state(false);
  let prepRunning = $state(false);

  // Step 4 — Default projects folder
  let projectsDir = $state("");
  let savingFolder = $state(false);
  let folderError = $state<string | null>(null);

  // Final snapshot produced at step 4->5
  let finishedSnapshot = $state<DashboardSnapshot | null>(null);

  let unlistenAuth: UnlistenFn | null = null;
  let autoAdvanceTimer: number | null = null;
  let disposed = false;

  const progressPercent = $derived((step / 6) * 100);
  const transitionDuration = $derived(prefersReducedMotion ? 0 : 240);

  function goToStep(next: Step) {
    if (autoAdvanceTimer !== null) {
      window.clearTimeout(autoAdvanceTimer);
      autoAdvanceTimer = null;
    }
    direction = next >= step ? 1 : -1;
    step = next;
    if (next === 4) {
      void runAutomaticPreparation();
    }
  }

  function confirmMachineNameStep() {
    const trimmed = machineName.trim();
    if (!trimmed) {
      machineNameError = "Escribe un nombre para identificar a este equipo.";
      return;
    }
    machineName = trimmed.slice(0, 40);
    machineNameError = null;
    goToStep(3);
  }

  function goBack() {
    if (step === 2) {
      goToStep(1);
    } else if (step === 3) {
      void cancelGitHubLogin();
      goToStep(2);
    } else if (step === 4 && !prepRunning) {
      goToStep(3);
    } else if (step === 5 && !savingFolder) {
      goToStep(4);
    }
  }

  function clearTimers() {
    if (devicePollTimer !== null) {
      window.clearTimeout(devicePollTimer);
      devicePollTimer = null;
    }
    if (autoAdvanceTimer !== null) {
      window.clearTimeout(autoAdvanceTimer);
      autoAdvanceTimer = null;
    }
  }

  async function startGitHubLogin(forceBrowserPrompt = false) {
    authError = null;
    authWaiting = true;
    authUrl = null;
    authUserCode = null;
    authDeviceCode = null;
    authCodeCopied = false;
    clearTimers();

    try {
      const res = await api.startOnboardingGitHubLogin(forceBrowserPrompt);
      authUrl = res.authorize_url;

      if (res.mode === "device_flow") {
        authUserCode = res.user_code;
        authDeviceCode = res.device_code;
        try {
          await navigator.clipboard.writeText(res.user_code);
          authCodeCopied = true;
        } catch {
          authCodeCopied = false;
        }
        try {
          await openSafeHttpsUrl(res.authorize_url, ["github.com"]);
        } catch {
          // User can click the reopen link below if OS browser open fails
        }
        scheduleDevicePoll(res.device_code, Math.max(res.interval, 5) * 1000);
      } else {
        try {
          await openSafeHttpsUrl(res.authorize_url, ["github.com"]);
        } catch {
          // User can click the reopen link below
        }
      }
    } catch (e) {
      authWaiting = false;
      authError = String(e);
    }
  }

  function scheduleDevicePoll(deviceCode: string, delayMs: number) {
    if (disposed) return;
    devicePollTimer = window.setTimeout(async () => {
      if (disposed || !authWaiting || authDeviceCode !== deviceCode) return;
      try {
        const poll = await api.pollOnboardingDeviceAuth(deviceCode);
        if (disposed || !authWaiting || authDeviceCode !== deviceCode) return;
        if (poll.status === "authorized") {
          authWaiting = false;
          authUserCode = null;
          authDeviceCode = null;
          signedInUsername = poll.username;
          goToStep(4);
        } else if (poll.status === "pending") {
          scheduleDevicePoll(deviceCode, delayMs);
        } else if (poll.status === "slow_down") {
          scheduleDevicePoll(deviceCode, Math.max((poll.interval_secs ?? 10) * 1000, delayMs + 3000));
        } else if (poll.status === "expired") {
          authWaiting = false;
          authError = "El enlace de verificación caducó. Pulsa el botón para intentarlo de nuevo.";
        } else {
          authWaiting = false;
          authError = "Se canceló el permiso en GitHub. Puedes intentarlo de nuevo cuando quieras.";
        }
      } catch (e) {
        if (disposed) return;
        authWaiting = false;
        authError = String(e);
      }
    }, delayMs);
  }

  async function reopenAuthTab() {
    if (!authUrl) return;
    try {
      await openSafeHttpsUrl(authUrl, ["github.com"]);
    } catch {
      authError = "No pudimos abrir el navegador automáticamente. Copia el enlace de abajo o inténtalo de nuevo.";
    }
  }

  async function copyAuthUrl() {
    if (!authUrl) return;
    try {
      await navigator.clipboard.writeText(authUrl);
      authError = null;
    } catch {
      // Ignore clipboard failure
    }
  }

  async function copyAuthCode() {
    if (!authUserCode) return;
    try {
      await navigator.clipboard.writeText(authUserCode);
      authCodeCopied = true;
    } catch {
      // Ignore clipboard failure
    }
  }

  async function cancelGitHubLogin() {
    clearTimers();
    authWaiting = false;
    authUserCode = null;
    authDeviceCode = null;
    try {
      await api.cancelOnboardingGitHubLogin();
    } catch {
      // Ignore cleanup errors
    }
  }

  async function switchGitHubAccount() {
    try {
      await api.disconnectGitHub();
      signedInUsername = null;
    } catch {
      // Proceed to fresh login regardless
    }
    await startGitHubLogin(true);
  }

  async function runAutomaticPreparation(customGeminiDir: string | null = null) {
    if (prepRunning) return;
    prepRunning = true;
    prepError = null;
    prepNeedsManualFolder = false;

    taskDetectState = "running";
    taskDetectDetail = "Buscando tu instalación local de Antigravity...";
    taskStorageState = "idle";
    taskStorageDetail = "Crearemos o conectaremos tu espacio privado en GitHub.";
    taskIntegrateState = "idle";
    taskIntegrateDetail = "Activaremos la sincronización automática con Antigravity.";

    // 1. Detect local Antigravity installation
    try {
      const check = await api.onboardingCheckAntigravity(customGeminiDir);
      if (!check.detected) {
        taskDetectState = "error";
        taskDetectDetail = "No encontramos Antigravity en la ubicación habitual.";
        prepNeedsManualFolder = true;
        prepError =
          "No pudimos encontrar automáticamente tu carpeta de Antigravity. Asegúrate de haber abierto Antigravity al menos una vez o selecciona su carpeta manualmente.";
        prepRunning = false;
        return;
      }
      taskDetectState = "done";
      taskDetectDetail = "Instalación local de Antigravity encontrada.";
    } catch (e) {
      taskDetectState = "error";
      prepError = `No se pudo comprobar Antigravity: ${String(e)}`;
      prepRunning = false;
      return;
    }

    // 2. Connect or create private GitHub storage
    taskStorageState = "running";
    taskStorageDetail = "Preparando tu espacio privado en GitHub...";
    try {
      const repo = await api.onboardingSetupGitHubStorage();
      taskStorageState = "done";
      taskStorageDetail = repo.created
        ? `Espacio privado creado en tu cuenta (@${repo.owner}).`
        : `Conectado a tu espacio privado existente (@${repo.owner}).`;
    } catch (e) {
      taskStorageState = "error";
      taskStorageDetail = "No pudimos conectar con tu cuenta de GitHub.";
      prepError =
        "No se pudo preparar tu espacio privado en GitHub. Comprueba tu conexión a internet e inténtalo de nuevo.";
      prepRunning = false;
      return;
    }

    // 3. Activate automatic synchronization & Antigravity integration
    taskIntegrateState = "running";
    taskIntegrateDetail = "Activando la sincronización automática...";
    try {
      await api.onboardingActivateIntegration();
      taskIntegrateState = "done";
      taskIntegrateDetail = "Sincronización automática e integración activadas.";
    } catch (e) {
      taskIntegrateState = "error";
      prepError = `No se pudo activar la integración automática: ${String(e)}`;
      prepRunning = false;
      return;
    }

    prepRunning = false;
    autoAdvanceTimer = window.setTimeout(() => {
      if (step === 4 && taskIntegrateState === "done") {
        goToStep(5);
      }
    }, prefersReducedMotion ? 50 : 700);
  }

  async function pickAntigravityFolderManually() {
    const selected = await openFolderDialog({
      directory: true,
      multiple: false,
      title: "Seleccionar carpeta de datos de Antigravity",
    });
    if (typeof selected === "string" && selected.trim()) {
      await runAutomaticPreparation(selected.trim());
    }
  }

  async function pickDefaultProjectsFolder() {
    const selected = await openFolderDialog({
      directory: true,
      multiple: false,
      defaultPath: projectsDir || undefined,
      title: "Elegir carpeta por defecto para tus proyectos",
    });
    if (typeof selected === "string" && selected.trim()) {
      projectsDir = selected.trim();
      folderError = null;
    }
  }

  async function saveFolderAndFinishStep() {
    if (!projectsDir.trim()) {
      folderError = "Elige una carpeta donde guardar tus proyectos descargados.";
      return;
    }
    savingFolder = true;
    folderError = null;
    try {
      finishedSnapshot = await api.completeOnboarding(
        projectsDir.trim(),
        machineName.trim() || null
      );
      goToStep(6);
    } catch (e) {
      folderError = `No pudimos guardar la carpeta seleccionada: ${String(e)}`;
    } finally {
      savingFolder = false;
    }
  }

  function enterMainPanel() {
    if (finishedSnapshot) {
      onFinished(finishedSnapshot);
    } else {
      void api
        .getSnapshot()
        .then((snap) => onFinished(snap))
        .catch((e) => {
          folderError = `No pudimos abrir el panel principal: ${String(e)}`;
        });
    }
  }

  onMount(async () => {
    prefersReducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    projectsDir = snapshot.config.default_projects_dir ?? snapshot.suggested_projects_dir;
    const persistedName = snapshot.config.machine_name?.trim() ?? "";
    machineName = persistedName || snapshot.suggested_machine_name;
    machineNameLocked = persistedName.length > 0;
    signedInUsername = snapshot.authenticated ? snapshot.config.auth.github_username : null;

    const unsub = await listen<OnboardingAuthEvent>("agysync:onboarding-auth", (ev) => {
      if (disposed) return;
      const payload = ev.payload;
      authWaiting = false;
      if (payload.ok) {
        signedInUsername = payload.username;
        authError = null;
        goToStep(4);
      } else if (!payload.canceled) {
        authError =
          payload.error ?? "No se pudo completar el inicio de sesión. Inténtalo de nuevo.";
      }
    });
    if (disposed) {
      unsub();
    } else {
      unlistenAuth = unsub;
    }
  });

  onDestroy(() => {
    disposed = true;
    clearTimers();
    unlistenAuth?.();
    if (authWaiting) {
      authWaiting = false;
      void api.cancelOnboardingGitHubLogin().catch(() => {});
    }
  });
</script>

<div class="onboarding-shell">
  <!-- Thin top progress indicator -->
  <div class="onboarding-progress-bar" role="progressbar" aria-valuenow={step} aria-valuemin={1} aria-valuemax={6}>
    <div class="onboarding-progress-fill" style="width: {progressPercent}%"></div>
  </div>

  <!-- Minimal top bar with Back button and subtle step dots -->
  <header class="onboarding-topbar">
    <div>
      {#if step === 2 || (step === 3 && !authWaiting) || (step === 4 && !prepRunning) || (step === 5 && !savingFolder)}
        <button class="icon-btn" title="Paso anterior" aria-label="Atrás" onclick={goBack}>
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1">
            <path stroke-linecap="round" stroke-linejoin="round" d="M15 18l-6-6 6-6" />
          </svg>
        </button>
      {:else if step === 1 && onCloseIfExisting}
        <button class="icon-btn" title="Volver al panel" aria-label="Volver al panel" onclick={onCloseIfExisting}>
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1">
            <path stroke-linecap="round" stroke-linejoin="round" d="M15 18l-6-6 6-6" />
          </svg>
        </button>
      {/if}
    </div>

    <div class="onboarding-step-dots" aria-label={`Paso ${step} de 6`}>
      {#each [1, 2, 3, 4, 5, 6] as s}
        <span
          class="onboarding-dot"
          class:active={step === s}
          class:done={step > s}
        ></span>
      {/each}
    </div>

    <div class="muted" style="font-size: 12px">Paso {step} de 6</div>
  </header>

  <main class="onboarding-stage">
    {#key step}
      <section
        class="onboarding-card"
        in:fly={{ y: direction * 12, duration: transitionDuration, easing: cubicOut }}
      >
        {#if step === 1}
          <!-- STEP 1: WELCOME -->
          <div class="onboarding-logo-wrap" aria-hidden="true">
            <svg width="36" height="36" viewBox="0 0 36 36" fill="none">
              <circle cx="18" cy="18" r="15" stroke="currentColor" stroke-width="2.2" style="color: var(--primary)" />
              <path
                d="M12.5 19.5C12.5 16.46 14.96 14 18 14C20.2 14 22.1 15.29 22.97 17.16M23.5 16.5C23.5 19.54 21.04 22 18 22C15.8 22 13.9 20.71 13.03 18.84"
                stroke="currentColor"
                stroke-width="2.2"
                stroke-linecap="round"
                style="color: var(--primary)"
              />
              <circle cx="18" cy="18" r="2.2" fill="currentColor" style="color: var(--primary)" />
            </svg>
          </div>

          <h1 class="onboarding-title">
            Bienvenido a <span class="brand-agy">Agy</span><span class="brand-sync">Sync</span>
          </h1>
          <p class="onboarding-subtitle">
            Mantiene tu memoria y tus proyectos de Antigravity sincronizados entre tus ordenadores automáticamente, para que puedas seguir trabajando desde donde lo dejaste.
          </p>

          <div class="onboarding-actions">
            <button class="btn btn-primary btn-lg" onclick={() => goToStep(2)}>
              Empezar
            </button>
          </div>

        {:else if step === 2}
          <!-- STEP 2: PERMANENT COMPUTER NAME -->
          <div class="onboarding-logo-wrap" aria-hidden="true">
            <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" style="color: var(--primary)">
              <rect x="3" y="4" width="18" height="12" rx="2.5" />
              <path stroke-linecap="round" d="M8 20h8M12 16v4" />
            </svg>
          </div>

          <h1 class="onboarding-title">Nombra este ordenador</h1>
          <p class="onboarding-subtitle" style="margin-bottom: 16px">
            Este nombre permanente identificará a este equipo en tus otros ordenadores para filtrar y organizar tus proyectos.
          </p>

          <div class="onboarding-name-field">
            <input
              class="input onboarding-name-input"
              type="text"
              maxlength="40"
              placeholder="Ej. SAVIN, MacBook, PC Casa..."
              disabled={machineNameLocked}
              bind:value={machineName}
              onkeydown={(e) => {
                if (e.key === "Enter") confirmMachineNameStep();
              }}
            />
            {#if machineNameLocked}
              <span class="muted" style="font-size: 11.5px">
                Nombre permanente ya asignado a este equipo.
              </span>
            {:else}
              <span class="muted" style="font-size: 11.5px">
                Se guardará de forma permanente en este ordenador.
              </span>
            {/if}
          </div>

          {#if machineNameError}
            <div class="onboarding-error-note">{machineNameError}</div>
          {/if}

          <div class="onboarding-actions">
            <button class="btn btn-primary btn-lg" onclick={confirmMachineNameStep}>
              Continuar
            </button>
          </div>

        {:else if step === 3}
          <!-- STEP 3: SIGN IN WITH GITHUB (ZERO TECHNICAL INPUTS) -->
          <div class="onboarding-logo-wrap" aria-hidden="true">
            <svg width="34" height="34" viewBox="0 0 24 24" fill="currentColor" style="color: var(--text-strong)">
              <path
                fill-rule="evenodd"
                clip-rule="evenodd"
                d="M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0112 6.844c.85.004 1.705.115 2.504.337 1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.019 10.019 0 0022 12.017C22 6.484 17.522 2 12 2z"
              />
            </svg>
          </div>

          <h1 class="onboarding-title">Conecta tu cuenta de GitHub</h1>
          <p class="onboarding-subtitle">
            Usaremos tu cuenta de GitHub como espacio privado automático para guardar y sincronizar tus datos de forma segura entre ordenadores.
          </p>

          {#if authError}
            <div class="onboarding-error-note">{authError}</div>
          {/if}

          {#if authWaiting}
            <div class="onboarding-waiting">
              <div class="onboarding-spinner" aria-hidden="true"></div>
              <div style="font-weight: 600; color: var(--text-strong)">
                Completa el inicio de sesión en tu navegador...
              </div>
              {#if authUserCode}
                <div class="muted" style="max-width: 360px">
                  Introduce este código en la página de GitHub que acabamos de abrir{authCodeCopied ? " (ya lo copiamos por ti)" : ""}:
                </div>
                <button
                  type="button"
                  class="code-box"
                  style="width: 100%; margin: 4px 0; cursor: pointer"
                  title="Pulsa para copiar el código"
                  onclick={copyAuthCode}
                >
                  {authUserCode}
                </button>
              {:else}
                <div class="muted">
                  En cuanto confirmes el acceso, continuaremos automáticamente.
                </div>
              {/if}

              <div class="onboarding-actions-row" style="margin-top: 4px">
                {#if authUrl}
                  <button class="onboarding-link-btn" onclick={reopenAuthTab}>
                    Volver a abrir pestaña
                  </button>
                  <button class="onboarding-link-btn" onclick={copyAuthUrl}>
                    Copiar enlace
                  </button>
                {/if}
                <button class="onboarding-link-btn" onclick={cancelGitHubLogin}>
                  Cancelar
                </button>
              </div>
            </div>
          {:else if signedInUsername}
            <div class="onboarding-waiting">
              <div style="font-weight: 600; color: var(--text-strong)">
                Sesión conectada como @{signedInUsername}
              </div>
              <div class="muted">Tu acceso ya está guardado de forma segura en este ordenador.</div>
              <div class="onboarding-actions-row" style="margin-top: 6px">
                <button class="btn btn-primary btn-lg" onclick={() => goToStep(4)}>
                  Continuar con @{signedInUsername}
                </button>
              </div>
              <button class="onboarding-link-btn" onclick={switchGitHubAccount}>
                Usar otra cuenta de GitHub
              </button>
            </div>
          {:else}
            <div class="onboarding-actions">
              <button class="btn btn-primary btn-lg" onclick={() => startGitHubLogin(false)}>
                <svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                  <path
                    fill-rule="evenodd"
                    clip-rule="evenodd"
                    d="M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0112 6.844c.85.004 1.705.115 2.504.337 1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.019 10.019 0 0022 12.017C22 6.484 17.522 2 12 2z"
                  />
                </svg>
                Iniciar sesión con GitHub
              </button>
              <span class="muted">Se abrirá tu navegador y volverás aquí automáticamente.</span>
            </div>
          {/if}

        {:else if step === 4}
          <!-- STEP 4: AUTOMATIC PREPARATION -->
          <h1 class="onboarding-title">Preparando tu entorno</h1>
          <p class="onboarding-subtitle" style="margin-bottom: 18px">
            Estamos dejando todo listo automáticamente. Esto solo tardará unos segundos.
          </p>

          <div class="onboarding-checklist">
            <div class="onboarding-task" class:done={taskDetectState === "done"} class:error={taskDetectState === "error"}>
              <div class="onboarding-task-icon {taskDetectState}" aria-hidden="true">
                {#if taskDetectState === "done"}
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="none">
                    <path class="onboarding-check-path" d="M3.5 8.5L6.5 11.5L12.5 4.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" />
                  </svg>
                {:else if taskDetectState === "error"}
                  <span style="font-size: 13px; font-weight: 700">!</span>
                {/if}
              </div>
              <div>
                <div class="onboarding-task-title">Detección de Antigravity</div>
                <div class="onboarding-task-desc">{taskDetectDetail}</div>
              </div>
            </div>

            <div class="onboarding-task" class:done={taskStorageState === "done"} class:error={taskStorageState === "error"}>
              <div class="onboarding-task-icon {taskStorageState}" aria-hidden="true">
                {#if taskStorageState === "done"}
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="none">
                    <path class="onboarding-check-path" d="M3.5 8.5L6.5 11.5L12.5 4.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" />
                  </svg>
                {:else if taskStorageState === "error"}
                  <span style="font-size: 13px; font-weight: 700">!</span>
                {/if}
              </div>
              <div>
                <div class="onboarding-task-title">Espacio privado en GitHub</div>
                <div class="onboarding-task-desc">{taskStorageDetail}</div>
              </div>
            </div>

            <div class="onboarding-task" class:done={taskIntegrateState === "done"} class:error={taskIntegrateState === "error"}>
              <div class="onboarding-task-icon {taskIntegrateState}" aria-hidden="true">
                {#if taskIntegrateState === "done"}
                  <svg width="14" height="14" viewBox="0 0 16 16" fill="none">
                    <path class="onboarding-check-path" d="M3.5 8.5L6.5 11.5L12.5 4.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" />
                  </svg>
                {:else if taskIntegrateState === "error"}
                  <span style="font-size: 13px; font-weight: 700">!</span>
                {/if}
              </div>
              <div>
                <div class="onboarding-task-title">Sincronización automática con Antigravity</div>
                <div class="onboarding-task-desc">{taskIntegrateDetail}</div>
              </div>
            </div>
          </div>

          {#if prepError}
            <div class="onboarding-error-note">{prepError}</div>
            <div class="onboarding-actions-row">
              {#if prepNeedsManualFolder}
                <button class="btn btn-primary" onclick={pickAntigravityFolderManually}>
                  Elegir carpeta de Antigravity...
                </button>
              {/if}
              <button class="btn" onclick={() => runAutomaticPreparation()}>
                Reintentar
              </button>
            </div>
          {:else if taskIntegrateState === "done"}
            <div class="onboarding-actions">
              <button class="btn btn-primary btn-lg" onclick={() => goToStep(5)}>
                Continuar
              </button>
            </div>
          {/if}

        {:else if step === 5}
          <!-- STEP 5: DEFAULT PROJECTS FOLDER -->
          <div class="onboarding-logo-wrap" aria-hidden="true">
            <svg width="32" height="32" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" style="color: var(--primary)">
              <path stroke-linecap="round" stroke-linejoin="round" d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z" />
            </svg>
          </div>

          <h1 class="onboarding-title">Carpeta para tus proyectos</h1>
          <p class="onboarding-subtitle" style="margin-bottom: 12px">
            Aquí se guardarán por defecto los proyectos que decidas descargar desde tus otros ordenadores. Siempre podrás cambiarla más adelante.
          </p>

          <div class="onboarding-folder-box">
            <div>
              <div class="muted" style="font-size: 11.5px; margin-bottom: 2px">Ubicación seleccionada</div>
              <div class="onboarding-folder-path">{projectsDir}</div>
            </div>
            <button class="btn btn-sm" disabled={savingFolder} onclick={pickDefaultProjectsFolder}>
              Cambiar...
            </button>
          </div>

          {#if folderError}
            <div class="onboarding-error-note">{folderError}</div>
          {/if}

          <div class="onboarding-actions">
            <button
              class="btn btn-primary btn-lg"
              disabled={savingFolder}
              onclick={saveFolderAndFinishStep}
            >
              {savingFolder ? "Guardando..." : "Continuar"}
            </button>
          </div>

        {:else if step === 6}
          <!-- STEP 6: ALL SET -->
          <div class="onboarding-success-ring" aria-hidden="true">
            <svg width="34" height="34" viewBox="0 0 24 24" fill="none">
              <path
                class="onboarding-check-path"
                d="M5 13l4 4L19 7"
                stroke="currentColor"
                stroke-width="2.6"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
            </svg>
          </div>

          <h1 class="onboarding-title">¡Todo listo!</h1>
          <p class="onboarding-subtitle">
            AgySync se abrirá automáticamente junto a Antigravity en segundo plano y terminará cualquier subida pendiente incluso al cerrarlo.
          </p>

          <div class="onboarding-actions">
            <button class="btn btn-primary btn-lg" onclick={enterMainPanel}>
              Abrir panel principal
            </button>
          </div>
        {/if}
      </section>
    {/key}
  </main>
</div>
