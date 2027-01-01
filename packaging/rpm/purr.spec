Name:           purr
Version:        0.2.2
Release:        1%{?dist}
Summary:        Small, fast workload manager compatible with Slurm commands
License:        MIT
URL:            https://github.com/BeeGass/purr
Source0:        https://github.com/BeeGass/purr/archive/refs/tags/v%{version}.tar.gz#/%{name}-%{version}.tar.gz
# Source0 SHA-256: 654e52f425065d5f11c6249396299c23daf50769d55a003e15765e4719b0a72c # PIN:source-tarball

BuildRequires:  cargo >= 1.96
BuildRequires:  rust >= 1.96
BuildRequires:  systemd-rpm-macros
Requires:       glibc >= 2.28

%description
purr is a single-binary workload manager that implements Slurm commands (sbatch,
srun, salloc, squeue, sinfo, scancel, scontrol, sacct, sacctmgr, sbcast,
scrontab, sdiag, sprio, sreport, sshare, sstat, strigger, sattach, sdebug,
slurmrestd) without requiring MariaDB or munge.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --locked -p purr --bin purr --bin purr-daemon
cargo build --release --locked --manifest-path packaging/pmi/Cargo.toml

%check
./target/release/purr version
./target/release/purr completions bash >/dev/null

%install
install -D -m 0755 target/release/purr %{buildroot}%{_bindir}/purr
install -D -m 0755 target/release/purr-daemon %{buildroot}%{_bindir}/purr-daemon
install -D -m 0755 packaging/pmi/target/release/libpurr_pmi.so %{buildroot}%{_libdir}/purr/libpmi.so
install -D -m 0755 packaging/pmi/target/release/libpurr_pmi.so %{buildroot}%{_libdir}/purr/libpmi2.so
install -D -m 0644 packaging/man/purr.1 %{buildroot}%{_mandir}/man1/purr.1
./target/release/purr completions bash | install -D -m 0644 /dev/stdin %{buildroot}%{_datadir}/bash-completion/completions/purr
./target/release/purr completions zsh  | install -D -m 0644 /dev/stdin %{buildroot}%{_datadir}/zsh/site-functions/_purr
./target/release/purr completions fish | install -D -m 0644 /dev/stdin %{buildroot}%{_datadir}/fish/vendor_completions.d/purr.fish
install -D -m 0644 packaging/systemd/purr.service %{buildroot}%{_unitdir}/purr.service
install -D -m 0644 packaging/systemd/purr-ctld.service %{buildroot}%{_unitdir}/purr-ctld.service
install -D -m 0644 packaging/systemd/purr-node.service %{buildroot}%{_unitdir}/purr-node.service
install -D -m 0644 packaging/systemd/purr-login.service %{buildroot}%{_unitdir}/purr-login.service
install -D -m 0644 packaging/systemd/purr-user.service %{buildroot}%{_userunitdir}/purr.service

%post
%systemd_post purr.service purr-ctld.service purr-node.service purr-login.service

%preun
%systemd_preun purr.service purr-ctld.service purr-node.service purr-login.service

%postun
%systemd_postun_with_restart purr.service purr-ctld.service purr-node.service purr-login.service

%files
%license LICENSE
%doc README.md CHANGELOG.md
%{_bindir}/purr
%{_bindir}/purr-daemon
%{_libdir}/purr/libpmi.so
%{_libdir}/purr/libpmi2.so
%{_mandir}/man1/purr.1*
%{_datadir}/bash-completion/completions/purr
%{_datadir}/zsh/site-functions/_purr
%{_datadir}/fish/vendor_completions.d/purr.fish
%{_unitdir}/purr.service
%{_unitdir}/purr-ctld.service
%{_unitdir}/purr-node.service
%{_unitdir}/purr-login.service
%{_userunitdir}/purr.service

%changelog
* Fri Jan 01 2027 BeeGass <BeeGass@users.noreply.github.com> - 0.2.2-1
- Parallelize file broadcasts and improve launch times
- Correct guest timeout reporting and require complete quorum replication scans

* Thu Dec 31 2026 BeeGass <BeeGass@users.noreply.github.com> - 0.2.1-1
- Add offline Slurm history import and update migration documentation

* Wed Dec 30 2026 BeeGass <BeeGass@users.noreply.github.com> - 0.2.0-1
- Release purr 0.2.0 with HA failover, HetJobs, TLS 1.3/mTLS REST, libpmi shims, and completions
