# Running the server

Every setting is an environment variable. The full list, with defaults, is at the top of [engine/src/bin/beengad.rs](../engine/src/bin/beengad.rs).

## Passwords and encryption

`beengad` below is `engine/target/release/beengad`.

```
beengad --make-keys keys                       # the files' keys. Keep a copy: without them the data is gone
openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 365 -subj /CN=localhost \
  -addext subjectAltName=DNS:localhost -addext basicConstraints=critical,CA:FALSE
beengad --add-user users app all               # reads a password of 12 characters or more
SERVER_KEYS=keys SERVER_USERS=users SERVER_TLS_CERT=cert.pem SERVER_TLS_KEY=key.pem beengad mydata 4406
mysql -h 127.0.0.1 -P 4406 -u app -p --ssl-mode=REQUIRED
```

- That certificate is for trying it out. For other machines, put your server's name in place of `localhost`, or use one from a certificate authority.
- Passwords are taken only over TLS.
- It listens on this machine only. `SERVER_BIND=0.0.0.0` opens it to others.
- In place of `all`, rights can be `read=<tables>;write=<tables>`, or `db=shop` in front to keep the account to one database.
- `SERVER_TLS_REQUIRE=1` turns away clients that don't ask for encryption.

## How safe a commit is

| `SERVER_FLUSH` | An answer to COMMIT means |
|---|---|
| `drive` | it is on the disk, past the drive's own cache |
| `system` (the default) | the system says it is on disk. On Linux this is a real sync. On a Mac the drive may still hold it in its cache |
| `later` | not yet written. Faster. If the server stops for any reason, the last moments are lost |

## Backups

```
beengad --backup mydata backups/today          # while the server runs; checked by opening it
beengad --check-backup backups/today
beengad --restore backups/today newdata        # where nothing is yet
```

Set `SERVER_KEYS` for these too if the files are encrypted. **A backup doesn't hold the keys or the accounts file.** It is read whole into memory while it is made.

`SERVER_BACKUPS=<folder>` has the server take one by itself, once a day unless `SERVER_BACKUP_HOURS` says otherwise, kept for `SERVER_BACKUP_DAYS` (7). Then:

```sql
SHOW BACKUPS;
RESTORE DATABASE shop FROM '20261229T012201Z' AS shop_before;   -- beside the one there now
RESTORE DATABASE shop FROM '20261229T012201Z';                  -- in its place; the old one is put aside for 7 days
```

This works on databases made with `CREATE DATABASE`. The server's own first one, `beenga`, can only be put beside.

## History

The log keeps every change ever made. `SERVER_HISTORY_MB=256` has the server delete the old part once it is larger than that and larger than all rows.

## A standby

Start a second server on an empty data file, with keys of its own:

```
SERVER_FOLLOW=<host>:<port> SERVER_FOLLOW_USER=<name> SERVER_FOLLOW_PASSWORD_FILE=<file> SERVER_FOLLOW_CA=<cert.pem> \
SERVER_KEYS=keys2 SERVER_USERS=users2 SERVER_TLS_CERT=cert2.pem SERVER_TLS_KEY=key2.pem beengad data2 4406
```

The account it logs in with needs every right on the first server. It answers reads and refuses writes. `SHOW STANDBY` on either says how far behind it is. `TAKE OVER` makes it take writes.

**Before `TAKE OVER`, make sure the first server is stopped and stays stopped.** Nothing here does that for you, and two servers that both took writes can't be put together again.

## From MySQL, and back

```
mysqldump ... shop > shop.sql
mysql -h 127.0.0.1 -P 4406 ... shop < shop.sql       # loads as it is
```

Loaded this way, foreign keys are on ordinary columns, because a dump turns key checks off. To have rows stored with their owners:

```
beengad --from-mysql shop.sql > schema.sql           # a suggested schema, with notes. Read it and change it
beengad --from-mysql shop.sql --schema schema.sql > load.sql
```

Each database made with `CREATE DATABASE` has a data file of its own, `mydata.databases/<name>/data`:

```
beengad --export mydata.databases/shop/data > shop.sql                  # every table and row, as SQL
beengad --export-csv mydata.databases/shop/data orders > orders.csv     # one table
```

Both work while the server runs.

## Limits

`SERVER_MAX_MB` (rows of one database), `SERVER_MAX_CONNECTIONS`, `SERVER_ACCOUNT_CONNECTIONS`, `SERVER_STATEMENT_MS`, and `SERVER_LIMITS=<file>` for limits of one account's own. `SHOW USAGE` says how much is used.

## Before you depend on it

- **Size:** it has been tried with tables of a few GB, not more. A backup reads the whole log and database into memory.
- **A standby is a moment behind,** and a person decides when it takes over.
- **File formats can still change.** Export before you upgrade.
- **Docker:** there's no ready-made image to download. You build it from the `Dockerfile`; this repository's tests build it and run the tour against it.
- **Security:** there has been no outside audit. The cryptography comes from [rustls](https://github.com/rustls/rustls) and [aws-lc-rs](https://github.com/aws/aws-lc-rs); how it is used here is our own.
