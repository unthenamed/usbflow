#!/usr/bin/env bash
# usbflow installer
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash -s -- --with-usbguard
#
# The script installs dependencies, verifies the USB/IP kernel modules, builds
# usbflow, installs /usr/local/bin/usbflow and the systemd unit, and starts the
# service when /etc/usbflow/peer.toml already exists.
set -euo pipefail

REPO_URL="${USBFLOW_REPO_URL:-https://github.com/unthenamed/usbflow.git}"
REF="${USBFLOW_REF:-main}"
SRC_DIR=""
SKIP_TESTS=0
NO_START=0
WITH_USBGUARD=0
TMP_DIR=""
APT_UPDATED=0
USBGUARD_RULES_CREATED=0

say() { printf '==> %s\n' "$*"; }
warn() { printf 'PERINGATAN: %s\n' "$*" >&2; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Installer usbflow.

Pemakaian:
  curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash
  curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash -s -- [opsi]

Opsi:
  --with-usbguard   Pasang USBGuard dan siapkan aturan ADB bila rules.conf belum ada.
  --skip-tests      Lewati `cargo test` (lebih cepat).
  --no-start        Jangan enable/start/restart service systemd.
  --ref <ref>       Branch/tag/commit repo yang di-build (default: main).
  --repo <url>      URL git repo (default: GitHub unthenamed/usbflow).
  --src <dir>       Build dari checkout lokal yang sudah ada (tidak clone).
  -h, --help        Tampilkan bantuan ini.

Config /etc/usbflow/peer.toml dan token yang sudah ada tidak pernah ditimpa.
Script memakai `sudo` bila dijalankan sebagai user biasa.
EOF
}

cleanup() {
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT

while [[ $# -gt 0 ]]; do
    case "$1" in
        --with-usbguard) WITH_USBGUARD=1 ;;
        --skip-tests) SKIP_TESTS=1 ;;
        --no-start) NO_START=1 ;;
        --ref)
            [[ $# -ge 2 ]] || die "--ref memerlukan argumen"
            REF="$2"
            shift
            ;;
        --ref=*) REF="${1#*=}" ;;
        --repo)
            [[ $# -ge 2 ]] || die "--repo memerlukan argumen"
            REPO_URL="$2"
            shift
            ;;
        --repo=*) REPO_URL="${1#*=}" ;;
        --src)
            [[ $# -ge 2 ]] || die "--src memerlukan argumen"
            SRC_DIR="$2"
            shift
            ;;
        --src=*) SRC_DIR="${1#*=}" ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "Opsi tidak dikenal: $1 (lihat --help)"
            ;;
    esac
    shift
done

if [[ -z "$REF" ]]; then
    die "--ref tidak boleh kosong"
fi
if [[ -z "$REPO_URL" && -z "$SRC_DIR" ]]; then
    die "--repo tidak boleh kosong"
fi

if (( EUID == 0 )); then
    SUDO=()
else
    command -v sudo >/dev/null 2>&1 || die "sudo diperlukan untuk memasang paket dan file sistem"
    SUDO=(sudo)
fi

run_root() {
    "${SUDO[@]}" "$@"
}

if command -v apt-get >/dev/null 2>&1; then
    PM=apt
elif command -v dnf >/dev/null 2>&1; then
    PM=dnf
elif command -v pacman >/dev/null 2>&1; then
    PM=pacman
else
    PM=unknown
fi

apt_update_once() {
    if [[ "$PM" != "apt" || "$APT_UPDATED" -eq 1 ]]; then
        return 0
    fi
    run_root env DEBIAN_FRONTEND=noninteractive apt-get update -qq
    APT_UPDATED=1
}

install_packages() {
    case "$PM" in
        apt)
            apt_update_once
            run_root env DEBIAN_FRONTEND=noninteractive \
                apt-get install -y --no-install-recommends "$@"
            ;;
        dnf)
            run_root dnf install -y "$@"
            ;;
        pacman)
            run_root pacman -S --needed --noconfirm "$@"
            ;;
        *)
            die "Package manager tidak dikenali; pasang manual: $*"
            ;;
    esac
}

ensure_base_tools() {
    local missing=0
    for tool in git curl make cc modinfo modprobe; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            missing=1
        fi
    done
    if [[ "$missing" -eq 0 ]]; then
        return 0
    fi

    say "Memasang alat build dasar..."
    case "$PM" in
        apt) install_packages git curl make build-essential ca-certificates kmod ;;
        dnf) install_packages git curl make gcc kmod ;;
        pacman) install_packages git curl make base-devel kmod ;;
        *) die "Alat build tidak lengkap dan package manager tidak dikenali (butuh: git curl make cc modinfo modprobe)" ;;
    esac

    for tool in git curl make cc modinfo modprobe; do
        command -v "$tool" >/dev/null 2>&1 || die "Alat wajib '$tool' masih tidak ditemukan setelah instalasi paket"
    done
}

