#!/bin/sh
# Compila, firma y empaqueta la versión de Cargo.toml para publicarla:
#
#   dist/Midulive-X.Y.Z-macos-arm64.zip         la app
#   dist/Midulive-X.Y.Z-macos-arm64.zip.sha256  su suma
#   dist/release-notes.md                       novedades desde la versión anterior
#
# Lo usa scripts/release.sh (también con --dry-run). Todo ocurre en este Mac.
#
# Firma: con un certificado «Developer ID Application» en el llavero y credenciales de
# notarytool en el perfil del llavero MIDULIVE_NOTARY_PROFILE (por defecto «midulive»,
# guardado con `xcrun notarytool store-credentials`), la app se firma con hardened
# runtime, se notariza y se grapa: abre sin avisos en cualquier Mac. Si falta algo, se
# queda con la firma de bundle.sh y release.sh no la publica.
set -eu
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP=dist/Midulive.app
ZIP="dist/Midulive-$VERSION-macos-arm64.zip"
NOTES=dist/release-notes.md

# Sin Client ID de Twitch la app publicada no podría iniciar sesión en Twitch.
if [ -z "${MIDULIVE_TWITCH_CLIENT_ID:-}" ] && ! grep -Eq '^MIDULIVE_TWITCH_CLIENT_ID=.+' .env.local 2>/dev/null; then
	echo "Error: falta MIDULIVE_TWITCH_CLIENT_ID (en el entorno o en .env.local)" >&2
	exit 1
fi

./scripts/bundle.sh --no-install

DEVID=$(security find-identity -v -p codesigning | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "Developer ID Application.*/\1/p' | head -1)
PROFILE=${MIDULIVE_NOTARY_PROFILE:-midulive}
rm -f "$ZIP" "$ZIP.sha256"
if [ -n "$DEVID" ] && xcrun notarytool history --keychain-profile "$PROFILE" >/dev/null 2>&1; then
	codesign --force --options runtime --timestamp --sign "$DEVID" --entitlements resources/entitlements.plist "$APP"
	codesign --verify --strict --deep "$APP"
	ditto -c -k --keepParent "$APP" "$ZIP"
	ID=$(xcrun notarytool submit "$ZIP" --keychain-profile "$PROFILE" --output-format json | plutil -extract id raw -o - -)
	echo "Notarizando ($ID)…"
	# Apple tarda minutos; un corte de red mientras se espera no pierde el envío.
	attempt=1
	while :; do
		RESULT=$(xcrun notarytool wait "$ID" --keychain-profile "$PROFILE" --output-format json || true)
		STATUS=$(echo "$RESULT" | plutil -extract status raw -o - - 2>/dev/null || true)
		[ -z "$STATUS" ] || break
		[ "$attempt" -lt 5 ] || { echo "Error: no se ha podido seguir la notarización $ID" >&2; exit 1; }
		attempt=$((attempt + 1))
		sleep 30
	done
	if [ "$STATUS" != Accepted ]; then
		echo "Error: Apple no ha aceptado la notarización ($STATUS). Su informe:" >&2
		xcrun notarytool log "$ID" --keychain-profile "$PROFILE" >&2 || true
		exit 1
	fi
	xcrun stapler staple "$APP"
	spctl --assess --type execute --verbose "$APP"
	rm -f "$ZIP"
else
	echo "Aviso: sin Developer ID o sin credenciales en el perfil «$PROFILE» de notarytool la app no va notarizada." >&2
fi
ditto -c -k --keepParent "$APP" "$ZIP"
(cd dist && shasum -a 256 "$(basename "$ZIP")" > "$(basename "$ZIP").sha256")

# Notas: los commits desde la versión anterior, por tipo. Los de la web (scope «web»)
# no cambian la app y no salen.
PREVIOUS=$(git describe --tags --abbrev=0 --match 'v[0-9]*' --exclude "v$VERSION" HEAD 2>/dev/null || true)
RANGE=${PREVIOUS:+$PREVIOUS..}HEAD
: > "$NOTES"
section() {
	lines=$(git log --format=%s "$RANGE" | grep -E "^$1(\(|!?:)" | grep -v "^$1(web)" | sed -E 's/^[a-z]+(\([^)]*\))?!?: /- /' || true)
	[ -n "$lines" ] && printf '## %s\n\n%s\n\n' "$2" "$lines" >> "$NOTES"
	return 0
}
section feat "New"
section fix "Fixes"
section perf "Performance"
printf '## Install\n\nUnzip and move **Midulive** to Applications, or install it with Homebrew:\n\n```sh\nbrew install --cask midudev/tap/midulive\n```\n\nRequires macOS 14 or later on Apple Silicon.\n' >> "$NOTES"

echo "Paquete: $ZIP"
echo "Notas: $NOTES"
