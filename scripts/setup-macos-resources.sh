#!/usr/bin/env bash
# macOS 빌드 리소스 셋업 — node, kordoc, dylib 들을 src-tauri/resources/ 에 채운다.
# MAC_ARCH=arm64(기본, Apple Silicon) 또는 x64(인텔 맥, 이슈 #53)
# - Node v22 darwin-<arch>
# - kordoc dist + node_modules (prod)
# - ONNX Runtime v1.23.0 osx-<arch> dylib (NuGet 공식 패키지, macOS 13.4 이상)
# - pdfium mac-<arch> dylib (스캔 PDF 래스터화)
#
# 이 셋은 .gitignore 대상이라 새 체크아웃에는 없다 — 안 돌리면 tauri build.rs 의 리소스
# 검증이 "resource path ... doesn't exist" 로 실패한다(cargo test 포함).
#
# 사용:
#   bash scripts/setup-macos-resources.sh
#   KORDOC_DIR=/path/to/kordoc bash scripts/setup-macos-resources.sh
#   MAC_ARCH=x64 bash scripts/setup-macos-resources.sh   (인텔 맥 번들)
set -euo pipefail

MAC_ARCH="${MAC_ARCH:-arm64}"
case "$MAC_ARCH" in
    arm64) ORT_RID="osx-arm64"; LIPO_ARCH="arm64" ;;
    x64)   ORT_RID="osx-x64"; LIPO_ARCH="x86_64" ;;
    *) echo "ERROR: MAC_ARCH 는 arm64 또는 x64 ($MAC_ARCH)" >&2; exit 1 ;;
esac

# Windows 번들(publish.yml setup-node 22)과 같은 메이저. v20 은 2026-04 지원 종료.
NODE_VERSION="v22.23.2"
ORT_VERSION="1.23.0"
# pdfium (스캔/이미지 PDF 래스터화 fallback) — bblanchon/pdfium-binaries.
# constants.rs 의 mac-arm64 SHA 와 반드시 동기화. 번들에 넣어 런타임 다운로드를 제거하면
# 망분리 환경 기동 실패 + EDR(ZombieZERO 등) dropper 오탐을 함께 차단한다.
PDFIUM_TAG="chromium/7920"
if [[ "$MAC_ARCH" == x64 ]]; then
    PDFIUM_MAC_SHA256="0c78b8d55a4c97e02c9bb516997253cb972739373009cf29554c959a2f6b194a"
else
    PDFIUM_MAC_SHA256="c032aa59be58b0f12e41e76a8ef707e347b9841b0426446f646b2568d350ec4f"
fi
# ONNX Runtime — github.com/microsoft/onnxruntime 이 2026-11-17 부터 릴리스 첨부까지 404 라 같은 버전을
# NuGet 공식 패키지(Microsoft.ML.OnnxRuntime)에서 받는다. nupkg 는 ZIP 이고 runtimes/osx-*/native/ 에 dylib 이 있다.
ORT_NUPKG_URL="https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/${ORT_VERSION}/microsoft.ml.onnxruntime.${ORT_VERSION}.nupkg"
ORT_NUPKG_SHA256="cadbf21358de4b6002eddce08329465071271d52bb1483779f6f09670af281fc"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RES_DIR="$REPO_ROOT/src-tauri/resources"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

mkdir -p "$RES_DIR/onnxruntime" "$RES_DIR/paddleocr" "$RES_DIR/pdfium"

echo "==> [1/4] Node ${NODE_VERSION} darwin-${MAC_ARCH}"
NODE_DEST="$RES_DIR/node"
# 버전과 아키텍처가 모두 맞을 때만 건너뛴다 — arm64 로 받아 둔 node 를 x64 번들에 넣지 않게
if [[ -x "$NODE_DEST" ]] && "$NODE_DEST" --version 2>/dev/null | grep -q "${NODE_VERSION}" \
    && lipo -archs "$NODE_DEST" 2>/dev/null | grep -qw "$LIPO_ARCH"; then
    echo "  skip — already $("$NODE_DEST" --version)"
else
    NODE_TGZ="$TMP_DIR/node.tar.gz"
    curl -fL --retry 3 -o "$NODE_TGZ" \
        "https://nodejs.org/dist/${NODE_VERSION}/node-${NODE_VERSION}-darwin-${MAC_ARCH}.tar.gz"
    tar -xzf "$NODE_TGZ" -C "$TMP_DIR"
    cp "$TMP_DIR/node-${NODE_VERSION}-darwin-${MAC_ARCH}/bin/node" "$NODE_DEST"
    chmod +x "$NODE_DEST"
    echo "  -> $(lipo -archs "$NODE_DEST")"
fi

echo "==> [2/4] kordoc bundle"
KORDOC_DEST="$RES_DIR/kordoc"
KORDOC_SRC="${KORDOC_DIR:-}"
if [[ -z "$KORDOC_SRC" ]]; then
    for c in "$REPO_ROOT/../kordoc" "$HOME/workspace/kordoc"; do
        if [[ -d "$c" ]]; then KORDOC_SRC="$(cd "$c" && pwd)"; break; fi
    done
