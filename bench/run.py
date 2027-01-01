#!/usr/bin/env python3
"""sysbench on BeengaDB, PostgreSQL and MySQL, on this machine, one after another.

    python3 bench/run.py <empty folder> [options]

It starts each server itself in the folder given, with new data, and touches no
other. The client is sysbench 1.0.20 as its author published it, with its own
scripts; nothing in it is changed. Python 3.9 or later and nothing else.

  --commits safe|fast   safe (default): a commit is answered once it is on disk.
                        fast: a commit is answered before it is written, on all three:
                        a crash can lose the last moments
  --encrypted           encrypted connections on all three, and BeengaDB's files
                        encrypted too (the other two have no such thing built in
                        that matches: MySQL and PostgreSQL files stay plain)
  --engines a,b,c       beenga,postgres,mysql; old=<path> is another beengad
  --tests a,b           names of sysbench scripts; all ten by default
  --tables 10  --rows 100000  --threads 1,8,64  --seconds 10  --reps 3
  --memory 25           percent of memory for each server's cache of rows
  --disk-ms 0.8         begin a run only once the disk keeps 4 KB within this many
                        milliseconds, waiting up to --disk-wait 1200 seconds. For
                        rented disks, which have slow spells. The same for all three;
                        no run is thrown away
  --client "ssh me@other"  --address 10.0.0.5
                        run sysbench on another machine, which has it installed
                        and reaches this one at that address
  --beengad, --pg-bin, --mysqld, --sysbench    where they are, if not found
  --out results.json

What it does: for each repeat, each server in turn is started, filled, warmed,
measured and stopped, so none shares the machine with another. The order moves
round from one repeat to the next. The figure shown is the middle repeat; every
one is in the results file, with versions, settings and the machine.
"""
import argparse, datetime, hashlib, json, os, platform, re, shutil, signal, socket, statistics, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
READS = ["oltp_point_select", "select_random_points", "select_random_ranges", "oltp_read_only"]
WRITES = ["oltp_read_write", "oltp_write_only", "oltp_update_index", "oltp_update_non_index", "oltp_insert", "oltp_delete"]
MAC = sys.platform == "darwin"


def run(cmd, **kw):
    r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if r.returncode:
        raise SystemExit(f"{' '.join(map(str, cmd))[:300]}\n{(r.stdout + r.stderr)[-2000:]}")
    return r.stdout


def find(name, *more):
    for p in [shutil.which(name), *more]:
        if p and os.path.exists(p):
            return p


