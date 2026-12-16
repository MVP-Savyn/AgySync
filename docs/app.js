(() => {
  /* =====================================================================
     1. FONDO ANIMADO INTERACTIVO (RED DE NODOS EN CANVAS) + TEMAS
     ===================================================================== */
  const canvas = document.getElementById("bgCanvas");
  const canvasWrap = document.getElementById("bgCanvasWrap");
  const btnAnimar = document.getElementById("btnAnimar");
  const circlesTray = document.getElementById("circlesTray");
  const circleBtns = Array.from(document.querySelectorAll(".circle-btn"));

  const THEME_COLORS = {
    cyber: { dot: "rgba(0, 212, 255, 0.7)", line: "rgba(0, 212, 255, 0.14)" },
    amber: { dot: "rgba(245, 158, 11, 0.72)", line: "rgba(245, 158, 11, 0.14)" },
    indigo: { dot: "rgba(124, 140, 255, 0.72)", line: "rgba(124, 140, 255, 0.15)" }
  };

  let activeTheme = "cyber";
  let animEnabled = !window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  let nodes = [];
  let rafId = null;

  const initNodes = () => {
    if (!canvas) return;
    canvas.width = window.innerWidth;
    canvas.height = window.innerHeight;
    const count = Math.min(54, Math.max(22, Math.floor((canvas.width * canvas.height) / 32000)));
    nodes = Array.from({ length: count }, () => ({
      x: Math.random() * canvas.width,
      y: Math.random() * canvas.height,
      vx: (Math.random() - 0.5) * 0.42,
      vy: (Math.random() - 0.5) * 0.42,
      r: 1.5 + Math.random() * 1.8
    }));
  };

  const renderBg = () => {
    if (!animEnabled || !canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    const palette = THEME_COLORS[activeTheme] || THEME_COLORS.cyber;
    ctx.clearRect(0, 0, canvas.width, canvas.height);

    for (let i = 0; i < nodes.length; i++) {
      const a = nodes[i];
      a.x += a.vx;
      a.y += a.vy;
      if (a.x < 0 || a.x > canvas.width) a.vx *= -1;
      if (a.y < 0 || a.y > canvas.height) a.vy *= -1;

      for (let j = i + 1; j < nodes.length; j++) {
        const b = nodes[j];
        const dist = Math.hypot(a.x - b.x, a.y - b.y);
        if (dist < 155) {
          ctx.strokeStyle = palette.line;
          ctx.lineWidth = 1;
          ctx.beginPath();
          ctx.moveTo(a.x, a.y);
          ctx.lineTo(b.x, b.y);
          ctx.stroke();
        }
      }

      ctx.fillStyle = palette.dot;
      ctx.beginPath();
      ctx.arc(a.x, a.y, a.r, 0, Math.PI * 2);
      ctx.fill();
    }
    rafId = requestAnimationFrame(renderBg);
  };

  initNodes();
  if (animEnabled) renderBg();
  window.addEventListener("resize", initNodes);

  btnAnimar?.addEventListener("click", () => {
    animEnabled = !animEnabled;
    btnAnimar.classList.toggle("active", animEnabled);
    canvasWrap?.classList.toggle("active", animEnabled);
    circlesTray?.classList.toggle("open", animEnabled);
    if (animEnabled) renderBg();
    else if (rafId) cancelAnimationFrame(rafId);
  });

  circleBtns.forEach((btn) => {
    btn.addEventListener("click", () => {
      activeTheme = btn.dataset.theme || "cyber";
      document.body.dataset.theme = activeTheme;
      circleBtns.forEach((b) => b.classList.toggle("active", b === btn));
    });
  });

  /* =====================================================================
     2. SCROLL SPY DEL ÍNDICE LATERAL
     ===================================================================== */
  const sideDots = Array.from(document.querySelectorAll(".side-index-dot"));
  const sections = sideDots
    .map((dot) => document.querySelector(dot.getAttribute("href") || ""))
    .filter(Boolean);

  if ("IntersectionObserver" in window && sections.length) {
    const io = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (!entry.isIntersecting) return;
          const id = "#" + entry.target.id;
          sideDots.forEach((d) => d.classList.toggle("active", d.getAttribute("href") === id));
        });
      },
      { rootMargin: "-35% 0px -50% 0px" }
    );
    sections.forEach((sec) => io.observe(sec));
  }

  /* =====================================================================
     3. DETECCIÓN DINÁMICA DE LA ÚLTIMA RELEASE DESDE GITHUB API
     ===================================================================== */
  const versionBadge = document.getElementById("latestVersionBadge");
  fetch("https://api.github.com/repos/MVP-Savyn/AgySync/releases/latest")
    .then((r) => (r.ok ? r.json() : null))
    .then((rel) => {
      if (rel && rel.tag_name && versionBadge) {
        versionBadge.textContent = `${rel.tag_name} · WINDOWS · LINUX · MACOS`;
      }
    })
    .catch(() => {
      // Silencioso si hay rate limit de GitHub API
    });

  /* =====================================================================
     4. SIMULADOR INTERACTIVO DE AGYSYNC EN VIVO
     ===================================================================== */
  const mockOrbitSvg = document.getElementById("mockOrbitSvg");
  const mockStatusPill = document.getElementById("mockStatusPill");
  const mockSubText = document.getElementById("mockSubText");
  const mockSyncBtn = document.getElementById("mockSyncBtn");
  const mockProjList = document.getElementById("mockProjList");
  const mockHookFeed = document.getElementById("mockHookFeed");
  const mockOsTabs = Array.from(document.querySelectorAll(".mock-os-tab"));

  // Generar los 12 puntitos alrededor del avatar con onda horaria de opacidad
  if (mockOrbitSvg) {
    for (let i = 0; i < 12; i++) {
      const angle = ((i * 30 - 90) * Math.PI) / 180;
      const cx = (63 + 55 * Math.cos(angle)).toFixed(2);
      const cy = (63 + 55 * Math.sin(angle)).toFixed(2);
      const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
      c.setAttribute("class", "mock-orbit-dot");
      c.setAttribute("cx", cx);
      c.setAttribute("cy", cy);
      c.setAttribute("r", "2.6");
      c.style.animationDelay = `${((i - 12) * 0.1).toFixed(2)}s`;
      mockOrbitSvg.appendChild(c);
    }
  }

  const MOCK_PROJECTS_BY_OS = {
    windows: [
      { name: "AntigravitySYNC", path: "D:\\PROJECTS\\AntigravitySYNC", size: "8.6 MB", synced: true },
      { name: "DiscordP2P", path: "D:\\PROJECTS\\SavinCord\\DiscordP2P", size: "168.3 MB", synced: false },
      { name: "Portfolio", path: "D:\\PROJECTS\\Portfolio", size: "14.2 MB", synced: true },
      { name: "AI-Studio", path: "D:\\PROJECTS\\AI-Studio", size: "42.6 MB", synced: false }
    ],
    linux: [
      { name: "AntigravitySYNC", path: "~/Projects/AntigravitySYNC", size: "8.6 MB", synced: true },
      { name: "DiscordP2P", path: "~/Projects/DiscordP2P", size: "168.3 MB", synced: false },
      { name: "Portfolio", path: "~/Projects/Portfolio", size: "14.2 MB", synced: true },
      { name: "AI-Studio", path: "~/Projects/AI-Studio", size: "42.6 MB", synced: true }
    ],
    macos: [
      { name: "AntigravitySYNC", path: "~/Projects/AntigravitySYNC", size: "8.6 MB", synced: true },
      { name: "DiscordP2P", path: "~/Projects/DiscordP2P", size: "168.3 MB", synced: true },
      { name: "Portfolio", path: "~/Projects/Portfolio", size: "14.2 MB", synced: false },
      { name: "AI-Studio", path: "~/Projects/AI-Studio", size: "42.6 MB", synced: true }
    ]
  };

  const detectVisitorOs = () => {
    const raw = (
      navigator.userAgentData?.platform ||
      navigator.platform ||
      navigator.userAgent ||
      ""
    ).toLowerCase();
    if (raw.includes("mac")) return "macos";
    if (raw.includes("linux") || raw.includes("x11")) return "linux";
    return "windows";
  };

  const detectedOs = detectVisitorOs();
  let mockOs = detectedOs;
  let mockBusy = false;

  mockOsTabs.forEach((tab) => {
    tab.classList.toggle("active", tab.dataset.os === detectedOs);
  });

  const setMockSyncing = (active, feedMsg) => {
    mockBusy = active;
    mockOrbitSvg?.classList.toggle("active", active);
    if (mockStatusPill) {
      mockStatusPill.className = `mock-pill ${active ? "syncing" : "synced"}`;
      mockStatusPill.textContent = active ? "● Sincronizando..." : "● Sincronizado";
    }
    if (mockSubText) {
      mockSubText.textContent = active ? "Actualizando en segundo plano" : "Hace un momento";
    }
    if (feedMsg && mockHookFeed) {
      mockHookFeed.innerHTML = `<span>${feedMsg}</span><span style="opacity:.65">agysync-cli</span>`;
    }
  };

  const renderMockProjects = () => {
    if (!mockProjList) return;
    const items = MOCK_PROJECTS_BY_OS[mockOs] || MOCK_PROJECTS_BY_OS.windows;
    mockProjList.innerHTML = items
      .map(
        (p, idx) => `
      <div class="mock-proj-row">
        <div class="mock-proj-main">
          <div class="mock-proj-name">
            <span class="mock-dot ${p.synced ? "synced" : "modified"}"></span>
            <span>${p.name}</span>
          </div>
          <div class="mock-proj-sub">
            <span>${p.path}</span>
            <span class="mock-proj-size">${p.size}</span>
          </div>
        </div>
        <button type="button" class="mock-proj-btn" data-idx="${idx}">
          ${p.synced ? "Actualizar" : "Subir"}
        </button>
      </div>`
      )
      .join("");

    mockProjList.querySelectorAll(".mock-proj-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        if (mockBusy) return;
        const idx = Number(btn.getAttribute("data-idx"));
        const item = items[idx];
        if (!item) return;
        setMockSyncing(true, `zstdmt -> GitHub Private Release (${item.name} · ${item.size})...`);
        setTimeout(() => {
          item.synced = true;
          setMockSyncing(false, `✓ ${item.name} verificado (SHA-256) · rutas traducidas para ${mockOs}`);
          renderMockProjects();
        }, 1450);
      });
    });
  };

  mockOsTabs.forEach((tab) => {
    tab.addEventListener("click", () => {
      mockOs = tab.dataset.os || "windows";
      mockOsTabs.forEach((t) => t.classList.toggle("active", t === tab));
      renderMockProjects();
      setMockSyncing(true, `SessionStart hook: traduciendo rutas {{AGY_HOME}} -> ${mockOs}...`);
      setTimeout(() => {
        setMockSyncing(false, `✓ Memoria de Antigravity y proyectos listos en ${mockOs}`);
      }, 1100);
    });
  });

  mockSyncBtn?.addEventListener("click", () => {
    if (mockBusy) return;
    setMockSyncing(true, "Sincronizando Vault aislado + SQLite WAL-safe...");
    setTimeout(() => {
      (MOCK_PROJECTS_BY_OS[mockOs] || []).forEach((p) => (p.synced = true));
      renderMockProjects();
      setMockSyncing(false, "✓ Todo sincronizado en tu repo privado de GitHub");
    }, 1400);
  });

  renderMockProjects();

  const cascadeCta = document.getElementById("cascadeCta");
  const installSteps = document.getElementById("installSteps");

  const OS_DOWNLOAD_META = {
    windows: {
      href: "https://github.com/MVP-Savyn/AgySync/releases/latest/download/AgySync-Windows-Setup.exe",
      mainLabel: "Descargar para Windows (.exe)",
      subLabel: "Windows (.exe)",
      title: "Descargar instalador para Windows (.exe)",
      icon: `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M3 5.5 10.5 4.4v7.1H3V5.5Zm8.5-1.2L21 3v8.5h-9.5V4.3ZM3 12.5h7.5v7.1L3 18.5v-6Zm8.5 0H21V21l-9.5-1.3v-7.2Z"/></svg>`
    },
    macos: {
      href: "https://github.com/MVP-Savyn/AgySync/releases/latest/download/AgySync-macOS.dmg",
      mainLabel: "Descargar para macOS (.dmg)",
      subLabel: "macOS (.dmg)",
      title: "Descargar imagen universal para macOS (.dmg)",
      icon: `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M18.71 19.5c-.83 1.24-1.71 2.45-3.05 2.47-1.34.03-1.77-.79-3.29-.79-1.53 0-2 .77-3.27.82-1.31.05-2.3-1.32-3.14-2.53C4.25 17 2.94 12.45 4.7 9.39c.87-1.52 2.43-2.48 4.12-2.51 1.28-.02 2.5.87 3.29.87.78 0 2.26-1.07 3.81-.91.65.03 2.47.26 3.64 1.98-.09.06-2.17 1.28-2.15 3.81.03 3.02 2.65 4.03 2.68 4.04-.03.07-.42 1.44-1.38 2.83M15.96 6.32c.67-.81 1.12-1.94 1-3.07-.96.04-2.13.64-2.82 1.45-.62.71-1.16 1.86-1.01 2.96 1.07.08 2.16-.54 2.83-1.34"/></svg>`
    },
    linux: {
      href: null,
      mainLabel: "Instalar en Linux (universal)",
      subLabel: "Linux (universal)",
      title: "Instalar en cualquier distribución Linux",
      icon: `<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M12.5 2C10.1 2 8.7 3.8 8.7 6.5c0 1.4.2 2.4-.5 3.7-.9 1.6-2.4 3.2-2.6 5.4-.1 1.1.3 2.2 1.1 2.9-.5.5-.9 1.1-.8 1.8.2.9 1.4 1.2 2.7 1.2 1.1 0 2.1-.2 2.8-.6.4.1.8.1 1.2.1s.8 0 1.2-.1c.7.4 1.7.6 2.8.6 1.3 0 2.5-.3 2.7-1.2.1-.7-.3-1.3-.8-1.8.8-.7 1.2-1.8 1.1-2.9-.2-2.2-1.7-3.8-2.6-5.4-.7-1.3-.5-2.3-.5-3.7C16.5 3.8 14.9 2 12.5 2zm-1.4 4.2a.8.8 0 1 1 0 1.6.8.8 0 0 1 0-1.6zm2.8 0a.8.8 0 1 1 0 1.6.8.8 0 0 1 0-1.6zM12.5 8c1 0 1.8.4 1.8.9s-.8.9-1.8.9-1.8-.4-1.8-.9.8-.9 1.8-.9zm0 3.2c1.8 0 3.3 1.7 3.3 4.2 0 1.7-.7 3.1-1.8 3.7-.4-.2-.9-.3-1.5-.3s-1.1.1-1.5.3c-1.1-.6-1.8-2-1.8-3.7 0-2.5 1.5-4.2 3.3-4.2z"/></svg>`
    }
  };

  const OS_ORDER_BY_VISITOR = {
    windows: ["windows", "macos", "linux"],
    linux: ["linux", "windows", "macos"],
    macos: ["macos", "windows", "linux"]
  };

  const orderedOses = OS_ORDER_BY_VISITOR[detectedOs] || OS_ORDER_BY_VISITOR.windows;

  if (cascadeCta) {
    const downloadSvg = `<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M5 21h14"/></svg>`;
    cascadeCta.innerHTML = orderedOses
      .map((osKey, index) => {
        const meta = OS_DOWNLOAD_META[osKey];
        const isMain = index === 0;
        const cls = isMain ? "main-cta-btn" : `cascade-sub cascade-sub-${index}`;
        const icon = isMain ? downloadSvg : meta.icon;
        const label = isMain ? meta.mainLabel : meta.subLabel;
        if (meta.href) {
          return `<a href="${meta.href}" class="${cls}" title="${meta.title}">${icon}<span>${label}</span></a>`;
        }
        return `<button type="button" id="btnLinuxCascade" class="${cls}" title="${meta.title}">${icon}<span>${label}</span></button>`;
      })
      .join("");
  }

  if (installSteps) {
    const stepByOs = {
      windows: document.getElementById("sec-install-windows"),
      linux: document.getElementById("sec-install-linux"),
      macos: document.getElementById("sec-install-macos")
    };
    orderedOses.forEach((osKey, index) => {
      const card = stepByOs[osKey];
      if (!card) return;
      const numEl = card.querySelector(".step-num");
      if (numEl) numEl.textContent = String(index + 1);
      installSteps.appendChild(card);
    });
  }

  /* =====================================================================
     5. MODAL DE INSTALACIÓN LINUX Y BOTONES DE COPIAR
     ===================================================================== */
  const linuxModal = document.getElementById("linuxModal");
  const btnLinuxCascade = document.getElementById("btnLinuxCascade");
  const linuxModalClose = document.getElementById("linuxModalClose");
  const linuxModalCopyBtn = document.getElementById("linuxModalCopyBtn");
  const btnCopyLinuxCurl = document.getElementById("btnCopyLinuxCurl");
  const linuxCurlCmd = document.getElementById("linuxCurlCmd");

  const openLinuxModal = () => {
    if (!linuxModal) return;
    linuxModal.classList.add("open");
    linuxModal.setAttribute("aria-hidden", "false");
  };

  const closeLinuxModal = () => {
    if (!linuxModal) return;
    linuxModal.classList.remove("open");
    linuxModal.setAttribute("aria-hidden", "true");
  };

  btnLinuxCascade?.addEventListener("click", openLinuxModal);
  linuxModalClose?.addEventListener("click", closeLinuxModal);
  linuxModal?.addEventListener("click", (e) => {
    if (e.target === linuxModal) closeLinuxModal();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") closeLinuxModal();
  });

  const copyText = async (text) => {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      return ok;
    }
  };

  linuxModalCopyBtn?.addEventListener("click", async () => {
    const cmd = linuxModalCopyBtn.dataset.copy || "";
    if (!cmd) return;
    await copyText(cmd);
    linuxModalCopyBtn.classList.add("copied");
    setTimeout(() => linuxModalCopyBtn.classList.remove("copied"), 1800);
  });

  btnCopyLinuxCurl?.addEventListener("click", async () => {
    const cmd = linuxCurlCmd?.textContent?.trim() || "";
    if (!cmd) return;
    await copyText(cmd);
    const prev = btnCopyLinuxCurl.textContent;
    btnCopyLinuxCurl.textContent = "¡Copiado!";
    setTimeout(() => (btnCopyLinuxCurl.textContent = prev || "Copiar"), 1800);
  });
})();