fi
if [[ -z "$KORDOC_SRC" || ! -d "$KORDOC_SRC" ]]; then
    echo "ERROR: kordoc 소스 미발견. KORDOC_DIR=/path/to/kordoc 설정하거나 ../kordoc 에 두세요." >&2
    exit 1
fi
echo "  source: $KORDOC_SRC"

if [[ ! -d "$KORDOC_SRC/dist" ]]; then
    # kordoc 은 npm 레포(package-lock.json) — pnpm 은 출력 없이 실패한다 (2026-07-03 실측)
    echo "  building kordoc dist (npm ci + build)…"
    (cd "$KORDOC_SRC" && npm ci --loglevel=error && npm run build)
fi

rm -rf "$KORDOC_DEST"
mkdir -p "$KORDOC_DEST"
# dist 내용 복사 (sourcemap/타입 정의 제외)
# macOS BSD find 는 -exec cp --parents 미지원 → 디렉토리 구조 보존하며 직접 복사
(cd "$KORDOC_SRC/dist" && find . -type f \
    ! -name '*.map' ! -name '*.cts' ! -name 'index.d.ts' \
    -print0 | while IFS= read -r -d '' f; do
        mkdir -p "$KORDOC_DEST/$(dirname "$f")"
        cp "$f" "$KORDOC_DEST/$f"
    done)
# 검증 — cli.js 가 복사됐어야 한다 (없으면 hwp/hwpx/docx/pdf 파싱 실패)
[[ -f "$KORDOC_DEST/cli.js" ]] || { echo "ERROR: kordoc dist 복사 실패 ($KORDOC_DEST/cli.js 미존재)" >&2; exit 1; }

# package.json (ESM)
cat > "$KORDOC_DEST/package.json" <<'EOF'
{"type":"module","name":"kordoc-bundle","private":true}
EOF

echo "  installing kordoc runtime deps (npm, prod-only)…"
# 목록·버전 범위는 kordoc package.json 이 정본 (scripts/kordoc-runtime-deps.cjs)
# 번들 node 가 다른 아키텍처(arm64 러너에서 x64 번들)면 실행이 안 되니 빌드 머신의 node 로 읽는다
DEPS=($(node "$REPO_ROOT/scripts/kordoc-runtime-deps.cjs" "$KORDOC_SRC/package.json"))
echo "  ${DEPS[*]}"
# --cpu: 네이티브 선택 의존성(sharp 등)을 번들 아키텍처 것으로 받는다
NPM_CPU="$( [[ $MAC_ARCH == x64 ]] && echo x64 || echo arm64 )"
(cd "$KORDOC_DEST" && npm install --omit=dev --no-package-lock --no-fund --no-audit --loglevel=error --os=darwin --cpu="$NPM_CPU" "${DEPS[@]}")

# trim 불필요 파일
# LICENSE*/NOTICE*/COPYING* 는 지우지 않는다 — 이 node_modules 는 배포본에 그대로
# 번들되므로, MIT·Apache-2.0 등 대부분의 라이선스가 요구하는 저작권 고지가
# 수령자에게 함께 전달되어야 한다.
find "$KORDOC_DEST/node_modules" -type f \( \
    -name '*.d.ts' -o -name '*.d.mts' -o -name '*.map' \
    -o -name 'CHANGELOG*' -o -name 'tsconfig*' \) -delete 2>/dev/null || true
find "$KORDOC_DEST/node_modules" -type f -name '*.md' \
    ! -iname 'LICENSE*' ! -iname 'NOTICE*' ! -iname 'COPYING*' \
    -delete 2>/dev/null || true
# 다른 플랫폼 바이너리 제거. onnxruntime-node 는 darwin·linux·win32 바이너리를 모두 담아
# 온다(약 290MB). 로더는 bin/napi-v*/<platform>/<arch> 하나만 읽는다. darwin/x64 바이너리는 패키지에
# 없어서 인텔 번들에서는 kordoc 의 onnxruntime-node 기능(수식 OCR)이 빠진다 — 앱 OCR 은 위 dylib 로 따로 돈다.
ORT_BIN="$KORDOC_DEST/node_modules/onnxruntime-node/bin"
if [[ -d "$ORT_BIN" ]]; then
    find "$ORT_BIN" -mindepth 3 -maxdepth 3 -type d ! -path "*/darwin/${NPM_CPU}" -exec rm -rf {} +
    find "$ORT_BIN" -mindepth 2 -maxdepth 2 -type d -empty -delete
fi
# onnxruntime-web(약 120MB)은 브라우저용. kordoc 은 Node 에서 onnxruntime-node 만 쓰고,
# 수식 OCR 토크나이저(@huggingface/tokenizers)도 이것 없이 로드된다(실측).
rm -rf "$KORDOC_DEST/node_modules/onnxruntime-web"

