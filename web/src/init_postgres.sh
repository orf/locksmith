#!/bin/sh
set -eu

PG_BIN="{{PG_BIN}}"
export PATH="${PG_BIN}:/bin:/usr/bin:/sbin:/usr/sbin"
export LANG=C
export LC_ALL=C

ip link set lo up 2>/dev/null || ifconfig lo 127.0.0.1 up 2>/dev/null || true

mkdir -p /etc /tmp /var/run/postgresql /tmp/pgdata /dev/shm
grep -q '^root:' /etc/passwd 2>/dev/null || echo 'root:x:0:0:root:/root:/bin/sh' >> /etc/passwd
grep -q '^postgres:' /etc/passwd 2>/dev/null || echo 'postgres:x:70:70:postgres:/tmp:/bin/sh' >> /etc/passwd
grep -q '^postgres:' /etc/group 2>/dev/null || echo 'postgres:x:70:' >> /etc/group
grep -q '^127.0.0.1' /etc/hosts 2>/dev/null || echo '127.0.0.1 localhost' >> /etc/hosts
chown -R 70:70 /tmp/pgdata /var/run/postgresql
chmod 1777 /tmp /dev/shm

if [ -f /mnt/pgcache/pgdata.tar ]; then
    rm -rf /tmp/pgdata
    tar -xf /mnt/pgcache/pgdata.tar -C /tmp
    chown -R 70:70 /tmp/pgdata
    chmod 700 /tmp/pgdata
    echo "PGDATA_RESTORED=1"
else
    su postgres -s /bin/sh -c "${PG_BIN}/initdb -D /tmp/pgdata -U postgres --auth=trust --no-sync --locale=C --encoding=UTF8"

    cat >> /tmp/pgdata/postgresql.conf << 'EOF'
listen_addresses = '127.0.0.1'
port = 5432
unix_socket_directories = '/var/run/postgresql'
fsync = off
synchronous_commit = off
full_page_writes = off
max_connections = 32
shared_buffers = 32MB
dynamic_shared_memory_type = mmap
EOF

    tar -cf /mnt/pgcache/pgdata.tar -C /tmp pgdata
    echo "PGDATA_RESTORED=0"
fi