have_usbip_modules() {
    command -v modinfo >/dev/null 2>&1 &&
        modinfo usbip-host >/dev/null 2>&1 &&
        modinfo vhci-hcd >/dev/null 2>&1
}

ensure_usbip_modules() {
    if ! have_usbip_modules; then
        say "Modul kernel USB/IP belum tersedia; mencoba memasang paket modul kernel..."
        local kver
        kver="$(uname -r)"
        case "$PM" in
            apt)
                install_packages "linux-modules-extra-${kver}" || true
                ;;
            dnf)
                install_packages "kernel-modules-extra-${kver}" ||
                    install_packages kernel-modules-extra || true
                ;;
            *)
                warn "Package manager tidak mendukung pemasangan paket modul otomatis"
                ;;
        esac
    fi

    if ! have_usbip_modules; then
        die "Modul kernel usbip-host/vhci-hcd tidak ditemukan. Pasang paket modul kernel untuk kernel $(uname -r) (lihat bagian prasyarat README), lalu jalankan ulang installer."
    fi

    say "Memuat modul kernel usbip-host dan vhci-hcd..."
    run_root modprobe usbip-host vhci-hcd || die "modprobe usbip-host vhci-hcd gagal (cek kernel/secure boot)"
}

version_ge() {
    local have="$1" want="$2" lowest
    lowest="$(printf '%s\n%s\n' "$want" "$have" | sort -V | head -n1)"
    [[ "$lowest" == "$want" ]]
}

rust_ok() {
    command -v rustc >/dev/null 2>&1 || return 1
    command -v cargo >/dev/null 2>&1 || return 1
    local ver
    ver="$(rustc --version | awk '{print $2}')"
    version_ge "$ver" "1.75"
}

ensure_rust() {
    if rust_ok; then
        say "Rust $(rustc --version) terdeteksi."
        return 0
    fi

    say "Memasang Rust 1.75+ lewat rustup..."
    command -v curl >/dev/null 2>&1 || die "curl diperlukan untuk memasang rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
        sh -s -- -y --profile minimal --no-modify-path
    export PATH="${HOME}/.cargo/bin:${PATH}"
    hash -r

    rust_ok || die "Rust 1.75+ tidak tersedia setelah instalasi rustup (PATH=$PATH)"
    say "Rust $(rustc --version) terpasang."
}

prepare_source() {
    if [[ -n "$SRC_DIR" ]]; then
        [[ -f "$SRC_DIR/Cargo.toml" ]] || die "Checkout lokal tidak valid (Cargo.toml tidak ada): $SRC_DIR"
        SRC_DIR="$(cd "$SRC_DIR" && pwd)"
        say "Memakai checkout lokal: $SRC_DIR"
        return 0
    fi

    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/usbflow-install.XXXXXX")"
    local repo_dir="${TMP_DIR}/repo"
    say "Mengambil sumber usbflow ($REF)..."
    if ! git clone --quiet --depth 1 --branch "$REF" "$REPO_URL" "$repo_dir" 2>/dev/null; then
        rm -rf "$repo_dir"
        git clone --quiet "$REPO_URL" "$repo_dir" ||
            die "Gagal clone repo $REPO_URL"
        git -C "$repo_dir" checkout --quiet "$REF" ||
            die "Gagal checkout ref $REF"
    fi
    SRC_DIR="$repo_dir"
}

build_and_install() {
    say "Build release usbflow..."
    (
        cd "$SRC_DIR"
        cargo build --release --locked
    )

    if (( ! SKIP_TESTS )); then
        say "Menjalankan test..."
        (
            cd "$SRC_DIR"
            cargo test --workspace --locked
        )
    fi

    say "Memasang /usr/local/bin/usbflow dan unit systemd..."
    run_root install -d -m 0755 /usr/local/bin
    run_root install -m 0755 "$SRC_DIR/target/release/usbflow" /usr/local/bin/usbflow
    run_root install -d -m 0755 /etc/systemd/system
    run_root install -m 0644 "$SRC_DIR/deploy/usbflow-peer.service" /etc/systemd/system/usbflow-peer.service
    if [[ ! -d /etc/usbflow ]]; then
        run_root install -d -m 0750 /etc/usbflow
    fi
}

