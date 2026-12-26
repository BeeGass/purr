#!/bin/sh
# Installs a package, or an archive, and runs a few jobs with it. Runs as root in a container of
# some distribution, with the file as its argument; see .github/workflows/release.yml.
set -eu
file=$1
case $file in
    *.deb) dpkg -i "$file" ;;
    # Newer versions of rpm refuse packages without a signature unless they are told.
    *.rpm) rpm -i --nosignature "$file" ;;
    *.pkg.tar.zst) pacman -U --noconfirm "$file" ;;
    *.tar.gz) tar -xzf "$file" -C /tmp && install -m 755 /tmp/purr-*/purr /usr/local/bin/purr ;;
esac
purr version
purr links /usr/local/bin
purr daemon --state-dir /tmp/state >/tmp/daemon.log 2>&1 &
daemon=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    sinfo -h -o %T 2>/dev/null | grep -q idle && break
    sleep 0.5
done
cd /tmp
[ "$(srun sh -c 'echo job $SLURM_JOB_ID')" = "job 1" ]
sbatch --wait -o out --wrap 'echo from a script'
grep -qx 'from a script' out
sacct -a | grep -q COMPLETED
kill "$daemon"
echo "well: $(purr version) on $(. /etc/os-release && echo "$PRETTY_NAME")"
