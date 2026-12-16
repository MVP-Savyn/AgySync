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

  let mockOs = "windows";
  let mockBusy = false;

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