setup_usbguard() {
    if ! command -v usbguard >/dev/null 2>&1; then
        say "Memasang USBGuard..."
        install_packages usbguard || die "Gagal memasang paket usbguard"
    fi

    local rules=/etc/usbguard/rules.conf
    if [[ ! -e "$rules" ]]; then
        run_root install -d -m 0750 /etc/usbguard
        printf 'block with-interface one-of { ff:42:01 }\nallow\n' |
            run_root tee "$rules" >/dev/null
        run_root chmod 0600 "$rules"
        USBGUARD_RULES_CREATED=1
        say "Aturan USBGuard ADB dibuat di $rules (mode 0600)."
    elif run_root grep -q 'ff:42:01' "$rules"; then
        say "Aturan USBGuard ADB sudah ada di $rules; tidak diubah."
    else
        warn "$rules sudah ada tanpa aturan block ff:42:01; tidak diubah. Tambahkan 'block with-interface one-of { ff:42:01 }' sebelum aturan 'allow' (lihat README bagian Android ADB)."
    fi

    if have_systemd; then
        if (( NO_START )); then
            say "Melewati start USBGuard karena --no-start."
            return 0
        fi
        run_root systemctl enable usbguard >/dev/null 2>&1 || warn "Gagal enable usbguard"
        if run_root systemctl is-active --quiet usbguard; then
            if (( USBGUARD_RULES_CREATED )); then
                run_root systemctl restart usbguard || warn "Gagal restart usbguard"
            fi
        else
            run_root systemctl start usbguard || warn "Gagal start usbguard"
        fi
    else
        warn "systemd tidak berjalan; USBGuard tidak di-start otomatis."
    fi
}

have_systemd() {
    command -v systemctl >/dev/null 2>&1 && [[ -d /run/systemd/system ]]
}

start_usbflow() {
    if (( NO_START )); then
        say "Melewati start/restart usbflow-peer karena --no-start."
        return 0
    fi

    if [[ ! -f /etc/usbflow/peer.toml ]]; then
        say "Config /etc/usbflow/peer.toml belum ada; service belum dijalankan."
        return 0
    fi

    if ! have_systemd; then
        warn "systemd tidak berjalan; daemon tidak di-start otomatis. Jalankan manual: sudo usbflow --config /etc/usbflow/peer.toml"
        return 0
    fi

    run_root systemctl enable usbflow-peer >/dev/null 2>&1 || warn "Gagal enable usbflow-peer"
    if run_root systemctl is-active --quiet usbflow-peer; then
        say "Me-restart usbflow-peer untuk memakai binary baru..."
        if ! run_root systemctl restart usbflow-peer; then
            warn "usbflow-peer gagal restart. Cek: systemctl status usbflow-peer && journalctl -u usbflow-peer -n 50"
        fi
    else
        say "Menjalankan usbflow-peer..."
        if ! run_root systemctl start usbflow-peer; then
            warn "usbflow-peer gagal start. Cek: systemctl status usbflow-peer && journalctl -u usbflow-peer -n 50"
        fi
    fi
}

say "Mendeteksi lingkungan..."
if [[ "$(uname -s)" != "Linux" ]]; then
    die "usbflow hanya mendukung Linux"
fi

ensure_base_tools
ensure_usbip_modules
ensure_rust
prepare_source
build_and_install

if have_systemd; then
    say "Memuat ulang unit systemd..."
    run_root systemctl daemon-reload || die "systemctl daemon-reload gagal"
fi

if (( WITH_USBGUARD )); then
    setup_usbguard
fi

if have_systemd; then
    start_usbflow
else
    warn "systemd tidak berjalan; unit dipasang tetapi daemon tidak di-start otomatis."
fi

printf '\n'
say "Instalasi selesai."
printf '%s\n' "  Binary : /usr/local/bin/usbflow"
printf '%s\n' "  Unit   : /etc/systemd/system/usbflow-peer.service"
if [[ ! -f /etc/usbflow/peer.toml ]]; then
    printf '%s\n' "  Config : belum ada"
    printf '%s\n' ""
    printf '%s\n' "Langkah berikutnya:"
    printf '%s\n' "  sudo usbflow tui   # isi layar Pengaturan (3), lalu tekan s untuk menyimpan"
else
    printf '%s\n' "  Config : /etc/usbflow/peer.toml (tidak diubah)"
fi
printf '%s\n' "  Cek    : sudo usbflow check"
printf '%s\n' "  Status : systemctl status usbflow-peer"
