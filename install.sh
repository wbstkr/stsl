#!/usr/bin/env bash
set -euo pipefail

PREFIX="/usr/local"
SKIP_DEPS=0
USE_USER_PREFIX=0
ENABLE_SETUID=1
EXPLICIT_SETUID=0

usage() {
    cat <<'EOF'
Usage: ./install.sh [OPTIONS]

Installs runtime/build dependencies (kitty, cage, PAM), builds stsl in release
mode, installs `stsl` into `<prefix>/bin`, and installs `stsl-interface` into
`<prefix>/lib/stsl`.

System installs enable root setuid (chmod 4755) on `stsl` by default so
locked-VT locking works immediately without sudo prompts.

Options:
  --user           Install into ~/.local/bin (implies --no-setuid)
  --prefix <DIR>   Install into <DIR>/bin (default: /usr/local)
  --skip-deps      Skip installing system packages via the package manager
  --setuid         Enable root setuid (chmod 4755) on `stsl` (default for system installs)
  --no-setuid      Skip setting root setuid (use `sudo -n stsl` or `--no-cage`)
  -h, --help       Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --user)
            USE_USER_PREFIX=1
            PREFIX="${HOME}/.local"
            if [[ "$EXPLICIT_SETUID" -eq 0 ]]; then
                ENABLE_SETUID=0
            fi
            shift
            ;;
        --prefix)
            if [[ $# -lt 2 ]]; then
                echo "Error: --prefix requires a directory argument" >&2
                exit 1
            fi
            PREFIX="$2"
            shift 2
            ;;
        --skip-deps)
            SKIP_DEPS=1
            shift
            ;;
        --setuid)
            ENABLE_SETUID=1
            EXPLICIT_SETUID=1
            shift
            ;;
        --no-setuid)
            ENABLE_SETUID=0
            EXPLICIT_SETUID=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

install_deps() {
    if command -v pacman >/dev/null 2>&1; then
        echo "Installing dependencies with pacman..."
        sudo pacman -S --needed kitty cage pam
    elif command -v apt-get >/dev/null 2>&1; then
        echo "Installing dependencies with apt-get..."
        sudo apt-get update
        sudo apt-get install -y kitty cage libpam0g-dev
    elif command -v dnf >/dev/null 2>&1; then
        echo "Installing dependencies with dnf..."
        sudo dnf install -y kitty cage pam-devel
    elif command -v zypper >/dev/null 2>&1; then
        echo "Installing dependencies with zypper..."
        sudo zypper install -y kitty cage pam-devel
    else
        echo "Warning: unsupported package manager. Ensure kitty, cage, and PAM dev headers are installed." >&2
    fi
}

if [[ "$SKIP_DEPS" -eq 0 ]]; then
    install_deps
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: cargo not found. Install Rust via https://rustup.rs or your package manager." >&2
    exit 1
fi

echo "Building stsl (release)..."
cargo build --release

BIN_DIR="${PREFIX}/bin"
LIB_DIR="${PREFIX}/lib/stsl"
if [[ "$USE_USER_PREFIX" -eq 1 || ( -d "$BIN_DIR" && -w "$BIN_DIR" && ( ! -e "$LIB_DIR" || -w "$LIB_DIR" ) ) ]]; then
    install -Dm755 target/release/stsl "${BIN_DIR}/stsl"
    install -Dm755 target/release/stsl-interface "${LIB_DIR}/stsl-interface"
    rm -f "${BIN_DIR}/stsl-interface"
else
    sudo install -Dm755 target/release/stsl "${BIN_DIR}/stsl"
    sudo install -Dm755 target/release/stsl-interface "${LIB_DIR}/stsl-interface"
    sudo rm -f "${BIN_DIR}/stsl-interface"
fi

if [[ "$ENABLE_SETUID" -eq 1 ]]; then
    echo "Setting root setuid bit on ${BIN_DIR}/stsl..."
    sudo chown root:root "${BIN_DIR}/stsl"
    sudo chmod 4755 "${BIN_DIR}/stsl"
fi

echo "Installed stsl to ${BIN_DIR}/stsl and stsl-interface to ${LIB_DIR}/stsl-interface."
if [[ ":${PATH}:" != *":${BIN_DIR}:"* ]]; then
    echo "Note: ${BIN_DIR} is not currently on your \$PATH."
fi

if [[ "$ENABLE_SETUID" -eq 0 ]]; then
    cat <<EOF

To enable true VT-locked screen locking (no sudo prompt, works with hypridle):
  sudo chown root:root ${BIN_DIR}/stsl && sudo chmod 4755 ${BIN_DIR}/stsl

(Or re-run this script without --no-setuid/--user, or configure a NOPASSWD sudoers rule for \`sudo -n stsl\`.)
EOF
fi
