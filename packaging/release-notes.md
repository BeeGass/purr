
## Install

| System | Package / Archive |
|---|---|
| Debian, Ubuntu (`amd64`, `arm64`, `ppc64el`, `riscv64`) | `sudo apt install ./purr_VERSION_amd64.deb` |
| Fedora, RHEL, Rocky, Alma (`x86_64`, `aarch64`, `ppc64le`, `riscv64`) | `sudo dnf install ./purr-VERSION-1.x86_64.rpm` |
| openSUSE | `sudo zypper install --allow-unsigned-rpm ./purr-VERSION-1.x86_64.rpm` |
| Arch Linux (`x86_64`, `aarch64`) | `sudo pacman -U purr-VERSION-1-x86_64.pkg.tar.zst` |
| Alpine Linux (`x86_64`, `aarch64`, static `musl`) | `sudo apk add --allow-untrusted ./purr_VERSION_x86_64.apk` |
| Any Linux (`glibc` or static `musl`, `x86_64`/`aarch64`/`ppc64le`/`riscv64`) | `purr-VERSION-linux-x86_64.tar.gz`, `purr-VERSION-linux-x86_64-musl.tar.gz`, or [`install.sh`](https://github.com/BeeGass/purr/blob/vVERSION/install.sh) |
| macOS client (Universal2, Apple Silicon `arm64`, Intel `x86_64`) | `brew install beegass/purr/purr`, or `purr-VERSION-macos.tar.gz` |
| Windows (WSL 2 launcher, `x86_64` and `arm64`) | `purr-VERSION-windows-x86_64.zip` (`purr-VERSION-windows.zip`) or `purr-VERSION-windows-arm64.zip`, and run `install.ps1` |
| Python 3 REST client SDK (zero dependencies) | `pip install ./purr_client-VERSION-py3-none-any.whl` |
| Container (`linux/amd64`, `linux/arm64`) | `docker run -it --rm ghcr.io/beegass/purr:VERSION` |

Linux packages include `purr`, the slim `purr-daemon` binary, `/usr/lib/purr/libpmi{,2}.so`, shell
completions (`bash`, `zsh`, `fish`), `purr(1)`, and `systemd` units (`purr`, `purr-ctld`, `purr-node`,
`purr-login`). `SHA256SUMS` lists all checksums, and
`gh attestation verify FILE --repo BeeGass/purr` verifies cryptographic build provenance.
[Installation](https://github.com/BeeGass/purr/blob/vVERSION/docs/installation.md) goes on from there.
