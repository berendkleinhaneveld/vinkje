#!/bin/sh
# Adds the File Provider extension and its helper to a built Vinkje.app,
# then signs and, when asked, notarises the app.
#
#   platform/macos/build.sh path/to/Vinkje.app
#
# Environment:
#   SIGN_IDENTITY       "Developer ID Application: ..." Without it the app
#                       is signed ad hoc, which is enough to compile-check
#                       but not to load the extension.
#   PROFILE_APP         provisioning profile for the app (for the app group)
#   PROFILE_EXTENSION   provisioning profile for the extension
#   NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER
#                       App Store Connect API key (.p8 path, key id, issuer
#                       id). With all three the app is notarised and stapled.
#   ARCHS               default "arm64 x86_64"
set -eu

app="${1:?usage: build.sh path/to/Vinkje.app}"
here="$(cd "$(dirname "$0")" && pwd)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../../Cargo.toml" | head -n1)"
archs="${ARCHS:-arm64 x86_64}"
identity="${SIGN_IDENTITY:--}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Compiles Swift sources for every architecture and joins the results.
compile() {
    out="$1"; shift
    slices=""
    for arch in $archs; do
        xcrun swiftc -O -target "$arch-apple-macos13.0" "$@" -o "$work/$(basename "$out").$arch"
        slices="$slices $work/$(basename "$out").$arch"
    done
    # shellcheck disable=SC2086
    lipo -create $slices -output "$out"
}

# The extension.
appex="$app/Contents/PlugIns/VinkjeFileProvider.appex"
rm -rf "$appex"
mkdir -p "$appex/Contents/MacOS"
sed "s/VINKJE_VERSION/$version/g" "$here/FileProvider/Info.plist" > "$appex/Contents/Info.plist"
compile "$appex/Contents/MacOS/VinkjeFileProvider" \
    -module-name VinkjeFileProvider -parse-as-library -application-extension \
    -framework FileProvider -framework AppKit -framework UniformTypeIdentifiers \
    -Xlinker -e -Xlinker _NSExtensionMain \
    "$here"/FileProvider/*.swift

# The helper the service runs.
compile "$app/Contents/MacOS/vinkje-fpctl" -framework FileProvider "$here/fpctl/main.swift"

# Profiles, which carry the right to use the app group.
if [ -n "${PROFILE_APP:-}" ]; then cp "$PROFILE_APP" "$app/Contents/embedded.provisionprofile"; fi
if [ -n "${PROFILE_EXTENSION:-}" ]; then cp "$PROFILE_EXTENSION" "$appex/Contents/embedded.provisionprofile"; fi

# Sign from the inside out.
sign() {
    codesign --force --options runtime --timestamp --sign "$identity" "$@"
}
if [ "$identity" = "-" ]; then
    sign() { codesign --force --sign - "$@"; }
fi
sign --entitlements "$here/FileProvider/FileProvider.entitlements" "$appex"
for bin in "$app"/Contents/MacOS/*; do
    case "$(basename "$bin")" in
        Vinkje|vinkje-app) ;;
        *) sign --entitlements "$here/Vinkje.entitlements" "$bin" ;;
    esac
done
sign --entitlements "$here/Vinkje.entitlements" "$app"
codesign --verify --deep --strict "$app"

if [ -n "${NOTARY_KEY:-}" ] && [ -n "${NOTARY_KEY_ID:-}" ] && [ -n "${NOTARY_ISSUER:-}" ]; then
    zip="$work/Vinkje.zip"
    ditto -c -k --keepParent "$app" "$zip"
    xcrun notarytool submit "$zip" --key "$NOTARY_KEY" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER" --wait
    xcrun stapler staple "$app"
fi
echo "built $appex"
