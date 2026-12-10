#!/bin/sh
# Compila en release, genera dist/Midulive.app y lo instala en /Applications.
#
# La firma usa siempre el mismo certificado para que macOS conserve los permisos
# (cámara, micrófono, grabación de pantalla) entre versiones. Por defecto toma el
# «Developer ID Application» del llavero o, si no hay, la primera identidad de firma;
# MIDULIVE_SIGN_IDENTITY permite elegir otra.
# Con firma ad-hoc (sin certificado) los permisos se pierden en cada compilación.
#
# Nunca cambia el bundle con Midulive abierta: macOS comprueba la firma de una app
# abierta contra lo que hay en disco y, si ya no coinciden, le deniega esos permisos
# sin preguntar hasta que se reabre. Si está abierta, la versión nueva queda en
# dist/pending/ y un proceso aparte la instala en cuanto cierras Midulive.
#
#   ./scripts/bundle.sh              compila, firma e instala
#   ./scripts/bundle.sh --no-install sólo genera dist/Midulive.app
#   ./scripts/bundle.sh --pending    instala ya lo pendiente, si Midulive está cerrada
set -eu
cd "$(dirname "$0")/.."
SELF="$PWD/scripts/bundle.sh"

APP=dist/Midulive.app
DEST=/Applications/Midulive.app
PENDING_DIR=dist/pending
PENDING=$PENDING_DIR/Midulive.app
WAITER_PID=$PENDING_DIR/waiter.pid
INSTALLED=0 OPEN=10 NOTHING=11 # resultados de install_pending

# ¿Hay algo en marcha desde el bundle? Con ps y no con pgrep, que se salta a sus ancestros.
is_open() { ps -axo command= | grep -E "^$DEST/Contents/MacOS/" >/dev/null; }

notify() {
	osascript -e "display notification \"$1\" with title \"Midulive\"" >/dev/null 2>&1 || true
}

# Todo lo que toca /Applications o dist/pending va bajo un candado: una instalación a mano y
# el que espera al cierre no se pisan.
locked() { mkdir -p "$PENDING_DIR"; lockf -k "$PENDING_DIR/.lock" "$SELF" --locked "$@"; }

install_pending() {
	[ -d "$PENDING" ] || return $NOTHING
	is_open && return $OPEN
	# Errores comprobados a mano: llamada con `||`, `set -e` no actúa aquí dentro.
	# Se sustituye el bundle entero, sin borrarlo antes de tener el nuevo en su sitio.
	rm -rf "$DEST.new" "$DEST.old"
	mv "$PENDING" "$DEST.new" || return 1
	if [ -d "$DEST" ]; then mv "$DEST" "$DEST.old" || return 1; fi
	if ! mv "$DEST.new" "$DEST"; then
		[ -d "$DEST.old" ] && mv "$DEST.old" "$DEST"
		return 1
	fi
	rm -rf "$DEST.old"
	# Refresca el icono y el registro de la app en Finder, Dock y Launchpad.
	touch "$DEST"
	/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$DEST"
	echo "Instalado: $DEST"
	return $INSTALLED
}

stage_and_install() {
	rm -rf "$PENDING"
	ditto "$APP" "$PENDING"
	status=0
	install_pending || status=$?
	[ $status = $OPEN ] || return $status
	echo "Midulive está abierta: la instalo en cuanto la cierres."
	start_waiter
}

start_waiter() {
	if [ -f "$WAITER_PID" ] && kill -0 "$(cat "$WAITER_PID")" 2>/dev/null; then return 0; fi
	# En su propia sesión (setsid): que no muera con la terminal que lo lanzó.
	nohup /usr/bin/python3 -I -c 'import os, sys; os.setsid(); os.execv(sys.argv[1], sys.argv[1:])' \
		"$SELF" --wait >>"$PENDING_DIR/wait.log" 2>&1 </dev/null &
	echo $! >"$WAITER_PID"
}

wait_and_install() {
	echo $$ >"$WAITER_PID"
	trap 'rm -f "$WAITER_PID"' EXIT
	while [ -d "$PENDING" ]; do
		if ! is_open; then
			status=0
			locked install_pending || status=$?
			case $status in
			"$INSTALLED")
				echo "[$(date '+%F %T')] instalada al cerrar Midulive"
				notify "Nueva versión instalada: ya puedes abrir Midulive."
				return 0 ;;
			"$OPEN") ;;             # se reabrió justo ahora: a seguir esperando
			"$NOTHING") return 0 ;; # ya la instaló otro
			*) echo "[$(date '+%F %T')] falló la instalación ($status)"; return 1 ;;
			esac
		fi
		sleep 0.3
	done
}

case "${1:-}" in
--locked) shift; "$@"; exit ;;
--wait) wait_and_install; exit ;;
--pending)
	status=0
	locked install_pending || status=$?
	case $status in
	"$INSTALLED" | "$NOTHING") exit 0 ;;
	"$OPEN") echo "Midulive sigue abierta: no la instalo." >&2; exit 1 ;;
	*) exit $status ;;
	esac ;;
esac

INSTALL=1
[ "${1:-}" = "--no-install" ] && INSTALL=0

cargo build --release

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/midulive "$APP/Contents/MacOS/midulive"
cp resources/Info.plist "$APP/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$APP/Contents/Info.plist"
[ -f resources/AppIcon.icns ] && cp resources/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
# Textos de los permisos de macOS en cada idioma.
cp -R resources/en.lproj resources/es.lproj "$APP/Contents/Resources/"
# Las licencias de terceros viajan con la app (MIT, Apache… lo piden también en binario).
cp THIRD_PARTY_LICENSES.md "$APP/Contents/Resources/THIRD_PARTY_LICENSES.md"
# La licencia y sus términos adicionales viajan también con la app (GPL-3.0, secciones 4 y 7).
cp LICENSE NOTICE.md TRADEMARKS.md "$APP/Contents/Resources/"

# Con varias identidades, Developer ID Application primero: es la de las versiones
# publicadas, así una compilación local y una release comparten permisos.
IDENTITIES=$(security find-identity -v -p codesigning)
DEVID=$(echo "$IDENTITIES" | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "Developer ID Application.*/\1/p' | head -1)
IDENTITY=${MIDULIVE_SIGN_IDENTITY:-${DEVID:-$(echo "$IDENTITIES" | sed -n 's/^ *1) \([0-9A-F]\{40\}\) .*/\1/p')}}
if [ -z "$IDENTITY" ]; then
	echo "Aviso: no hay certificado de firma; se usa firma ad-hoc y macOS volverá a pedir los permisos." >&2
	IDENTITY=-
fi
codesign --force --sign "$IDENTITY" --entitlements resources/entitlements.plist "$APP"
echo "Listo: $APP ($VERSION)"

if [ "$INSTALL" = 1 ]; then
	locked stage_and_install
fi
