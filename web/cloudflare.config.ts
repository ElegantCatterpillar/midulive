// La web de midu.live: un Worker sólo con estáticos. Se publica con
// `cf deploy .` desde esta carpeta (sin build ni package.json).
// El import es sólo de tipos, así que no hace falta instalar `cf` aquí.
import type { CloudflareConfig } from "cf/config";

export default {
	worker: {
		name: "midu-live",
		compatibilityDate: "2026-12-01",
		assets: {
			htmlHandling: "auto-trailing-slash",
			notFoundHandling: "none",
		},
		domains: ["midu.live", "www.midu.live"],
	},
} satisfies CloudflareConfig;
