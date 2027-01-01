<h1 align="center"><a href="https://beengadb.com"><img src="docs/pictures/banner.png" alt="BeengaDB. SQL you know. An engine built differently." width="100%"></a></h1>

<p align="center">
  <a href="https://beengadb.com/new"><img src="docs/pictures/create.png" alt="Create a free database" height="50"></a>&nbsp;
  <a href="https://beengadb.com/#ask"><img src="docs/pictures/demo.png" alt="Try the live demo" height="50"></a>
</p>

<p align="center">
  <b><a href="https://beengadb.com">beengadb.com</a></b> ·
  <a href="https://beengadb.com/quickstart">Quickstart</a> ·
  <a href="https://beengadb.com/#pricing">Pricing</a> ·
  <a href="#try-it-in-five-minutes">Run it yourself</a> ·
  <a href="docs/benchmarks.md">Benchmarks</a> ·
  <a href="docs/how-it-works.md">How it works</a>
</p>

**A SQL database that keeps your totals ready, answers questions in plain English, and encrypts everything against tomorrow's computers.** It speaks MySQL's protocol, so the drivers and tools you have already work.

<table>
<tr>
<td width="50%" valign="top"><h3>🧱 Built from scratch</h3>Storage, query planner and SQL are our own Rust code. There's no MySQL or PostgreSQL inside.</td>
<td width="50%" valign="top"><h3>🔐 Post-quantum encryption</h3>Database files, their backups, and every connection whose driver supports it. <a href="#post-quantum-encryption">On by default</a>.</td>
</tr>
<tr>
<td width="50%" valign="top"><h3>🚀 Ahead in 30 of 30</h3>More transactions a second than PostgreSQL 19 and MySQL 26.10 in <a href="#how-fast">every sysbench case we ran</a>.</td>
<td width="50%" valign="top"><h3>💚 Open source</h3><a href="LICENSE">Apache 2.0</a>. Run it yourself, or let us <a href="https://beengadb.com">host it</a>.</td>
</tr>
</table>

## See it

```sql
ASK 'which 5 customers spent the most?';

SELECT SUM(amount), COUNT(*) FROM lines WHERE customers_id = 1;     -- no rows read, however many there are

UPDATE member SET points = points + 10 WHERE league_id = 1;         -- 100,000 rows, kept as one rule
```

## What you get

