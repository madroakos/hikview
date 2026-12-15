#!/usr/bin/env bash
# Builds target/HikView.app and target/HikView-macOS.zip on a Mac with Rust and the Xcode command line tools.
set -euo pipefail

cd "$(dirname "$0")/.."
TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
APP="$TARGET_DIR/HikView.app"
ZIP="$TARGET_DIR/HikView-macOS.zip"
SOURCE_PNG=logo/hikview-256.png

native=no
for arg in "$@"; do
	case "$arg" in
	--native) native=yes ;;
	*) echo "usage: $0 [--native]" >&2; exit 1 ;;
	esac
done

for tool in cargo rustc lipo codesign plutil sips iconutil ditto; do
	if ! command -v "$tool" >/dev/null 2>&1; then
		echo "error: $tool is not on PATH. Install the Xcode command line tools: xcode-select --install" >&2
		exit 1
	fi
done

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [ -z "$version" ]; then
	echo "error: could not read the version from Cargo.toml" >&2
	exit 1
fi

case "$(uname -m)" in
	arm64) host=aarch64-apple-darwin ;;
	x86_64) host=x86_64-apple-darwin ;;
	*) echo "error: unknown host architecture: $(uname -m)" >&2; exit 1 ;;
esac

if [ "$native" = yes ]; then
	targets=("$host")
else
	targets=(aarch64-apple-darwin x86_64-apple-darwin)
fi

sysroot=$(rustc --print sysroot)
for target in "${targets[@]}"; do
	if [ ! -d "$sysroot/lib/rustlib/$target/lib" ]; then
		echo "error: the Rust target $target is not installed. Run: rustup target add $target" >&2
		exit 1
	fi
done

if [ ! -f "$SOURCE_PNG" ]; then
	echo "error: $SOURCE_PNG is missing" >&2
	exit 1
fi

for target in "${targets[@]}"; do
	echo "== cargo build --release --target $target"
	MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --release --locked --target "$target"
done

rm -rf "$APP" "$ZIP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

plist="$APP/Contents/Info.plist"
cp res/Info.plist "$plist"
plutil -replace CFBundleShortVersionString -string "$version" "$plist"
plutil -replace CFBundleVersion -string "$version" "$plist"

bin="$APP/Contents/MacOS/hikview"
if [ "${#targets[@]}" -eq 1 ]; then
	cp "$TARGET_DIR/${targets[0]}/release/hikview" "$bin"
else
	lipo -create -output "$bin" \
		"$TARGET_DIR/${targets[0]}/release/hikview" \
		"$TARGET_DIR/${targets[1]}/release/hikview"
fi

# The only committed PNG is 256x256, so the iconset holds every size it can produce by shrinking.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
iconset="$work/AppIcon.iconset" # iconutil insists on this extension
mkdir "$iconset"
sips -z 16 16 "$SOURCE_PNG" --out "$iconset/icon_16x16.png" >/dev/null
sips -z 32 32 "$SOURCE_PNG" --out "$iconset/icon_16x16@2x.png" >/dev/null
sips -z 32 32 "$SOURCE_PNG" --out "$iconset/icon_32x32.png" >/dev/null
sips -z 64 64 "$SOURCE_PNG" --out "$iconset/icon_32x32@2x.png" >/dev/null
sips -z 128 128 "$SOURCE_PNG" --out "$iconset/icon_128x128.png" >/dev/null
sips -z 256 256 "$SOURCE_PNG" --out "$iconset/icon_128x128@2x.png" >/dev/null
sips -z 256 256 "$SOURCE_PNG" --out "$iconset/icon_256x256.png" >/dev/null
iconutil -c icns "$iconset" -o "$APP/Contents/Resources/AppIcon.icns"

codesign --force --sign - "$APP"
codesign --verify --strict "$APP"
plutil -lint "$plist"

ditto -c -k --keepParent "$APP" "$ZIP"

echo
echo "Built $APP (version $version, ${targets[*]})"
echo "Zip    $ZIP"
