#!/usr/bin/env bash
# Everything bench/run.py needs, on a fresh Ubuntu 24.04 machine (x86-64), as root:
#
#     bash bench/setup.sh
#
# sysbench 1.0.20 from Ubuntu, PostgreSQL 19 from postgresql.org, MySQL 26.10
# from mysql.com, and BeengaDB built from this folder. For others:
# PG_VERSION=17 MYSQL_VERSION=9.5.0 bash bench/setup.sh. Use a machine kept for
# this: it installs system packages.
set -euo pipefail
cd "$(dirname "$0")/.."
PG_VERSION="${PG_VERSION:-19}"
MYSQL_VERSION="${MYSQL_VERSION:-26.10.0}"
export DEBIAN_FRONTEND=noninteractive
APT="apt-get -o DPkg::Lock::Timeout=300 -q -y"
# A fresh machine updates itself first. apt waits for some of its locks, not for
# the one on the lists, so that is tried again for up to five minutes.
for i in $(seq 60); do
  $APT update && break
  [ "$i" -lt 60 ] || { echo "apt is still in use by another program" >&2; exit 1; }
  sleep 5
done
$APT install --no-install-recommends build-essential cmake clang curl ca-certificates postgresql-common libaio1t64 libnuma1 libncurses6 xz-utils openssl python3 git sysbench
# No PostgreSQL server of the system's own: run.py starts one when it needs it.
mkdir -p /etc/postgresql-common
echo "create_main_cluster = false" >> /etc/postgresql-common/createcluster.conf
/usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y
$APT install --no-install-recommends "postgresql-$PG_VERSION" &
PG=$!
if [ ! -x /opt/mysql/bin/mysqld ]; then
  curl -sfL "https://cdn.mysql.com/archives/mysql-${MYSQL_VERSION%.*}/mysql-$MYSQL_VERSION-linux-glibc2.28-x86_64-minimal.tar.xz" -o /opt/mysql.tar.xz
  mkdir -p /opt/mysql
  tar xf /opt/mysql.tar.xz -C /opt/mysql --strip-components 1
  ln -sf /usr/lib/x86_64-linux-gnu/libaio.so.1t64 /usr/lib/x86_64-linux-gnu/libaio.so.1
fi
wait $PG
command -v cargo >/dev/null || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
export PATH="$HOME/.cargo/bin:$PATH"
(cd engine && cargo build --profile ship --features server --locked --bin beengad)
sysbench --version
"/usr/lib/postgresql/$PG_VERSION/bin/postgres" --version
/opt/mysql/bin/mysqld --version
echo "Ready: python3 bench/run.py /srv/bench-1"
