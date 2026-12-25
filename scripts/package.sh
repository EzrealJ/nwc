#!/usr/bin/env bash
# 本地打包脚本：产物与 .github/workflows/release.yml 一致。
#
# 用法（先自行完成构建，本脚本只做打包，不隐藏构建错误）：
#   cargo build --release -p nwc-mac                                # macOS（本机架构）
#   cargo build --release -p nwc-win --target x86_64-pc-windows-gnu # Windows 交叉编译
#   scripts/package.sh [TAG]     # TAG 缺省 = v{Cargo.toml 版本}
#
# 产物（dist/）：
#   NetWorkClipboard-$TAG-macos-<arch>.dmg  macOS 镜像（内含 .app + Applications 快捷方式）
#   NetWorkClipboard-$TAG-win-x64.exe       Windows 单文件可执行程序

set -euo pipefail
cd "$(dirname "$0")/.."

TAG="${1:-}"
if [ -z "$TAG" ]; then
    VER=$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')
    TAG="v$VER"
fi
ARCH_VER="${TAG#v}"

mkdir -p dist

# 陈旧产物防护：二进制 mtime 早于最近一次源码变更 → 跳过该产物并警告
# （防旧版本残留混进新版本产物；只构建部分平台时其它残留不阻塞本地产物）
newest_src=$(find crates Cargo.toml Cargo.lock -type f -print0 2>/dev/null | xargs -0 stat -f '%m %N' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f1)
check_fresh() { # $1 = 二进制路径；陈旧返回 1
    local bin_mtime
    bin_mtime=$(stat -f '%m' "$1")
    if [ -z "$newest_src" ] || [ "$bin_mtime" -lt "$newest_src" ]; then
        echo "警告：跳过陈旧构建 $1（早于最近一次源码变更，请重新构建）" >&2
        return 1
    fi
}

# ---- macOS：本机构建产物 → .app bundle → .dmg ----
package_mac() { # $1 = 产物目录前缀, $2 = arch 名
    local bin_dir="$1" arch="$2"
    [ -x "$bin_dir/nwc-mac" ] || return 1
    check_fresh "$bin_dir/nwc-mac" || return 1

    local stage dmg
    stage="$(mktemp -d)"
    trap 'rm -rf "$stage"' RETURN
    local app="$stage/NetWorkClipboard.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cp "$bin_dir/nwc-mac" "$app/Contents/MacOS/nwc-mac"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleName</key><string>NetWorkClipboard</string>
  <key>CFBundleDisplayName</key><string>NetWorkClipboard</string>
  <key>CFBundleIdentifier</key><string>com.ezrealj.nwc</string>
  <key>CFBundleExecutable</key><string>nwc-mac</string>
  <key>CFBundleVersion</key><string>$ARCH_VER</string>
  <key>CFBundleShortVersionString</key><string>$ARCH_VER</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>NetWorkClipboard 需要访问本地网络来发现并连接你的另一台电脑，同步剪贴板。</string>
</dict>
</plist>
PLIST
    codesign -s - --force "$app" >/dev/null 2>&1 || true
    ln -s /Applications "$stage/Applications"

    dmg="dist/NetWorkClipboard-$TAG-macos-$arch.dmg"
    rm -f "$dmg"
    local ok=0
    for i in 1 2 3; do
        if hdiutil create -volname "NetWorkClipboard" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null; then
            ok=1
            break
        fi
        sleep 2
    done
    [ "$ok" -eq 1 ] || { echo "hdiutil create failed for $dmg" >&2; exit 1; }
    hdiutil verify "$dmg" >/dev/null
    echo "$dmg OK"
}

if [ -x "target/aarch64-apple-darwin/release/nwc-mac" ]; then
    package_mac "target/aarch64-apple-darwin/release" arm64
fi
if [ -x "target/x86_64-apple-darwin/release/nwc-mac" ]; then
    package_mac "target/x86_64-apple-darwin/release" x64 || true
fi
package_mac "target/release" "$(uname -m | sed 's/arm64/arm64/;s/x86_64/x64/')" || true

# ---- Windows：交叉编译产物（单文件直接拷贝，不打包 zip）----
if [ -x "target/x86_64-pc-windows-gnu/release/nwc.exe" ] && check_fresh "target/x86_64-pc-windows-gnu/release/nwc.exe"; then
    out_exe="dist/NetWorkClipboard-$TAG-win-x64.exe"
    cp "target/x86_64-pc-windows-gnu/release/nwc.exe" "$out_exe"
    python3 - "$out_exe" <<'PY'
import sys
p = sys.argv[1]
with open(p, 'rb') as f:
    head = f.read(2)
assert head == b'MZ', f'{p}: invalid PE header {head!r}'
print(f'{p} OK')
PY
fi

ls -lh dist/
