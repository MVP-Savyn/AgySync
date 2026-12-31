<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { open as openFolderDialog } from "@tauri-apps/plugin-dialog";
  import { disable as disableAutostart, enable as enableAutostart } from "@tauri-apps/plugin-autostart";
  import OnboardingWizard from "./lib/OnboardingWizard.svelte";
  import OsIcon from "./lib/OsIcon.svelte";
  import Titlebar from "./lib/Titlebar.svelte";
  import antigravityLogo from "./assets/antigravity.svg";
  import {
    api,
    openSafeHttpsUrl,
    type AppSessionKind,
    type BundleProviderKind,
    type BundleRecord,
    type DashboardSnapshot,
    type DiscoveredProject,
    type MachineRecord,
    type NewerLocalFile,
    type OsKind,
    type ProjectsOverview,
    type SessionQueueEvent,
    type TrayHealth,
    type UploadJob,
    type UploadJobStatus,
  } from "./lib/api";

  type MainView = "projects" | "settings" | "conflicts";
  const SESSION_STORAGE_KEY = "agysync:active-session";

  function loadStoredSession(): AppSessionKind {
    if (typeof window === "undefined") return "antigravity";
    return window.localStorage.getItem(SESSION_STORAGE_KEY) === "opencode"
      ? "opencode"
      : "antigravity";
  }

  let activeSession = $state<AppSessionKind>(loadStoredSession());
  let sessionSwitchSeq = 0;
  let sessionPulse = $state(false);
  let sessionPulseTimer: number | null = null;
  let disposed = false;
  let snapshot = $state<DashboardSnapshot | null>(null);
  let projectsOverview = $state<ProjectsOverview | null>(null);
  let showOnboarding = $state(false);
  let reopenedOnboarding = $state(false);
  let view = $state<MainView>("projects");
  let introPhase = $state<"center" | "ready">("center");
  let introPlayed = false;
  let introTimer: number | null = null;

  let initialSyncing = $state(false);
  let syncingNow = $state(false);
  let busy = $state(false);
  let avatarFailed = $state(false);
  let toast = $state<{ kind: "info" | "error"; text: string } | null>(null);

  // Project transfer interactive states
  let expandedProjectId = $state<string | null>(null);
  let optimisticUploadingIds = $state<string[]>([]);
  let selectedMachineIds = $state<string[]>([]);
  let onlyRemoteFilter = $state(false);
  let groupByMachine = $state(false);
  let machineNameDraft = $state("");
  let savingMachineName = $state(false);
  let archivingConfirmId = $state<string | null>(null);
  let archivingMachineId = $state<string | null>(null);
  let openingGitHubRemote = $state<string | null>(null);
  let resolvedGitHubCache: Record<string, string> = {};
  let selectedDownloadOs = $state<Record<string, OsKind>>({});

  // Living ambient background palette (persisted in localStorage)
  interface AmbientPalette {
    c1: string;
    c2: string;
    c3: string;
  }

  const DEFAULT_AMBIENT_PALETTE: AmbientPalette = {
    c1: "#3b82f6",
    c2: "#0ea5e9",
    c3: "#6366f1",
  };

  const AMBIENT_PRESETS: Array<{ name: string; palette: AmbientPalette }> = [
    { name: "Océano", palette: { c1: "#3b82f6", c2: "#0ea5e9", c3: "#6366f1" } },
    { name: "Aurora", palette: { c1: "#8b5cf6", c2: "#06b6d4", c3: "#ec4899" } },
    { name: "Esmeralda", palette: { c1: "#10b981", c2: "#0ea5e9", c3: "#14b8a6" } },
    { name: "Atardecer", palette: { c1: "#f97316", c2: "#ec4899", c3: "#8b5cf6" } },
    { name: "Ciber", palette: { c1: "#06b6d4", c2: "#2563eb", c3: "#22d3ee" } },
    { name: "Rubí", palette: { c1: "#f43f5e", c2: "#a855f7", c3: "#fb7185" } },
  ];

  const PALETTE_STORAGE_KEY = "agysync:ambient-palette";

  function loadStoredPalette(): AmbientPalette {
    if (typeof window === "undefined") return { ...DEFAULT_AMBIENT_PALETTE };
    try {
      const raw = window.localStorage.getItem(PALETTE_STORAGE_KEY);
      if (!raw) return { ...DEFAULT_AMBIENT_PALETTE };
      const parsed = JSON.parse(raw) as Partial<AmbientPalette>;
      const hex = /^#[0-9a-fA-F]{6}$/;
      if (parsed.c1 && parsed.c2 && parsed.c3 && hex.test(parsed.c1) && hex.test(parsed.c2) && hex.test(parsed.c3)) {
        return { c1: parsed.c1, c2: parsed.c2, c3: parsed.c3 };
      }
    } catch {
      // Ignore malformed storage
    }
    return { ...DEFAULT_AMBIENT_PALETTE };
  }

  let ambientPalette = $state<AmbientPalette>(loadStoredPalette());
  let colorPopoverOpen = $state(false);
  let lastRandomHue = 215;

  function persistAmbientPalette(next: AmbientPalette) {
    ambientPalette = next;
    try {
      window.localStorage.setItem(PALETTE_STORAGE_KEY, JSON.stringify(next));
    } catch {
      // Ignore storage quota errors
    }
  }

  function hslToHex(h: number, s: number, l: number): string {
    const sNorm = s / 100;
    const lNorm = l / 100;
    const c = (1 - Math.abs(2 * lNorm - 1)) * sNorm;
    const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
    const m = lNorm - c / 2;
    let r = 0;
    let g = 0;
    let b = 0;
    if (h < 60) {
      r = c;
      g = x;
    } else if (h < 120) {
      r = x;
      g = c;
    } else if (h < 180) {
      g = c;
      b = x;
    } else if (h < 240) {
      g = x;
      b = c;
    } else if (h < 300) {
      r = x;
      b = c;
    } else {
      r = c;
      b = x;
    }
    const toHex = (v: number) =>
      Math.round((v + m) * 255)
        .toString(16)
        .padStart(2, "0");
    return `#${toHex(r)}${toHex(g)}${toHex(b)}`;
  }

  function randomizeAmbientPalette() {
    // Shift hue noticeably from previous value while preserving smooth analogous harmony
    const h1 = (lastRandomHue + 55 + Math.floor(Math.random() * 250)) % 360;
    lastRandomHue = h1;
    const h2 = (h1 + 38 + Math.floor(Math.random() * 42)) % 360;
    const h3 = (h1 + 300 + Math.floor(Math.random() * 38)) % 360;
    persistAmbientPalette({
      c1: hslToHex(h1, 84, 58),
      c2: hslToHex(h2, 86, 54),
      c3: hslToHex(h3, 78, 60),
    });
  }

  function updateManualAmbientColor(slot: "c1" | "c2" | "c3", value: string) {
    persistAmbientPalette({
      ...ambientPalette,
      [slot]: value,
    });
  }

  function resetAmbientPalette() {
    lastRandomHue = 215;
    persistAmbientPalette({ ...DEFAULT_AMBIENT_PALETTE });
  }
  let pendingOverwrite = $state<{
    projectId: string;
    projectName: string;
    sourceOs: OsKind;
    destDir: string;
    newerFiles: NewerLocalFile[];
    localArchivePath: string | null;
  } | null>(null);
  let browserFallback = $state<{
    projectId: string;
    projectName: string;
    sourceOs: OsKind;
    destDir: string;
    downloadPage: string;
    expectedFilename: string;
    reason: string;
  } | null>(null);

  let unlistenRefresh: UnlistenFn | null = null;
  let unlistenNav: UnlistenFn | null = null;
  let unlistenQueue: UnlistenFn | null = null;
  let toastTimer: number | null = null;

  // 12 evenly spaced dots around the circular avatar (clockwise from 12 o'clock)
  const orbitDots = Array.from({ length: 12 }, (_, i) => {
    const angle = (i * 30 - 90) * (Math.PI / 180);
    const radius = 61;
    return {
      cx: 69 + radius * Math.cos(angle),
      cy: 69 + radius * Math.sin(angle),
      delaySec: ((i - 12) * 0.1).toFixed(2),
    };
  });

  // 8 mini clockwise opacity-wave dots shown per project while queued or uploading
  const miniOrbitDots = Array.from({ length: 8 }, (_, i) => {
    const angle = (i * 45 - 90) * (Math.PI / 180);
    const radius = 10.5;
    return {
      cx: 15 + radius * Math.cos(angle),
      cy: 15 + radius * Math.sin(angle),
      delaySec: ((i - 8) * 0.11).toFixed(2),
    };
  });

  const healthLabels: Record<TrayHealth, string> = {
    synced: "Sincronizado",
    syncing: "Sincronizando...",
    offline_queued: "Sin conexión",
    conflict_or_error: "Requiere atención",
    paused: "En pausa",
  };

  function isJobActive(status: UploadJobStatus): boolean {
    return (
      status === "pending" ||
      status === "compressing" ||
      status === "uploading" ||
      status === "verifying" ||
      status === "cleaning_old"
    );
  }

  function showToast(kind: "info" | "error", text: string) {
    toast = { kind, text };
    if (toastTimer !== null) window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => {
      toast = null;
    }, 5500);
  }

  function formatBytes(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  }

  function formatSpeed(bytesPerSec: number): string {
    if (bytesPerSec <= 0) return "";
    return `${(bytesPerSec / (1024 * 1024)).toFixed(1)} MB/s`;
  }

  function formatRelativeTime(iso: string | null): string {
    if (!iso) return "Aún sin sincronizar";
    const diffSec = Math.max(0, Math.floor((Date.now() - new Date(iso).getTime()) / 1000));
    if (diffSec < 45) return "Hace un momento";
    if (diffSec < 3600) return `Hace ${Math.floor(diffSec / 60)} min`;
    if (diffSec < 86400) return `Hace ${Math.floor(diffSec / 3600)} h`;
    return new Date(iso).toLocaleDateString();
  }

  function formatExactDateTime(iso: string): string {
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    return d.toLocaleString(undefined, {
      day: "2-digit",
      month: "short",
      hour: "2-digit",
      minute: "2-digit",
    });
  }

  function toggleExpandProject(id: string) {
    expandedProjectId = expandedProjectId === id ? null : id;
  }

  function isFromThisMachine(bundle: BundleRecord): boolean {
    if (!projectsOverview) return false;
    if (bundle.machine_id) {
      if (projectsOverview.self_machine_ids.includes(bundle.machine_id)) {
        return true;
      }
      if (projectsOverview.current_machine_id) {
        return bundle.machine_id === projectsOverview.current_machine_id;
      }
    }
    if (bundle.source_os !== projectsOverview.current_os) {
      return false;
    }
    const bName = bundle.machine_name.trim().toLowerCase();
    return (
      bName === projectsOverview.current_machine_name.trim().toLowerCase() ||
      bName === projectsOverview.current_os_hostname.trim().toLowerCase()
    );
  }

  function hasNewerRemoteVersion(proj: DiscoveredProject, remoteList: BundleRecord[]): boolean {
    const latest = remoteList[0];
    if (!latest) return false;
    if (proj.synced_bundle_sha256 && proj.synced_bundle_sha256 === latest.archive_sha256) {
      return false;
    }
    if (isFromThisMachine(latest)) {
      return false;
    }
    const latestTs = Math.floor(new Date(latest.created_at).getTime() / 1000);
    const ownBundle = remoteList.find((b) => isFromThisMachine(b));
    const ownTs = ownBundle ? Math.floor(new Date(ownBundle.created_at).getTime() / 1000) : 0;
    return latestTs > Math.max(proj.latest_mtime_unix_secs, ownTs);
  }

  async function openProjectFolder(path: string) {
    try {
      await api.openLocalFolder(path);
    } catch (e) {
      showToast("error", String(e));
    }
  }

  async function changeProjectLocation(proj: DiscoveredProject) {
    const selected = await openFolderDialog({
      directory: true,
      multiple: false,
      defaultPath: proj.local_path,
      title: `Nueva ubicación local para '${proj.name}'`,
    });
    if (typeof selected !== "string" || !selected.trim()) return;
    busy = true;
    try {
      projectsOverview = await api.remapProjectLocation(
        proj.project_id,
        proj.name,
        selected.trim(),
        activeSession
      );
      showToast("info", `Ubicación de '${proj.name}' actualizada.`);
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  function osLabel(os: OsKind | string): string {
    if (os === "windows") return "Windows";
    if (os === "linux") return "Linux";
    if (os === "macos") return "macOS";
    return os;
  }

  function activeBranchName(): string {
    if (activeSession === "opencode") {
      return snapshot?.config.opencode?.branch?.trim() || "OpenSync";
    }
    return snapshot?.config.git.branch?.trim() || "main";
  }

  function githubRepoUrl(): string | null {
    const remote = snapshot?.config.git.remote_url?.trim();
    let base: string | null = null;
    if (remote && remote.startsWith("https://github.com/")) {
      base = remote.replace(/\.git$/i, "");
    } else {
      const user = snapshot?.config.auth.github_username?.trim();
      const repo = snapshot?.config.git.repo_name?.trim();
      if (user && repo) {
        base = `https://github.com/${user}/${repo}`;
      }
    }
    if (!base) return null;
    if (activeSession === "opencode") {
      return `${base}/tree/${encodeURIComponent(activeBranchName())}`;
    }
    return base;
  }

  function githubRepoSlug(): string | null {
    const remote = snapshot?.config.git.remote_url?.trim();
    let slug: string | null = null;
    if (remote && remote.startsWith("https://github.com/")) {
      slug = remote.replace(/\.git$/i, "").replace(/^https:\/\/github\.com\//i, "");
    } else {
      const user = snapshot?.config.auth.github_username?.trim();
      const repo = snapshot?.config.git.repo_name?.trim();
      if (user && repo) slug = `${user}/${repo}`;
    }
    if (!slug) return null;
    return `${slug} · ${activeBranchName()}`;
  }

  async function openPrivateRepoInBrowser() {
    const url = githubRepoUrl();
    if (!url) {
      showToast("error", "Aún no hay un repositorio privado conectado.");
      return;
    }
    try {
      await openSafeHttpsUrl(url, ["github.com"]);
    } catch (e) {
      showToast("error", `No se pudo abrir el navegador: ${String(e)}`);
    }
  }

  function isGitHubRemote(remote: string | null | undefined): boolean {
    if (!remote) return false;
    const trimmed = remote.trim();
    if (trimmed.toLowerCase().startsWith("git@github.com:")) return true;
    try {
      const parsed = new URL(trimmed);
      return parsed.hostname.toLowerCase() === "github.com";
    } catch {
      return false;
    }
  }

  async function openProjectGitHubLink(remote: string) {
    const key = remote.trim();
    if (!key) return;
    const cached = resolvedGitHubCache[key];
    if (cached) {
      try {
        await openSafeHttpsUrl(cached, ["github.com", ".github.io"]);
      } catch (e) {
        showToast("error", `No se pudo abrir el navegador: ${String(e)}`);
      }
      return;
    }

    openingGitHubRemote = key;
    try {
      const resolved = await api.resolveProjectGitHubUrl(key);
      if (Object.keys(resolvedGitHubCache).length > 100) {
        resolvedGitHubCache = {};
      }
      resolvedGitHubCache[key] = resolved.url;
      await openSafeHttpsUrl(resolved.url, ["github.com", ".github.io"]);
    } catch (e) {
      showToast("error", `No se pudo abrir el enlace de GitHub: ${String(e)}`);
    } finally {
      if (openingGitHubRemote === key) {
        openingGitHubRemote = null;
      }
    }
  }

  function friendlyJobError(raw: string | null): string {
    if (!raw) return "No se pudo completar la subida.";
    if (raw.includes("Repository is empty")) {
      return "El almacén remoto se estaba inicializando. Pulsa Reintentar para subirlo ahora.";
    }
    if (raw.includes("401") || raw.includes("403") || raw.toLowerCase().includes("token")) {
      return "Tu sesión de GitHub caducó. Vuelve a conectar en Ajustes.";
    }
    if (raw.toLowerCase().includes("timeout") || raw.toLowerCase().includes("dns")) {
      return "Sin conexión con GitHub. Puedes reintentar cuando vuelva internet.";
    }
    return raw.length > 120 ? `${raw.slice(0, 120)}…` : raw;
  }

  function joinPath(base: string, child: string): string {
    const cleanChild = child.replace(/[<>:"/\\|?*]/g, "-").trim() || "proyecto";
    const sep = base.includes("\\") ? "\\" : "/";
    return `${base.replace(/[\\/]+$/, "")}${sep}${cleanChild}`;
  }

  function activeQueueJobs(): UploadJob[] {
    const jobs = projectsOverview?.upload_queue.jobs ?? snapshot?.upload_queue.jobs ?? [];
    return jobs.filter((j) => isJobActive(j.status));
  }

  function awaitingConsentJobs(): UploadJob[] {
    const jobs = projectsOverview?.upload_queue.jobs ?? snapshot?.upload_queue.jobs ?? [];
    return jobs.filter((j) => j.status === "awaiting_gofile_consent");
  }

  function latestJobForProject(projectId: string): UploadJob | null {
    const jobs = projectsOverview?.upload_queue.jobs ?? snapshot?.upload_queue.jobs ?? [];
    for (let i = jobs.length - 1; i >= 0; i--) {
      if (jobs[i].project_id === projectId && jobs[i].status !== "canceled") {
        return jobs[i];
      }
    }
    return null;
  }

  function unresolvedConflictsCount(): number {
    return snapshot?.state.conflicts.filter((c) => !c.resolved).length ?? 0;
  }

  function bundlesForProject(projectId: string): BundleRecord[] {
    return projectsOverview?.remote_bundles.filter((b) => b.project_id === projectId) ?? [];
  }

  function isProjectFullySynced(proj: DiscoveredProject): boolean {
    const job = latestJobForProject(proj.project_id);
    const jobActive = job ? isJobActive(job.status) : false;
    if (jobActive || optimisticUploadingIds.includes(proj.project_id)) {
      return false;
    }
    const remoteList = bundlesForProject(proj.project_id);
    const latestBundle = remoteList[0] ?? null;
    if (!latestBundle) return false;
    return !proj.has_local_changes && !hasNewerRemoteVersion(proj, remoteList);
  }

  function sortedLocalProjects(): DiscoveredProject[] {
    if (!projectsOverview) return [];
    return [...projectsOverview.projects].sort((a, b) => {
      const aSynced = isProjectFullySynced(a) ? 1 : 0;
      const bSynced = isProjectFullySynced(b) ? 1 : 0;
      if (aSynced !== bSynced) return aSynced - bSynced;
      return a.name.localeCompare(b.name, undefined, { sensitivity: "base" });
    });
  }

  function pendingUploadProjects(): DiscoveredProject[] {
    if (!projectsOverview) return [];
    return projectsOverview.projects.filter(
      (p) =>
        !isProjectFullySynced(p) &&
        (p.has_local_changes || bundlesForProject(p.project_id).length === 0)
    );
  }

  function startIntroChoreography() {
    if (introPlayed) return;
    introPlayed = true;
    const reduced =
      typeof window !== "undefined" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (reduced) {
      introPhase = "ready";
      return;
    }
    introPhase = "center";
    if (introTimer !== null) window.clearTimeout(introTimer);
    introTimer = window.setTimeout(() => {
      introPhase = "ready";
    }, 560);
  }

  function knownMachines(): MachineRecord[] {
    return projectsOverview?.machines ?? [];
  }

  function activeSelectedMachineIds(): string[] {
    if (selectedMachineIds.length === 0) return [];
    const valid = new Set(knownMachines().map((m) => m.machine_id));
    return selectedMachineIds.filter((id) => valid.has(id));
  }

  function toggleMachineFilter(machineId: string) {
    if (projectsOverview && machineId === projectsOverview.current_machine_id && onlyRemoteFilter) {
      onlyRemoteFilter = false;
    }
    if (selectedMachineIds.includes(machineId)) {
      selectedMachineIds = selectedMachineIds.filter((id) => id !== machineId);
    } else {
      selectedMachineIds = [...selectedMachineIds, machineId];
    }
  }

  function toggleOnlyRemoteFilter() {
    onlyRemoteFilter = !onlyRemoteFilter;
    if (onlyRemoteFilter) {
      groupByMachine = false;
      if (projectsOverview) {
        selectedMachineIds = selectedMachineIds.filter(
          (id) => id !== projectsOverview!.current_machine_id
        );
      }
    }
  }

  function clearMachineFilters() {
    selectedMachineIds = [];
    onlyRemoteFilter = false;
  }

  function formatLastSeen(machine: MachineRecord, isCurrent: boolean): string {
    if (isCurrent) return "Activo ahora";
    const rel = formatRelativeTime(machine.last_seen_at);
    return `Visto ${rel.charAt(0).toLowerCase()}${rel.slice(1)}`;
  }

  async function archiveOldMachine(machine: MachineRecord) {
    archivingMachineId = machine.machine_id;
    try {
      projectsOverview = await api.archiveMachine(machine.machine_id, activeSession);
      selectedMachineIds = selectedMachineIds.filter((id) => id !== machine.machine_id);
      archivingConfirmId = null;
      showToast(
        "info",
        `Equipo '${machine.machine_name}' retirado. Sus proyectos en la nube siguen intactos.`
      );
    } catch (e) {
      showToast("error", String(e));
    } finally {
      archivingMachineId = null;
    }
  }

  function machinesHavingProject(projectId: string): MachineRecord[] {
    return knownMachines().filter((m) => m.project_ids.includes(projectId));
  }

  function projectMatchesMachineFilter(projectId: string): boolean {
    const selected = activeSelectedMachineIds();
    if (selected.length === 0) return true;
    const byId = new Map(knownMachines().map((m) => [m.machine_id, m]));
    return selected.every((mid) => byId.get(mid)?.project_ids.includes(projectId) ?? false);
  }

  function remoteOnlyBundles(): BundleRecord[] {
    if (!projectsOverview) return [];
    const localIds = new Set(projectsOverview.projects.map((p) => p.project_id));
    const seen = new Set<string>();
    const result: BundleRecord[] = [];
    for (const b of projectsOverview.remote_bundles) {
      if (localIds.has(b.project_id) || isFromThisMachine(b) || seen.has(b.project_id)) {
        continue;
      }
      seen.add(b.project_id);
      result.push(b);
    }
    return result;
  }

  function filteredLocalProjects(): DiscoveredProject[] {
    if (onlyRemoteFilter) return [];
    return sortedLocalProjects().filter((p) => projectMatchesMachineFilter(p.project_id));
  }

  function filteredRemoteOnlyBundles(): BundleRecord[] {
    return remoteOnlyBundles().filter((b) => projectMatchesMachineFilter(b.project_id));
  }

  type MachineSectionItem =
    | { kind: "local"; project: DiscoveredProject; sortRank: number }
    | { kind: "remote"; bundle: BundleRecord; sortRank: number };

  interface MachineSection {
    machine: MachineRecord;
    isCurrent: boolean;
    items: MachineSectionItem[];
  }

  function groupedMachineSections(): MachineSection[] {
    if (!projectsOverview) return [];
    const machines = knownMachines();
    const selected = activeSelectedMachineIds();
    const targetMachines =
      selected.length > 0 ? machines.filter((m) => selected.includes(m.machine_id)) : machines;

    const localById = new Map(projectsOverview.projects.map((p) => [p.project_id, p]));
    const latestBundleById = new Map<string, BundleRecord>();
    for (const b of projectsOverview.remote_bundles) {
      if (!latestBundleById.has(b.project_id)) {
        latestBundleById.set(b.project_id, b);
      }
    }

    return targetMachines.map((machine) => {
      const items: MachineSectionItem[] = [];
      for (const pid of machine.project_ids) {
        const local = localById.get(pid);
        if (local) {
          items.push({
            kind: "local",
            project: local,
            sortRank: isProjectFullySynced(local) ? 2 : 0,
          });
        } else {
          const bundle = latestBundleById.get(pid);
          if (bundle) {
            items.push({
              kind: "remote",
              bundle,
              sortRank: 1,
            });
          }
        }
      }
      items.sort((a, b) => {
        if (a.sortRank !== b.sortRank) return a.sortRank - b.sortRank;
        const nameA = a.kind === "local" ? a.project.name : a.bundle.project_name;
        const nameB = b.kind === "local" ? b.project.name : b.bundle.project_name;
        return nameA.localeCompare(nameB, undefined, { sensitivity: "base" });
      });

      return {
        machine,
        isCurrent: machine.machine_id === projectsOverview!.current_machine_id,
        items,
      };
    });
  }

  function totalUniqueProjectsCount(): number {
    if (!projectsOverview) return 0;
    return projectsOverview.projects.length + remoteOnlyBundles().length;
  }

  function visibleProjectsCount(): number {
    if (!projectsOverview) return 0;
    if (groupByMachine) {
      const unique = new Set<string>();
      for (const sec of groupedMachineSections()) {
        for (const item of sec.items) {
          unique.add(item.kind === "local" ? item.project.project_id : item.bundle.project_id);
        }
      }
      return unique.size;
    }
    return filteredLocalProjects().length + filteredRemoteOnlyBundles().length;
  }

  function hasActiveProjectFilter(): boolean {
    return activeSelectedMachineIds().length > 0 || onlyRemoteFilter;
  }

  function selectedMachinesLabel(): string {
    const selected = activeSelectedMachineIds();
    const byId = new Map(knownMachines().map((m) => [m.machine_id, m.machine_name]));
    const names = selected.map((id) => byId.get(id)).filter((n): n is string => Boolean(n));
    if (names.length === 2) return `En ${names[0]} y ${names[1]}`;
    if (names.length > 2) return `En los ${names.length} equipos seleccionados`;
    return "";
  }

  async function savePermanentMachineName() {
    const trimmed = machineNameDraft.trim();
    if (!trimmed) {
      showToast("error", "Escribe un nombre válido para este equipo.");
      return;
    }
    savingMachineName = true;
    try {
      await api.setPermanentMachineName(trimmed);
      snapshot = await api.getSnapshot(activeSession);
      await loadProjects();
      showToast("info", `Equipo registrado como '${trimmed}'.`);
    } catch (e) {
      showToast("error", String(e));
    } finally {
      savingMachineName = false;
    }
  }

  function isOrbitSpinning(): boolean {
    return (
      initialSyncing ||
      syncingNow ||
      activeQueueJobs().length > 0 ||
      optimisticUploadingIds.length > 0
    );
  }

  function primaryStatusKind(): TrayHealth {
    if (isOrbitSpinning()) return "syncing";
    if (!snapshot) return "syncing";
    if (snapshot.config.paused) return "paused";
    if (unresolvedConflictsCount() > 0) return "conflict_or_error";
    return snapshot.state.health;
  }

  function primaryStatusText(): string {
    const active = activeQueueJobs();
    if (active.length > 0) {
      const total = active.reduce((acc, j) => acc + j.total_bytes, 0);
      const done = active.reduce((acc, j) => acc + j.bytes_processed, 0);
      const pct = total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0;
      return active.length === 1
        ? `Subiendo (${pct}%)`
        : `Subiendo ${active.length} (${pct}%)`;
    }
    if (initialSyncing || syncingNow) return "Sincronizando...";
    if (!snapshot) return "Cargando...";
    return healthLabels[primaryStatusKind()];
  }

  function toggleSession() {
    void switchSession(activeSession === "antigravity" ? "opencode" : "antigravity");
  }

  async function switchSession(next: AppSessionKind) {
    if (next === activeSession) return;
    const seq = ++sessionSwitchSeq;
    activeSession = next;
    sessionPulse = true;
    if (sessionPulseTimer !== null) {
      window.clearTimeout(sessionPulseTimer);
    }
    sessionPulseTimer = window.setTimeout(() => {
      sessionPulseTimer = null;
      if (seq === sessionSwitchSeq) sessionPulse = false;
    }, 420);
    if (typeof window !== "undefined") {
      try {
        window.localStorage.setItem(SESSION_STORAGE_KEY, next);
      } catch {
        // Ignore storage errors
      }
    }
    projectsOverview = null;
    expandedProjectId = null;
    selectedMachineIds = [];
    onlyRemoteFilter = false;
    groupByMachine = false;
    optimisticUploadingIds = [];
    pendingOverwrite = null;
    browserFallback = null;
    archivingConfirmId = null;
    selectedDownloadOs = {};
    resolvedGitHubCache = {};
    initialSyncing = false;
    view = "projects";
    await refresh(false);
    if (seq !== sessionSwitchSeq) return;
    if (snapshot?.authenticated && !snapshot.config.paused) {
      if (next === "antigravity" || snapshot.config.opencode?.enabled) {
        void runInitialBackgroundSync();
      }
    }
  }

  async function loadProjects() {
    const targetSession = activeSession;
    const seq = sessionSwitchSeq;
    try {
      const ov = await api.getProjectsOverview(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      projectsOverview = ov;
      const nextSel: Record<string, OsKind> = { ...selectedDownloadOs };
      for (const proj of ov.projects) {
        if (!nextSel[proj.project_id]) {
          const bundles = ov.remote_bundles.filter((b) => b.project_id === proj.project_id);
          const otherOs = bundles.find((b) => b.source_os !== ov.current_os);
          const chosen = otherOs ?? bundles[0];
          if (chosen) nextSel[proj.project_id] = chosen.source_os;
        }
      }
      selectedDownloadOs = nextSel;
    } catch (e) {
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      showToast("error", String(e));
    }
  }

  async function refresh(isInitial = false) {
    const targetSession = activeSession;
    const seq = sessionSwitchSeq;
    try {
      const snap = await api.getSnapshot(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      snapshot = snap;
      if (!machineNameDraft.trim()) {
        machineNameDraft = snap.config.machine_name ?? snap.suggested_machine_name;
      }
      avatarFailed = false;
      if (isInitial && snap.onboarding_needed) {
        showOnboarding = true;
        reopenedOnboarding = false;
        introPhase = "ready";
        introPlayed = true;
        return;
      }
      if (isInitial) {
        startIntroChoreography();
      }
      await loadProjects();
      if (isInitial && snap.authenticated && !snap.config.paused) {
        void runInitialBackgroundSync();
      }
    } catch (e) {
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      showToast("error", String(e));
    }
  }

  async function runInitialBackgroundSync() {
    if (initialSyncing) return;
    const targetSession = activeSession;
    const seq = sessionSwitchSeq;
    initialSyncing = true;
    try {
      await api.syncNow(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      snapshot = await api.getSnapshot(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      await loadProjects();
    } catch {
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      // Keep UI calm on offline startup; status pill reflects offline state cleanly
      try {
        snapshot = await api.getSnapshot(targetSession);
      } catch {
        // Ignore
      }
    } finally {
      if (seq === sessionSwitchSeq) {
        initialSyncing = false;
      }
    }
  }

  async function handleOnboardingFinished(updated: DashboardSnapshot) {
    snapshot = updated;
    showOnboarding = false;
    reopenedOnboarding = false;
    view = "projects";
    await loadProjects();
    if (updated.authenticated && !updated.config.paused) {
      void runInitialBackgroundSync();
    }
  }

  async function syncNow() {
    if (syncingNow) return;
    const targetSession = activeSession;
    const seq = sessionSwitchSeq;
    syncingNow = true;
    try {
      await api.syncNow(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      snapshot = await api.getSnapshot(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      await loadProjects();
      showToast(
        "info",
        targetSession === "opencode"
          ? "Sesiones y proyectos de OpenCode actualizados."
          : "Memoria y lista de proyectos actualizadas."
      );
    } catch (e) {
      if (seq === sessionSwitchSeq) {
        showToast("error", `No se pudo sincronizar: ${String(e)}`);
      }
    } finally {
      if (seq === sessionSwitchSeq) {
        syncingNow = false;
      }
    }
  }

  async function togglePause() {
    busy = true;
    try {
      const paused = await api.togglePause();
      showToast("info", paused ? "Sincronización en pausa." : "Sincronización reanudada.");
      await refresh();
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  async function refreshRemotes() {
    const targetSession = activeSession;
    const seq = sessionSwitchSeq;
    syncingNow = true;
    try {
      const ov = await api.refreshRemoteTransfers(targetSession);
      if (seq !== sessionSwitchSeq || targetSession !== activeSession) return;
      projectsOverview = ov;
      snapshot = await api.getSnapshot(targetSession);
    } catch (e) {
      if (seq === sessionSwitchSeq) {
        showToast("error", String(e));
      }
    } finally {
      if (seq === sessionSwitchSeq) {
        syncingNow = false;
      }
    }
  }

  async function uploadProject(
    proj: DiscoveredProject,
    provider: BundleProviderKind | null = null,
    gofileConsent = false
  ) {
    if (!optimisticUploadingIds.includes(proj.project_id)) {
      optimisticUploadingIds = [...optimisticUploadingIds, proj.project_id];
    }
    try {
      await api.enqueueProjectUpload(proj.project_id, provider, gofileConsent, activeSession);
    } catch (e) {
      optimisticUploadingIds = optimisticUploadingIds.filter((id) => id !== proj.project_id);
      showToast("error", String(e));
    }
  }

  async function uploadAllProjects() {
    const targets = pendingUploadProjects();
    if (targets.length === 0) return;
    const targetIds = targets.map((p) => p.project_id);
    optimisticUploadingIds = Array.from(new Set([...optimisticUploadingIds, ...targetIds]));
    try {
      await api.enqueueAllProjectsUpload(true, activeSession);
    } catch (e) {
      optimisticUploadingIds = optimisticUploadingIds.filter((id) => !targetIds.includes(id));
      showToast("error", String(e));
    }
  }

  async function retryJob(jobId: string, gofileConsent: boolean) {
    busy = true;
    try {
      await api.retryUploadJob(jobId, gofileConsent, activeSession);
      await loadProjects();
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  async function dismissJob(jobId: string) {
    try {
      await api.dismissUploadJob(jobId, activeSession);
      await loadProjects();
    } catch (e) {
      showToast("error", String(e));
    }
  }

  async function cancelJob(jobId: string, projectId?: string) {
    if (projectId) {
      optimisticUploadingIds = optimisticUploadingIds.filter((id) => id !== projectId);
    }
    try {
      await api.cancelUploadJob(jobId, activeSession);
      await loadProjects();
    } catch (e) {
      showToast("error", String(e));
    }
  }

  async function cancelProjectUpload(projectId: string, job: UploadJob | null) {
    optimisticUploadingIds = optimisticUploadingIds.filter((id) => id !== projectId);
    if (job && isJobActive(job.status)) {
      await cancelJob(job.job_id, projectId);
    }
  }

  async function cancelAllActiveUploads() {
    optimisticUploadingIds = [];
    try {
      await api.cancelAllUploadJobs(activeSession);
      await loadProjects();
    } catch (e) {
      showToast("error", String(e));
    }
  }

  async function startRestoreBundle(
    bundle: BundleRecord,
    destDir: string,
    forceOverwrite = false,
    createBackup = false
  ) {
    syncingNow = true;
    try {
      const resp = await api.downloadAndRestoreBundle(
        bundle.project_id,
        bundle.source_os,
        destDir,
        forceOverwrite,
        createBackup,
        activeSession
      );
      if (resp.kind === "needs_browser_fallback") {
        browserFallback = {
          projectId: bundle.project_id,
          projectName: bundle.project_name,
          sourceOs: bundle.source_os,
          destDir,
          downloadPage: resp.download_page,
          expectedFilename: resp.expected_filename,
          reason: resp.reason,
        };
      } else if (resp.outcome.status === "needs_confirmation") {
        pendingOverwrite = {
          projectId: bundle.project_id,
          projectName: bundle.project_name,
          sourceOs: bundle.source_os,
          destDir: resp.outcome.dest_dir,
          newerFiles: resp.outcome.newer_files,
          localArchivePath: null,
        };
      } else {
        pendingOverwrite = null;
        showToast("info", `'${bundle.project_name}' actualizado en su carpeta.`);
        await refresh();
      }
    } catch (e) {
      showToast("error", String(e));
    } finally {
      syncingNow = false;
    }
  }

  async function updateExistingProject(proj: DiscoveredProject) {
    if (!projectsOverview) return;
    const os = selectedDownloadOs[proj.project_id];
    const bundle = projectsOverview.remote_bundles.find(
      (b) => b.project_id === proj.project_id && (!os || b.source_os === os)
    );
    if (!bundle) return;
    await startRestoreBundle(bundle, proj.local_path, false, false);
  }

  async function downloadRemoteProject(bundle: BundleRecord, pickCustomFolder = false) {
    const defaultRoot =
      snapshot?.config.default_projects_dir ?? snapshot?.suggested_projects_dir ?? "";
    let targetDir: string;

    if (!pickCustomFolder && defaultRoot) {
      targetDir = joinPath(defaultRoot, bundle.project_name);
    } else {
      const selected = await openFolderDialog({
        directory: true,
        multiple: false,
        defaultPath: defaultRoot || undefined,
        title: `Dónde guardar '${bundle.project_name}'`,
      });
      if (typeof selected !== "string" || !selected.trim()) return;
      targetDir = selected.trim();
    }

    await startRestoreBundle(bundle, targetDir, false, false);
  }

  async function confirmPendingOverwrite(createBackup: boolean) {
    if (!pendingOverwrite) return;
    const req = pendingOverwrite;
    syncingNow = true;
    try {
      if (req.localArchivePath) {
        const outcome = await api.restoreBundleFromLocalFile(
          req.projectId,
          req.sourceOs,
          req.localArchivePath,
          req.destDir,
          true,
          createBackup,
          activeSession
        );
        if (outcome.status === "extracted") {
          pendingOverwrite = null;
          browserFallback = null;
          showToast("info", `'${req.projectName}' actualizado correctamente.`);
          await refresh();
        }
      } else {
        const resp = await api.downloadAndRestoreBundle(
          req.projectId,
          req.sourceOs,
          req.destDir,
          true,
          createBackup,
          activeSession
        );
        if (resp.kind === "outcome" && resp.outcome.status === "extracted") {
          pendingOverwrite = null;
          showToast("info", `'${req.projectName}' actualizado correctamente.`);
          await refresh();
        }
      }
    } catch (e) {
      showToast("error", String(e));
    } finally {
      syncingNow = false;
    }
  }

  async function pickDownloadedGofileArchive() {
    if (!browserFallback) return;
    const fb = browserFallback;
    const selected = await openFolderDialog({
      directory: false,
      multiple: false,
      title: `Seleccionar archivo descargado (${fb.expectedFilename})`,
    });
    if (typeof selected !== "string" || !selected.trim()) return;
    syncingNow = true;
    try {
      const outcome = await api.restoreBundleFromLocalFile(
        fb.projectId,
        fb.sourceOs,
        selected,
        fb.destDir,
        false,
        false,
        activeSession
      );
      if (outcome.status === "needs_confirmation") {
        pendingOverwrite = {
          projectId: fb.projectId,
          projectName: fb.projectName,
          sourceOs: fb.sourceOs,
          destDir: outcome.dest_dir,
          newerFiles: outcome.newer_files,
          localArchivePath: selected,
        };
      } else {
        browserFallback = null;
        showToast("info", `'${fb.projectName}' restaurado correctamente.`);
        await refresh();
      }
    } catch (e) {
      showToast("error", String(e));
    } finally {
      syncingNow = false;
    }
  }

  async function changeDefaultProjectsDir() {
    const current =
      snapshot?.config.default_projects_dir ?? snapshot?.suggested_projects_dir ?? undefined;
    const selected = await openFolderDialog({
      directory: true,
      multiple: false,
      defaultPath: current,
      title: "Carpeta por defecto para proyectos",
    });
    if (typeof selected !== "string" || !selected.trim()) return;
    busy = true;
    try {
      await api.setDefaultProjectsDir(selected.trim());
      showToast("info", "Carpeta de proyectos actualizada.");
      await refresh();
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  async function updateSimpleSetting(mutator: (cfg: DashboardSnapshot["config"]) => void) {
    if (!snapshot) return;
    // Clone plain config via Svelte 5 $state.snapshot so no reactive Proxy ever hits Tauri IPC
    const prevConfig = structuredClone($state.snapshot(snapshot.config));
    const nextConfig = structuredClone(prevConfig);
    mutator(nextConfig);
    snapshot.config = nextConfig;
    try {
      await api.saveConfig(nextConfig);
      if (prevConfig.autostart !== nextConfig.autostart) {
        try {
          if (nextConfig.autostart) {
            await enableAutostart();
          } else {
            await disableAutostart();
          }
        } catch {
          // Ignore autostart failures in dev mode outside installed binary
        }
      }
    } catch (e) {
      if (snapshot) {
        snapshot.config = prevConfig;
      }
      showToast("error", String(e));
    }
  }

  async function disconnectAccount() {
    busy = true;
    try {
      await api.disconnectGitHub();
      snapshot = await api.getSnapshot(activeSession);
      reopenedOnboarding = false;
      showOnboarding = true;
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  async function resolveConflict(
    relativePath: string,
    conflictCopyPath: string,
    strategy: "keep_main" | "use_conflict" | "keep_both"
  ) {
    busy = true;
    try {
      await api.resolveConflict(relativePath, conflictCopyPath, strategy, activeSession);
      await refresh();
      if (unresolvedConflictsCount() === 0) {
        view = "projects";
      }
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  async function resolveAllConflicts(strategy: "keep_main" | "use_conflict" | "keep_both") {
    busy = true;
    try {
      const count = await api.resolveAllConflicts(strategy, activeSession);
      await refresh();
      if (count > 0) {
        showToast("info", `${count} conflicto(s) resuelto(s).`);
      }
      if (unresolvedConflictsCount() === 0) {
        view = "projects";
      }
    } catch (e) {
      showToast("error", String(e));
    } finally {
      busy = false;
    }
  }

  function reopenOnboardingWizard() {
    reopenedOnboarding = true;
    showOnboarding = true;
  }

  onMount(async () => {
    await refresh(true);
    if (disposed) return;
    const uRefresh = await listen("agysync:refresh", () => {
      if (!disposed) void refresh(false);
    });
    if (disposed) {
      uRefresh();
      return;
    }
    unlistenRefresh = uRefresh;

    const uNav = await listen<string>("agysync:navigate", (ev) => {
      if (disposed) return;
      if (ev.payload === "settings") {
        view = "settings";
      } else if (ev.payload === "conflicts" && unresolvedConflictsCount() > 0) {
        view = "conflicts";
      } else {
        view = "projects";
      }
    });
    if (disposed) {
      uNav();
      return;
    }
    unlistenNav = uNav;

    const uQueue = await listen<SessionQueueEvent>("agysync:queue-update", (ev) => {
      if (disposed || ev.payload.session !== activeSession) return;
      const queue = ev.payload.queue;
      if (snapshot) {
        snapshot.upload_queue = queue;
        snapshot.active_uploads = queue.jobs.some((j) => isJobActive(j.status));
      }
      if (projectsOverview) {
        projectsOverview.upload_queue = queue;
        projectsOverview.active_uploads = queue.jobs.some((j) => isJobActive(j.status));
      }
      if (optimisticUploadingIds.length > 0) {
        const activeIds = new Set(
          queue.jobs.filter((j) => isJobActive(j.status)).map((j) => j.project_id)
        );
        optimisticUploadingIds = optimisticUploadingIds.filter((id) => !activeIds.has(id));
      }
    });
    if (disposed) {
      uQueue();
      return;
    }
    unlistenQueue = uQueue;
  });

  onDestroy(() => {
    disposed = true;
    if (toastTimer !== null) window.clearTimeout(toastTimer);
    if (introTimer !== null) window.clearTimeout(introTimer);
    if (sessionPulseTimer !== null) window.clearTimeout(sessionPulseTimer);
    unlistenRefresh?.();
    unlistenNav?.();
    unlistenQueue?.();
  });
</script>

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape" && colorPopoverOpen) {
      colorPopoverOpen = false;
    }
  }}
  onclick={() => {
    if (colorPopoverOpen) colorPopoverOpen = false;
  }}
/>

<div
  class="ambient-canvas"
  aria-hidden="true"
  style="--grad-c1: {ambientPalette.c1}; --grad-c2: {ambientPalette.c2}; --grad-c3: {ambientPalette.c3};"
>
  <div class="ambient-wash"></div>
  <div class="ambient-orb ambient-orb-1"></div>
  <div class="ambient-orb ambient-orb-2"></div>
  <div class="ambient-orb ambient-orb-3"></div>
</div>

<Titlebar />

{#if snapshot && showOnboarding}
  <OnboardingWizard
    {snapshot}
    onFinished={handleOnboardingFinished}
    onCloseIfExisting={reopenedOnboarding
      ? () => {
          showOnboarding = false;
          reopenedOnboarding = false;
        }
      : undefined}
  />
{:else if !snapshot}
  <div class="onboarding-shell">
    <main class="onboarding-stage">
      <div class="onboarding-spinner" aria-label="Cargando agysync"></div>
    </main>
  </div>
{:else}
  <div class="app-shell" class:intro-centering={introPhase === "center"}>
    <!-- LEFT COLUMN: GitHub Circular Avatar + Orbiting Loading Dots + Status Pills -->
    <aside class="profile-pane" class:intro-centered={introPhase === "center"}>
      <div class="profile-brand" data-tauri-drag-region>
        <h2 class="profile-brand-title" data-tauri-drag-region>
          <span class="brand-agy">{activeSession === "opencode" ? "Open" : "Agy"}</span><span class="brand-sync">Sync</span>
        </h2>
        <span class="profile-brand-os" data-tauri-drag-region>
          <OsIcon os={projectsOverview?.current_os ?? "windows"} size={11} />
          <span>{projectsOverview?.current_machine_name ?? snapshot.suggested_machine_name}</span>
        </span>

        <button
          type="button"
          class="session-morph-btn"
          class:is-opencode={activeSession === "opencode"}
          class:pulsing={sessionPulse}
          title={activeSession === "antigravity"
            ? "Sesión Antigravity (main) · Clic para cambiar a OpenCode"
            : "Sesión OpenCode (OpenSync) · Clic para cambiar a Antigravity"}
          aria-label={activeSession === "antigravity"
            ? "Cambiar a sesión de OpenCode"
            : "Cambiar a sesión de Antigravity"}
          onclick={toggleSession}
        >
          <span class="session-morph-stage" aria-hidden="true">
            <span class="session-logo-face agy-face" class:visible={activeSession === "antigravity"}>
              <img src={antigravityLogo} alt="" class="session-logo-img" draggable="false" />
            </span>
            <span class="session-logo-face oc-face" class:visible={activeSession === "opencode"}>
              <svg
                class="session-logo-svg"
                viewBox="0 0 240 300"
                fill="none"
                xmlns="http://www.w3.org/2000/svg"
              >
                <path d="M180 240H60V120H180V240Z" class="oc-inner" />
                <path d="M180 60H60V240H180V60ZM240 300H0V0H240V300Z" class="oc-frame" />
              </svg>
            </span>
          </span>
        </button>
      </div>

      <div class="profile-center">
        <div class="avatar-orbit-wrap">
          <!-- Clockwise opacity-wave dots ring around the avatar while syncing -->
          <svg
            class="avatar-orbit-svg"
            class:spinning={isOrbitSpinning()}
            viewBox="0 0 138 138"
            aria-hidden="true"
          >
            {#each orbitDots as dot}
              <circle
                class="orbit-dot"
                class:active={isOrbitSpinning()}
                cx={dot.cx}
                cy={dot.cy}
                r="2.65"
                fill="var(--primary)"
                style="animation-delay: {dot.delaySec}s"
              />
            {/each}
          </svg>

          <!-- Subtle resting halo when settled -->
          <div
            class="avatar-halo {primaryStatusKind()}"
            class:hidden={isOrbitSpinning()}
            aria-hidden="true"
          ></div>

          <div class="avatar-circle">
            {#if snapshot.github_avatar_url && !avatarFailed}
              <img
                src={snapshot.github_avatar_url}
                alt={snapshot.config.auth.github_username ?? "GitHub"}
                onerror={() => (avatarFailed = true)}
              />
            {:else}
              <span class="avatar-fallback">
                {(snapshot.config.auth.github_username ?? "A").slice(0, 1)}
              </span>
            {/if}
          </div>
        </div>

        <h1 class="profile-name">
          {snapshot.config.auth.github_username
            ? `@${snapshot.config.auth.github_username}`
            : "Sin conectar"}
        </h1>
        <p class="profile-sub">
          {isOrbitSpinning()
            ? "Actualizando en segundo plano"
            : formatRelativeTime(snapshot.state.last_sync_at)}
        </p>

        <!-- Minimal status pills -->
        <div class="status-pills">
          <span class="pill {primaryStatusKind()}">
            <span
              class="pill-dot"
              style="background: {primaryStatusKind() === 'synced'
                ? 'var(--green)'
                : primaryStatusKind() === 'syncing'
                  ? 'var(--primary)'
                  : primaryStatusKind() === 'offline_queued'
                    ? 'var(--amber)'
                    : primaryStatusKind() === 'conflict_or_error'
                      ? 'var(--red)'
                      : 'var(--muted)'}"
            ></span>
            {primaryStatusText()}
          </span>

          {#if activeSession === "opencode"}
            {#if snapshot.opencode_detected}
              <span class="pill">OpenCode listo</span>
            {:else}
              <span class="pill offline_queued">OpenCode no detectado</span>
            {/if}
          {:else if snapshot.antigravity_detected}
            <span class="pill">Antigravity listo</span>
          {:else}
            <span class="pill offline_queued">Antigravity no detectado</span>
          {/if}

          {#if !snapshot.authenticated}
            <button
              class="pill offline_queued pill-btn"
              title="Volver a conectar tu cuenta de GitHub"
              onclick={reopenOnboardingWizard}
            >
              Reconectar GitHub
            </button>
          {/if}

          {#if unresolvedConflictsCount() > 0}
            <button
              class="pill conflict_or_error pill-btn"
              onclick={() => (view = view === "conflicts" ? "projects" : "conflicts")}
            >
              {unresolvedConflictsCount()} conflicto(s)
            </button>
          {/if}
        </div>

        <!-- Sync controls (Sync + Pause/Resume) grouped cleanly, separate from Settings -->
        <div class="sync-controls">
          <button
            class="sync-icon-btn primary"
            title={syncingNow || initialSyncing ? "Sincronizando..." : "Sincronizar ahora"}
            aria-label="Sincronizar ahora"
            disabled={isOrbitSpinning() || busy}
            onclick={syncNow}
          >
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path stroke-linecap="round" stroke-linejoin="round" d="M21 12a9 9 0 00-15.36-6.36L3 8m0-5v5h5" />
              <path stroke-linecap="round" stroke-linejoin="round" d="M3 12a9 9 0 0015.36 6.36L21 16m0 5v-5h-5" />
            </svg>
          </button>

          <button
            class="sync-icon-btn"
            class:paused={snapshot.config.paused}
            title={snapshot.config.paused ? "Reanudar sincronización" : "Pausar sincronización"}
            aria-label={snapshot.config.paused ? "Reanudar sincronización" : "Pausar sincronización"}
            disabled={busy}
            onclick={togglePause}
          >
            {#if snapshot.config.paused}
              <svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor">
                <path d="M8 5.14v13.72a1 1 0 001.53.85l10.86-6.86a1 1 0 000-1.7L9.53 4.29A1 1 0 008 5.14z" />
              </svg>
            {:else}
              <svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor">
                <rect x="6.5" y="5" width="4" height="14" rx="1.2" />
                <rect x="13.5" y="5" width="4" height="14" rx="1.2" />
              </svg>
            {/if}
          </button>
        </div>
      </div>

      <!-- Settings gear & minimal bordered ambient-color circle at the bottom corner -->
      <div class="profile-footer">
        <button
          class="icon-btn"
          class:active={view === "settings"}
          title={view === "settings" ? "Volver a proyectos" : "Ajustes"}
          aria-label="Ajustes"
          onclick={() => (view = view === "settings" ? "projects" : "settings")}
        >
          <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85">
            <path
              stroke-linecap="round"
              stroke-linejoin="round"
              d="M12 15a3 3 0 100-6 3 3 0 000 6z"
            />
            <path
              stroke-linecap="round"
              stroke-linejoin="round"
              d="M19.4 15a1.65 1.65 0 00.33 1.82l.06.06a2 2 0 01-2.83 2.83l-.06-.06a1.65 1.65 0 00-1.82-.33 1.65 1.65 0 00-1 1.51V21a2 2 0 01-4 0v-.09a1.65 1.65 0 00-1-1.51 1.65 1.65 0 00-1.82.33l-.06.06a2 2 0 01-2.83-2.83l.06-.06a1.65 1.65 0 00.33-1.82 1.65 1.65 0 00-1.51-1H3a2 2 0 010-4h.09a1.65 1.65 0 001.51-1 1.65 1.65 0 00-.33-1.82l-.06-.06a2 2 0 012.83-2.83l.06.06a1.65 1.65 0 001.82.33H9a1.65 1.65 0 001-1.51V3a2 2 0 014 0v.09a1.65 1.65 0 001 1.51 1.65 1.65 0 001.82-.33l.06-.06a2 2 0 012.83 2.83l-.06.06a1.65 1.65 0 00-.33 1.82V9c0 .66.39 1.26 1 1.51.19.08.39.12.6.12H21a2 2 0 010 4h-.09a1.65 1.65 0 00-1.51 1z"
            />
          </svg>
        </button>

        <div class="color-picker-anchor" role="presentation" onclick={(e) => e.stopPropagation()}>
          <button
            class="color-dot-btn"
            class:open={colorPopoverOpen}
            style="background: linear-gradient(135deg, {ambientPalette.c1}, {ambientPalette.c2}, {ambientPalette.c3})"
            title="Colores del fondo (clic para elegir · clic derecho para aleatorio)"
            aria-label="Cambiar colores del fondo"
            aria-expanded={colorPopoverOpen}
            onclick={() => (colorPopoverOpen = !colorPopoverOpen)}
            oncontextmenu={(e) => {
              e.preventDefault();
              randomizeAmbientPalette();
            }}
          ></button>

          {#if colorPopoverOpen}
            <div class="color-popover" role="dialog" aria-label="Colores del fondo">
              <div class="color-popover-head">
                <span class="color-popover-title">Fondo</span>
                <div class="color-popover-head-actions">
                  <button
                    class="color-random-dot"
                    style="background: linear-gradient(135deg, {ambientPalette.c1}, {ambientPalette.c2}, {ambientPalette.c3})"
                    title="Cambiar colores aleatoriamente"
                    aria-label="Colores aleatorios"
                    onclick={randomizeAmbientPalette}
                  ></button>
                  <button
                    class="color-reset-btn"
                    title="Restablecer azul por defecto"
                    aria-label="Restablecer colores"
                    onclick={resetAmbientPalette}
                  >
                    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1">
                      <path stroke-linecap="round" stroke-linejoin="round" d="M3 12a9 9 0 109-9 9.75 9.75 0 00-6.74 2.74L3 8" />
                      <path stroke-linecap="round" stroke-linejoin="round" d="M3 3v5h5" />
                    </svg>
                  </button>
                </div>
              </div>

              <div class="color-presets-row">
                {#each AMBIENT_PRESETS as preset (preset.name)}
                  {@const isActivePreset =
                    ambientPalette.c1.toLowerCase() === preset.palette.c1 &&
                    ambientPalette.c2.toLowerCase() === preset.palette.c2 &&
                    ambientPalette.c3.toLowerCase() === preset.palette.c3}
                  <button
                    class="color-preset-dot"
                    class:active={isActivePreset}
                    style="background: linear-gradient(135deg, {preset.palette.c1}, {preset.palette.c2}, {preset.palette.c3})"
                    title={preset.name}
                    aria-label={preset.name}
                    onclick={() => persistAmbientPalette({ ...preset.palette })}
                  ></button>
                {/each}
              </div>

              <div class="color-manual-row">
                <label class="color-swatch-input" title="Color principal">
                  <span class="color-swatch-circle" style="background: {ambientPalette.c1}"></span>
                  <input
                    type="color"
                    value={ambientPalette.c1}
                    oninput={(e) => updateManualAmbientColor("c1", e.currentTarget.value)}
                  />
                </label>
                <label class="color-swatch-input" title="Color secundario">
                  <span class="color-swatch-circle" style="background: {ambientPalette.c2}"></span>
                  <input
                    type="color"
                    value={ambientPalette.c2}
                    oninput={(e) => updateManualAmbientColor("c2", e.currentTarget.value)}
                  />
                </label>
                <label class="color-swatch-input" title="Color de acento">
                  <span class="color-swatch-circle" style="background: {ambientPalette.c3}"></span>
                  <input
                    type="color"
                    value={ambientPalette.c3}
                    oninput={(e) => updateManualAmbientColor("c3", e.currentTarget.value)}
                  />
                </label>
              </div>
            </div>
          {/if}
        </div>
      </div>
    </aside>

    <!-- RIGHT COLUMN: Borderless Minimalist Project List / Simple Settings -->
    <main class="projects-pane" class:intro-hidden={introPhase === "center"}>
      {#if toast}
        <div class="soft-toast {toast.kind}">
          <span>{toast.text}</span>
          <button
            class="action-icon-btn toast-close-btn"
            aria-label="Cerrar aviso"
            onclick={() => (toast = null)}
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
              <path stroke-linecap="round" stroke-linejoin="round" d="M6 6l12 12M18 6L6 18" />
            </svg>
          </button>
        </div>
      {/if}

      {#if view === "projects"}
        {#snippet localProjectCard(proj: DiscoveredProject)}
          {@const remoteList = bundlesForProject(proj.project_id)}
          {@const latestBundle = remoteList[0] ?? null}
          {@const hasNewerRemote = hasNewerRemoteVersion(proj, remoteList)}
          {@const job = latestJobForProject(proj.project_id)}
          {@const jobActive = job ? isJobActive(job.status) : false}
          {@const isUploading = jobActive || optimisticUploadingIds.includes(proj.project_id)}
          {@const isFullySynced =
            !isUploading && Boolean(latestBundle) && !proj.has_local_changes && !hasNewerRemote}
          {@const isExpanded = expandedProjectId === proj.project_id}
          {@const presentMachines = machinesHavingProject(proj.project_id)}
          {@const projectGitRemote = proj.git_remote ?? latestBundle?.git_remote ?? null}
          {@const hasGitHubRepo = isGitHubRemote(projectGitRemote)}
          {@const jobPct =
            job && job.total_bytes > 0
              ? Math.min(100, Math.round((job.bytes_processed / job.total_bytes) * 100))
              : 0}

          <div
            class="project-card"
            class:expanded={isExpanded}
            role="button"
            tabindex="0"
            aria-expanded={isExpanded}
            onclick={() => toggleExpandProject(proj.project_id)}
            onkeydown={(e) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                toggleExpandProject(proj.project_id);
              }
            }}
          >
            <div class="project-row-head">
              <div class="project-main">
                <div class="project-name-line">
                  <span
                    class="state-dot {isFullySynced ? 'synced' : 'modified'}"
                    title={isFullySynced
                      ? "Al día en este equipo y en la nube"
                      : hasNewerRemote
                        ? "Hay una versión más reciente en la nube"
                        : "Cambios pendientes de subir"}
                  ></span>
                  <span class="project-name">{proj.name}</span>
                  {#if isUploading}
                    <span class="pill syncing" style="padding: 2px 8px; font-size: 11px">
                      {#if !job || job.status === "pending"}
                        En cola...
                      {:else if job.status === "compressing"}
                        Preparando...
                      {:else if job.status === "verifying"}
                        Guardando...
                      {:else if job.status === "cleaning_old"}
                        Finalizando...
                      {:else}
                        {jobPct}%
                        {#if job.speed_bytes_per_sec > 0}
                          · {formatSpeed(job.speed_bytes_per_sec)}
                        {/if}
                      {/if}
                    </span>
                  {/if}
                </div>

                <div class="project-path-row">
                  <span class="project-path" title={proj.local_path}>
                    {proj.local_path}
                  </span>
                  <span class="project-size">{formatBytes(proj.estimated_source_bytes)}</span>
                </div>

                {#if isUploading}
                  <div class="project-inline-progress">
                    <div
                      class="project-inline-fill"
                      class:indeterminate={!job || job.status === "pending" || job.status === "compressing"}
                      style="width: {job && job.status !== 'pending' && job.status !== 'compressing' ? jobPct : 35}%"
                    ></div>
                  </div>
                {:else if job && job.status === "failed"}
                  <div class="project-inline-error">
                    <span>{friendlyJobError(job.last_error)}</span>
                    <button
                      class="onboarding-link-btn"
                      style="padding: 0; color: var(--text-strong)"
                      onclick={(e) => {
                        e.stopPropagation();
                        void retryJob(job.job_id, false);
                      }}
                    >
                      Reintentar
                    </button>
                    <button
                      class="onboarding-link-btn"
                      style="padding: 0"
                      onclick={(e) => {
                        e.stopPropagation();
                        void dismissJob(job.job_id);
                      }}
                    >
                      Descartar
                    </button>
                  </div>
                {/if}
              </div>

              <div class="project-actions">
                {#if hasGitHubRepo && projectGitRemote}
                  <button
                    class="action-icon-btn github-link-btn"
                    title="Abrir GitHub Pages o repositorio"
                    aria-label={`Abrir ${proj.name} en GitHub`}
                    disabled={openingGitHubRemote === projectGitRemote.trim()}
                    onclick={(e) => {
                      e.stopPropagation();
                      void openProjectGitHubLink(projectGitRemote);
                    }}
                  >
                    <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                      <path
                        fill-rule="evenodd"
                        clip-rule="evenodd"
                        d="M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0112 6.844c.85.004 1.705.115 2.504.337 1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.019 10.019 0 0022 12.017C22 6.484 17.522 2 12 2z"
                      />
                    </svg>
                  </button>
                {/if}
                {#if isUploading}
                  <span
                    class="project-loading-dots"
                    title="Subiendo proyecto..."
                    aria-label="Subiendo proyecto"
                  >
                    <svg width="26" height="26" viewBox="0 0 30 30" aria-hidden="true">
                      {#each miniOrbitDots as dot}
                        <circle
                          class="mini-orbit-dot"
                          cx={dot.cx}
                          cy={dot.cy}
                          r="2"
                          fill="var(--primary)"
                          style="animation-delay: {dot.delaySec}s"
                        />
                      {/each}
                    </svg>
                  </span>
                  <button
                    class="action-icon-btn cancel-btn"
                    title="Cancelar subida"
                    aria-label="Cancelar subida"
                    onclick={(e) => {
                      e.stopPropagation();
                      void cancelProjectUpload(proj.project_id, job);
                    }}
                  >
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
                      <path stroke-linecap="round" stroke-linejoin="round" d="M6 6l12 12M18 6L6 18" />
                    </svg>
                  </button>
                {:else if isFullySynced}
                  <span
                    class="synced-check"
                    title="Actualizado en este equipo y en la nube"
                    aria-label="Actualizado"
                  >
                    <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6">
                      <path stroke-linecap="round" stroke-linejoin="round" d="M5 13l4 4L19 7" />
                    </svg>
                  </span>
                {:else}
                  {#if hasNewerRemote}
                    <button
                      class="action-icon-btn"
                      class:accent={!proj.has_local_changes}
                      disabled={syncingNow || busy}
                      title="Descargar versión más reciente de la nube"
                      aria-label="Actualizar proyecto"
                      onclick={(e) => {
                        e.stopPropagation();
                        void updateExistingProject(proj);
                      }}
                    >
                      <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                        <path stroke-linecap="round" stroke-linejoin="round" d="M7 16a4.6 4.4 0 010-9 5 4.5 0 019.6-1A3.5 3.5 0 0117 13" />
                        <path stroke-linecap="round" stroke-linejoin="round" d="M12 11v8m0 0l-3-3m3 3l3-3" />
                      </svg>
                    </button>
                  {/if}

                  {#if proj.has_local_changes || !latestBundle}
                    <button
                      class="action-icon-btn"
                      class:accent={proj.has_local_changes || !latestBundle}
                      title="Subir proyecto a la nube"
                      aria-label="Subir proyecto"
                      disabled={busy}
                      onclick={(e) => {
                        e.stopPropagation();
                        void uploadProject(proj);
                      }}
                    >
                      <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                        <path stroke-linecap="round" stroke-linejoin="round" d="M7 18a4.6 4.4 0 010-9 5 4.5 0 019.6-1A3.5 3.5 0 0117 15" />
                        <path stroke-linecap="round" stroke-linejoin="round" d="M12 19v-7m0 0l-3 3m3-3l3 3" />
                      </svg>
                    </button>
                  {/if}
                {/if}
              </div>
            </div>

            {#if isExpanded}
              <div
                class="project-details"
                role="presentation"
                onclick={(e) => e.stopPropagation()}
              >
                <div class="project-details-grid">
                  <div class="detail-item">
                    <span class="detail-label">Última versión en la nube</span>
                    {#if latestBundle}
                      <span class="detail-value">
                        {formatRelativeTime(latestBundle.created_at)}
                        <span class="detail-muted">
                          · {formatExactDateTime(latestBundle.created_at)} · {formatBytes(latestBundle.total_size_bytes)}
                        </span>
                      </span>
                    {:else}
                      <span class="detail-value detail-muted">Aún no se ha subido a la nube</span>
                    {/if}
                  </div>

                  <div class="detail-item">
                    <span class="detail-label">Subido desde</span>
                    {#if latestBundle}
                      <span class="detail-value">
                        <OsIcon os={latestBundle.source_os} size={13} />
                        {latestBundle.machine_name}
                        <span class="detail-chip">
                          {isFromThisMachine(latestBundle)
                            ? "Este equipo"
                            : osLabel(latestBundle.source_os)}
                        </span>
                      </span>
                    {:else}
                      <span class="detail-value detail-muted">—</span>
                    {/if}
                  </div>

                  {#if presentMachines.length > 0}
                    <div class="detail-item detail-item-wide">
                      <span class="detail-label">Presente en</span>
                      <div class="present-chips">
                        {#each presentMachines as m (m.machine_id)}
                          <span
                            class="present-chip"
                            class:current={m.machine_id === projectsOverview?.current_machine_id}
                            title={`${m.machine_name} (${osLabel(m.os)})`}
                          >
                            <OsIcon os={m.os} size={11} />
                            {m.machine_name}
                          </span>
                        {/each}
                      </div>
                    </div>
                  {/if}
                </div>

                <div class="project-details-actions">
                  <button
                    class="btn btn-sm"
                    onclick={() => openProjectFolder(proj.local_path)}
                  >
                    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                      <path stroke-linecap="round" stroke-linejoin="round" d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z" />
                    </svg>
                    Abrir ubicación
                  </button>

                  <button
                    class="btn btn-sm"
                    disabled={busy || jobActive}
                    onclick={() => changeProjectLocation(proj)}
                  >
                    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                      <path stroke-linecap="round" stroke-linejoin="round" d="M12 20h9M16.5 3.5a2.121 2.121 0 113 3L7 19l-4 1 1-4 12.5-12.5z" />
                    </svg>
                    Cambiar ubicación
                  </button>

                  {#if remoteList.length > 1}
                    <div class="detail-version-picker">
                      <select
                        class="select-input"
                        value={selectedDownloadOs[proj.project_id] ?? remoteList[0].source_os}
                        onchange={(e) => {
                          selectedDownloadOs = {
                            ...selectedDownloadOs,
                            [proj.project_id]: e.currentTarget.value as OsKind,
                          };
                        }}
                      >
                        {#each remoteList as b}
                          <option value={b.source_os}>
                            {osLabel(b.source_os)} ({b.machine_name})
                          </option>
                        {/each}
                      </select>
                      <button
                        class="btn btn-ghost btn-sm"
                        disabled={syncingNow || busy || jobActive}
                        onclick={() => updateExistingProject(proj)}
                      >
                        Restaurar
                      </button>
                    </div>
                  {/if}
                </div>
              </div>
            {/if}
          </div>
        {/snippet}

        {#snippet remoteProjectCard(bundle: BundleRecord)}
          {@const presentMachines = machinesHavingProject(bundle.project_id)}
          <div class="project-row">
            <div class="project-main">
              <div class="project-name-line">
                <span class="state-dot remote" title="Disponible en otro ordenador"></span>
                <span class="project-name">{bundle.project_name}</span>
                {#if !groupByMachine && presentMachines.length > 0}
                  <div class="inline-machine-tags">
                    {#each presentMachines as m (m.machine_id)}
                      <span class="inline-machine-tag">
                        <OsIcon os={m.os} size={10} />
                        {m.machine_name}
                      </span>
                    {/each}
                  </div>
                {/if}
              </div>
              <div class="project-path-row">
                <span class="project-path">
                  {bundle.machine_name} · {osLabel(bundle.source_os)} · {formatRelativeTime(bundle.created_at)}
                </span>
                <span class="project-size">{formatBytes(bundle.total_size_bytes)}</span>
              </div>
            </div>

            <div class="project-actions">
              {#if isGitHubRemote(bundle.git_remote) && bundle.git_remote}
                <button
                  class="action-icon-btn github-link-btn"
                  title="Abrir GitHub Pages o repositorio"
                  aria-label={`Abrir ${bundle.project_name} en GitHub`}
                  disabled={openingGitHubRemote === bundle.git_remote.trim()}
                  onclick={() => openProjectGitHubLink(bundle.git_remote!)}
                >
                  <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                    <path
                      fill-rule="evenodd"
                      clip-rule="evenodd"
                      d="M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0112 6.844c.85.004 1.705.115 2.504.337 1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.019 10.019 0 0022 12.017C22 6.484 17.522 2 12 2z"
                    />
                  </svg>
                </button>
              {/if}
              <button
                class="action-icon-btn accent"
                disabled={syncingNow || busy}
                title="Descargar en tu carpeta de proyectos"
                aria-label="Descargar proyecto"
                onclick={() => downloadRemoteProject(bundle, false)}
              >
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                  <path stroke-linecap="round" stroke-linejoin="round" d="M7 16a4.6 4.4 0 010-9 5 4.5 0 019.6-1A3.5 3.5 0 0117 13" />
                  <path stroke-linecap="round" stroke-linejoin="round" d="M12 11v8m0 0l-3-3m3 3l3-3" />
                </svg>
              </button>
              <button
                class="action-icon-btn"
                disabled={syncingNow || busy}
                title="Elegir otra carpeta destino"
                aria-label="Elegir carpeta"
                onclick={() => downloadRemoteProject(bundle, true)}
              >
                <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                  <path stroke-linecap="round" stroke-linejoin="round" d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z" />
                </svg>
              </button>
            </div>
          </div>
        {/snippet}

        <header class="projects-header" data-tauri-drag-region>
          <div class="projects-header-left" data-tauri-drag-region></div>

          <div class="projects-header-center" data-tauri-drag-region>
            <h2 class="projects-title" data-tauri-drag-region>
              Proyectos
              {#if projectsOverview}
                <span class="projects-count">
                  {#if hasActiveProjectFilter() && !groupByMachine}
                    {visibleProjectsCount()} / {totalUniqueProjectsCount()}
                  {:else}
                    {totalUniqueProjectsCount()}
                  {/if}
                </span>
              {/if}
            </h2>
          </div>

          <div class="projects-header-right">
            <button
              class="action-icon-btn"
              title="Buscar cambios en otros ordenadores"
              aria-label="Actualizar lista"
              disabled={syncingNow || busy}
              onclick={refreshRemotes}
            >
              <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                <path stroke-linecap="round" stroke-linejoin="round" d="M21 12a9 9 0 00-15.36-6.36L3 8m0-5v5h5" />
                <path stroke-linecap="round" stroke-linejoin="round" d="M3 12a9 9 0 0015.36 6.36L21 16m0 5v-5h-5" />
              </svg>
            </button>
            {#if activeQueueJobs().length > 0 || optimisticUploadingIds.length > 0}
              <button
                class="action-icon-btn cancel-btn"
                title="Cancelar todas las subidas en curso"
                aria-label="Cancelar subidas"
                onclick={cancelAllActiveUploads}
              >
                <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
                  <path stroke-linecap="round" stroke-linejoin="round" d="M6 6l12 12M18 6L6 18" />
                </svg>
              </button>
            {:else if pendingUploadProjects().length > 0}
              <button
                class="action-icon-btn accent"
                title={`Subir ${pendingUploadProjects().length} proyecto(s) pendiente(s)`}
                aria-label="Subir pendientes"
                disabled={busy}
                onclick={uploadAllProjects}
              >
                <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                  <path stroke-linecap="round" stroke-linejoin="round" d="M7 18a4.6 4.4 0 010-9 5 4.5 0 019.6-1A3.5 3.5 0 0117 15" />
                  <path stroke-linecap="round" stroke-linejoin="round" d="M12 19v-7m0 0l-3 3m3-3l3 3" />
                </svg>
              </button>
            {/if}
          </div>
        </header>

        <!-- Multi-Machine Filter Bar & Quick Group-by-Machine View Toggle -->
        {#if projectsOverview && knownMachines().length > 0}
          <div class="machine-filter-bar">
            <div class="machine-pills-scroll" role="group" aria-label="Filtrar por equipo">
              {#each knownMachines() as machine (machine.machine_id)}
                {@const isSelected = activeSelectedMachineIds().includes(machine.machine_id)}
                {@const isCurrent = machine.machine_id === projectsOverview.current_machine_id}
                <button
                  class="machine-pill"
                  class:active={isSelected}
                  aria-pressed={isSelected}
                  title={`${machine.machine_name} · ${osLabel(machine.os)} · ${formatLastSeen(machine, isCurrent)}`}
                  onclick={() => toggleMachineFilter(machine.machine_id)}
                >
                  <span class="machine-pill-os" class:current={isCurrent}>
                    <OsIcon os={machine.os} size={12} />
                  </span>
                  <span class="machine-pill-name">{machine.machine_name}</span>
                  <span class="machine-pill-count">{machine.project_ids.length}</span>
                </button>
              {/each}

              {#if knownMachines().length > 1 || remoteOnlyBundles().length > 0}
                <button
                  class="machine-pill remote-only-pill"
                  class:active={onlyRemoteFilter}
                  aria-pressed={onlyRemoteFilter}
                  title="Ver únicamente los proyectos que aún no has descargado en este equipo"
                  onclick={toggleOnlyRemoteFilter}
                >
                  <svg width="12.5" height="12.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" aria-hidden="true">
                    <path stroke-linecap="round" stroke-linejoin="round" d="M7 16a4.6 4.4 0 010-9 5 4.5 0 019.6-1A3.5 3.5 0 0117 13" />
                    <path stroke-linecap="round" stroke-linejoin="round" d="M12 11v8m0 0l-3-3m3 3l3-3" />
                  </svg>
                  <span class="machine-pill-name">Solo en otros</span>
                  <span class="machine-pill-count">{remoteOnlyBundles().length}</span>
                </button>
              {/if}

              {#if hasActiveProjectFilter()}
                <button
                  class="machine-clear-btn"
                  title="Quitar filtros"
                  aria-label="Quitar filtros"
                  onclick={clearMachineFilters}
                >
                  <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.3">
                    <path stroke-linecap="round" stroke-linejoin="round" d="M6 6l12 12M18 6L6 18" />
                  </svg>
                </button>
              {/if}
            </div>

            <div class="machine-filter-actions">
              {#if !groupByMachine && activeSelectedMachineIds().length >= 2}
                <span class="filter-intersection-hint" title="Mostrando proyectos presentes en todos los equipos seleccionados">
                  {selectedMachinesLabel()}
                </span>
              {/if}
              <button
                class="action-icon-btn view-toggle-btn"
                class:active={groupByMachine}
                aria-pressed={groupByMachine}
                title={groupByMachine ? "Vista unificada" : "Dividir por equipos"}
                aria-label={groupByMachine ? "Vista unificada" : "Dividir por equipos"}
                onclick={() => {
                  groupByMachine = !groupByMachine;
                  if (groupByMachine) onlyRemoteFilter = false;
                }}
              >
                <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9">
                  <rect x="3" y="4" width="18" height="6.5" rx="2" />
                  <rect x="3" y="13.5" width="18" height="6.5" rx="2" />
                </svg>
              </button>
            </div>
          </div>
        {/if}

        <!-- Gofile >10 GB explicit consent banner -->
        {#each awaitingConsentJobs() as consentJob}
          <div class="soft-banner">
            <div style="margin-bottom: 6px">
              <strong>{consentJob.project_name} supera el límite de GitHub</strong>
            </div>
            <p style="margin: 0 0 10px">
              Cualquier persona con el enlace puede descargar los archivos subidos a Gofile gratuito. ¿Quieres subirlo allí igualmente?
            </p>
            <div class="row">
              <button
                class="btn btn-warning btn-sm"
                disabled={busy}
                onclick={() => retryJob(consentJob.job_id, true)}
              >
                Aceptar y subir a Gofile
              </button>
              <button class="btn btn-ghost btn-sm" onclick={() => cancelJob(consentJob.job_id)}>
                Cancelar
              </button>
            </div>
          </div>
        {/each}

        <!-- Safe overwrite confirmation when local files are newer -->
        {#if pendingOverwrite}
          <div class="soft-banner">
            <div style="margin-bottom: 6px">
              <strong>Hay cambios locales más recientes en {pendingOverwrite.projectName}</strong>
            </div>
            <p style="margin: 0 0 10px">
              Se detectaron {pendingOverwrite.newerFiles.length} archivo(s) más nuevos en este equipo. Tus dependencias locales se mantendrán intactas.
            </p>
            <div class="row">
              <button
                class="btn btn-primary btn-sm"
                disabled={syncingNow}
                onclick={() => confirmPendingOverwrite(true)}
              >
                Actualizar con copia de seguridad
              </button>
              <button
                class="btn btn-sm"
                disabled={syncingNow}
                onclick={() => confirmPendingOverwrite(false)}
              >
                Sobrescribir
              </button>
              <button class="btn btn-ghost btn-sm" onclick={() => (pendingOverwrite = null)}>
                Cancelar
              </button>
            </div>
          </div>
        {/if}

        <!-- Gofile assisted browser download -->
        {#if browserFallback}
          <div class="soft-banner">
            <div style="margin-bottom: 6px">
              <strong>Descarga desde navegador — {browserFallback.projectName}</strong>
            </div>
            <p style="margin: 0 0 10px">{browserFallback.reason}</p>
            <div class="row">
              <button
                class="btn btn-primary btn-sm"
                onclick={() => {
                  void openSafeHttpsUrl(browserFallback!.downloadPage, [".gofile.io"]).catch((e) =>
                    showToast("error", `No se pudo abrir el enlace: ${String(e)}`)
                  );
                }}
              >
                Abrir enlace
              </button>
              <button class="btn btn-sm" disabled={syncingNow} onclick={pickDownloadedGofileArchive}>
                Elegir archivo descargado
              </button>
              <button class="btn btn-ghost btn-sm" onclick={() => (browserFallback = null)}>
                Cerrar
              </button>
            </div>
          </div>
        {/if}

        {#if !projectsOverview}
          <div class="empty-state">
            <div class="onboarding-spinner" style="margin: 0 auto 12px"></div>
            <p class="muted">Buscando tus proyectos...</p>
          </div>
        {:else if projectsOverview.projects.length === 0 && remoteOnlyBundles().length === 0}
          <div class="empty-state">
            <h3>Todavía no hay proyectos detectados</h3>
            <p class="muted" style="max-width: 340px; margin: 0 auto 14px">
              Coloca tus proyectos en tu carpeta configurada o ábrelos con Antigravity y aparecerán aquí automáticamente.
            </p>
            <button class="btn btn-sm" onclick={changeDefaultProjectsDir}>
              Cambiar carpeta de proyectos
            </button>
          </div>
        {:else if groupByMachine}
          <!-- Quick Grouped View: One clean section per computer -->
          <div class="machine-sections">
            {#each groupedMachineSections() as section (section.machine.machine_id)}
              <section class="machine-section">
                <div class="machine-section-header">
                  <div class="machine-section-title">
                    <OsIcon os={section.machine.os} size={14} />
                    <span>{section.machine.machine_name}</span>
                    <span class="machine-section-os">
                      {formatLastSeen(section.machine, section.isCurrent)}
                    </span>
                    {#if section.isCurrent}
                      <span class="detail-chip">Este equipo</span>
                    {/if}
                  </div>
                  <span class="projects-count">{section.items.length}</span>
                </div>

                {#if section.items.length === 0}
                  <div class="machine-section-empty">
                    Sin proyectos registrados en este equipo.
                  </div>
                {:else}
                  <div class="project-list">
                    {#each section.items as item (item.kind === "local" ? `l:${section.machine.machine_id}:${item.project.project_id}` : `r:${section.machine.machine_id}:${item.bundle.project_id}`)}
                      {#if item.kind === "local"}
                        {@render localProjectCard(item.project)}
                      {:else}
                        {@render remoteProjectCard(item.bundle)}
                      {/if}
                    {/each}
                  </div>
                {/if}
              </section>
            {/each}
          </div>
        {:else if filteredLocalProjects().length === 0 && filteredRemoteOnlyBundles().length === 0}
          <!-- Empty filter state -->
          <div class="empty-state">
            {#if onlyRemoteFilter}
              <h3>Ya tienes todos los proyectos</h3>
              <p class="muted" style="max-width: 340px; margin: 0 auto 14px">
                No quedan proyectos pendientes de descargar desde tus otros ordenadores.
              </p>
            {:else}
              <h3>Sin proyectos en común</h3>
              <p class="muted" style="max-width: 340px; margin: 0 auto 14px">
                Ningún proyecto está presente simultáneamente en todos los equipos seleccionados.
              </p>
            {/if}
            <button class="btn btn-sm" onclick={clearMachineFilters}>
              Mostrar todos los proyectos
            </button>
          </div>
        {:else}
          <!-- Unified List: Local projects + Remote-only projects -->
          {#if filteredLocalProjects().length > 0}
            <div class="project-list">
              {#each filteredLocalProjects() as proj (proj.project_id)}
                {@render localProjectCard(proj)}
              {/each}
            </div>
          {/if}

          {#if filteredRemoteOnlyBundles().length > 0}
            <div class="section-label">En otros ordenadores</div>
            <div class="project-list">
              {#each filteredRemoteOnlyBundles() as bundle (bundle.project_id)}
                {@render remoteProjectCard(bundle)}
              {/each}
            </div>
          {/if}
        {/if}

      {:else if view === "conflicts"}
        <header class="projects-header" data-tauri-drag-region>
          <div class="projects-header-left">
            <button
              class="action-icon-btn"
              title="Volver a proyectos"
              aria-label="Volver"
              onclick={() => (view = "projects")}
            >
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1">
                <path stroke-linecap="round" stroke-linejoin="round" d="M15 18l-6-6 6-6" />
              </svg>
            </button>
          </div>
          <div class="projects-header-center" data-tauri-drag-region>
            <h2 class="projects-title" data-tauri-drag-region>Conflictos</h2>
          </div>
          <div class="projects-header-right" data-tauri-drag-region>
            {#if unresolvedConflictsCount() > 1}
              <button
                class="btn btn-primary btn-sm"
                disabled={busy}
                title="Mantener la versión actual en todos los conflictos"
                onclick={() => resolveAllConflicts("keep_main")}
              >
                Mantener todas
              </button>
            {/if}
          </div>
        </header>

        <div class="project-list">
          {#each snapshot.state.conflicts.filter((c) => !c.resolved) as c}
            {@const sameOs = Boolean(projectsOverview && c.source_os === projectsOverview.current_os)}
            <div class="project-row" style="align-items: flex-start; flex-direction: column">
              <div>
                <div class="project-name">{c.relative_path}</div>
                <div class="project-meta">
                  {#if sameOs}
                    Detectado en este equipo ({osLabel(c.source_os)}) · {formatRelativeTime(c.detected_at)}
                  {:else}
                    Editado en {osLabel(c.source_os)} · {formatRelativeTime(c.detected_at)}
                  {/if}
                </div>
              </div>
              <div class="row" style="margin-top: 8px">
                <button
                  class="btn btn-primary btn-sm"
                  disabled={busy}
                  onclick={() => resolveConflict(c.relative_path, c.conflict_copy_path, "keep_main")}
                >
                  Mantener actual
                </button>
                <button
                  class="btn btn-sm"
                  disabled={busy}
                  onclick={() => resolveConflict(c.relative_path, c.conflict_copy_path, "use_conflict")}
                >
                  {sameOs ? "Usar copia guardada" : "Usar versión del otro equipo"}
                </button>
                <button
                  class="btn btn-ghost btn-sm"
                  disabled={busy}
                  onclick={() => resolveConflict(c.relative_path, c.conflict_copy_path, "keep_both")}
                >
                  Conservar ambas
                </button>
              </div>
            </div>
          {/each}
        </div>

      {:else if view === "settings"}
        <header class="projects-header" data-tauri-drag-region>
          <div class="projects-header-left">
            <button
              class="action-icon-btn"
              title="Volver a proyectos"
              aria-label="Volver"
              onclick={() => (view = "projects")}
            >
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1">
                <path stroke-linecap="round" stroke-linejoin="round" d="M15 18l-6-6 6-6" />
              </svg>
            </button>
          </div>
          <div class="projects-header-center" data-tauri-drag-region>
            <h2 class="projects-title" data-tauri-drag-region>Ajustes</h2>
          </div>
          <div class="projects-header-right" data-tauri-drag-region></div>
        </header>

        <div class="settings-sheet">
          <div class="setting-row">
            <div>
              <div class="setting-title">
                Nombre de este equipo
                {#if snapshot.config.machine_name}
                  <span class="lock-badge" title="Este nombre es permanente y no se puede cambiar">
                    <svg width="10.5" height="10.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
                      <rect x="5" y="11" width="14" height="10" rx="2" />
                      <path stroke-linecap="round" d="M8 11V7a4 4 0 018 0v4" />
                    </svg>
                    Permanente
                  </span>
                {/if}
              </div>
              <div class="setting-desc">
                {#if snapshot.config.machine_name}
                  Identificado en todos tus dispositivos como <strong>{snapshot.config.machine_name}</strong>.
                {:else}
                  Asigna un nombre permanente para identificar este equipo al filtrar proyectos.
                {/if}
              </div>
            </div>

            {#if !snapshot.config.machine_name}
              <div class="settings-inline-name">
                <input
                  class="input settings-name-input"
                  type="text"
                  maxlength="40"
                  placeholder="Ej. SAVIN"
                  disabled={savingMachineName}
                  bind:value={machineNameDraft}
                  onkeydown={(e) => {
                    if (e.key === "Enter") void savePermanentMachineName();
                  }}
                />
                <button
                  class="setting-icon-btn accent"
                  title="Guardar nombre permanente"
                  aria-label="Guardar nombre permanente"
                  disabled={savingMachineName || !machineNameDraft.trim()}
                  onclick={savePermanentMachineName}
                >
                  <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4">
                    <path stroke-linecap="round" stroke-linejoin="round" d="M5 13l4 4L19 7" />
                  </svg>
                </button>
              </div>
            {/if}
          </div>

          {#if knownMachines().length > 0}
            <div class="setting-group">
              <div class="setting-group-head">
                <div class="setting-title">Equipos conectados</div>
                <div class="setting-desc">
                  Retira equipos antiguos de los filtros sin borrar tus proyectos en la nube.
                </div>
              </div>
              <div class="machines-settings-list">
                {#each knownMachines() as m (m.machine_id)}
                  {@const isCurrent = m.machine_id === projectsOverview?.current_machine_id}
                  <div class="machine-setting-item">
                    <div class="machine-setting-info">
                      <div class="machine-setting-name">
                        <OsIcon os={m.os} size={13.5} />
                        <span>{m.machine_name}</span>
                        {#if isCurrent}
                          <span class="detail-chip">Este equipo</span>
                        {/if}
                      </div>
                      <div class="machine-setting-meta">
                        {osLabel(m.os)} · {formatLastSeen(m, isCurrent)} · {m.project_ids.length} proyecto(s)
                      </div>
                    </div>

                    {#if !isCurrent}
                      {#if archivingConfirmId === m.machine_id}
                        <div class="machine-archive-confirm">
                          <button
                            class="btn btn-danger btn-sm"
                            disabled={archivingMachineId === m.machine_id}
                            onclick={() => archiveOldMachine(m)}
                          >
                            Retirar
                          </button>
                          <button
                            class="action-icon-btn"
                            title="Cancelar"
                            aria-label="Cancelar"
                            onclick={() => (archivingConfirmId = null)}
                          >
                            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
                              <path stroke-linecap="round" stroke-linejoin="round" d="M6 6l12 12M18 6L6 18" />
                            </svg>
                          </button>
                        </div>
                      {:else}
                        <button
                          class="setting-icon-btn danger"
                          title="Retirar equipo antiguo (no borra tus proyectos en la nube)"
                          aria-label={`Retirar ${m.machine_name}`}
                          onclick={() => (archivingConfirmId = m.machine_id)}
                        >
                          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.95">
                            <path stroke-linecap="round" stroke-linejoin="round" d="M3 6h18M8 6V4a1 1 0 011-1h6a1 1 0 011 1v2m-1 0v13a2 2 0 01-2 2H9a2 2 0 01-2-2V6h10z" />
                          </svg>
                        </button>
                      {/if}
                    {/if}
                  </div>
                {/each}
              </div>
            </div>
          {/if}

          <div class="setting-row">
            <div>
              <div class="setting-title">
                Repositorio de proyectos
                <span class="privacy-badge" title="Solo tú puedes ver este repositorio en GitHub">
                  <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
                    <rect x="5" y="11" width="14" height="10" rx="2" />
                    <path stroke-linecap="round" d="M8 11V7a4 4 0 018 0v4" />
                  </svg>
                  Privado
                </span>
              </div>
              <div class="setting-desc mono">
                {githubRepoSlug() ?? "Aún sin conectar"}
              </div>
            </div>
            <button
              class="setting-icon-btn"
              title="Abrir repositorio privado en GitHub"
              aria-label="Abrir repositorio en GitHub"
              disabled={!githubRepoUrl()}
              onclick={openPrivateRepoInBrowser}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                <path stroke-linecap="round" stroke-linejoin="round" d="M18 13v6a2 2 0 01-2 2H5a2 2 0 01-2-2V8a2 2 0 012-2h6" />
                <path stroke-linecap="round" stroke-linejoin="round" d="M15 3h6v6M10 14L21 3" />
              </svg>
            </button>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Carpeta para proyectos</div>
              <div class="setting-desc mono">
                {snapshot.config.default_projects_dir ?? snapshot.suggested_projects_dir}
              </div>
            </div>
            <button
              class="setting-icon-btn"
              title="Cambiar carpeta para proyectos"
              aria-label="Cambiar carpeta"
              disabled={busy}
              onclick={changeDefaultProjectsDir}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.95">
                <path stroke-linecap="round" stroke-linejoin="round" d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v8a2 2 0 01-2 2H5a2 2 0 01-2-2V7z" />
              </svg>
            </button>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Sincronización de OpenCode</div>
              <div class="setting-desc">
                Sincroniza configuración, sesiones y proyectos de OpenCode en la rama
                <span class="mono">{snapshot.config.opencode?.branch ?? "OpenSync"}</span>.
              </div>
            </div>
            <label class="switch">
              <input
                type="checkbox"
                checked={snapshot.config.opencode?.enabled ?? true}
                onchange={(e) => {
                  const v = e.currentTarget.checked;
                  void updateSimpleSetting((c) => {
                    if (!c.opencode) {
                      c.opencode = {
                        enabled: v,
                        branch: "OpenSync",
                        config_dir_override: null,
                        data_dir_override: null,
                        sync_config: true,
                        sync_sessions_db: true,
                      };
                    } else {
                      c.opencode.enabled = v;
                    }
                  });
                }}
              />
              <span class="switch-track"></span>
            </label>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Iniciar con el sistema</div>
              <div class="setting-desc">AgySync ya arranca y se cierra automáticamente junto a Antigravity.</div>
            </div>
            <label class="switch">
              <input
                type="checkbox"
                checked={snapshot.config.autostart}
                onchange={(e) => {
                  const v = e.currentTarget.checked;
                  void updateSimpleSetting((c) => (c.autostart = v));
                }}
              />
              <span class="switch-track"></span>
            </label>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Subir cambios al cerrar Antigravity</div>
              <div class="setting-desc">Envía tus proyectos editados automáticamente en segundo plano.</div>
            </div>
            <label class="switch">
              <input
                type="checkbox"
                checked={snapshot.config.transfers.auto_upload_on_close}
                onchange={(e) => {
                  const v = e.currentTarget.checked;
                  void updateSimpleSetting((c) => (c.transfers.auto_upload_on_close = v));
                }}
              />
              <span class="switch-track"></span>
            </label>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Cerrar al terminar las subidas</div>
              <div class="setting-desc">Oculta el icono de la bandeja cuando termine la cola pendiente.</div>
            </div>
            <label class="switch">
              <input
                type="checkbox"
                checked={snapshot.config.transfers.auto_exit_after_uploads}
                onchange={(e) => {
                  const v = e.currentTarget.checked;
                  void updateSimpleSetting((c) => (c.transfers.auto_exit_after_uploads = v));
                }}
              />
              <span class="switch-track"></span>
            </label>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Asistente de configuración</div>
              <div class="setting-desc">Recorre de nuevo los pasos iniciales cuando lo necesites.</div>
            </div>
            <button
              class="setting-icon-btn"
              title="Abrir asistente de configuración"
              aria-label="Abrir asistente"
              onclick={reopenOnboardingWizard}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.95">
                <path stroke-linecap="round" stroke-linejoin="round" d="M12 3l1.9 5.1L19 10l-5.1 1.9L12 17l-1.9-5.1L5 10l5.1-1.9L12 3z" />
              </svg>
            </button>
          </div>

          <div class="setting-row">
            <div>
              <div class="setting-title">Cuenta de GitHub</div>
              <div class="setting-desc">
                {snapshot.config.auth.github_username
                  ? `Conectado como @${snapshot.config.auth.github_username}`
                  : "No conectado"}
              </div>
            </div>
            <button
              class="setting-icon-btn danger"
              title="Cerrar sesión de GitHub"
              aria-label="Cerrar sesión"
              disabled={busy}
              onclick={disconnectAccount}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                <path stroke-linecap="round" stroke-linejoin="round" d="M9 21H5a2 2 0 01-2-2V5a2 2 0 012-2h4" />
                <path stroke-linecap="round" stroke-linejoin="round" d="M16 17l5-5-5-5M21 12H9" />
              </svg>
            </button>
          </div>
        </div>
      {/if}
    </main>
  </div>
{/if}
