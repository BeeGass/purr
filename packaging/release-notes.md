{{changes}}

## Download purr {{version}}

[All assets]({{release}}) · [SHA256SUMS]({{download}}/SHA256SUMS) · [Installation]({{source}}/docs/installation.md) · [Release checks]({{run}})

The links below point to this exact version. For a different CPU architecture,
choose the matching file from the release assets. Package manager recipes are
updated separately after publication.

| Platform | Download | Architectures |
|---|---|---|
| Debian and Ubuntu | [DEB]({{download}}/purr_{{version}}_amd64.deb) | amd64, arm64, ppc64el, riscv64 |
| Fedora, RHEL, Rocky, Alma and openSUSE | [RPM]({{download}}/purr-{{version}}-1.x86_64.rpm) | x86_64, aarch64, ppc64le, riscv64 |
| Arch Linux | [Package]({{download}}/purr-{{version}}-1-x86_64.pkg.tar.zst) | x86_64, aarch64 |
| Alpine Linux | [APK]({{download}}/purr_{{version}}_x86_64.apk) | x86_64, aarch64 |
| Other Linux | [glibc]({{download}}/purr-{{version}}-linux-x86_64.tar.gz) · [static musl]({{download}}/purr-{{version}}-linux-x86_64-musl.tar.gz) | x86_64 and aarch64, plus ppc64le and riscv64 for glibc |
| macOS client | [Universal2]({{download}}/purr-{{version}}-macos.tar.gz) · [Apple Silicon]({{download}}/purr-{{version}}-macos-arm64.tar.gz) · [Intel]({{download}}/purr-{{version}}-macos-x86_64.tar.gz) | arm64, x86_64 |
| Windows with WSL 2 | [x64 launcher]({{download}}/purr-{{version}}-windows-x86_64.zip) · [Arm launcher]({{download}}/purr-{{version}}-windows-arm64.zip) | x86_64, arm64 |
| Python REST client | [Wheel]({{download}}/purr_client-{{version}}-py3-none-any.whl) · [Source]({{download}}/purr_client-{{version}}.tar.gz) | Python 3, no third-party dependencies |

### Try it in a container

```sh
docker run -it --rm ghcr.io/beegass/purr:{{version}}
```

Inside the container, run `srun hostname` or `purr queue`. The default container
demonstrates scheduling without enforcing host cgroup limits.

### Verify the Linux installers

Use a new directory and download the [standard]({{download}}/install.sh),
[coexistence]({{download}}/install-coexist.sh) and [transition]({{download}}/install-transition.sh)
scripts. The following commands check all three digests and preview the two
Slurm workflows without switching services.

```sh
set -eu
base='{{download}}'
curl -fsSLO "$base/SHA256SUMS"
for file in install.sh install-coexist.sh install-transition.sh; do
  curl -fsSLO "$base/$file"
  awk -v name="$file" '$2 == name { print }' SHA256SUMS | sha256sum --check -
done
sh install-coexist.sh --version {{version}} --user --cpus 8 --mem 16G --gpus 0 --dry-run
sh install-transition.sh --version {{version}} --dry-run
```

For a downloaded package, verify its checksum and build provenance with
`gh attestation verify FILE --repo BeeGass/purr`. After installing, run
`purr version` and `purr doctor`.

[Full changelog]({{source}}/CHANGELOG.md) · [Changes since v{{previous}}]({{compare}}) · [Compatibility]({{source}}/docs/compatibility.md) · [Report a problem](https://github.com/BeeGass/purr/issues/new/choose)
