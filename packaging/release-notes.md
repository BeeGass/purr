
## Install

| Operating System / Ecosystem | Recommended Pinned Installation |
|---|---|
| **Debian, Ubuntu** (`amd64`, `arm64`, `ppc64el`, `riscv64`) | `sudo apt install ./purr_VERSION_amd64.deb` |
| **Fedora, RHEL, Rocky, Alma** (`x86_64`, `aarch64`, `ppc64le`, `riscv64`) | `sudo dnf install ./purr-VERSION-1.x86_64.rpm` (RPM spec: `packaging/rpm/purr.spec`) |
| **openSUSE** | `sudo zypper install --allow-unsigned-rpm ./purr-VERSION-1.x86_64.rpm` |
| **Arch Linux** (`x86_64`, `aarch64`) | `sudo pacman -U purr-VERSION-1-x86_64.pkg.tar.zst` (AUR: `packaging/arch/PKGBUILD` & `PKGBUILD.bin`) |
| **Alpine Linux** (`x86_64`, `aarch64`, static `musl`) | `sudo apk add --allow-untrusted ./purr_VERSION_x86_64.apk` (`packaging/alpine/APKBUILD`) |
| **Nix / NixOS** (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, `x86_64-darwin`) | `nix profile install "github:BeeGass/purr?dir=packaging/nix"` |
| **Any Linux** (`glibc >= 2.28` or static `musl`) | `purr-VERSION-linux-x86_64.tar.gz`, `purr-VERSION-linux-x86_64-musl.tar.gz`, or [`install.sh`](https://github.com/BeeGass/purr/blob/vVERSION/install.sh) |
| **Slurm transition** | Download [install-transition.sh](https://github.com/BeeGass/purr/releases/download/vVERSION/install-transition.sh), verify its checksum and preview with `sh install-transition.sh --version VERSION --dry-run`. Read the [transfer and rollback guide](https://github.com/BeeGass/purr/blob/vVERSION/docs/migration-from-slurm.md) before switching. |
| **Run alongside Slurm** | Download [install-coexist.sh](https://github.com/BeeGass/purr/releases/download/vVERSION/install-coexist.sh), verify its checksum and preview with `sh install-coexist.sh --version VERSION --user --dry-run`. |
| **macOS** (Universal2, Apple Silicon `arm64`, Intel `x86_64`) | `brew tap beegass/purr https://github.com/BeeGass/purr && brew install beegass/purr/purr-bin` (prebuilt) or `brew install beegass/purr/purr` (source), or `purr-VERSION-macos.tar.gz` |
| **Windows** (WSL 2 launcher, `x86_64` and `arm64`) | `scoop install https://raw.githubusercontent.com/BeeGass/purr/main/packaging/scoop/purr.json`, `winget install --manifest packaging/winget`, or `purr-VERSION-windows-x86_64.zip` + `install.ps1` |
| **Python 3 REST SDK** (zero external dependencies) | `pip install ./purr_client-VERSION-py3-none-any.whl` |
| **Containers & Multi-Node Compose** (`linux/amd64`, `linux/arm64`) | `docker run -it --rm ghcr.io/beegass/purr:VERSION`, or `docker compose -f packaging/container/compose.yaml up -d` |

Debian, RPM and Arch packages bundle `purr`, slim `purr-daemon`, `/usr/lib/purr/libpmi{,2}.so`, shell completions
(`bash`, `zsh`, `fish`), `purr(1)`, and `systemd` units (`purr`, `purr-ctld`, `purr-node`, `purr-login`).
After installing, run `purr doctor` to verify readiness or `purr init` to scaffold `slurm.conf` / `purr.conf`.
`SHA256SUMS` lists all checksums, and `gh attestation verify FILE --repo BeeGass/purr` verifies
cryptographic build provenance. See [Installation](https://github.com/BeeGass/purr/blob/vVERSION/docs/installation.md).
