#!/bin/sh
# Starts the cluster, and then what the container was called with, as an ordinary user.
purr daemon >/var/log/purr.log 2>&1 &
for _ in 1 2 3 4 5 6 7 8 9 10; do
    sinfo -h -o %T 2>/dev/null | grep -q idle && break
    sleep 0.2
done
if [ -t 1 ]; then
    echo "A cluster of one machine. Try: srun hostname; sbatch --wrap 'sleep 20'; squeue; purr why 2"
fi
exec setpriv --reuid=alice --regid=alice --init-groups env HOME=/home/alice USER=alice "$@"
