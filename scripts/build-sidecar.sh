#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# build-sidecar.sh — Build the Python/FastAPI backend as a Tauri sidecar.
#
# Prerequisites:
#   - Rust toolchain installed (rustc, cargo)
#   - Python venv active with requirements.txt installed (includes pyinstaller)
#   - Run from any directory — script resolves project root automatically.
#
# Output:
#   src-tauri/binaries/taskos-server/   (PyInstaller onedir: executable + _internal/)
#   Bundled by tauri.conf.json "resources" into Contents/Resources/sidecar/.
#
# Usage:
#   ./scripts/build-sidecar.sh
# ---------------------------------------------------------------------------
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$PROJECT_ROOT"

# ---------------------------------------------------------------------------
# 1. Validate prerequisites
# ---------------------------------------------------------------------------

if ! command -v rustc &>/dev/null; then
  echo "ERROR: rustc not found. Install the Rust toolchain first:"
  echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  exit 1
fi

# Which Python gets frozen into the sidecar is decided by the venv used here,
# so choose it explicitly — never "whatever pyinstaller is first on PATH" (a
# conda base there bundles conda's Python/SQLite, which deadlocked under load).
# Order: $TASKOS_SIDECAR_VENV, then an active virtualenv, then $PROJECT_ROOT/.venv.
# Venvs inside iCloud Drive or built on conda are refused.
SIDECAR_VENV="${TASKOS_SIDECAR_VENV:-${VIRTUAL_ENV:-}}"
if [ -z "$SIDECAR_VENV" ] && [ -d "$PROJECT_ROOT/.venv" ]; then
  SIDECAR_VENV="$PROJECT_ROOT/.venv"
fi
if [ -z "$SIDECAR_VENV" ] || [ ! -x "$SIDECAR_VENV/bin/pyinstaller" ]; then
  echo "ERROR: no virtualenv with pyinstaller. Set TASKOS_SIDECAR_VENV to one created with"
  echo "  python3 -m venv <dir> && <dir>/bin/pip install -r requirements.txt"
  exit 1
fi
SIDECAR_VENV="$(cd "$SIDECAR_VENV" && pwd)"
case "$SIDECAR_VENV" in
  *"/Mobile Documents/"*) echo "ERROR: $SIDECAR_VENV is inside iCloud Drive; use a venv outside it."; exit 1 ;;
esac
if grep -qiE "conda|miniforge|mamba" "$SIDECAR_VENV/pyvenv.cfg" 2>/dev/null; then
  echo "ERROR: $SIDECAR_VENV is built on a conda Python; use a python.org/Homebrew Python venv."
  exit 1
fi
export PATH="$SIDECAR_VENV/bin:$PATH"
echo "Sidecar venv: $SIDECAR_VENV"
"$SIDECAR_VENV/bin/python" -c 'import sys, sqlite3; print(f"Bundling Python {sys.version.split()[0]} ({sys.base_prefix}), SQLite {sqlite3.sqlite_version}")'
echo "pyinstaller: $(command -v pyinstaller)"

if [ ! -f "backend/server.py" ]; then
  echo "ERROR: backend/server.py not found."
  exit 1
fi

# ---------------------------------------------------------------------------
# 2. Detect Rust target triple
# ---------------------------------------------------------------------------

TARGET_TRIPLE="$(rustc -vV | grep '^host:' | cut -d' ' -f2)"
if [ -z "$TARGET_TRIPLE" ]; then
  echo "ERROR: Could not detect Rust target triple from rustc -vV."
  exit 1
fi
echo "Target triple: $TARGET_TRIPLE"

# ---------------------------------------------------------------------------
# 3. Clean stale artifacts from previous builds
# ---------------------------------------------------------------------------

DIST_DIR="$PROJECT_ROOT/dist-sidecar"
WORK_DIR="$PROJECT_ROOT/build-sidecar-tmp"
BINARIES_DIR="$PROJECT_ROOT/src-tauri/binaries"
DEST_DIR="$BINARIES_DIR/taskos-server"