def memory_mb():
    return (int(run(["sysctl", "-n", "hw.memsize"])) if MAC else os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")) >> 20


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    """One server: started in a folder of its own, stopped by its own process."""

    def __init__(self, o, name, path):
        self.o, self.name, self.path, self.dir, self.port, self.p = o, name, path, os.path.join(o.folder, re.sub(r"\W", "_", name)), free_port(), None
        self.bind = "0.0.0.0" if o.client else "127.0.0.1"

    def begin(self, cmd, env=None, **who):
        self.cmd = cmd
        self.log = open(self.dir + ".log", "a")
        self.p = subprocess.Popen(cmd, stdout=self.log, stderr=self.log, env=env, start_new_session=True, **who)
        for _ in range(600):
            if self.p.poll() is not None:
                raise SystemExit(f"{self.name} didn't start: see {self.dir}.log")
            try:
                socket.create_connection(("127.0.0.1", self.port), 1).close()
                return
            except OSError:
                time.sleep(0.1)
        raise SystemExit(f"{self.name} didn't answer: see {self.dir}.log")

    def stop(self):
        if self.p and self.p.poll() is None:
            # PostgreSQL's quick and orderly stop is SIGINT; the others' is SIGTERM.
            self.p.send_signal(signal.SIGINT if isinstance(self, Postgres) else signal.SIGTERM)
            try:
                self.p.wait(120)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()
            # One still there would run beside the next engine and slow it down.
            try:
                socket.create_connection(("127.0.0.1", self.port), 1).close()
            except OSError:
                return
            raise SystemExit(f"{self.name} was stopped and still answers on port {self.port}: stop it by hand")

    def clean(self):
        shutil.rmtree(self.dir, ignore_errors=True)


class Beenga(Server):
    def start(self):
        os.makedirs(self.dir)
        o = self.o
        # On a Mac only "drive" reaches the disk itself; on Linux "system" (fdatasync) does.
        self.set = {"SERVER_FLUSH": ("later" if self.name == "beenga" else "never") if o.commits == "fast" else "drive" if MAC else "system", "SERVER_PAGE_CACHE_MB": str(o.cache), "SERVER_BIND": self.bind}
        if o.encrypted:
            self.set |= {"SERVER_TLS_CERT": o.cert, "SERVER_TLS_KEY": o.key, "SERVER_TLS_REQUIRE": "1", "SERVER_KEYS": self.dir + "/keys"}
            run([self.path, "--make-keys", self.dir + "/keys"])
        if o.client:
            self.set["SERVER_INSECURE_NETWORK"] = "1"
        self.begin([self.path, self.dir + "/data", str(self.port), "--insecure"], dict(os.environ, **self.set))

    def version(self):
        if self.name != "beenga":
            return self.path
        # Which program ran, whether or not this folder came with its history.
        git = subprocess.run(["git", "-C", HERE, "describe", "--always", "--dirty"], capture_output=True, text=True) if shutil.which("git") else None
        with open(self.path, "rb") as f:
            made = "sha256 " + hashlib.sha256(f.read()).hexdigest()
        return "beengad " + (f"{git.stdout.strip()}, " if git and git.returncode == 0 else "") + made

    def client(self):
        return ["--db-driver=mysql", f"--mysql-host={self.o.address}", f"--mysql-port={self.port}", "--mysql-user=root", "--mysql-db=beenga"]


class MySQL(Server):
    def start(self):
        o = self.o
        run([self.path, "--no-defaults", "--initialize-insecure", f"--datadir={self.dir}", *self.user()])
        first = self.dir + ".sql"
        with open(first, "w") as f:
            # No password: MySQL asks for encryption before it takes a new one.
            f.write("CREATE DATABASE sbtest; CREATE USER sb@'%' IDENTIFIED BY ''; GRANT ALL ON sbtest.* TO sb@'%';\n")
        self.set = {"innodb_buffer_pool_size": f"{o.cache}M", "innodb_redo_log_capacity": "8G" if o.cache > 2000 else "2G",
                    "innodb_flush_log_at_trx_commit": 0 if o.commits == "fast" else 1, "max_connections": 1000, "max_prepared_stmt_count": 1000000}
        tls = [f"--ssl-cert={o.cert}", f"--ssl-key={o.key}", "--require-secure-transport=ON"] if o.encrypted else ["--tls-version="]
        # No binary log: it is for replicas, and would make MySQL write each commit twice.
        self.begin([self.path, "--no-defaults", f"--datadir={self.dir}", f"--port={self.port}", f"--bind-address={self.bind}", f"--socket={o.short}/my.sock", "--mysqlx=OFF",
                    "--skip-log-bin", f"--init-file={first}", *[f"--{k}={v}" for k, v in self.set.items()], *tls, *self.user()])

    def user(self):
        return ["--user=root"] if os.geteuid() == 0 else []

    def version(self):
        return run([self.path, "--version"]).strip().split("  ")[-1]

    def client(self):
        return ["--db-driver=mysql", f"--mysql-host={self.o.address}", f"--mysql-port={self.port}", "--mysql-user=sb", "--mysql-db=sbtest"]


class Postgres(Server):
    def start(self):
        o = self.o
        me, who = [], {}
        os.makedirs(self.dir, mode=0o700)
        if os.geteuid() == 0:
            # PostgreSQL won't run as root.
            shutil.chown(self.dir, "postgres")
            me = ["runuser", "-u", "postgres", "--"]
            # The server itself, with no program between: the signal to stop must reach it.
            who = {"user": "postgres", "group": "postgres", "extra_groups": [], "cwd": "/"}
        run([*me, self.path + "/initdb", "-D", self.dir, "-U", "sb", "-A", "trust", "-E", "UTF8", "--locale=C"], cwd="/")
        with open(self.dir + "/pg_hba.conf", "w") as f:
            f.write(f"{'hostssl' if o.encrypted else 'host'} all all 0.0.0.0/0 trust\n")
        self.set = {"shared_buffers": f"{o.cache}MB", "effective_cache_size": f"{o.cache * 3}MB", "max_wal_size": "8GB", "checkpoint_timeout": "15min", "random_page_cost": 1.1,
                    "synchronous_commit": "off" if o.commits == "fast" else "on", "max_connections": 1000}
        if MAC and o.commits == "safe":
            self.set["wal_sync_method"] = "fsync_writethrough"
        if o.encrypted:
            for a, b in ((o.cert, "server.crt"), (o.key, "server.key")):
                shutil.copy(a, f"{self.dir}/{b}")
                os.chmod(f"{self.dir}/{b}", 0o600)
                if me:
                    shutil.chown(f"{self.dir}/{b}", "postgres")
        c = [x for k, v in dict(self.set, listen_addresses=self.bind, unix_socket_directories="", ssl="on" if o.encrypted else "off").items() for x in ("-c", f"{k}={v}")]
        self.begin([self.path + "/postgres", "-D", self.dir, "-p", str(self.port), *c], **who)
        self.ready()

    def ready(self):
        # Its port answers a little before it takes connections ("the database system is starting up").
        for _ in range(600):
            if subprocess.run([self.path + "/pg_isready", "-q", "-h", "127.0.0.1", "-p", str(self.port)]).returncode == 0:
                return
            time.sleep(0.1)
        raise SystemExit(f"{self.name} took no connections: see {self.dir}.log")

    def version(self):
        return run([self.path + "/postgres", "--version"]).strip()

    def client(self):
        return ["--db-driver=pgsql", f"--pgsql-host={self.o.address}", f"--pgsql-port={self.port}", "--pgsql-user=sb", "--pgsql-db=postgres"]


def sysbench(o, s, test, threads, what, seconds=0):
    cmd = [o.sysbench, o.scripts + test + ".lua" if o.scripts else test, *s.client(), f"--tables={o.tables}", f"--table-size={o.rows}", f"--threads={threads}", f"--time={seconds}", "--report-interval=0", "--percentile=99", what]
    r = subprocess.run([*o.client.split(), " ".join(cmd)] if o.client else cmd, capture_output=True, text=True, cwd=o.scripts or None)
    out = r.stdout + r.stderr
    if r.returncode or "FATAL" in out:
        lines = [l for l in out.splitlines() if "FATAL" in l] or out.splitlines()[-3:]
        return {"failed": " / ".join(lines[:2])[:400]}
    if what != "run":
        return {}
    num = lambda p: float(re.search(p, out).group(1))
    return {"tps": num(r"transactions:\s+\d+\s+\(([\d.]+) per sec"), "qps": num(r"queries:\s+\d+\s+\(([\d.]+) per sec"), "avg_ms": num(r"avg:\s+([\d.]+)"), "p99_ms": num(r"99th percentile:\s+([\d.]+)"),
            "errors": int(num(r"ignored errors:\s+(\d+)"))}


def disk(o):
    """How long the disk takes to keep 4 KB, the middle of 200, with no test running: a rented disk has slow spells."""
    path = o.folder + "/disk"
    if not os.path.exists(path):
        with open(path, "wb") as f:
            f.write(os.urandom(200 * 4096))
            os.fsync(f.fileno())
    keep, took = getattr(os, "fdatasync", os.fsync), []
    f = os.open(path, os.O_WRONLY)
    for i in range(200):
        t = time.time()
        os.pwrite(f, os.urandom(4096), i * 4096)
        keep(f)
        took.append(time.time() - t)
    os.close(f)
    return round(statistics.median(took) * 1000, 3)


def quiet(o):
    """The disk's time, once it is within what was asked, or after the longest wait; and how long that was."""
    t = time.time()
    while True:
        ms, waited = disk(o), time.time() - t
        if not o.disk_ms or ms <= o.disk_ms or waited >= o.disk_wait:
            return ms, round(waited, 1)
        time.sleep(min(5, o.disk_wait))


def options():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("folder")
    a.add_argument("--commits", choices=["safe", "fast"], default="safe")
    a.add_argument("--encrypted", action="store_true")
    a.add_argument("--engines", default="beenga,postgres,mysql")
    a.add_argument("--tests", default=",".join(READS + WRITES))
    for n, d in (("tables", 10), ("rows", 100000), ("seconds", 10), ("reps", 3), ("memory", 25)):
        a.add_argument("--" + n, type=int, default=d)
    a.add_argument("--threads", default="1,8,64")
    a.add_argument("--disk-ms", type=float, default=0)
    a.add_argument("--disk-wait", type=int, default=1200)
    a.add_argument("--client", default="")
    a.add_argument("--address", default="127.0.0.1")
    for n in ("beengad", "pg-bin", "mysqld", "sysbench", "scripts", "out"):
        a.add_argument("--" + n)
    o = a.parse_args()
    o.folder = os.path.abspath(o.folder)
    if os.path.exists(o.folder) and os.listdir(o.folder):
        raise SystemExit(f"{o.folder} isn't empty: give a new folder")
    os.makedirs(o.folder, exist_ok=True)
    os.chmod(o.folder, 0o755)
    # Run as root, the servers run as users of their own, who must get to the folder.
    up = o.folder
    while not MAC and os.getuid() == 0 and up != "/":
        up = os.path.dirname(up)
        if not os.stat(up).st_mode & 0o001:
            raise SystemExit(f"PostgreSQL and MySQL run as their own users, who can't open {up}: give a folder elsewhere, such as /srv/bench-1")
    o.short = run(["mktemp", "-d", "/tmp/bench.XXXXXX"]).strip()  # a socket's path has a short limit
    root = os.path.dirname(HERE)
    o.beengad = o.beengad or find("beengad", root + "/engine/target/ship/beengad", root + "/engine/target/release/beengad")
    o.pg_bin = o.pg_bin or next((p for v in (19, 18, 17) for p in (f"/usr/lib/postgresql/{v}/bin", f"/usr/local/opt/postgresql@{v}/bin", f"/opt/homebrew/opt/postgresql@{v}/bin") if os.path.exists(p)), None)
    o.mysqld = o.mysqld or find("mysqld", "/usr/sbin/mysqld", "/opt/mysql/bin/mysqld")
    o.sysbench = o.sysbench or ("sysbench" if o.client else find("sysbench"))
    if not o.sysbench:
        raise SystemExit("sysbench isn't installed (bench/setup.sh installs everything on Ubuntu)")
    # A sysbench that isn't installed finds its scripts only from their own folder.
    beside = os.path.join(os.path.dirname(o.sysbench), "lua")
    o.scripts = o.scripts or (beside if not o.client and os.path.exists(beside + "/oltp_common.lua") else "")
    o.scripts = os.path.abspath(o.scripts) + "/" if o.scripts else ""
    o.cache = memory_mb() * o.memory // 100
    if o.encrypted:
        o.cert, o.key = o.folder + "/cert.pem", o.folder + "/key.pem"
        run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=bench", "-keyout", o.key, "-out", o.cert])
        os.chmod(o.key, 0o644)  # a key for this run alone; MySQL and PostgreSQL may run as another user
    return o


def machine():
    m = {"system": platform.platform(), "processors": os.cpu_count(), "memory_mb": memory_mb(), "when": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"), "load_before": os.getloadavg()[0]}
    try:
        m["processor"] = run(["sysctl", "-n", "machdep.cpu.brand_string"]).strip() if MAC else re.search(r"model name\s*: (.*)", open("/proc/cpuinfo").read()).group(1)
    except (AttributeError, OSError):
        pass
    return m


def main():
    o = options()
    kinds = {"beenga": (Beenga, o.beengad), "postgres": (Postgres, o.pg_bin), "mysql": (MySQL, o.mysqld)}
    servers = []
    for e in o.engines.split(","):
        kind, path = (Beenga, e.split("=", 1)[1]) if e.startswith("old=") else kinds.get(e) or sys.exit(f"no engine {e}")
        if not path:
            raise SystemExit(f"{e} wasn't found: say where it is, or leave it out with --engines")
        servers.append(Server.__new__(kind))
        servers[-1].__init__(o, e.split("=")[0], path)
    tests = o.tests.split(",")
    if set(tests) - set(READS + WRITES):
        raise SystemExit(f"no such test: {set(tests) - set(READS + WRITES)}")
    # Reads first, on rows as they were loaded; then changes; deletes last.
    tests = [t for t in READS + WRITES if t in tests]
    threads = [int(x) for x in o.threads.split(",")]
    say = lambda *a: print(*a, flush=True)
    report = {"machine": machine(), "commits": o.commits, "encrypted": o.encrypted, "tables": o.tables, "rows": o.rows, "seconds": o.seconds, "reps": o.reps, "disk_ms_asked": o.disk_ms, "disk_wait_s": o.disk_wait, "cache_mb": o.cache,
              "sysbench": run([*o.client.split(), o.sysbench, "--version"]).strip(), "engines": {}, "runs": []}
    out = o.out or o.folder + "/results.json"
    cells, live = {}, None
    try:
        for rep in range(o.reps):
            for s in servers[rep % len(servers):] + servers[:rep % len(servers)]:
                live = s
                s.clean()
                s.start()
                report["engines"][s.name] = {"version": s.version(), "settings": s.set}
                t = time.time()
                fill = lambda: sysbench(o, s, "oltp_read_write", min(o.tables, os.cpu_count()), "prepare")
                r = fill()
                if r:
                    raise SystemExit(f"{s.name} couldn't be filled: {r['failed']}")
                say(f"repeat {rep + 1}, {s.name}: filled in {time.time() - t:.1f} s")
                sysbench(o, s, "oltp_read_only", 8, "run", min(5, o.seconds))  # warm
                for test in tests:
                    for n in threads:
                        if test == "oltp_delete" and (n != threads[0] or test != tests[0]):
                            # Each run of deletes starts with every row there.
                            sysbench(o, s, "oltp_read_write", 1, "cleanup")
                            fill()
                        ms, waited = quiet(o)
                        r = sysbench(o, s, test, n, "run", o.seconds)
                        if r.get("failed"):
                            say(f"  {s.name} {test} {n}: FAILED {r['failed']}")
                        cells.setdefault((test, n), {}).setdefault(s.name, []).append(r)
                        report["runs"].append({"repeat": rep + 1, "engine": s.name, "test": test, "threads": n, "disk_ms": ms, "waited_s": waited, "disk_after_ms": disk(o), **r})
                        with open(out, "w") as f:
                            json.dump(report, f, indent=1)
                s.stop()
                s.clean()
    finally:
        if live:
            live.stop()
        shutil.rmtree(o.short, ignore_errors=True)
    names = [s.name for s in servers]
    mid = lambda l: statistics.median(x["tps"] for x in l) if all("tps" in x for x in l) else None
    say(f"\nTransactions a second, the middle of {o.reps}; commits {o.commits}{', encrypted' if o.encrypted else ''}; {o.tables} tables of {o.rows:,} rows")
    say(f"{'test':24}{'clients':>8}" + "".join(f"{n:>12}" for n in names) + (f"{names[0] + ' against the best other':>32}" if len(names) > 1 else ""))
    for (test, n), by in cells.items():
        v = [mid(by[x]) for x in names]
        best = max([x for x in v[1:] if x], default=None)
        say(f"{test:24}{n:>8}" + "".join(f"{x:>12,.0f}" if x else f"{'failed':>12}" for x in v) + (f"{v[0] / best:>31.2f}x" if v[0] and best else ""))
    if o.disk_ms:
        over = [x for x in report["runs"] if x["disk_ms"] > o.disk_ms]
        say(f"\nBegun with the disk slower than {o.disk_ms} ms, after the longest wait: {len(over)} of {len(report['runs'])} runs. Waited {sum(x['waited_s'] for x in report['runs']):.0f} s in all")
    say(f"\nEvery run: {out}")


main()