| | |
|---|---|
| 🗣️ [Ask in plain words](#ask-in-plain-words) | The database writes the SQL, shows it, and runs it with your rights |
| ⚡ [Totals always ready](#totals-always-ready) | `SUM` and `COUNT` for every owner, kept as rows change |
| 🏆 [Live leaderboards](#live-leaderboards) | Top lists that are never sorted when you ask |
| 🛡️ [Rules on totals](#rules-on-totals) | "This account can't go below zero", held by the database itself |
| 🧮 [Huge updates as one rule](#huge-updates-as-one-rule) | Change 100,000 rows without rewriting them |
| 🤝 [No queue at a busy row](#no-queue-at-a-busy-row) | Many people can add to one counter at once |
| 🔐 [Post-quantum encryption](#post-quantum-encryption) | Connections, files, backups and signed history. On by default, nothing to set up but your keys |
| 🧾 [History you can check](#history-you-can-check) | A chained log, and signatures that show nobody rewrote it |
| 🔎 [Cost before you run](#cost-before-you-run) | `EXPLAIN` gives the most rows a query can read |
| 🐬 [Works with MySQL tools](#works-with-mysql-tools) | Drivers, ORMs, `mysqldump`, stored procedures |
| 🧰 [Ready to operate](#ready-to-operate) | Daily backups, one database restored on its own, a standby, limits |
| 🚀 [Fast](#how-fast) | Ahead of PostgreSQL 19 and MySQL 26.10 in all 30 sysbench cases we ran, with fast commits, safe ones, and encryption |

## Try it in five minutes

> **Nothing to install:** [create a free database at beengadb.com](https://beengadb.com/new). It's a public beta, free up to 100 MB, and no card is needed.

You need Rust, CMake, a C compiler and a MySQL client.

```
cd engine
cargo build --release --features server --locked
target/release/beengad mydata 4406 --insecure     # this machine only, no passwords, no encryption
```

In another terminal, from the top folder:

```
mysql -h 127.0.0.1 -P 4406 -u root --ssl-mode=DISABLED -t < examples/tour.sql
```

[examples/tour.sql](examples/tour.sql) runs most of what is on this page. Your own app connects to `mysql://root@127.0.0.1:4406/tour`. For passwords, encryption, backups and a standby, see [docs/server.md](docs/server.md).

## What makes it different

### Ask in plain words

Give the server a Claude API key, and anyone with a MySQL client can ask:

```
mysql> ASK 'who spent the most?';
| Question | SQL                                                    | Note                               | Outcome     |
|        1 | SELECT c.name, SUM(l.amount) AS spent FROM lines l ... | Counting every order, open or not. | gave 2 rows |

| name | spent |
| Ben  | 45.00 |
| Chen |  7.25 |

mysql> ASK 'cancel order 3';
|        2 | UPDATE orders SET status = 'cancelled' WHERE id = 3    |                                    | waits for ASK CONFIRM 2 |

mysql> ASK CONFIRM 2;
```

- **You always see the SQL,** and it runs with your own rights, never more.
- **A change waits for your yes.** Nothing is written until `ASK CONFIRM`. Dropping or altering a table is refused.
- **The model never sees your rows.** It gets table and column names, types and comments, and only for tables you may read. `SHOW ASK PROMPT` prints exactly what it is told.
- **You stay in charge of cost:** a limit on questions a day, and on the rows a question may read.
- **Every question is on record,** with its SQL and what came of it: `SHOW QUESTIONS`.

How to turn it on: [docs/ask.md](docs/ask.md).

### Totals always ready

Say who owns what with one word, `IN`:

```sql
CREATE TABLE customers (name VARCHAR(60) NOT NULL);
CREATE TABLE orders IN customers (status VARCHAR(20) NOT NULL DEFAULT 'open');
CREATE TABLE lines IN orders (item VARCHAR(60) NOT NULL, qty INT NOT NULL, price DECIMAL(10,2) NOT NULL,
  amount DECIMAL(12,2) AS (qty * price) STORED);

EXPLAIN SELECT SUM(amount), COUNT(*) FROM lines WHERE customers_id = 1;
-- kept totals of lines: no rows read
```

That one word does four jobs: rows are stored next to their owner, the links are indexed, deleting an owner takes what it owns, and totals are kept at every level. No summary tables, no triggers, no nightly job, no cache to go stale.

A plain MySQL `FOREIGN KEY ... ON DELETE CASCADE` to a table's `id` does the same, so an app or ORM gets this without knowing.

### Live leaderboards

```sql
CREATE TOP LIST best ON customers BY SUM(lines.amount);

SELECT customers_id, SUM(amount) FROM lines GROUP BY customers_id ORDER BY SUM(amount) DESC LIMIT 10;
-- EXPLAIN says: top list best: the first 10 entries ... no rows read
```

The list moves with every change, in the same transaction. People often add Redis to an app for this.

### Rules on totals

```sql
CREATE TABLE entries IN accounts (amount DECIMAL(12,2) NOT NULL,
  CONSTRAINT no_overdraft CHECK (SUM(amount) >= 0));

INSERT INTO entries (accounts_id, amount) VALUES (1, -80);
-- ERROR: check no_overdraft is violated: the entries of accounts 1 would total -10.00
```

Two people spending the same money at the same moment can't both get through. The usual answer is a trigger or locks in every app that writes.

### Huge updates as one rule

`UPDATE member SET points = points + 10 WHERE league_id = 1` is written down as that sentence: "everything under league 1, points + 10". The rows aren't rewritten. Reads apply the rule, and totals and top lists are right at once. It works inside a transaction, and `ROLLBACK` takes the rule away. The tour does it to 100,000 rows; watch the time your client prints. [docs/sql.md](docs/sql.md#huge-updates) says which updates qualify.

### No queue at a busy row

A view counter, a stock level, a daily total: everyone updates the same row. Here, `SET n = n + 1` from many transactions at once doesn't make each wait for the one before to commit.

### Post-quantum encryption

Someone can record your traffic or copy your backup today, and open it once large quantum computers exist. BeengaDB guards against that now, and not only on the wire:

- **Connections:** TLS 1.3 with X25519 and ML-KEM-768 together, NIST's post-quantum standard. Older clients get ordinary TLS key exchange. The certificate that proves which server it is still uses today's signatures: that part can't be broken after the fact by someone who recorded the traffic.
- **Files:** AES-256-GCM, with keys wrapped by the same pair. The log, the data and the backups. It's on unless you turn it off.
- **History:** the log can be signed with ML-DSA-65, so a signature can't be forged later either.

| Out of the box | BeengaDB | PostgreSQL 19 | MySQL 9.5 | MySQL 26.7 |
|---|---|---|---|---|
| Post-quantum key exchange | On | Off. You can add it to `ssl_groups` with OpenSSL 3.5 | No | Yes, with OpenSSL 3.5 |
| Files encrypted by the database | On | Not built in. The manual points to disk encryption | Off. You can turn it on | Not checked |
| File keys wrapped with a post-quantum scheme | On | No | None found | None found |
| History signed with a post-quantum signature | Built in | No | None found | None found |

As of 30 December 2026. We asked BeengaDB and MySQL 9.5.0 themselves with OpenSSL 3.6; the rest is from their manuals. MariaDB has the key exchange too. Tell us if a line is out of date.

- **Accounts:** passwords are taken only over TLS, repeated wrong ones lock the name, and rights go down to a single table.

### History you can check

Every commit carries a hash of all commits before it. Change one byte of the past and the chain breaks. Sign the latest hash with ML-DSA-65, also post-quantum, and hand it to an auditor: later they can check that the history they saw is still the one you have.

```
beengad --make-signing-key seed
beengad --sign-head data seed 1
beengad --check-head data <public key> <signed head>
```

### Cost before you run

`EXPLAIN` ends with a ceiling: `cost: at most 0 rows read`. The same number stops an `ASK` that would read too much. `SERVER_STATEMENT_MS` stops anything that runs too long.

### Works with MySQL tools

- **Drivers and ORMs:** compared with MySQL 26.10, statement by statement: PyMySQL, mysqlclient and MySQL Connector for Python, mysqli and PDO for PHP, MySQL's and MariaDB's drivers for Java, go-sql-driver, `mysql2` for Ruby, and `mariadb` for Node. `mysql2` for Node was compared with MySQL 9.5. Ids come as BIGINT UNSIGNED, and MariaDB's Java driver doesn't list foreign keys. For ORMs, [examples/drizzle-blog](examples/drizzle-blog) is a small app on Drizzle ORM.
- **Your data:** a `mysqldump` loads as it is. `beengad --from-mysql` suggests a schema with owners from it, CSV files load too, and `--export` writes everything back as SQL. No lock-in.
- **SQL:** joins, subqueries, `LATERAL`, `UNION`, window ranks, worked-out columns, `CHECK`, foreign keys, upserts, `ENUM`, `ALTER TABLE`, prepared statements and `information_schema`. [docs/sql.md](docs/sql.md) has the details.
- **Stored procedures,** with variables, `IF`, `CASE`, `WHILE` and several results.
- **JSON** as a real type: `data->>'$.city'`, `JSON_SET`, `JSON_CONTAINS`, `JSON_ARRAYAGG` and more, checked against MySQL's own answers.

### Ready to operate

- **Backups** the server takes by itself, each opened and checked after.
- **One database put back while the others go on:** `RESTORE DATABASE shop FROM '...' AS shop_before`.
- **A standby** that follows, answers reads, and takes over when you say `TAKE OVER`.
- **Many databases on one server,** each with its own files. Accounts can be kept to one, with their own size and connection limits: ready-made for hosting many customers.
- **No stop for saving:** checkpoints are written while everyone goes on, and only what changed.
- **One program, no parts to install.** The engine by itself has no dependencies at all.

## How fast

Transactions a second with 64 clients at once, every commit safe on disk:

| | BeengaDB | PostgreSQL 19 | MySQL 26.10 |
|---|---:|---:|---:|
| Read one row | **247,256** | 175,283 | 154,233 |
| Reads and writes mixed | **5,658** | 4,850 | 3,893 |
| Several writes together | **22,710** | 16,624 | 9,360 |
| Update an indexed column | **51,563** | 43,098 | 12,667 |
| Add a row | **45,365** | 39,313 | 13,439 |

That's five of the cases. All of them: sysbench 1.0.20 with its own scripts, unchanged, against PostgreSQL 19.0 and MySQL 26.10.0 on one rented 16-processor server, tables in memory, 10 tests with 1, 8 and 64 clients:

| | Cases ahead of PostgreSQL | Closest case | Cases ahead of MySQL | Closest case |
|---|---|---|---|---|
| Every commit safe on disk | 30 of 30 | 1.05 times | 30 of 30 | 1.45 times |
| The same, encrypted | 30 of 30 | 1.03 times | 30 of 30 | 1.40 times |
| Commits not waiting for the disk | 30 of 30 | 1.12 times | 30 of 30 | 1.23 times |

Small statements, on tables that fit in memory. The safe writes shown are from runs that waited for a quick disk, by the same rule for all three databases. [docs/benchmarks.md](docs/benchmarks.md) has every number and every run, those on a slow disk too, and [bench/](bench/README.md) runs it all again on your own machine.

## Good to know

BeengaDB is young and moving fast. Keep a backup, and export before you upgrade, since file formats can still change.

- **Text compares by its exact letters:** `'a' = 'A'` is false. Use `LOWER()` on both sides to ignore case.
- **Transactions are read committed,** also when an app asks for another level.

Moving an app from MySQL? [What's different](docs/sql.md#moving-from-mysql) has the full list, and [docs/server.md](docs/server.md) covers sizes, standbys and encryption.

## How it is tested

About 580 tests, run with the engine's own checks on as well. Many run random work against a simple model, cut a write short at every byte, or damage a file and see that it's noticed. Beside them, scripts of ours send random statements to it and to MySQL and compare the answers. We also plant bugs on purpose, some hundreds so far, and write a new test whenever none notices.

```
cd engine
cargo test --release --features server --locked
```

## License

[Apache 2.0](LICENSE). Copyright 2026 Birendra Kumar Jha. See [CONTRIBUTING.md](CONTRIBUTING.md) to help and [SECURITY.md](SECURITY.md) to report a hole.

<p align="center"><br><a href="https://beengadb.com"><b>beengadb.com</b></a> · <a href="https://beengadb.com/new">Create a free database</a> · <a href="https://beengadb.com/compatibility">What works from MySQL</a> · <a href="https://beengadb.com/security">Security</a></p>
