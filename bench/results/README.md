# Every results file

Every full or partial run on a rented server whose file we kept, good and bad. [docs/benchmarks.md](../../docs/benchmarks.md) explains the latest. Those before 30 December are of earlier versions, kept to show where it was behind. "Step" in a name is our own count of changes to the engine.

The files named `postgres19` are beside PostgreSQL 19.0 and MySQL 26.10.0. The others are beside older versions; each file names its own.

"Behind" counts the cases where the other's middle result was higher.

| File | Commits | Repeats | Cases | Behind PostgreSQL | Behind MySQL |
|---|---|---|---|---|---|
| [2026-12-27-464c51a-fast](2026-12-27-464c51a-fast.json) | fast | 3 | 30 | 17 of 30 | 8 of 30 |
| [2026-12-27-464c51a-safe](2026-12-27-464c51a-safe.json) | safe | 3 | 30 | 12 of 30 | 7 of 30 |
| [2026-12-27-step25-fast](2026-12-27-step25-fast.json) | fast | 3 | 30 | 12 of 30 | 6 of 30 |
| [2026-12-27-step25-safe](2026-12-27-step25-safe.json) | safe | 3 | 30 | 8 of 30 | 3 of 30 |
| [2026-12-27-step27-one-machine-fast](2026-12-27-step27-one-machine-fast.json) | fast | 2 | 10 | 6 of 10 | not run |
| [2026-12-27-step28-one-machine-fast](2026-12-27-step28-one-machine-fast.json) | fast | 2 | 9 | 3 of 9 | 0 of 9 |
| [2026-12-27-step28-one-machine-safe](2026-12-27-step28-one-machine-safe.json) | safe | 2 | 6 | 2 of 6 | 0 of 6 |
| [2026-12-28-step30-one-machine-fast](2026-12-28-step30-one-machine-fast.json) | fast | 2 | 6 | 4 of 6 | not run |
| [2026-12-28-step31-rest-fast](2026-12-28-step31-rest-fast.json) | fast | 3 | 12 | 1 of 12 | not run |
| [2026-12-28-step31-writes-fast](2026-12-28-step31-writes-fast.json) | fast | 3 | 6 | 4 of 6 | not run |
| [2026-12-28-step31-writes-safe](2026-12-28-step31-writes-safe.json) | safe | 3 | 6 | 2 of 6 | not run |
| [2026-12-29-public-encrypted](2026-12-29-public-encrypted.json) | safe, encrypted | 3 | 30 | 4 of 30 | 0 of 30 |
| [2026-12-29-public-fast](2026-12-29-public-fast.json) | fast | 3 | 30 | 2 of 30 | 0 of 30 |
| [2026-12-29-public-safe](2026-12-29-public-safe.json) | safe | 3 | 30 | 5 of 30 | 0 of 30 |
| [2026-12-29-step39-before-gather-safe](2026-12-29-step39-before-gather-safe.json) | safe | 3 | 30 | 9 of 30 | not run |
| [2026-12-29-step39-fast](2026-12-29-step39-fast.json) | fast | 3 | 30 | 0 of 30 | not run |
| [2026-12-29-step39-quick-fast](2026-12-29-step39-quick-fast.json) | fast | 1 | 30 | 5 of 30 | not run |
| [2026-12-29-step39-quick-safe](2026-12-29-step39-quick-safe.json) | safe | 1 | 30 | 2 of 30 | not run |
| [2026-12-29-step39-writes-safe](2026-12-29-step39-writes-safe.json) | safe | 5 | 18 | 3 of 18 | not run |
| [2026-12-29-step40-public-fast](2026-12-29-step40-public-fast.json) | fast | 3 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-29-step40-public-safe](2026-12-29-step40-public-safe.json) | safe | 3 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-29-step40-short-encrypted](2026-12-29-step40-short-encrypted.json) | safe, encrypted | 2 | 30 | 3 of 30 | 0 of 30 |
| [2026-12-30-postgres19-encrypted-uneven-disk](2026-12-30-postgres19-encrypted-uneven-disk.json) | safe, encrypted | 3 | 30 | 2 of 30 | 1 of 30 |
| [2026-12-30-postgres19-encrypted-writes-cut-short](2026-12-30-postgres19-encrypted-writes-cut-short.json) | safe, encrypted | 3 | 18 | 0 of 18 | 0 of 18 |
| [2026-12-30-postgres19-fast](2026-12-30-postgres19-fast.json) | fast | 3 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-30-postgres19-safe-uneven-disk](2026-12-30-postgres19-safe-uneven-disk.json) | safe | 3 | 30 | 2 of 30 | 1 of 30 |
| [2026-12-30-postgres19-safe-writes](2026-12-30-postgres19-safe-writes.json) | safe | 5 | 18 | 0 of 18 | 0 of 18 |
| [2026-12-30-step41-encrypted-cut-short](2026-12-30-step41-encrypted-cut-short.json) | safe, encrypted | 1 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-30-step41-encrypted](2026-12-30-step41-encrypted.json) | safe, encrypted | 3 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-30-step41-fast](2026-12-30-step41-fast.json) | fast | 3 | 30 | 0 of 30 | 0 of 30 |
| [2026-12-30-step41-first-look](2026-12-30-step41-first-look.json) | safe, encrypted | 3 | 3 | 0 of 3 | not run |
| [2026-12-30-step41-safe-uneven-disk](2026-12-30-step41-safe-uneven-disk.json) | safe | 3 | 30 | 4 of 30 | 0 of 30 |
| [2026-12-30-step41-safe-writes-slow-disk](2026-12-30-step41-safe-writes-slow-disk.json) | safe | 5 | 18 | 2 of 18 | 0 of 18 |
| [2026-12-30-step41-safe-writes](2026-12-30-step41-safe-writes.json) | safe | 3 | 18 | 0 of 18 | 0 of 18 |
