#!/bin/bash
# Builds BubbleWorks.app for macOS and zips it for release:
#   scripts/macos-bundle.sh            this Mac's architecture only (quick, for testing)
#   scripts/macos-bundle.sh universal  Apple silicon and Intel in one app (a release)
# → dist/BubbleWorks.app and dist/BubbleWorks-<version>-macOS-<arch>.zip
#
# The app is signed ad hoc (no Apple Developer ID), so a downloaded copy is not
# notarised: macOS asks once, and the user allows it in System Settings > Privacy &
# Security > Open Anyway. It opens .bubble sessions from the Finder and the Dock.
set -euo pipefail
cd "$(dirname "$0")/.."
KIND="${1:-native}"
VERSION=$(cargo pkgid -p bubble-ui | sed 's/.*[#@]//')
ID="app.bubbleworks.BubbleWorks"

case $KIND in
    native)
        TARGETS=("$(rustc -vV | sed -n 's/^host: //p')")
        ARCH=$(uname -m)
        ;;
    universal)
        TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
        ARCH=universal
        ;;
    *) echo "usage: $0 [native|universal]" >&2; exit 2 ;;
esac

BINS=()
for t in "${TARGETS[@]}"; do
    cargo build --release --locked -p bubble-ui --target "$t"
    BINS+=("target/$t/release/BubbleWorks")
done

# The icon, from the one source of the logo.
cargo run --release --locked -q -p bubble-icon -- assets/logo.svg target/icon >/dev/null
iconutil -c icns target/icon/Bubble.iconset -o target/BubbleWorks.icns

# Put together and signed outside this folder: a folder synced by iCloud (Documents)
# adds Finder attributes that codesign refuses.
STAGE=$(mktemp -d -t bubbleworks-bundle)
trap 'rm -rf "$STAGE"' EXIT
APP="$STAGE/BubbleWorks.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create "${BINS[@]}" -output "$APP/Contents/MacOS/BubbleWorks"
cp target/BubbleWorks.icns "$APP/Contents/Resources/BubbleWorks.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>BubbleWorks</string>
  <key>CFBundleDisplayName</key><string>BubbleWorks</string>
  <key>CFBundleIdentifier</key><string>$ID</string>
  <key>CFBundleExecutable</key><string>BubbleWorks</string>
  <key>CFBundleIconFile</key><string>BubbleWorks</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleDevelopmentRegion</key><string>en-GB</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>BubbleWorks Session</string>
      <key>CFBundleTypeRole</key><string>Editor</string>
      <key>LSHandlerRank</key><string>Owner</string>
      <key>CFBundleTypeIconFile</key><string>BubbleWorks</string>
      <key>LSItemContentTypes</key><array><string>$ID.session</string></array>
    </dict>
  </array>
  <key>UTExportedTypeDeclarations</key>
  <array>
    <dict>
      <key>UTTypeIdentifier</key><string>$ID.session</string>
      <key>UTTypeDescription</key><string>BubbleWorks Session</string>
      <key>UTTypeIconFile</key><string>BubbleWorks</string>
      <key>UTTypeConformsTo</key><array><string>public.data</string><string>public.content</string></array>
      <key>UTTypeTagSpecification</key>
      <dict><key>public.filename-extension</key><array><string>bubble</string></array></dict>
    </dict>
  </array>
</dict></plist>
PLIST
plutil -lint "$APP/Contents/Info.plist" >/dev/null
xattr -cr "$APP"
codesign --force --sign - --timestamp=none "$APP"
codesign --verify --strict "$APP"

NAME="BubbleWorks-$VERSION-macOS-$ARCH"
mkdir -p "$STAGE/$NAME" dist
ditto "$APP" "$STAGE/$NAME/BubbleWorks.app"
cp LICENSE "$STAGE/$NAME/LICENSE.txt"
cp THIRD-PARTY-LICENSES.txt "$STAGE/$NAME/THIRD-PARTY-LICENSES.txt"
rm -f "dist/$NAME.zip"
ditto -c -k --keepParent "$STAGE/$NAME" "dist/$NAME.zip"
# A copy to run here (iCloud may add its attributes again; the zip is what ships).
rm -rf dist/BubbleWorks.app
ditto "$APP" dist/BubbleWorks.app
echo "dist/BubbleWorks.app"
echo "dist/$NAME.zip ($(du -h "dist/$NAME.zip" | cut -f1))"