echo "==> [3/4] ONNX Runtime ${ORT_VERSION} ${ORT_RID}"
DYLIB_DEST="$RES_DIR/onnxruntime/libonnxruntime.dylib"
# -s (크기 > 0): CI 는 tauri 리소스 검증용으로 0바이트 placeholder 를 touch 한다
# (.github/workflows/ci.yml). -f 로만 보면 그 빈 파일을 실물로 착각해 skip 하고,
# 0바이트 dylib 이 그대로 번들에 들어간다.
if [[ -s "$DYLIB_DEST" ]] && lipo -archs "$DYLIB_DEST" 2>/dev/null | grep -qw "$LIPO_ARCH"; then
    echo "  skip — already exists ($(du -h "$DYLIB_DEST" | cut -f1))"
else
    ORT_PKG="$TMP_DIR/ort.nupkg"
    curl -fL --retry 3 -o "$ORT_PKG" "$ORT_NUPKG_URL"
    ACTUAL="$(shasum -a 256 "$ORT_PKG" | cut -d' ' -f1)"
    [[ "$ACTUAL" == "$ORT_NUPKG_SHA256" ]] || {
        echo "ERROR: onnxruntime nupkg SHA 불일치 — 기대 $ORT_NUPKG_SHA256, 실제 $ACTUAL" >&2; exit 1; }
    unzip -q -o "$ORT_PKG" "runtimes/${ORT_RID}/native/libonnxruntime.dylib" -d "$TMP_DIR/ort"
    SRC="$TMP_DIR/ort/runtimes/${ORT_RID}/native/libonnxruntime.dylib"
    [[ -f "$SRC" ]] || { echo "ERROR: dylib 미발견: $SRC" >&2; exit 1; }
    cp "$SRC" "$DYLIB_DEST"
    # 자기 install_name 을 절대경로 → @rpath 로 (앱 번들 내부 로드용)
    install_name_tool -id "@rpath/libonnxruntime.dylib" "$DYLIB_DEST" 2>/dev/null || true
    echo "  -> $(du -h "$DYLIB_DEST" | cut -f1)"
fi
# install_name_tool 이 Mach-O 를 수정해 MS linker-signed 서명이 invalid 가 된다.
# invalid 서명 dylib 은 dyld 가 로드 시점에 SIGKILL(CODESIGNING, Invalid Page) 로 죽이므로
# ad-hoc 재서명으로 봉인. publish.yml 의 .app 재서명은 tauri build 가 이미 만든 dmg 에
# 반영되지 않으므로 (dmg 안 앱은 빌드 시점 상태) 반드시 여기 — 번들에 들어가기 전 — 서명한다.
# skip 경로(기존 파일)도 멱등 재서명해 과거에 받아둔 invalid 파일을 복구한다.
codesign --force --sign - "$DYLIB_DEST"
codesign --verify "$DYLIB_DEST" || { echo "ERROR: dylib 서명 검증 실패" >&2; exit 1; }

echo "==> [4/4] pdfium ${PDFIUM_TAG} mac-${MAC_ARCH}"
PDFIUM_DEST="$RES_DIR/pdfium/libpdfium.dylib"
# -s: 위 ONNX Runtime 과 같은 이유 — 0바이트 placeholder 를 실물로 착각하지 않는다.
if [[ -s "$PDFIUM_DEST" ]] && lipo -archs "$PDFIUM_DEST" 2>/dev/null | grep -qw "$LIPO_ARCH"; then
    echo "  skip — already exists ($(du -h "$PDFIUM_DEST" | cut -f1))"
else
    PDFIUM_TGZ="$TMP_DIR/pdfium-mac.tgz"
    curl -fL --retry 3 -o "$PDFIUM_TGZ" \
        "https://github.com/bblanchon/pdfium-binaries/releases/download/${PDFIUM_TAG}/pdfium-mac-${MAC_ARCH}.tgz"
    ACTUAL="$(shasum -a 256 "$PDFIUM_TGZ" | cut -d' ' -f1)"
    [[ "$ACTUAL" == "$PDFIUM_MAC_SHA256" ]] || {
        echo "ERROR: pdfium tgz SHA 불일치 — 기대 $PDFIUM_MAC_SHA256, 실제 $ACTUAL" >&2; exit 1; }
    tar -xzf "$PDFIUM_TGZ" -C "$TMP_DIR"
    SRC="$TMP_DIR/lib/libpdfium.dylib"
    [[ -f "$SRC" ]] || { echo "ERROR: pdfium dylib 미발견: $SRC" >&2; exit 1; }
    cp "$SRC" "$PDFIUM_DEST"
    # onnxruntime dylib 과 동일 관례: 절대경로 install_name → @rpath, ad-hoc 재서명으로 봉인
    install_name_tool -id "@rpath/libpdfium.dylib" "$PDFIUM_DEST" 2>/dev/null || true
    echo "  -> $(du -h "$PDFIUM_DEST" | cut -f1)"
fi
codesign --force --sign - "$PDFIUM_DEST"
codesign --verify "$PDFIUM_DEST" || { echo "ERROR: pdfium dylib 서명 검증 실패" >&2; exit 1; }

echo ""
echo "=== 완료 ==="
echo "  $RES_DIR/node"
echo "  $RES_DIR/kordoc/"
echo "  $RES_DIR/onnxruntime/libonnxruntime.dylib"
echo "  $RES_DIR/pdfium/libpdfium.dylib"
