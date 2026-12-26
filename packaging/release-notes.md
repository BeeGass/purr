
## Install

| | |
|---|---|
| Debian, Ubuntu | `sudo apt install ./purr_VERSION_amd64.deb` |
| Fedora, RHEL | `sudo dnf install ./purr-VERSION-1.x86_64.rpm` |
| openSUSE | `sudo zypper install --allow-unsigned-rpm ./purr-VERSION-1.x86_64.rpm` |
| Arch | `sudo pacman -U purr-VERSION-1-x86_64.pkg.tar.zst` |
| Any other Linux | `purr-VERSION-linux-x86_64.tar.gz`, or [`install.sh`](https://github.com/BeeGass/purr/blob/vVERSION/install.sh) |
| macOS (client) | `purr-VERSION-macos.tar.gz`, for Apple and Intel processors |
| Windows (through WSL 2) | `purr-VERSION-windows.zip`, and run `install.ps1` |
| Just to try it, anywhere | `docker run -it --rm ghcr.io/beegass/purr:VERSION` |

There are `arm64` and `aarch64` files for ARM. `SHA256SUMS` lists the checksums, and
`gh attestation verify FILE --repo BeeGass/purr` proves that a file was built from this repository.
[Installation](https://github.com/BeeGass/purr/blob/vVERSION/docs/installation.md) goes on from there.