# Remove the staged sidecar so a failed build doesn't leave an old one in
# place, plus the pre-onedir single-file binary (taskos-server-<triple>).
rm -rf "$DEST_DIR" "$DIST_DIR/taskos-server"
rm -f "$BINARIES_DIR/taskos-server-$TARGET_TRIPLE"

# ---------------------------------------------------------------------------
# 4. Run PyInstaller (--onedir)
#
# --onedir, not --onefile: a onefile binary unpacks its whole Python runtime
#   into a fresh temp directory on EVERY launch, and macOS security-scans
#   every newly seen dylib there before it may load. Measured on the packaged
#   sidecar: ~6 s from spawn to /health with --onefile on every launch, versus
#   ~0.3 s with --onedir (the scan happens once, on the first launch after
#   install, and is cached for the files inside the .app from then on).
#   Tauri's externalBin only bundles single files, so the onedir tree ships
#   through tauri.conf.json "resources" and lib.rs spawns it from there.
#
# --paths: adds project root to PyInstaller's module search path so that the
#   backend package is found during static analysis.
#
# --collect-submodules backend: explicitly collects all submodules under
#   backend/ (main, database, logic, etc.) even if not directly imported by
#   static analysis from server.py.
#
# --specpath build-sidecar-tmp: keeps the generated .spec inside the work dir
#   rather than the repo root.
# ---------------------------------------------------------------------------

echo "Building sidecar with PyInstaller (--onedir)..."
pyinstaller \
  --onedir \
  --name taskos-server \
  --distpath "$DIST_DIR" \
  --workpath "$WORK_DIR" \
  --specpath "$WORK_DIR" \
  --paths "$PROJECT_ROOT" \
  --collect-submodules backend \
  --exclude-module PyQt5 \
  --exclude-module PyQt6 \
  --exclude-module PySide2 \
  --exclude-module PySide6 \
  --exclude-module tkinter \
  --exclude-module IPython \
  --exclude-module jedi \
  --exclude-module nbformat \
  --exclude-module pytest \
  --noconfirm \
  --add-data "$PROJECT_ROOT/PRIVACY.md:." \
  --add-data "$PROJECT_ROOT/ACCESSIBILITY.md:." \
  --add-data "$PROJECT_ROOT/TERMS.md:." \
  --hidden-import uvicorn.logging \
  --hidden-import uvicorn.loops \
  --hidden-import uvicorn.loops.auto \
  --hidden-import uvicorn.protocols.http \
  --hidden-import uvicorn.protocols.http.auto \
  --hidden-import uvicorn.protocols.http.h11_impl \
  --hidden-import uvicorn.lifespan.off \
  --hidden-import uvicorn.lifespan.on \
  --hidden-import fastapi \
  --hidden-import starlette.routing \
  --hidden-import starlette.middleware.cors \
  backend/server.py

# ---------------------------------------------------------------------------
# 5. Stage the onedir tree where tauri.conf.json "resources" picks it up
# ---------------------------------------------------------------------------

SRC_DIR="$DIST_DIR/taskos-server"

if [ ! -x "$SRC_DIR/taskos-server" ]; then
  echo "ERROR: PyInstaller output not found at $SRC_DIR/taskos-server"
  exit 1
fi

mkdir -p "$BINARIES_DIR"
# -L dereferences the few symlinks PyInstaller leaves inside
# _internal/Python.framework. Tauri's resource copier would follow file
# symlinks but silently drop directory symlinks, so stage plain files and
# bundle exactly this tree. (Only _internal/Python is loaded at runtime; the
# duplicates cost ~20 MB on disk.)
cp -RL "$SRC_DIR" "$DEST_DIR"

echo ""
echo "Sidecar built successfully:"
echo "  $DEST_DIR/"
echo ""
echo "Next step: npm --prefix frontend run tauri:build"
