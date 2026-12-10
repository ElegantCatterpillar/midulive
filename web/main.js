// Idioma (inglés o español), cabecera, enlace de descarga a la última versión
// publicada y animaciones al hacer scroll.

const REPO = "midudev/midulive";
const root = document.documentElement;

const ES = {
  navLabel: "Secciones",
  navFeatures: "Funciones",
  navPerf: "Rendimiento",
  language: "Idioma",
  downloadShort: "Descargar",
  destinations: "Destinos",
  live: "En directo",
  title: "Emite en todas partes a la vez.",
  lead: "Una app nativa de macOS para emitir en YouTube, Twitch, Kick, TikTok, Instagram, X y Facebook al mismo tiempo. Una sola codificación por hardware, ligera para tu Mac.",
  download: "Descargar para macOS",
  source: "Ver el código",
  copy: "Copiar el comando de Homebrew",
  version: "Versión",
  requires: "macOS 14 o superior con Apple Silicon",
  free: "Gratis y de código abierto",
  shotAlt: "Midulive con un lienzo horizontal y otro vertical, emitiendo a YouTube, Twitch, Kick y TikTok",
  featuresTitle: "Qué hace",
  f1t: "Multistream",
  f1: "Todos los destinos reciben la misma codificación. Si uno se cae, se reconecta solo y el resto sigue.",
  f2t: "Horizontal y vertical",
  f2: "Un segundo lienzo 9:16 con su propia disposición para TikTok, Instagram y Shorts, a la vez.",
  f3t: "Twitch y YouTube integrados",
  f3: "Inicia sesión y la clave de emisión se configura sola. Los dos chats en un panel, y el título y la categoría desde la app.",
  f4t: "El chat en pantalla",
  f4: "Muestra los últimos mensajes en el directo, o haz clic en uno para destacarlo con la foto de su autor.",
  f5t: "Sin croma",
  f5: "Quita el fondo de tu cámara en el Neural Engine.",
  f6t: "Grabaciones a prueba de cortes",
  f6: "MP4 directamente de la emisión, sin codificar dos veces. El archivo se abre aunque el Mac se apague.",
  perfTitle: "Ligera por diseño",
  perfLead: "La misma escena emitiendo en 1080p30: pantalla 4K, cámara 4K, micro y un overlay web. El vídeo nunca sale de la GPU, y si la imagen no cambia, no se vuelve a dibujar.",
  memory: "Memoria",
  gpu: "Tiempo de GPU",
  threads: "Hilos",
  method: "Medido en un M4 Max, H.264 a 6000 kbps hacia un servidor local, media de 60 segundos.",
  license: "Software libre bajo la GPL-3.0.",
  projectBy: "un proyecto de",
  sourceCode: "Código fuente",
  termsLink: "Términos adicionales",
  trademarksLink: "Marcas",
  thirdParty: "Licencias de terceros",
  thanks: "Gracias a OBS Studio por abrir el camino.",
  trademarks: "Los logos de las plataformas son marcas de sus propietarios.",
  releases: "Versiones",
  licenseLink: "Licencia",
};

// El inglés es el que trae el HTML: se guarda al cargar para poder volver a él.
const EN = {};
const EN_ALT = {};
const EN_LABEL = {};
for (const el of document.querySelectorAll("[data-i18n]")) EN[el.dataset.i18n] ??= el.textContent;
for (const el of document.querySelectorAll("[data-i18n-alt]")) EN_ALT[el.dataset.i18nAlt] = el.alt;
for (const el of document.querySelectorAll("[data-i18n-label]")) EN_LABEL[el.dataset.i18nLabel] = el.getAttribute("aria-label");
const EN_TITLE = document.title;
const langButtons = document.querySelectorAll(".lang-switch button");

function setLanguage(lang) {
  const es = lang === "es";
  root.lang = lang;
  root.dataset.lang = lang;
  document.title = es ? "Midulive — Emite en todas partes a la vez" : EN_TITLE;
  for (const el of document.querySelectorAll("[data-i18n]")) {
    el.textContent = (es && ES[el.dataset.i18n]) || EN[el.dataset.i18n];
  }
  for (const el of document.querySelectorAll("[data-i18n-alt]")) {
    el.alt = (es && ES[el.dataset.i18nAlt]) || EN_ALT[el.dataset.i18nAlt];
  }
  for (const el of document.querySelectorAll("[data-i18n-label]")) {
    el.setAttribute("aria-label", (es && ES[el.dataset.i18nLabel]) || EN_LABEL[el.dataset.i18nLabel]);
  }
  for (const button of langButtons) button.setAttribute("aria-pressed", String(button.dataset.lang === lang));
  document.dispatchEvent(new Event("langchange"));
}

// El script del <head> ya eligió el idioma y, si es español, ocultó la página.
setLanguage(root.dataset.lang === "es" ? "es" : "en");
root.classList.remove("i18n-pending");

for (const button of langButtons) {
  button.addEventListener("click", () => {
    try {
      localStorage.setItem("lang", button.dataset.lang);
    } catch {}
    setLanguage(button.dataset.lang);
  });
}

// La cabecera es transparente sobre la portada y se vuelve opaca al bajar.
const header = document.querySelector("[data-top]");
const updateHeader = () => header.classList.toggle("scrolled", scrollY > 8);
addEventListener("scroll", updateHeader, { passive: true });
updateHeader();

// Enlace directo al zip de la última versión y su número. Si GitHub no
// responde, se quedan los enlaces a la página de la última release.
fetch(`https://api.github.com/repos/${REPO}/releases/latest`, { headers: { Accept: "application/vnd.github+json" } })
  .then((res) => (res.ok ? res.json() : Promise.reject(res.status)))
  .then((release) => {
    const zip = release.assets.find((a) => a.name.endsWith("-macos-arm64.zip"));
    if (zip) for (const a of document.querySelectorAll("[data-download]")) a.href = zip.browser_download_url;
    document.querySelector("[data-version]").textContent = release.tag_name.replace(/^v/, "");
  })
  .catch(() => {});

// Copiar el comando de Homebrew: el icono pasa a un check un momento.
const copyStatus = document.querySelector("[data-copy-status]");
for (const button of document.querySelectorAll("[data-copy]")) {
  let timer;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(button.dataset.copy);
    } catch {
      return;
    }
    button.classList.add("done");
    copyStatus.textContent = root.lang === "es" ? "Copiado" : "Copied";
    clearTimeout(timer);
    timer = setTimeout(() => {
      button.classList.remove("done");
      copyStatus.textContent = "";
    }, 1600);
  });
}

// Animaciones al hacer scroll: cada bloque entra una sola vez.
const reduced = matchMedia("(prefers-reduced-motion: reduce)").matches;

// Orden de encendido de los píxeles de cada icono: en diagonal desde arriba a la izquierda.
for (const icon of document.querySelectorAll(".px")) {
  for (const rect of icon.querySelectorAll("rect")) {
    rect.style.setProperty("--p", Number(rect.getAttribute("x")) + Number(rect.getAttribute("y")));
  }
}
document.querySelectorAll("[data-reveal-children] > *").forEach((el, i) => el.style.setProperty("--delay", `${(i % 3) * 110}ms`));
document.querySelectorAll(".metrics .metric").forEach((metric, row) => metric.style.setProperty("--row", row));

const targets = document.querySelectorAll("[data-reveal], [data-reveal-children] > *");
if (reduced || !("IntersectionObserver" in window)) {
  targets.forEach((el) => el.classList.add("in"));
} else {
  const observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        entry.target.classList.add("in");
        observer.unobserve(entry.target);
      }
    },
    { rootMargin: "0px 0px -12% 0px", threshold: 0.15 },
  );
  targets.forEach((el) => observer.observe(el));
}
